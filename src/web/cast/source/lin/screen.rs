//! 屏幕采集：mutter ScreenCast + PipeWire（gst）为主路径，X11 下退回 xcap 逐帧抓屏。

use std::io::{BufRead, BufReader};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{gst, monitor, screencast};
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline::{self, Captured, Mailbox, Pixels, Pump};
use crate::web::cast::scale::BoxScaler;

/// 屏幕采集的两种模式：mutter 私有接口（主路径）或 xcap 逐帧抓屏（X11 兜底）。
enum ScreenMode {
    Mutter { node: u32, connection: zbus::blocking::Connection },
    Xcap,
}

pub(super) fn run(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let (connector, source_w, source_h) = monitor::detect();
    let (width, height) = pipeline::target_size(source_w, source_h);
    let fps = pipeline::SCREEN_FPS;

    // 主路径不通就退回 xcap（只在真·X11 会话里有意义；Wayland 下会看到 Xwayland 根窗口）。
    let mode = match screencast::open(&connector) {
        Ok((node, connection)) => ScreenMode::Mutter { node, connection },
        Err(error) => {
            crate::utils::trace_log::trace(&format!("cast screen mutter ScreenCast 不可用（{error}），退回 xcap"));
            ScreenMode::Xcap
        }
    };

    let mut pump = Pump::new(Kind::Screen, width, height, 0, fps, channel, generation)?;
    // gst 已把画面缩到编码尺寸并补好黑边，BoxScaler 在 Linux 上是直通。
    let mut scaler = BoxScaler::new(width, height);
    crate::utils::trace_log::trace(&format!(
        "cast screen 尺寸: 显示器 {source_w}x{source_h} -> 编码 {width}x{height} @{fps}fps"
    ));

    let mail = Arc::new(Mailbox::new());
    let (capture, mut gst): (std::thread::JoinHandle<Result<(), String>>, Option<Child>) = match mode {
        ScreenMode::Mutter { node, connection } => {
            let mut child = gst::spawn_screen(node, width, height, fps)?;
            let stdout = child.stdout.take().ok_or_else(|| "gst stdout 没打开".to_owned())?;
            let stderr = child.stderr.take();
            if let Some(stderr) = stderr {
                std::thread::spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        crate::utils::trace_log::trace(&format!("gst: {line}"));
                    }
                });
            }
            let mail = Arc::clone(&mail);
            let stop = Arc::clone(stop);
            let reader = std::thread::spawn(move || {
                let result = gst::read_frames(stdout, &mail, &stop, None, None, width, height, "screen", "PipeWire");
                // connection 必须活到读取线程结束；放在这里持有，退出作用域即断连。
                drop(connection);
                result
            });
            (reader, Some(child))
        }
        ScreenMode::Xcap => {
            let mail = Arc::clone(&mail);
            let stop = Arc::clone(stop);
            let reader = std::thread::spawn(move || xcap_loop(&mail, &stop));
            (reader, None)
        }
    };

    let result = pipeline::screen_loop(&mut pump, &mut scaler, &mail, stop, fps);
    // 先杀 gst 再 join：read_exact 可能正卡在等下一帧，杀掉子进程关掉管道让它立刻返回。
    // 正常停帧时 stop 已经置位，`gst::read_frames` 会把这次 EOF 当成干净收工。
    if let Some(child) = gst.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let captured = capture.join().unwrap_or_else(|_| Err("采集线程异常退出".to_owned()));
    crate::utils::trace_log::trace(&format!("cast screen 收工: 编码侧 {result:?} 采集侧 {captured:?}"));
    result.and(captured)
}

/// X11 兜底：xcap 逐帧抓屏。Monitor 里有裸指针不是 Send，只能在线程内枚举。
fn xcap_loop(mail: &Mailbox, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .next()
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    let (mut count, mut stat_at) = (0u32, Instant::now());
    while !stop.load(Ordering::Acquire) {
        match monitor.capture_image() {
            Ok(frame) => {
                let (width, height) = (frame.width(), frame.height());
                mail.publish(Captured { width, height, raw: Arc::new(frame.into_raw()), pixels: Pixels::Rgba });
                count += 1;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!("cast screen 采集侧: {:.1} 帧/秒 X11 逐帧抓屏（xcap）", count as f64 / secs));
            count = 0;
            stat_at = Instant::now();
        }
    }
    Ok(())
}
