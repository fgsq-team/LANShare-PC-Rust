//! 相机：V4L2 枚举 + gst 取流。
//!
//! 为什么 Linux 上不用 nokhwa：它的 V4L2 后端（`V4LCaptureDevice::new`）会自己重建一份
//! 格式表——只收 fourcc 认得出的、离散帧间隔只收 `numerator == 1` 的、
//! `enum_frameintervals` 一报错就当空。Droidcam / v4l2loopback 这类虚拟摄像头恰恰不实现
//! 帧间隔枚举，格式表整张为空，`fulfill` 对每种请求都返回 None（连
//! `RequestedFormatType::None` 都过不去），报 "Could not get device property CameraFormat"。
//!
//! 换协商策略救不回来，所以这里直接 V4L2 + gst：v4l2src 取流、jpegdec 解 MJPEG、
//! videoconvert 转 BGRA，裸帧从 stdout 出来，交给与屏幕共用的编码循环。

use std::io::{BufRead, BufReader};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::gst;
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline::{self, Mailbox, Pump};
use crate::web::cast::scale::BoxScaler;

/// 相机帧率（与 Windows 一致）。
const CAMERA_FPS: u32 = 20;

/// 一台 /dev/video* 节点。`capture` 为假表示它现在取不到流（metadata 节点，
/// 或 loopback 的写端还没连上）。
struct CameraNode {
    index: u32,
    name: String,
    capture: bool,
}

/// fourcc → gst 的 raw 格式名（videoconvert 认这些名字）。
fn gst_raw_format(fourcc: &str) -> Option<&'static str> {
    Some(match fourcc {
        "YUYV" | "YUY2" => "YUY2",
        "UYVY" => "UYVY",
        "NV12" | "NM12" => "NV12",
        "NV21" => "NV21",
        "YU12" | "I420" => "I420",
        "YV12" => "YV12",
        "RGB3" => "RGB",
        "BGR3" => "BGR",
        "RGB4" => "RGBA",
        "BGR4" => "BGRA",
        "GREY" | "Y800" => "GRAY8",
        _ => return None,
    })
}

fn is_mjpeg(fourcc: &str) -> bool {
    matches!(fourcc, "MJPG" | "JPEG")
}

/// 这条 fourcc 能不能走通 gst：MJPEG 走 jpegdec，其余走 videoconvert。
fn decodable(fourcc: &str) -> bool {
    is_mjpeg(fourcc) || gst_raw_format(fourcc).is_some()
}

/// 枚举 /dev/video* 并标出哪些**当前**能取流。
///
/// 两类别混在一起看：UVC 会额外暴露 metadata 节点（没有 VIDIOC_G_FMT，一问就错），
/// v4l2loopback 在 `exclusive_caps=1` 且写端（Droidcam 客户端）没连上时只报
/// 「输出」能力——这两种都不能用，但名字要留着，好在错误里说清楚是哪种情况。
fn camera_nodes() -> Vec<CameraNode> {
    use v4l::capability::Flags;
    use v4l::video::Capture;

    let mut out = Vec::new();
    for node in v4l::context::enum_devices() {
        let index = node.index() as u32;
        let Ok(device) = v4l::Device::new(index as usize) else { continue };
        let readable = device.format().is_ok();
        let capture = match device.query_caps() {
            Ok(caps) => caps.capabilities.contains(Flags::VIDEO_CAPTURE),
            // 老驱动不报 caps 就当它能采，交给下面读格式去证伪。
            Err(_) => readable,
        };
        if !readable && !capture {
            continue;
        }
        out.push(CameraNode {
            index,
            name: node.name().unwrap_or_else(|| format!("/dev/video{index}")),
            capture: readable && capture,
        });
    }
    out.sort_by_key(|node| node.index);
    out
}

/// 把设备推到它支持的**最大分辨率**。枚举时完全不看帧间隔——虚拟摄像头
/// 常常不实现 VIDIOC_ENUM_FRAMEINTERVALS，一看就整张表为空。
/// 虚拟摄像头的格式由写端（Droidcam 那侧）定死，S_FMT 会被忽略或拒绝，
/// 所以这里失败也无所谓：调用方随后会重读真正生效的格式。
fn prefer_largest(device: &v4l::Device) {
    use v4l::video::Capture;

    let Ok(formats) = device.enum_formats() else { return };
    let mut best: Option<(u32, u32, v4l::FourCC)> = None;
    for description in formats {
        if !decodable(description.fourcc.str().unwrap_or("")) {
            continue;
        }
        let Ok(sizes) = device.enum_framesizes(description.fourcc) else { continue };
        for size in sizes {
            let (width, height) = match size.size {
                v4l::framesize::FrameSizeEnum::Discrete(d) => (d.width, d.height),
                v4l::framesize::FrameSizeEnum::Stepwise(s) => (s.max_width, s.max_height),
            };
            if best.map_or(true, |(bw, bh, _)| width * height > bw * bh) {
                best = Some((width, height, description.fourcc));
            }
        }
    }
    if let Some((width, height, fourcc)) = best {
        let _ = device.set_format(&v4l::Format::new(width, height, fourcc));
    }
}

/// 读设备**现在**到底在输出哪套格式。S_FMT 之后必须重读：驱动可能拒绝或调整
/// 请求（虚拟摄像头一律按写端来），gst 的输入 caps 要照读回来的这套钉。
fn read_format(device: &v4l::Device) -> Option<(u32, u32, String)> {
    use v4l::video::Capture;

    let format = device.format().ok()?;
    // 四cc 不足四位时后面补空格（"Y8  "），必须去掉再查表。
    let fourcc = format.fourcc.str().unwrap_or("").trim_end().to_owned();
    Some((format.width, format.height, fourcc))
}

pub(super) fn run(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let all = camera_nodes();
    if all.is_empty() {
        return Err("没有可用摄像头（没找到 /dev/video*）".to_owned());
    }
    // 只留下现在真能取流的节点。剩下那些仍然写进报错里：loopback 的写端
    // （Droidcam 客户端）没连上时它只报输出能力，用户需要知道是这种情况，
    // 而不是一句「没有摄像头」。
    let nodes: Vec<&CameraNode> = all.iter().filter(|node| node.capture).collect();
    if nodes.is_empty() {
        let names = all
            .iter()
            .map(|node| format!("/dev/video{}（{}）", node.index, node.name))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "找到 {names}，但它当前不能取流——虚拟摄像头的写入端（Droidcam 客户端）连上了吗？"
        ));
    }
    // PC 没有前后置：`front=false` 取第一台，`front=true` 取下一台；
    // 只有一台时「切换摄像头」就是重建同一个会话。
    let preferred = usize::from(front) % nodes.len();
    let mut failures = Vec::new();
    for offset in 0..nodes.len() {
        let node = nodes[(preferred + offset) % nodes.len()];
        match stream_camera(node, channel, generation, stop) {
            Ok(()) => return Ok(()),
            Err(error) => {
                failures.push(format!("{}：{error}", node.name));
                // 会话已经被这次失败中止（stop 置位）就别再换设备，把原因带出去。
                if stop.load(Ordering::Acquire) {
                    break;
                }
            }
        }
        // 用户点了「停止 / 关闭相机」，不必再试下一台。
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
    }
    Err(failures.join("；"))
}

/// 起一路相机会话。返回时这一路已经收工（正常停止或失败）。
fn stream_camera(
    node: &CameraNode,
    channel: &Arc<Channel>,
    generation: u64,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    // 先设到最大分辨率再读回：真实摄像头吃 S_FMT，虚拟摄像头会忽略它、
    // 读回来的就是写端那套。两种情况后面都按读回值走。
    let (source_w, source_h, fourcc) = {
        let device = v4l::Device::new(node.index as usize)
            .map_err(|error| format!("/dev/video{} 打开失败：{error}", node.index))?;
        prefer_largest(&device);
        read_format(&device).ok_or_else(|| "读不到设备格式（VIDIOC_G_FMT 失败）".to_owned())?
    };
    if !decodable(&fourcc) {
        return Err(format!(
            "设备输出 {fourcc} {source_w}x{source_h}，这条路解不了（支持 MJPG / YUYV / NV12 / I420 / YV12 / RGB / BGR / GRAY8）"
        ));
    }
    let (width, height) = pipeline::target_size(source_w, source_h);
    crate::utils::trace_log::trace(&format!(
        "camera {} 格式 {fourcc} {source_w}x{source_h} -> 编码 {width}x{height} @{CAMERA_FPS}fps",
        node.name
    ));

    // 输入 caps 尽量钉死（读回来的那套最准），但驱动不一定认 gst 的格式名，
    // 所以留退路：一级钉死 caps、二级让 v4l2src 自己协商、MJPEG 再多试一次
    // 「不钉 caps 但硬塞 jpegdec」。哪一级出画面就用哪一级。
    let log = Arc::new(std::sync::Mutex::new(String::new()));
    let attempts: &[(bool, bool)] = if is_mjpeg(&fourcc) {
        &[(true, true), (false, true), (false, false)]
    } else {
        &[(true, false), (false, false)]
    };
    let mut stream = None;
    let mut failures = Vec::new();
    for &(pinned, jpegdec) in attempts {
        log.lock().unwrap_or_else(|error| error.into_inner()).clear();
        let caps = if !pinned {
            None
        } else if is_mjpeg(&fourcc) {
            Some(format!("image/jpeg,width={source_w},height={source_h}"))
        } else {
            match gst_raw_format(&fourcc) {
                Some(format) => Some(format!("video/x-raw,format={format},width={source_w},height={source_h}")),
                None => Some("video/x-raw".to_owned()),
            }
        };
        match launch_camera_stream(node.index, caps.as_deref(), jpegdec, width, height, stop, &log) {
            Ok(spawned) => {
                stream = Some(spawned);
                break;
            }
            Err(error) => failures.push(error),
        }
    }
    let Some(mut stream) = stream else {
        return Err(failures.join("；"));
    };

    let mut pump = match Pump::new(Kind::Camera, width, height, 0, CAMERA_FPS, channel, generation) {
        Ok(pump) => pump,
        Err(error) => {
            // 编码器起不来也要把 gst 收干净，否则留下一个孤儿进程一直写管道。
            stream.closing.store(true, Ordering::Release);
            let _ = stream.child.kill();
            let _ = stream.child.wait();
            let _ = stream.reader.join();
            return Err(error);
        }
    };
    let mut scaler = BoxScaler::new(width, height);
    // 与屏幕共用「信箱 → 缩放 → 编码 → 出片」这套循环，只是节拍是 20fps，
    // 而且要多盯一个 `failed`：gst 中途断了得立刻收手。
    let result = pipeline::frames_loop(
        &mut pump,
        &mut scaler,
        &stream.mail,
        &[stop, &stream.failed],
        CAMERA_FPS,
    );
    // 先杀 gst 再 join：读线程可能正卡在等下一帧，杀掉子进程关掉管道让它立刻返回。
    stream.closing.store(true, Ordering::Release);
    let _ = stream.child.kill();
    let _ = stream.child.wait();
    let read = stream.reader.join().unwrap_or_else(|_| Err("采集线程异常退出".to_owned()));
    crate::utils::trace_log::trace(&format!("camera 收工: 编码侧 {result:?} 采集侧 {read:?}"));
    if stream.failed.load(Ordering::Acquire) {
        return Err(match read {
            Err(error) => error,
            Ok(()) => "gst 采集链路意外中断".to_owned(),
        });
    }
    result.and(read)
}

/// 一路已经跑起来的 gst 采集：子进程 + 读线程 + 信箱 + 中断标记。
struct CameraStream {
    child: Child,
    reader: std::thread::JoinHandle<Result<(), String>>,
    mail: Arc<Mailbox>,
    closing: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}

/// 起 gst 并等第一帧；4 秒没画面就算这次尝试失败（插件缺 / 格式协商不过）。
fn launch_camera_stream(
    index: u32,
    input_caps: Option<&str>,
    jpegdec: bool,
    width: u32,
    height: u32,
    stop: &Arc<AtomicBool>,
    log: &Arc<std::sync::Mutex<String>>,
) -> Result<CameraStream, String> {
    let mut child = gst::spawn_camera(index, input_caps, jpegdec, width, height, CAMERA_FPS)?;
    let stdout = child.stdout.take().ok_or_else(|| "gst stdout 没打开".to_owned())?;
    // gst 的 stderr 收着：起不来时把最后一行塞进错误里，别让人去猜缺哪个插件。
    if let Some(stderr) = child.stderr.take() {
        let log = Arc::clone(log);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                crate::utils::trace_log::trace(&format!("gst: {line}"));
                let mut sink = log.lock().unwrap_or_else(|error| error.into_inner());
                sink.push_str(&line);
                sink.push('\n');
            }
        });
    }

    // `closing` 是「我们自己要关 gst」的标记：读线程看到它以后，管道 EOF 就不算故障、
    // 也不去置 stop，这样这一级失败还能换下一级/下一台设备再试。
    let closing = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let mail = Arc::new(Mailbox::new());
    let (reader_mail, reader_stop, reader_closing, reader_failed) = (
        Arc::clone(&mail),
        Arc::clone(stop),
        Arc::clone(&closing),
        Arc::clone(&failed),
    );
    let reader = std::thread::spawn(move || {
        gst::read_frames(
            stdout,
            &reader_mail,
            &reader_stop,
            Some(&reader_closing),
            Some(&reader_failed),
            width,
            height,
            "camera",
            "gst",
        )
    });

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut started = false;
    while Instant::now() < deadline {
        if mail.pending() {
            started = true;
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !started {
        closing.store(true, Ordering::Release);
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        let hint = log.lock().unwrap_or_else(|error| error.into_inner()).trim().to_owned();
        return Err(match hint.lines().last() {
            Some(line) if !line.is_empty() => format!("gst 没出画面：{line}"),
            _ => "gst 没出画面（4 秒内一帧都没有）".to_owned(),
        });
    }
    Ok(CameraStream { child, reader, mail, closing, failed })
}
