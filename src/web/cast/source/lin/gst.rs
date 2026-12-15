//! gst-launch 子进程：把 PipeWire node 或 V4L2 设备变成「BGRA 裸帧写 stdout」。
//!
//! 为什么不自己接 PipeWire / V4L2 的 DMA-BUF：一行命令行就同时拿到缩放、补黑边、
//! 格式转换、MJPEG 解码四件事，也不用为 libpipewire 的线程模型写 unsafe。
//! 代价是多一个进程和一次内存拷贝——实测 2560x1440@30 只占 6% 的核。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::web::cast::pipeline::{Captured, Mailbox, Pixels};

/// 起 gst-launch 子进程：PipeWire node → BGRA 裸帧写到 stdout。
///
/// videoscale 直接给出编码尺寸（add-borders=true，宽高比不符时补黑边不拉伸），
/// queue 限 2 帧 + leaky=downstream 防止积压，videorate 稳住帧率。
pub(super) fn spawn_screen(node: u32, width: u32, height: u32, fps: u32) -> Result<Child, String> {
    let caps = format!("video/x-raw,format=BGRA,width={width},height={height},framerate={fps}/1");
    Command::new("gst-launch-1.0")
        .arg("-q")
        .arg("pipewiresrc")
        .arg(format!("path={node}"))
        .arg("!")
        .arg("queue")
        .arg("max-size-buffers=2")
        .arg("leaky=downstream")
        .arg("!")
        .arg("videoconvert")
        .arg("!")
        .arg("videoscale")
        .arg("add-borders=true")
        .arg("!")
        .arg("videorate")
        .arg("!")
        .arg(caps)
        .arg("!")
        .arg("fdsink")
        .arg("fd=1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("启动 gst-launch-1.0 失败（装 gstreamer1.0-tools / plugins-* 没？）：{error}"))
}

/// 起 gst 子进程：V4L2 设备 → BGRA 裸帧写到 stdout。
pub(super) fn spawn_camera(
    index: u32,
    input_caps: Option<&str>,
    jpegdec: bool,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<Child, String> {
    let mut command = Command::new("gst-launch-1.0");
    command
        .arg("-q")
        .arg("v4l2src")
        .arg(format!("device=/dev/video{index}"))
        // 显式用 mmap：v4l2loopback 的 dmabuf 支持看内核版本，别赌。
        .arg("io-mode=mmap");
    if let Some(caps) = input_caps {
        command.arg("!").arg(caps);
    }
    if jpegdec {
        command.arg("!").arg("jpegdec");
    }
    let caps = format!("video/x-raw,format=BGRA,width={width},height={height},framerate={fps}/1");
    command
        .arg("!")
        .arg("queue")
        .arg("max-size-buffers=2")
        .arg("leaky=downstream")
        .arg("!")
        .arg("videoconvert")
        .arg("!")
        .arg("videoscale")
        .arg("add-borders=true")
        .arg("!")
        .arg("videorate")
        .arg("!")
        .arg(caps)
        .arg("!")
        .arg("fdsink")
        .arg("fd=1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("启动 gst-launch-1.0 失败（装 gstreamer1.0-tools / plugins-good 没？）：{error}"))
}

/// 从 gst stdout 按 W*H*4 读裸帧，覆盖信箱。
///
/// `closing` 是我们自己关管道时的标记：那时 EOF 属正常收工，不报错也不置标志。
/// `failed` 有值时（相机路径）把「采集中断」记在它上面，而不是会话的 `stop`——
/// 这样启动失败换下一级/下一台设备时，不会把整个会话提前按停。
pub(super) fn read_frames(
    mut stdout: impl Read,
    mail: &Mailbox,
    stop: &Arc<AtomicBool>,
    closing: Option<&Arc<AtomicBool>>,
    failed: Option<&Arc<AtomicBool>>,
    width: u32,
    height: u32,
    label: &'static str,
    source: &'static str,
) -> Result<(), String> {
    let frame_len = (width as usize) * (height as usize) * 4;
    let mut buf = vec![0u8; frame_len];
    let (mut count, mut stat_at) = (0u32, Instant::now());
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match stdout.read_exact(&mut buf) {
            Ok(()) => {
                mail.publish(Captured { width, height, raw: Arc::new(buf.clone()), pixels: Pixels::Bgra });
                count += 1;
            }
            Err(error) => {
                let expected = stop.load(Ordering::Acquire)
                    || closing.map_or(false, |flag| flag.load(Ordering::Acquire));
                if expected {
                    return Ok(());
                }
                // 采集挂了要停编码侧，否则它会一直补上一帧，网页看着像卡住。
                match failed {
                    Some(flag) => flag.store(true, Ordering::Release),
                    None => stop.store(true, Ordering::Release),
                }
                return Err(format!("{source} 裸帧读取中断：{error}"));
            }
        }
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!(
                "cast {label} 采集侧: {:.1} 帧/秒 {source}",
                count as f64 / secs
            ));
            count = 0;
            stat_at = Instant::now();
        }
    }
}
