//! Windows 屏幕采集：DXGI 桌面复制为主路径，xcap 逐帧抓屏兜底。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline::{self, Captured, Mailbox, Pixels, Pump};
use crate::web::cast::scale::BoxScaler;

pub(super) fn run(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let screen_index = 0usize;
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .nth(screen_index)
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    let (source_w, source_h) = (monitor.width().map_err(|e| e.to_string())?, monitor.height().map_err(|e| e.to_string())?);
    drop(monitor);
    let (width, height) = pipeline::target_size(source_w, source_h);
    let fps = pipeline::SCREEN_FPS;
    let mut pump = Pump::new(Kind::Screen, width, height, 0, fps, channel, generation)?;
    let mut scaler = BoxScaler::new(width, height);
    crate::utils::trace_log::trace(&format!(
        "cast screen 尺寸: 显示器 {source_w}x{source_h} -> 编码 {width}x{height} @{fps}fps"
    ));

    // 采集与编码分两条线程：抓屏一帧要 30ms，编码一帧只要十几毫秒，
    // 串行相加就被卡在 15fps；并行后帧率由较慢的一侧决定。
    let mail = Arc::new(Mailbox::new());
    let capture = {
        let mail = Arc::clone(&mail);
        let stop = Arc::clone(stop);
        std::thread::spawn(move || {
            if let Err(error) = capture_loop(screen_index, mail, stop) {
                crate::utils::trace_log::trace(&format!("cast screen 采集线程退出：{error}"));
            }
        })
    };

    let result = pipeline::screen_loop(&mut pump, &mut scaler, &mail, stop, fps);
    let _ = capture.join();
    result
}

/// 采集线程：不停抓屏，抓到就把信箱里那一槽覆盖掉。
///
/// 优先 DXGI 桌面复制（常驻会话，取一帧 2~3ms，跟得上显示器 60Hz）；
/// 拿不到才退回 xcap 逐帧抓屏（每帧新建 WGC 会话，30~40ms/帧）。
fn capture_loop(index: usize, mail: Arc<Mailbox>, stop: Arc<AtomicBool>) -> Result<(), String> {
    // 个别显卡驱动上桌面复制会给出黑屏/花帧，留一个开关能强制回到 xcap：
    // `LANSHARE_CAST_CAPTURE=xcap`。
    let forced = std::env::var("LANSHARE_CAST_CAPTURE").unwrap_or_default();
    let try_dxgi = !forced.eq_ignore_ascii_case("xcap");
    if try_dxgi {
        match crate::web::cast::dxgi::Duplicator::new(index) {
            Ok(mut duplicator) => {
                let (width, height) = duplicator.size();
                crate::utils::trace_log::trace(&format!("cast screen 采集模式: DXGI 桌面复制 {width}x{height}"));
                match dxgi_loop(index, &mut duplicator, &mail, &stop) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        crate::utils::trace_log::trace(&format!("cast screen 桌面复制中断（{error}），退回 xcap"))
                    }
                }
            }
            Err(error) => crate::utils::trace_log::trace(&format!("cast screen 桌面复制不可用（{error}），退回 xcap")),
        }
    } else {
        crate::utils::trace_log::trace("cast screen 采集模式: xcap 逐帧抓屏（手动指定）");
    }
    xcap_loop(index, mail, stop)
}

/// 桌面复制主循环。
///
/// 画面静止时 `AcquireNextFrame` 会超时返回 `Idle`——这里什么都不做，让编码侧重发
/// 上一帧撑住时间线即可；空转才会白白吃一个核。
fn dxgi_loop(
    index: usize,
    duplicator: &mut crate::web::cast::dxgi::Duplicator,
    mail: &Mailbox,
    stop: &AtomicBool,
) -> Result<(), String> {
    use crate::web::cast::dxgi::Grabbed;
    use std::sync::atomic::Ordering;

    let (mut count, mut stat_at) = (0u32, Instant::now());
    let mut reconnect = 0u32;
    while !stop.load(Ordering::Acquire) {
        // 编码侧还没消化上一帧，就不要再做一次 14.7MB 的 GPU→内存拷贝：
        // 桌面复制给帧比编码快得多，不拦一下光 memcpy 就吃掉半个核。
        if mail.pending() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        match duplicator.grab(16) {
            Ok(Grabbed::Frame(frame)) => {
                mail.publish(Captured { width: frame.width, height: frame.height, raw: frame.bgra, pixels: Pixels::Bgra });
                count += 1;
                reconnect = 0;
            }
            Ok(Grabbed::Idle) => {}
            Ok(Grabbed::Lost) => {
                // 切分辨率、锁屏恢复、UAC 安全桌面、显卡驱动重置都会把会话掐掉。
                reconnect += 1;
                if reconnect > 5 {
                    return Err("会话反复失效".to_owned());
                }
                std::thread::sleep(Duration::from_millis(200));
                *duplicator = crate::web::cast::dxgi::Duplicator::new(index)?;
            }
            Err(error) => return Err(error),
        }
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!("cast screen 采集侧: {:.1} 帧/秒 桌面复制", count as f64 / secs));
            count = 0;
            stat_at = Instant::now();
        }
    }
    Ok(())
}

/// 回退路径：xcap 逐帧抓屏。每帧都要新建一次 WGC 会话，实测 30~40ms/帧。
fn xcap_loop(index: usize, mail: Arc<Mailbox>, stop: Arc<AtomicBool>) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    // `Monitor` 里有裸指针，不是 Send：只能在本线程内部自己枚举一份。
    let monitor = xcap::Monitor::all()
        .map_err(|error| format!("枚举显示器失败：{error}"))?
        .into_iter()
        .nth(index)
        .ok_or_else(|| "没有可用显示器".to_owned())?;
    let (mut count, mut stat_at, mut failures) = (0u32, Instant::now(), 0u32);
    while !stop.load(Ordering::Acquire) {
        match monitor.capture_image() {
            Ok(frame) => {
                let (width, height) = (frame.width(), frame.height());
                mail.publish(Captured { width, height, raw: frame.into_raw(), pixels: Pixels::Rgba });
                count += 1;
            }
            Err(_) => {
                failures += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!(
                "cast screen 采集侧: {:.1} 帧/秒 失败 {failures} 次",
                count as f64 / secs
            ));
            count = 0;
            failures = 0;
            stat_at = Instant::now();
        }
    }
    Ok(())
}
