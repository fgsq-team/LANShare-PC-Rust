//! Windows 屏幕采集：DXGI 桌面复制为主路径，xcap 逐帧抓屏兜底。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::web::cast::feed::Feed;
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
/// 优先 DXGI 桌面复制（常驻会话，取一帧 2~3ms，跟得上显示器 60Hz）。但同一进程对同一块
/// 显示器只能建一份复制会话，网页投屏和手机投屏同时开时后起的那条必然失败，所以按
/// [`Feed`] 分工：先到的当 owner 真正抓屏并把帧广播出去，后到的直接取共享帧。
/// 两边都建不起会话才退回 xcap 逐帧抓屏（每帧新建 WGC 会话，实测 30~40ms/帧）。
fn capture_loop(index: usize, mail: Arc<Mailbox>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let feed = Feed::open(index);
    loop {
        if !feed.is_owner() {
            // `true` = 原 owner 退出后接管成功，回到循环按 owner 身份重走一遍
            if shared_loop(&feed, &mail, &stop)? {
                continue;
            }
            return Ok(());
        }
        return owner_loop(&feed, index, &mail, &stop);
    }
}

/// owner 的采集：桌面复制优先，失败或中断退回 xcap。两条路都把帧广播给共享槽。
fn owner_loop(feed: &Feed, index: usize, mail: &Mailbox, stop: &AtomicBool) -> Result<(), String> {
    // 个别显卡驱动上桌面复制会给出黑屏/花帧，留一个开关能强制回到 xcap：
    // `LANSHARE_CAST_CAPTURE=xcap`。
    if std::env::var("LANSHARE_CAST_CAPTURE").unwrap_or_default().eq_ignore_ascii_case("xcap") {
        crate::utils::trace_log::trace("cast screen 采集模式: xcap 逐帧抓屏（手动指定）");
        return xcap_loop(feed, index, mail, stop);
    }
    match crate::web::cast::dxgi::Duplicator::new(index) {
        Ok(mut duplicator) => {
            let (width, height) = duplicator.size();
            crate::utils::trace_log::trace(&format!("cast screen 采集模式: DXGI 桌面复制 {width}x{height}"));
            match dxgi_loop(feed, index, &mut duplicator, mail, stop) {
                Ok(()) => Ok(()),
                Err(error) => {
                    crate::utils::trace_log::trace(&format!("cast screen 桌面复制中断（{error}），退回 xcap"));
                    xcap_loop(feed, index, mail, stop)
                }
            }
        }
        Err(error) => {
            crate::utils::trace_log::trace(&format!("cast screen 桌面复制不可用（{error}），退回 xcap"));
            xcap_loop(feed, index, mail, stop)
        }
    }
}

/// 订阅其它会话的桌面复制帧：自己不碰 DXGI，只等共享槽里的新画面。
///
/// 返回 `true` 表示原 owner 已退出、这一路接管了所有权，调用方应改走 owner 路径。
fn shared_loop(feed: &Feed, mail: &Mailbox, stop: &AtomicBool) -> Result<bool, String> {
    use std::sync::atomic::Ordering;

    let (mut count, mut stat_at) = (0u32, Instant::now());
    while !stop.load(Ordering::Acquire) {
        if let Some(frame) = feed.take() {
            let pixels = if frame.bgra { Pixels::Bgra } else { Pixels::Rgba };
            mail.publish(Captured { width: frame.width, height: frame.height, raw: frame.pixels.clone(), pixels });
            count += 1;
            continue;
        }
        // 拿不到新帧只有两种可能：桌面本来就静止（owner 还在心跳），或者 owner 已经没了
        if feed.claim() {
            crate::utils::trace_log::trace("cast screen 采集模式: 原抓屏方已退出，本会话接管桌面复制");
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(4));
        if stat_at.elapsed() >= Duration::from_secs(2) {
            let secs = stat_at.elapsed().as_secs_f64();
            crate::utils::trace_log::trace(&format!("cast screen 采集侧: {:.1} 帧/秒 共享", count as f64 / secs));
            count = 0;
            stat_at = Instant::now();
        }
    }
    Ok(false)
}

/// 桌面复制主循环。
///
/// 画面静止时 `AcquireNextFrame` 会超时返回 `Idle`——这里什么都不做，让编码侧重发
/// 上一帧撑住时间线即可；空转才会白白吃一个核。
fn dxgi_loop(
    feed: &Feed,
    index: usize,
    duplicator: &mut crate::web::cast::dxgi::Duplicator,
    mail: &Mailbox,
    stop: &AtomicBool,
) -> Result<(), String> {
    use crate::web::cast::dxgi::Grabbed;
    use std::sync::atomic::Ordering;

    let (mut count, mut stat_at) = (0u32, Instant::now());
    let mut reconnect = 0u32;
    let tick = Duration::from_micros(1_000_000 / pipeline::SCREEN_FPS as u64);
    while !stop.load(Ordering::Acquire) {
        // 编码侧还没消化上一帧、而刚发出去那一帧还在一拍之内：别再做一次 14.7MB 的
        // GPU→内存拷贝。144Hz 面板上不加这一条，采集自己就能跑到 138 帧/秒，光拷贝
        // 吃掉大半个核，编码侧一帧都用不上。
        // 但超过一拍没新帧就照抓——另一路投屏最多只能等一拍，拦久了就把对方饿住。
        if mail.pending() && feed.since_post().map(|age| age < tick).unwrap_or(false) {
            feed.heartbeat();
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        // 手机浏览器选「触摸映射」时同样不合成光标，理由见 `input::touch_mapped`
        duplicator.show_cursor(!crate::web::cast::input::touch_mapped());
        match duplicator.grab(16) {
            Ok(Grabbed::Frame(frame)) => {
                let (width, height) = (frame.width, frame.height);
                let pixels = Arc::new(frame.bgra);
                feed.publish(crate::web::cast::feed::Fed { width, height, pixels: Arc::clone(&pixels), bgra: true });
                mail.publish(Captured { width, height, raw: pixels, pixels: Pixels::Bgra });
                count += 1;
                reconnect = 0;
            }
            Ok(Grabbed::Idle) => feed.heartbeat(),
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
fn xcap_loop(feed: &Feed, index: usize, mail: &Mailbox, stop: &AtomicBool) -> Result<(), String> {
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
                let pixels = Arc::new(frame.into_raw());
                feed.publish(crate::web::cast::feed::Fed { width, height, pixels: Arc::clone(&pixels), bgra: false });
                mail.publish(Captured { width, height, raw: pixels, pixels: Pixels::Rgba });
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
