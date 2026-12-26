//! 屏幕采集：ScreenCaptureKit 常驻会话，帧由回调送进零容量通道。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::PERMISSION_HINT;
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline::{self, Captured, Mailbox, Pixels, Pump};
use crate::web::cast::scale::BoxScaler;

pub(super) fn run(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .next()
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    // `width()` / `height()` 是显示器点数，采集侧同样按 `OutputSize::Logical` 要点数分辨率，
    // 两边口径一致：Retina 屏上不会这边按像素、那边按点算出两套尺寸。
    let (source_w, source_h) = (
        monitor.width().map_err(|error| format!("读显示器宽度失败：{error}"))?,
        monitor.height().map_err(|error| format!("读显示器高度失败：{error}"))?,
    );
    drop(monitor);
    let (width, height) = pipeline::target_size(source_w, source_h);
    let fps = pipeline::SCREEN_FPS;

    let mut pump = Pump::new(Kind::Screen, width, height, 0, fps, channel, generation)?;
    let mut scaler = BoxScaler::new(width, height);
    crate::utils::trace_log::trace(&format!(
        "cast screen 尺寸: 显示器 {source_w}x{source_h} -> 编码 {width}x{height} @{fps}fps"
    ));

    // 采集会话在采集线程里起（ScreenCaptureKit 要阻塞等 shareable content），起不起来
    // 通过 `ready` 告诉这边：权限没给时立刻把错误带给网页端，而不是让编码侧对着空信箱
    // 一直补帧，看着像「推流成功但画面不动」。
    let mail = Arc::new(Mailbox::new());
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let capture = {
        let mail = Arc::clone(&mail);
        let stop = Arc::clone(stop);
        std::thread::spawn(move || capture_loop(mail, stop, ready_tx))
    };
    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = capture.join();
            return Err(error);
        }
        Err(_) => {
            let _ = capture.join();
            return Err(format!("采集线程异常退出{PERMISSION_HINT}"));
        }
    }

    let result = pipeline::screen_loop(&mut pump, &mut scaler, &mail, stop, fps);
    let _ = capture.join();
    result
}

fn capture_loop(mail: Arc<Mailbox>, stop: Arc<AtomicBool>, ready: SyncSender<Result<(), String>>) {
    match start_stream() {
        Ok((recorder, frames)) => {
            let _ = ready.send(Ok(()));
            pump_frames(recorder, frames, &mail, &stop);
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
}

/// 起一条 ScreenCaptureKit 常驻会话：与 Windows 的桌面复制一样是一次建好、后续帧由
/// 回调送出，不像逐帧 `capture_image()` 那样每帧新建一次抓屏。
fn start_stream() -> Result<(xcap::VideoRecorder, Receiver<xcap::Frame>), String> {
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .next()
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    let options = xcap::VideoRecorderOptions::default()
        .fps(pipeline::SCREEN_FPS)
        .output_size(xcap::OutputSize::Logical)
        // 手机选「触摸映射」时画面里不该出现鼠标箭头（和 Windows DXGI 的 show_cursor 对齐）
        .captures_cursor(!crate::web::cast::input::touch_mapped());
    let (recorder, frames) = monitor
        .video_recorder_with_options(options)
        .map_err(|error| format!("ScreenCaptureKit 起不来：{error}{PERMISSION_HINT}"))?;
    recorder
        .start()
        .map_err(|error| format!("ScreenCaptureKit 启动失败：{error}{PERMISSION_HINT}"))?;
    Ok((recorder, frames))
}

fn pump_frames(recorder: xcap::VideoRecorder, frames: Receiver<xcap::Frame>, mail: &Mailbox, stop: &AtomicBool) {
    let (mut count, mut stat_at) = (0u32, Instant::now());
    while !stop.load(Ordering::Acquire) {
        match frames.recv_timeout(Duration::from_millis(200)) {
            Ok(frame) => {
                mail.publish(Captured {
                    width: frame.width,
                    height: frame.height,
                    raw: Arc::new(frame.raw),
                    pixels: Pixels::Rgba,
                });
                count += 1;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!(
                "cast screen 采集侧: {:.1} 帧/秒 ScreenCaptureKit",
                count as f64 / secs
            ));
            count = 0;
            stat_at = Instant::now();
        }
    }
    // 先丢接收端再停流：帧走的是零容量通道，回调里正卡在 send 上的那一帧没人接就
    // 永远醒不过来，stop 会白等到超时。
    drop(frames);
    let _ = recorder.stop();
}
