//! 被控端：把本机屏幕按 V5 帧推给对方，同时把对方发来的触控注入本机鼠标。
//!
//! 一条会话两条线程：
//! - 推流线程独占**写**方向（DXGI 抓屏 → 缩放 → openh264 → `1/2/8` 号帧），
//!   节拍按 30fps，抓屏比编码快时多余帧直接不做；
//! - 控制线程独占**读**方向（`5/6/7/9/11` 号帧），触控和滚轮直接交给网页投屏那套
//!   [`crate::web::cast::input`]——两边的 JSON 字段本来就是同一套。
//!
//! `Conn` 的读写各自一把锁，两条线程因此互不挡；写帧是单次 `write_all`，
//! 也不存在两个写者把一帧拆开的可能（这里只有推流线程在写）。
//!
//! 关键帧只在两种情况下补：开场（`need_key` 初值为真，第一帧必须是 IDR 对方才建得起解码器）
//! 和对方发来 `TYPE_KEY_FRAME_REQUEST`。画面静止时不重发上一帧——V5 的接收端按到达即渲染，
//! 没有容器时间线要撑，不编才对 CPU 友好。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::frame;
use super::{finish_incoming, started_incoming};
use crate::lanshare::device::Device;
use crate::lanshare::stream::Conn;
use crate::utils::trace_log;
use crate::web::cast::input;

/// 控制状态心跳，与安卓 `ScreenCastSender` 的 3 秒一致。
const STATUS_INTERVAL: Duration = Duration::from_secs(3);

/// 非 macOS 平台不需要权限提示；macOS 上复用网页投屏那一句（辅助功能另算，见 `input::mac`）。
#[cfg(target_os = "macos")]
const PERMISSION_HINT: &str = crate::web::cast::source::mac::PERMISSION_HINT;
#[cfg(not(target_os = "macos"))]
const PERMISSION_HINT: &str = "";

/// 一条「对方看本机」的会话。句柄留在 [`super`] 里只为「停止共享」与横幅状态。
pub struct Session {
    device: Device,
    conn: Conn,
    /// 推流与控制两条线程共用停止标记；置位后由 `stop` 方负责 `shutdown` 唤醒对方。
    stop: Arc<AtomicBool>,
    /// 对方要关键帧（`TYPE_KEY_FRAME_REQUEST`）时置位，推流线程在下一帧前消费。
    need_key: Arc<AtomicBool>,
}

impl Session {
    /// 用户已同意（`1102` 已写出）之后调用：起线程并交回句柄。
    pub(super) fn start(conn: Conn, device: Device) -> Arc<Self> {
        // macOS 直连投屏的控制靠 CGEvent，第一次被控时若还没给「辅助功能」权限就
        // 借用户点「同意」这一刻弹系统授权框，免得控制一直静默失效。
        #[cfg(target_os = "macos")]
        if input::model().is_none() {
            input::request_permission();
        }
        let session = Arc::new(Self {
            device,
            conn,
            stop: Arc::new(AtomicBool::new(false)),
            need_key: Arc::new(AtomicBool::new(true)),
        });
        let worker = {
            let session = Arc::clone(&session);
            std::thread::Builder::new().name("lanshare-cast-target".to_owned()).spawn(move || session.run())
        };
        if let Err(error) = worker {
            trace_log::trace(&format!("cast v5 推流线程起不来: {error}"));
            session.conn.shutdown();
        }
        session
    }

    /// 横幅与「停止共享」上的对端名字。
    pub(super) fn peer(&self) -> String {
        self.device.name.clone()
    }

    pub(super) fn device(&self) -> Device {
        self.device.clone()
    }

    /// 对端地址：握手里的 `devIp` 优先，缺了就用这条连接的真实地址。明细上只留个设备名
    /// 不够，用户认的是 IP。
    pub(super) fn peer_ip(&self) -> String {
        if !self.device.ip.is_empty() {
            return self.device.ip.clone();
        }
        self.conn.remote_addr().map(|addr| addr.ip().to_string()).unwrap_or_default()
    }

    /// 用户点「停止共享」/ 引擎收摊：两条线程都会因连接断开而退出。
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.conn.shutdown();
    }

    fn run(self: Arc<Self>) {
        started_incoming(&self);
        let reader = {
            let conn = self.conn.clone();
            let stop = Arc::clone(&self.stop);
            let need_key = Arc::clone(&self.need_key);
            std::thread::spawn(move || control_loop(conn, stop, need_key))
        };
        let result = self.stream_loop();
        self.stop.store(true, Ordering::Release);
        // 先让对端收到「我停了」，再关连接：安卓观看端据此正常收窗，而不是报链路错误
        let _ = frame::write(&self.conn, frame::TYPE_STOP, &[]);
        self.conn.shutdown();
        // 断在「按住」状态时对方那边不知道，本机鼠标会一直压着左键
        input::release_all();
        let _ = reader.join();
        match result {
            Ok(()) => trace_log::trace("cast v5 被控会话结束"),
            Err(error) => trace_log::trace(&format!("cast v5 被控会话结束（{error}）")),
        }
        finish_incoming(&self);
    }

    /// 抓屏 → 编码 → 出帧，直到停止或写失败（对端断了）。
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn stream_loop(&self) -> Result<(), String> {
        use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer};

        use crate::web::cast::pipeline::{Mailbox, Pixels};

        let (source_w, source_h) = monitor_size(0)?;
        let (mut width, mut height) = encode_size(source_w, source_h);
        let mut encoder = new_encoder(width, height)?;
        let mut scaler = crate::web::cast::scale::BoxScaler::new(width, height);
        let started = Instant::now();
        let interval = Duration::from_micros(1_000_000 / crate::web::cast::pipeline::SCREEN_FPS as u64);
        let mut last_emit: Option<Instant> = None;
        // 参数集没发出去之前一帧都不发：对方拿不到 SPS/PPS 就是黑屏，发了也是白编
        let mut config_sent = false;
        let mut status_at = started;
        // 单帧分账：编码与「写 socket」分开看，才知道顿是卡在 CPU 还是卡在链路/对端。
        // 网页那条路有 `Pump::report`，这条以前一个数字都没有。
        let mut frames = 0u64;
        let mut enc_us = 0u64;
        let mut write_us = 0u64;
        let mut peak_ms = 0u64;
        let mut report_at = started;
        // 抓屏与编码拆成两条线程（和网页那条路同构，见 `source/win/screen.rs`）：串在一条
        // 线上是「等画面变化 + 14.7MB 拷贝 + 缩放 + 编码」相加 ≈ 40ms，帧率压在 16fps，
        // 而这一路往往是共享桌面复制的 owner，它慢就把同时在看网页的那条一起拖死。
        let mail = Arc::new(Mailbox::new());
        let grab = Grab::start(Arc::clone(&mail), Arc::clone(&self.stop));
        trace_log::trace(&format!("cast v5 被控开始推流: 屏幕 {source_w}x{source_h} -> 编码 {width}x{height}"));

        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if self.need_key.swap(false, Ordering::AcqRel) {
                encoder.force_intra_frame();
            }
            // 采集比编码快时按 30fps 掐节拍，比它慢时来一帧发一帧（不为对齐把两帧并一帧）。
            // 锚点取「这一帧开始处理」而不是「上一帧发完」：放在发完之后就等于把缩放加编码
            // 那 20ms 又叠一份到 33ms 节拍上，实测整轮 56ms/帧、只有 17fps。
            if let Some(at) = last_emit {
                let wait = interval.saturating_sub(at.elapsed());
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                    // 睡满一拍再回头取帧，拿到的才是这一拍最新的画面（先取后睡会旧整整一拍）
                    continue;
                }
            }
            let Some(shot) = mail.take() else {
                // 等不到新帧只有两种可能：桌面本来就静止（采集线程还在跑），或者它已经退出了
                if let Some(error) = grab.error() {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            last_emit = Some(Instant::now());
            let (want_w, want_h) = encode_size(shot.width, shot.height);
            if (want_w, want_h) != (width, height) {
                // 换显示器 / 改分辨率 / 转屏：编码器按像素尺寸初始化，拿旧尺寸吃新缓冲会越界，
                // 而且对方必须重新拿到参数集，否则用旧 SPS 解新画面必然花屏。
                encoder = new_encoder(want_w, want_h)?;
                scaler = crate::web::cast::scale::BoxScaler::new(want_w, want_h);
                width = want_w;
                height = want_h;
                config_sent = false;
            }
            let pts_us = started.elapsed().as_micros() as i64;
            let pixels: &[u8] = if shot.width == scaler.width() && shot.height == scaler.height() {
                &shot.raw
            } else {
                scaler.resize(shot.width, shot.height, &shot.raw)?;
                scaler.buffer()
            };
            let size = (width as usize, height as usize);
            let yuv = match shot.pixels {
                Pixels::Bgra => YUVBuffer::from_bgra8_source(BgraSliceU8::new(pixels, size)),
                Pixels::Rgba => YUVBuffer::from_rgba8_source(RgbaSliceU8::new(pixels, size)),
            };
            let t_enc = Instant::now();
            let stream = encoder.encode(&yuv).map_err(|error| format!("H.264 编码失败：{error}"))?;
            let encode_time = t_enc.elapsed();
            let key_frame = matches!(stream.frame_type(), openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I);
            let annexb = stream.to_vec();
            // 码率控制主动跳帧时给空流：没有 NAL 就没什么可发的
            if annexb.is_empty() {
                continue;
            }
            if !config_sent {
                if !send_config(&self.conn, width, height, &annexb)? {
                    continue;
                }
                config_sent = true;
                status_at = Instant::now();
                send_status(&self.conn)?;
            }
            let t_write = Instant::now();
            frame::write(&self.conn, frame::TYPE_VIDEO_FRAME, &frame::video_frame(key_frame, pts_us, &annexb))
                .map_err(|error| format!("视频帧写出失败：{error}"))?;
            let write_time = t_write.elapsed();
            frames += 1;
            enc_us += encode_time.as_micros() as u64;
            write_us += write_time.as_micros() as u64;
            peak_ms = peak_ms.max((encode_time + write_time).as_millis() as u64);
            if status_at.elapsed() >= STATUS_INTERVAL {
                status_at = Instant::now();
                send_status(&self.conn)?;
            }
            if report_at.elapsed() >= Duration::from_secs(2) {
                let secs = report_at.elapsed().as_secs_f64();
                let k = frames.max(1);
                trace_log::trace(&format!(
                    "cast v5 被控诊断: 推流 {:.1}fps 编码 {:.1}ms 写出 {:.1}ms 单帧峰值 {}ms ({}x{})",
                    frames as f64 / secs,
                    enc_us as f64 / 1000.0 / k as f64,
                    write_us as f64 / 1000.0 / k as f64,
                    peak_ms,
                    width,
                    height
                ));
                frames = 0;
                enc_us = 0;
                write_us = 0;
                peak_ms = 0;
                report_at = Instant::now();
            }
        }
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    fn stream_loop(&self) -> Result<(), String> {
        Err("本平台没有屏幕采集实现".to_owned())
    }
}

/// 本机是否具备被投屏的采集能力（没有就别弹框让用户白点一次同意）。
pub(super) fn capture_supported() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

/// 读对方发来的控制帧，直到停止、断开或读到坏帧。
fn control_loop(conn: Conn, stop: Arc<AtomicBool>, need_key: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match frame::read(&conn, false) {
            Ok(None) => break,
            Ok(Some(unit)) => match unit.kind {
                frame::TYPE_TOUCH => {
                    // 安卓发的是 `phase/id/x/y/dt/t/seq`，触摸注入还要看 `via`（`"touch"` 就压掉
                    // 鼠标通路，改成注入真接触点，`id` 当 contact 编号）；没有 `btn` 就是左键，
                    // 与网页那条路的默认值一致。
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&unit.payload) else {
                        trace_log::trace("cast v5 触控 JSON 解析失败，丢弃");
                        continue;
                    };
                    input::on_command(crate::web::cast::manager::CMD_SCREEN_TOUCH, &value);
                }
                // 滚轮（手机触摸板上双指滑动）：字段与网页 22 号命令同一套，直接走同一段注入
                frame::TYPE_SCROLL => {
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&unit.payload) else {
                        trace_log::trace("cast v5 滚轮 JSON 解析失败，丢弃");
                        continue;
                    };
                    input::on_command(crate::web::cast::manager::CMD_SCREEN_SCROLL, &value);
                }
                frame::TYPE_KEY_FRAME_REQUEST => need_key.store(true, Ordering::Release),
                frame::TYPE_STOP => {
                    trace_log::trace("cast v5 对方结束了投屏");
                    break;
                }
                // TYPE_KEY（最近任务 / 桌面 / 返回）是安卓导航键，PC 没有对应物
                frame::TYPE_KEY => trace_log::trace("cast v5 收到安卓导航键，本机无对应操作"),
                // 本机不采音频：收到就丢掉（帧已按长度读满，丢掉等于跳过）
                frame::TYPE_AUDIO_CONFIG | frame::TYPE_AUDIO_FRAME => {}
                // 对方的静音开关：本机本来就没在推音频，没有要停的东西，回一行日志便于对账
                frame::TYPE_AUDIO_MUTE => trace_log::trace("cast v5 对方要求开关声音，本机未推音频"),
                other => trace_log::trace(&format!("cast v5 忽略未知控制帧 {other}")),
            },
            Err(error) => {
                trace_log::trace(&format!("cast v5 控制通道断开: {error}"));
                break;
            }
        }
    }
    stop.store(true, Ordering::Release);
    conn.shutdown();
}

/// 从关键帧码流里抽 SPS/PPS 发 `TYPE_VIDEO_CONFIG`。参数集没攒齐返回 `false`：
/// 这一帧丢掉，等下一个 IDR——发半套参数集会让对方建起一个解不出画面的解码器。
fn send_config(conn: &Conn, width: u32, height: u32, annexb: &[u8]) -> Result<bool, String> {
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    crate::web::cast::fmp4::collect_config(annexb, &mut sps, &mut pps);
    if sps.is_empty() || pps.is_empty() {
        return Ok(false);
    }
    let mut csd = Vec::new();
    for nal in sps.iter().chain(pps.iter()) {
        csd.extend_from_slice(&[0, 0, 0, 1]);
        csd.extend_from_slice(nal);
    }
    frame::write(conn, frame::TYPE_VIDEO_CONFIG, &frame::video_config(width, height, &csd))
        .map_err(|error| format!("参数集写出失败：{error}"))?;
    Ok(true)
}

/// 反向控制是否可用。同意弹框已经把「查看 + 控制」一次给完，所以恒为真；
/// 仍按协议发，是让对方的界面能显示「可控制」而不是永远灰着。
///
/// 顺带把本机输入模型（`cursor`）报出去：手机拿它决定悬浮菜单里给不给「鼠标指针」那一档，
/// 以及底部那排安卓导航键该不该显示——这些按钮对电脑没有对应物。
fn send_status(conn: &Conn) -> Result<(), String> {
    frame::write(conn, frame::TYPE_CONTROL_STATUS, &frame::status(true, input::model().or(Some("none"))))
        .map_err(|error| format!("控制状态写出失败：{error}"))
}

/// 编码尺寸：长边 1920 等比缩放取偶，与网页投屏同一套档位。
fn encode_size(width: u32, height: u32) -> (u32, u32) {
    crate::web::cast::pipeline::target_size(width, height)
}

/// 编码器：与网页投屏共用 `encoder_config`（相机实时 + Low + 切片多线程 + 关背景检测）。
/// 改之前这里单独写了一份 `ScreenContentRealTime`，1080p 单线程 172ms/帧，
/// 整机推给手机时就是那个「一卡一卡」的来源。
fn new_encoder(width: u32, height: u32) -> Result<openh264::encoder::Encoder, String> {
    use openh264::encoder::Encoder;
    use openh264::OpenH264API;

    let config = crate::web::cast::pipeline::encoder_config(width, height, crate::web::cast::pipeline::SCREEN_FPS);
    Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|error| format!("H.264 编码器初始化失败：{error}"))
}

// —————————————————————— 抓屏 ——————————————————————

/// 一帧原始画面。`bgra` 为真时按 BGRA 排列（DXGI / 部分 Linux 后端），否则 RGBA（xcap）。
///
/// 像素用 `Arc` 包着：网页投屏同时看这块屏时同一帧要广播给共享槽，
/// 多一个消费者就多拷一次 14.7MB 没有意义。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct Shot {
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
    bgra: bool,
}

/// 抓屏会话。Windows 上同一进程对同一块显示器只能建一份桌面复制，所以分两种身份：
/// `backend` 有值时本会话自己抓（并广播给共享槽），为 `None` 时只取别人的帧。
/// 详见 [`crate::web::cast::feed`]。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct Capture {
    #[cfg(windows)]
    feed: Option<crate::web::cast::feed::Feed>,
    backend: Option<Backend>,
}

/// 真正的抓屏实现：Windows 走 DXGI 桌面复制，macOS 走 ScreenCaptureKit 常驻会话，
/// 拿不到再退回 xcap 逐帧抓屏（30~40ms/帧）。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
enum Backend {
    #[cfg(windows)]
    Dxgi(Box<crate::web::cast::dxgi::Duplicator>),
    #[cfg(target_os = "macos")]
    ScreenCaptureKit {
        recorder: xcap::VideoRecorder,
        frames: std::sync::mpsc::Receiver<xcap::Frame>,
    },
    Xcap { monitor: xcap::Monitor, failures: u32 },
}

/// ScreenCaptureKit 会话退出时必须 `stop()`：xcap 的 `VideoRecorder` 没有 `Drop`。
#[cfg(target_os = "macos")]
impl Drop for Backend {
    fn drop(&mut self) {
        if let Self::ScreenCaptureKit { recorder, .. } = self {
            let _ = recorder.stop();
        }
    }
}

/// 订阅共享槽这一步的结果。
#[cfg(windows)]
enum SharedShot {
    Frame(std::sync::Arc<crate::web::cast::feed::Fed>),
    /// 这一拍没有新画面（桌面静止，与 DXGI 的 `Idle` 同义）
    Idle,
    /// 原抓屏方已退出，本会话接管
    Takeover,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Capture {
    fn open() -> Result<Self, String> {
        // 留一个强制回退开关：个别显卡驱动上桌面复制会给黑屏/花帧
        let forced = std::env::var("LANSHARE_CAST_CAPTURE").unwrap_or_default();
        #[cfg(windows)]
        {
            let feed = crate::web::cast::feed::Feed::open(0);
            if !feed.is_owner() {
                trace_log::trace("cast v5 采集模式: 复用其它投屏会话的桌面复制帧");
                return Ok(Self { feed: Some(feed), backend: None });
            }
            let backend = if forced.eq_ignore_ascii_case("xcap") { Backend::xcap()? } else { Backend::open()? };
            return Ok(Self { feed: Some(feed), backend: Some(backend) });
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "macos")]
            let backend = if forced.eq_ignore_ascii_case("xcap") { Backend::xcap()? } else { Backend::open()? };
            #[cfg(not(target_os = "macos"))]
            let backend = {
                let _ = &forced;
                Backend::open()?
            };
            Ok(Self { backend: Some(backend) })
        }
    }

    fn label(&self) -> &'static str {
        match &self.backend {
            Some(backend) => backend.label(),
            #[cfg(windows)]
            None => "共享桌面复制帧",
            // 非 Windows 没有共享槽，`open()` 一定带后端；补上这一臂只是为了穷尽匹配。
            #[cfg(not(windows))]
            None => "无可用抓屏后端",
        }
    }

    /// 这一拍能不能先不抓（省一次 14.7MB 的 GPU→内存拷贝）。
    ///
    /// 只有本会话自己在抓屏（`backend` 有值）时才谈得上拦；共享槽里那一帧还在一拍之内，
    /// 说明等着的那路投屏不会饿着。订阅别人帧的一路只传 `Arc`、不拷像素，拦它没意义。
    /// 非 Windows 没有共享槽，这一份帧没人复用，落后了就直接不抓。
    fn behind(&self, tick: Duration) -> bool {
        #[cfg(windows)]
        {
            self.backend.is_some() && self.feed.as_ref().and_then(|feed| feed.since_post()).map(|age| age < tick).unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            let _ = tick;
            self.backend.is_some()
        }
    }

    /// 取一帧。`None` = 画面没有变化（只可能出在桌面复制这条路上）。
    fn grab(&mut self) -> Result<Option<Shot>, String> {
        #[cfg(windows)]
        {
            let mut outcome = None;
            if self.backend.is_none() {
                let feed = self.feed.as_ref().ok_or("没有共享抓屏句柄")?;
                outcome = Some(shared_step(feed)?);
            }
            match outcome {
                Some(SharedShot::Frame(frame)) => {
                    return Ok(Some(Shot { width: frame.width, height: frame.height, pixels: Arc::clone(&frame.pixels), bgra: frame.bgra }))
                }
                Some(SharedShot::Idle) => return Ok(None),
                Some(SharedShot::Takeover) => {
                    trace_log::trace("cast v5 采集模式: 原抓屏方已退出，本会话接管桌面复制");
                    self.backend = Some(Backend::open()?);
                }
                None => {}
            }
        }
        let shot = match &mut self.backend {
            Some(backend) => backend.grab()?,
            None => return Err("没有可用的抓屏后端".to_owned()),
        };
        // 抓到的这一帧同时交给另一条投屏，两边共用同一次 GPU→内存拷贝
        #[cfg(windows)]
        if let Some(feed) = &self.feed {
            match &shot {
                Some(frame) => feed.publish(crate::web::cast::feed::Fed {
                    width: frame.width,
                    height: frame.height,
                    pixels: Arc::clone(&frame.pixels),
                    bgra: frame.bgra,
                }),
                None => feed.heartbeat(),
            }
        }
        Ok(shot)
    }
}

/// 采集线程：抓屏 + 把同一帧交给共享槽，抓到就覆盖信箱那一槽（旧帧直接丢，不排队）。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn capture_into(mail: Arc<crate::web::cast::pipeline::Mailbox>, stop: Arc<AtomicBool>) -> Result<(), String> {
    use crate::web::cast::pipeline::{Captured, Pixels};

    #[cfg(target_os = "linux")]
    {
        // Wayland 下 xcap 只能拿到 Xwayland 的空根窗口（实测 capture_image 报
        // "Cannot find required wayland protocol"），推流线程拿不到帧就立刻发 TYPE_STOP，
        // 手机端表现为「一到出画面就断」。所以 Linux 优先走 mutter ScreenCast + PipeWire
        // ——与网页投屏同一条路，已验证能拿到完整桌面。只有建会话失败（非 GNOME 等）
        // 才退回 xcap：那种环境通常是真·X11，xcap 才有用。
        use crate::web::cast::source::lin::{monitor, screencast};
        let (connector, source_w, source_h) = monitor::detect();
        let (width, height) = encode_size(source_w, source_h);
        match screencast::open(&connector) {
            Ok((node, connection)) => {
                trace_log::trace(&format!(
                    "cast v5 采集模式: mutter ScreenCast + PipeWire node={node}，屏幕 {source_w}x{source_h} -> 编码 {width}x{height}"
                ));
                return gst_screen_loop(node, connection, &mail, &stop, width, height);
            }
            Err(error) => {
                trace_log::trace(&format!("cast v5 mutter ScreenCast 不可用（{error}），退回 xcap"));
            }
        }
    }

    let tick = Duration::from_micros(1_000_000 / crate::web::cast::pipeline::SCREEN_FPS as u64);
    let mut capture = Capture::open()?;
    trace_log::trace(&format!("cast v5 采集线程启动: {}", capture.label()));
    while !stop.load(Ordering::Acquire) {
        if mail.pending() && capture.behind(tick) {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        if let Some(shot) = capture.grab()? {
            let pixels = if shot.bgra { Pixels::Bgra } else { Pixels::Rgba };
            mail.publish(Captured { width: shot.width, height: shot.height, raw: shot.pixels, pixels });
        }
    }
    Ok(())
}

/// Linux：mutter ScreenCast 拿到的 PipeWire node → gst 出 BGRA 裸帧写进信箱。
/// `connection` 必须活到采集结束——它是 ScreenCast session 的宿主，提前 drop 会让 node 消失。
#[cfg(target_os = "linux")]
fn gst_screen_loop(
    node: u32,
    connection: zbus::blocking::Connection,
    mail: &crate::web::cast::pipeline::Mailbox,
    stop: &Arc<AtomicBool>,
    width: u32,
    height: u32,
) -> Result<(), String> {
    use std::io::{BufRead, BufReader};

    use crate::web::cast::source::lin::gst;

    let fps = crate::web::cast::pipeline::SCREEN_FPS;
    let mut child = gst::spawn_screen(node, width, height, fps)?;
    let stdout = child.stdout.take().ok_or_else(|| "gst stdout 没打开".to_owned())?;
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                trace_log::trace(&format!("cast v5 gst: {line}"));
            }
        });
    }
    let result = gst::read_frames(stdout, mail, stop, None, None, width, height, "v5", "PipeWire");
    // read_exact 可能正卡在等下一帧：先杀子进程关管道让它立刻返回，再 join。
    let _ = child.kill();
    let _ = child.wait();
    drop(connection);
    result
}

/// 采集线程的把手：`Drop` 时置停止位并 join，所以推流循环无论从哪条路径退出（正常、出错、
/// `?` 直接返回）都不会留下一个还在满速抓屏的线程——它可能正是共享桌面复制的 owner。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct Grab {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    died: std::sync::mpsc::Receiver<String>,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Grab {
    fn start(mail: Arc<crate::web::cast::pipeline::Mailbox>, stop: Arc<AtomicBool>) -> Self {
        let (sender, died) = std::sync::mpsc::channel();
        let watcher = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            if let Err(error) = capture_into(mail, stop) {
                trace_log::trace(&format!("cast v5 采集线程退出：{error}"));
                let _ = sender.send(error);
            }
        });
        Self { stop: watcher, handle: Some(handle), died }
    }

    /// 采集线程已经退出时把原因交出去：再等下去信箱也不会有新帧。
    fn error(&self) -> Option<String> {
        self.died.try_recv().ok()
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Drop for Grab {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Windows：等共享槽里的新帧，最多等一拍（16ms）；期间发现 owner 失联就接管。
#[cfg(windows)]
fn shared_step(feed: &crate::web::cast::feed::Feed) -> Result<SharedShot, String> {
    let deadline = Instant::now() + Duration::from_millis(16);
    loop {
        if let Some(frame) = feed.take() {
            return Ok(SharedShot::Frame(frame));
        }
        if feed.claim() {
            return Ok(SharedShot::Takeover);
        }
        if Instant::now() >= deadline {
            return Ok(SharedShot::Idle);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 只显示器的像素尺寸（枚举很便宜，贵的是一次次 `capture_image`）。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn monitor_size(index: usize) -> Result<(u32, u32), String> {
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .nth(index)
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    Ok((monitor.width().map_err(|error| error.to_string())?, monitor.height().map_err(|error| error.to_string())?))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl Backend {
    fn open() -> Result<Self, String> {
        #[cfg(windows)]
        {
            match crate::web::cast::dxgi::Duplicator::new(0) {
                Ok(duplicator) => return Ok(Self::Dxgi(Box::new(duplicator))),
                Err(error) => trace_log::trace(&format!("cast v5 桌面复制不可用（{error}），改用 xcap")),
            }
        }
        #[cfg(target_os = "macos")]
        {
            match Self::sckit() {
                Ok(backend) => return Ok(backend),
                Err(error) => trace_log::trace(&format!("cast v5 ScreenCaptureKit 不可用（{error}），改用 xcap")),
            }
        }
        Self::xcap()
    }

    /// macOS：与网页投屏同一套 ScreenCaptureKit 常驻会话，一次建好后帧由回调送出。
    /// 按逻辑分辨率取帧，与 `monitor_size(0)` / 鼠标注入的点坐标同口径。
    #[cfg(target_os = "macos")]
    fn sckit() -> Result<Self, String> {
        let monitor = xcap::Monitor::all()
            .map_err(|error| format!("枚举显示器失败：{error}"))?
            .into_iter()
            .next()
            .ok_or_else(|| "没有可用显示器".to_owned())?;
        let options = xcap::VideoRecorderOptions::default()
            .fps(crate::web::cast::pipeline::SCREEN_FPS)
            .output_size(xcap::OutputSize::Logical)
            .captures_cursor(!crate::web::cast::input::touch_mapped())
            .excludes_own_windows(true);
        let (recorder, frames) = monitor
            .video_recorder_with_options(options)
            .map_err(|error| format!("ScreenCaptureKit 起不来：{error}{PERMISSION_HINT}"))?;
        recorder
            .start()
            .map_err(|error| format!("ScreenCaptureKit 启动失败：{error}{PERMISSION_HINT}"))?;
        Ok(Self::ScreenCaptureKit { recorder, frames })
    }

    fn xcap() -> Result<Self, String> {
        let monitor = xcap::Monitor::all()
            .map_err(|error| format!("枚举显示器失败：{error}{PERMISSION_HINT}"))?
            .into_iter()
            .next()
            .ok_or_else(|| "没有可用显示器".to_owned())?;
        Ok(Self::Xcap { monitor, failures: 0 })
    }

    fn label(&self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Dxgi(_) => "DXGI 桌面复制",
            #[cfg(target_os = "macos")]
            Self::ScreenCaptureKit { .. } => "ScreenCaptureKit 常驻会话",
            Self::Xcap { .. } => "xcap 逐帧抓屏",
        }
    }

    /// 取一帧。`None` = 画面没有变化（只可能出在桌面复制 / SCKit 常驻会话这两条路上）。
    fn grab(&mut self) -> Result<Option<Shot>, String> {
        match self {
            #[cfg(windows)]
            Self::Dxgi(duplicator) => Self::grab_dxgi(duplicator),
            #[cfg(target_os = "macos")]
            Self::ScreenCaptureKit { recorder, frames } => Self::grab_sckit(recorder, frames),
            Self::Xcap { monitor, failures } => Self::grab_xcap(monitor, failures),
        }
    }

    #[cfg(windows)]
    fn grab_dxgi(duplicator: &mut crate::web::cast::dxgi::Duplicator) -> Result<Option<Shot>, String> {
        use crate::web::cast::dxgi::Grabbed;

        // 会话反复失效（锁屏、切分辨率、驱动重置）时重建几次，一直拿不到就报错收摊，
        // 别在一个已经解不了的会话上把 CPU 白烧光
        for _ in 0..3 {
            // 手机选「触摸映射」时别把鼠标箭头画进画面（本机没有触摸硬件，注入会退回鼠标事件）
            duplicator.show_cursor(!crate::web::cast::input::touch_mapped());
            match duplicator.grab(16)? {
                Grabbed::Frame(frame) => {
                    return Ok(Some(Shot { width: frame.width, height: frame.height, pixels: Arc::new(frame.bgra), bgra: true }))
                }
                Grabbed::Idle => return Ok(None),
                Grabbed::Lost => {
                    std::thread::sleep(Duration::from_millis(200));
                    *duplicator = crate::web::cast::dxgi::Duplicator::new(0)?;
                }
            }
        }
        Err("桌面复制会话反复失效".to_owned())
    }

    /// ScreenCaptureKit 常驻会话取帧：回调送来的帧直接进零容量通道，等一拍（33ms）没有
    /// 新帧就当画面静止；通道断开直接报错让采集线程退出，不空转。
    #[cfg(target_os = "macos")]
    fn grab_sckit(
        recorder: &mut xcap::VideoRecorder,
        frames: &mut std::sync::mpsc::Receiver<xcap::Frame>,
    ) -> Result<Option<Shot>, String> {
        match frames.recv_timeout(Duration::from_millis(33)) {
            Ok(frame) => {
                Ok(Some(Shot { width: frame.width, height: frame.height, pixels: Arc::new(frame.raw), bgra: false }))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = recorder.stop();
                Err("ScreenCaptureKit 帧通道断开".to_owned())
            }
        }
    }

    /// 逐帧抓屏：一帧 30~40ms，帧率天然被采集侧压住。偶发失败等一下再看，
    /// 连续失败（显示器被拔掉、系统持续拒绝）才判定这条会话没救。
    fn grab_xcap(monitor: &mut xcap::Monitor, failures: &mut u32) -> Result<Option<Shot>, String> {
        match monitor.capture_image() {
            Ok(frame) => {
                *failures = 0;
                Ok(Some(Shot { width: frame.width(), height: frame.height(), pixels: Arc::new(frame.into_raw()), bgra: false }))
            }
            Err(error) => {
                *failures += 1;
                if *failures >= 30 {
                    return Err(format!("连续 {failures} 次抓屏失败：{error}{PERMISSION_HINT}"));
                }
                std::thread::sleep(Duration::from_millis(50));
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 编码档位与网页投屏同源：长边不超 1920、宽高取偶，且绝不出现 0。
    #[test]
    fn encode_size_matches_the_web_path() {
        assert_eq!(encode_size(2560, 1440), (1920, 1080));
        assert_eq!(encode_size(1080, 2400), (864, 1920));
        assert_eq!(encode_size(1, 1), (2, 2));
    }

    /// 编码器真能初始化并吐出 Annex-B（手机 MediaCodec 要的就是这个格式）。
    #[test]
    fn encoder_emits_annex_b() {
        let mut encoder = new_encoder(64, 64).expect("编码器可建");
        encoder.force_intra_frame();
        let yuv = {
            use openh264::formats::{RgbaSliceU8, YUVBuffer};
            let rgba = vec![200u8; 64 * 64 * 4];
            YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&rgba, (64, 64)))
        };
        let data = encoder.encode(&yuv).unwrap().to_vec();
        assert!(!data.is_empty());
        assert!(data.windows(4).any(|head| head == [0, 0, 0, 1]) || data.windows(3).any(|head| head == [0, 0, 1]));
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        crate::web::cast::fmp4::collect_config(&data, &mut sps, &mut pps);
        assert!(!sps.is_empty() && !pps.is_empty(), "IDR 里要带上参数集");
    }

    /// 参数集攒不齐时不能发配置帧（发半套 = 对方建一个解不出画面的解码器）。
    #[test]
    fn config_frame_needs_both_parameter_sets() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let conn = Conn::new(server).unwrap();
        assert!(!send_config(&conn, 64, 64, &[0, 0, 0, 1, 0x41, 0x01]).unwrap(), "只有片段的码流里没有参数集");
        drop(client);
        assert!(send_status(&conn).is_ok(), "控制状态帧应当可写");
    }

    /// 真机探针（默认 ignored）：Linux 下 capture_into 必须优先走 mutter ScreenCast + gst
    /// 拿到帧，而不是 xcap（Wayland 下 xcap 报 "Cannot find required wayland protocol"，
    /// 会让手机端一到出画面就断）。在有 GNOME + PipeWire 的会话里跑：
    ///   cargo test --lib v5_capture_yields_frames -- --ignored --nocapture
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "需要真实 GNOME/Wayland + PipeWire 会话"]
    fn v5_capture_yields_frames_via_mutter() {
        use crate::web::cast::pipeline::Mailbox;

        let mail = Arc::new(Mailbox::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (m, s) = (Arc::clone(&mail), Arc::clone(&stop));
        let worker = std::thread::spawn(move || capture_into(m, s));
        let mut frames = 0usize;
        for _ in 0..150 {
            if mail.take().is_some() {
                frames += 1;
                if frames >= 3 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        stop.store(true, Ordering::Release);
        let _ = worker.join();
        assert!(frames >= 3, "mutter+gst 应在 15 秒内出至少 3 帧，实际 {frames}");
    }
}
