//! 采集与编码后端。协议层只认 `Channel` 的几个回调，采集怎么来与它无关。
//!
//! 顶层 `start()` 只做平台分发，下面三个模块各自负责「帧从哪来」：
//! - `win`：DXGI 桌面复制 → xcap 兜底，相机走 Media Foundation；
//! - `lin`：mutter ScreenCast + PipeWire(gst) → xcap(X11) 兜底，相机走 V4L2；
//! - `mac`：ScreenCaptureKit（xcap 的常驻会话），相机走 AVFoundation。
//!
//! 帧拿到之后的事情（缩放、编码、封装、分发）全在 `pipeline`，三个平台共用。
//! 其它没有采集实现的平台，`start()` 会回一个 error 状态，网页端把按钮显示成
//! 「失败：…」，不会假装能推流。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::lanshare::Engine;

use super::manager::{Channel, Kind};
use super::pipeline;

/// 采集线程入口。由 `Channel::spawn_capture` 在独立线程里调用。
pub fn start(kind: Kind, front: bool, channel: Arc<Channel>, generation: u64, stop: Arc<AtomicBool>, engine: Arc<Engine>) {
    #[cfg(windows)]
    {
        let result = win::capture(kind, front, &channel, generation, &stop, &engine);
        crate::utils::trace_log::trace(&format!("cast {} 采集返回 gen={generation}: {result:?}", kind.label()));
        match result {
            Ok(()) => channel.on_capture_stopped(generation),
            Err(message) => channel.on_capture_error(generation, message),
        }
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let result = lin::capture(kind, front, &channel, generation, &stop, &engine);
        crate::utils::trace_log::trace(&format!("cast {} 采集返回 gen={generation}: {result:?}", kind.label()));
        match result {
            Ok(()) => channel.on_capture_stopped(generation),
            Err(message) => channel.on_capture_error(generation, message),
        }
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let result = mac::capture(kind, front, &channel, generation, &stop, &engine);
        crate::utils::trace_log::trace(&format!("cast {} 采集返回 gen={generation}: {result:?}", kind.label()));
        match result {
            Ok(()) => channel.on_capture_stopped(generation),
            Err(message) => channel.on_capture_error(generation, message),
        }
        return;
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (front, stop, engine);
        channel.on_capture_error(generation, format!("{} 采集暂未在此平台实现", kind.label()));
    }
}

// ———————————————————————————— Windows ————————————————————————————

#[cfg(windows)]
mod win {
    use std::time::{Duration, Instant};

    use openh264::encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, RateControlMode, UsageType,
    };
    use openh264::formats::{RgbaSliceU8, YUVBuffer};
    use openh264::OpenH264API;

    use super::*;
    use crate::web::cast::fmp4::{collect_config, to_avcc_sample, H264Mp4Muxer};
    use crate::web::cast::pipeline::{Captured, Mailbox, Pixels, Pump};
    use crate::web::cast::scale::BoxScaler;

    pub(super) fn capture(
        kind: Kind,
        front: bool,
        channel: &Arc<Channel>,
        generation: u64,
        stop: &Arc<AtomicBool>,
        engine: &Arc<Engine>,
    ) -> Result<(), String> {
        // 主机端提示：至少在日志里留一条「正在共享」的记录。
        // TODO: 接托盘气泡 / 一键停止（文档 7.4），目前网页端仍可用「停止投屏」按钮结束。
        let _ = engine;
        crate::utils::trace_log::trace(&format!("cast start kind={} front={front}", kind.label()));
        if std::env::var_os("LANSHARE_CAST_TEST").is_some() {
            return pipeline::test_pattern(channel, generation, stop);
        }
        match kind {
            Kind::Screen => screen(channel, generation, stop),
            Kind::Camera => camera(front, channel, generation, stop),
        }
    }

    // —————————————————————— 屏幕采集 ——————————————————————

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

    fn screen(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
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

    // —————————————————————— 相机 ——————————————————————

    /// 打开第 `index` 台摄像头，并选一条设备真能给的格式。
    ///
    /// 先问 Media Foundation 这台设备报什么 native media type：nokhwa 自己的协商对
    /// 「29.97fps（帧率分母 1001）」和「I420」都会失手，DroidCam 这类虚拟摄像头两条都踩，
    /// 只会得到一句「Failed to fulfill requested format」（详见 `crate::web::cast::mf`）。
    /// 拿到一条能解码的格式后，用 `Exact(.., fps = 0)` 交回去——0 是 nokhwa 内部的通配帧率。
    fn open_camera(index: usize) -> Result<nokhwa::Camera, String> {
        use nokhwa::pixel_format::RgbFormat;
        use nokhwa::utils::{CameraFormat, CameraIndex, RequestedFormat, RequestedFormatType, Resolution};
        use nokhwa::Camera;

        let offered = crate::web::cast::mf::offered(index).unwrap_or_default();
        let mut requests: Vec<RequestedFormat<'static>> = Vec::new();
        // 优先「设备真的给、nokhwa 又能解码」里最大的那条；同一分辨率取帧率高的。
        let best = offered
            .iter()
            .filter(|format| format.format.is_some())
            .max_by_key(|format| {
                let fps = format.fps_num.checked_div(format.fps_den.max(1)).unwrap_or(0);
                (u64::from(format.width) * u64::from(format.height), fps)
            });
        if let Some(best) = best {
            let chosen = CameraFormat::new(Resolution::new(best.width, best.height), best.format.unwrap(), 0);
            crate::utils::trace_log::trace(&format!(
                "camera index={index} 选用 {}（nokhwa 通配帧率 0）",
                best.describe()
            ));
            requests.push(RequestedFormat::new::<RgbFormat>(RequestedFormatType::Exact(chosen)));
        }
        // 兜底：普通摄像头（YUY2/MJPEG、帧率 x/1）走原来的策略就行。
        requests.push(RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate));

        let mut failure = String::new();
        for request in requests {
            let mut opened = match Camera::new(CameraIndex::Index(index as u32), request) {
                Ok(opened) => opened,
                Err(error) => {
                    failure = format!("打开失败：{error}");
                    continue;
                }
            };
            match opened.open_stream() {
                Ok(()) => return Ok(opened),
                Err(error) => failure = format!("启动失败：{error}"),
            }
        }
        // 设备一条 nokhwa 能解码的格式都没有时，把真相带出去：光靠「Failed to fulfill
        // requested format」用户永远不知道设备给的是 I420 还是别的什么。
        if !offered.is_empty() && offered.iter().all(|format| format.format.is_none()) {
            let list = offered.iter().map(crate::web::cast::mf::Offered::describe).collect::<Vec<_>>().join("、");
            failure = format!("{failure}（设备只提供：{list}）");
        }
        Err(failure)
    }

    fn camera(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
        use nokhwa::pixel_format::RgbFormat;
        use nokhwa::utils::ApiBackend;
        use nokhwa::query;

        let devices = query(ApiBackend::MediaFoundation).map_err(|error| format!("枚举摄像头失败：{error}"))?;
        if devices.is_empty() {
            return Err("没有可用摄像头".to_owned());
        }
        // PC 没有「前置/后置」概念：`front=false`（网页初始值，手机上表示后置）取第一台，
        // `front=true` 取第二台；只有一台时切换就是重建同一个会话。
        let preferred = usize::from(front) % devices.len();
        // 笔记本常有第二个「红外/Windows Hello」摄像头，它给不出彩色流。按「首选 → 其余」
        // 的顺序逐个试，别让一次打不开就整条通道报错。
        let mut camera = None;
        let mut failure = String::new();
        for offset in 0..devices.len() {
            let index = (preferred + offset) % devices.len();
            match open_camera(index) {
                Ok(opened) => {
                    crate::utils::trace_log::trace(&format!(
                        "camera opened index={index} name={}",
                        devices[index].human_name()
                    ));
                    camera = Some(opened);
                    break;
                }
                Err(error) => failure = format!("{}：{error}", devices[index].human_name()),
            }
        }
        let Some(mut camera) = camera else {
            return Err(if failure.is_empty() { "没有可用摄像头".to_owned() } else { format!("打开摄像头 {failure}") });
        };
        pipeline::camera_loop(&mut camera, channel, generation, stop)
    }

    // —————————————————————— 诊断基准（手动 --ignored 跑） ——————————————————————

    /// 基准：用真实屏幕帧测 720p 编码耗时（抓 40 帧，逐帧编码，只计编码）。
    /// `cargo test --release --lib -- --ignored bench_real_frames --nocapture`
    #[test]
    #[ignore]
    fn bench_real_frames() {
        let monitor = match xcap::Monitor::all() {
            Ok(list) => list.into_iter().next().unwrap(),
            Err(error) => {
                eprintln!("没有显示器：{error}");
                return;
            }
        };
        let (w, h) = (1280u32, 720u32);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(pipeline::bitrate(w, h, 30)))
            .max_frame_rate(FrameRate::from_hz(30.0))
            .intra_frame_period(IntraFramePeriod::from_num_frames(30))
            .skip_frames(true)
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::Baseline)
            .usage_type(UsageType::ScreenContentRealTime);
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
        let mut scaler = BoxScaler::new(w, h);
        let (mut enc_us, mut conv_us, mut mux_us, mut n) = (0u128, 0u128, 0u128, 0u32);
        let mut muxer = H264Mp4Muxer::new(w as u16, h as u16, 30);
        let mut pts = 0i64;
        for _ in 0..40 {
            let Ok(frame) = monitor.capture_image() else { continue };
            let (fw, fh) = (frame.width(), frame.height());
            let raw = if fw == w && fh == h {
                frame.into_raw()
            } else {
                scaler.resize(fw, fh, &frame.into_raw()).unwrap();
                scaler.buffer().to_vec()
            };
            let t = Instant::now();
            let source = RgbaSliceU8::new(&raw, (w as usize, h as usize));
            let yuv = YUVBuffer::from_rgba8_source(source);
            conv_us += t.elapsed().as_micros();
            let t = Instant::now();
            let stream = encoder.encode(&yuv).unwrap();
            let data = stream.to_vec();
            enc_us += t.elapsed().as_micros();
            let t = Instant::now();
            if !data.is_empty() {
                if !muxer.is_ready() {
                    let (mut sps, mut pps) = (Vec::new(), Vec::new());
                    collect_config(&data, &mut sps, &mut pps);
                    let mut cfg = Vec::new();
                    for nal in sps.iter().chain(pps.iter()) { cfg.extend_from_slice(&[0, 0, 0, 1]); cfg.extend_from_slice(nal); }
                    muxer.set_codec_config(&cfg);
                }
                if let Some(sample) = to_avcc_sample(&data) {
                    pts += 33_333;
                    if let Some(frag) = muxer.create_fragment(&sample, true, pts) { std::hint::black_box(frag.len()); }
                }
            }
            mux_us += t.elapsed().as_micros();
            n += 1;
        }
        eprintln!("真实帧 {n} 张：RGB→YUV {:.1}ms  编码 {:.1}ms  封装 {:.1}ms",
            conv_us as f64 / n as f64 / 1000.0, enc_us as f64 / n as f64 / 1000.0, mux_us as f64 / n as f64 / 1000.0);
    }

    /// 基准：手写 BoxScaler 的缩放耗时。默认忽略，手动跑：
    /// `cargo test --release --lib -- --ignored bench_scaler --nocapture`
    #[test]
    #[ignore]
    fn bench_scaler() {
        for (sw, sh, dw, dh) in [
            (2560u32, 1440u32, 1920u32, 1080u32),
            (1920, 1080, 1280, 720),
            (1280, 720, 1920, 1080),
        ] {
            let mut scaler = BoxScaler::new(dw, dh);
            let mut raw = vec![0u8; (sw * sh * 4) as usize];
            for (i, px) in raw.chunks_exact_mut(4).enumerate() {
                let x = (i as u32) % sw;
                let y = (i as u32) / sw;
                px.copy_from_slice(&[(x % 251) as u8, (y % 241) as u8, ((x ^ y) % 255) as u8, 255]);
            }
            scaler.resize(sw, sh, &raw).unwrap();
            let frames = 60;
            let t = Instant::now();
            for _ in 0..frames {
                scaler.resize(sw, sh, &raw).unwrap();
                std::hint::black_box(scaler.buffer()[0]);
            }
            eprintln!(
                "{sw}x{sh} -> {dw}x{dh}: {:.2} ms/帧",
                t.elapsed().as_secs_f64() / frames as f64 * 1000.0
            );
        }
    }

    /// 基准：720p 单帧编码耗时。默认忽略，手动跑：
    /// `cargo test --release --lib -- --ignored bench_encoder_720p --nocapture`
    #[test]
    #[ignore]
    fn bench_encoder_720p() {
        let (w, h) = (1280usize, 720usize);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(pipeline::bitrate(w as u32, h as u32, 30)))
            .max_frame_rate(FrameRate::from_hz(30.0))
            .intra_frame_period(IntraFramePeriod::from_num_frames(30))
            .skip_frames(true)
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::Baseline)
            .usage_type(UsageType::ScreenContentRealTime);
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
        let mut rgba = vec![0u8; w * h * 4];
        let mut total = 0u128;
        let frames = 60;
        for frame in 0..frames {
            let cx = (frame * 7) % (w - 200);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    let inside = x >= cx && x < cx + 200 && y >= 200 && y < 400;
                    rgba[i] = if inside { 250 } else { (x % 255) as u8 };
                    rgba[i + 1] = if inside { 120 } else { (y % 255) as u8 };
                    rgba[i + 2] = 80;
                    rgba[i + 3] = 255;
                }
            }
            let source = RgbaSliceU8::new(&rgba, (w, h));
            let yuv = YUVBuffer::from_rgba8_source(source);
            let t = Instant::now();
            let stream = encoder.encode(&yuv).unwrap();
            total += t.elapsed().as_micros();
            if frame == 0 {
                eprintln!("首帧 {}KB", stream.to_vec().len() / 1024);
            }
        }
        eprintln!("720p 平均 {:.1}ms/帧（{} 帧）", total as f64 / frames as f64 / 1000.0, frames);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 诊断用：把这台机器上每个摄像头「媒体基础层真实支持的格式」打出来。
        /// `cargo test --lib -- --ignored list_camera_formats --nocapture`
        #[test]
        #[ignore]
        fn list_camera_formats() {
            use nokhwa::pixel_format::RgbFormat;
            use nokhwa::utils::{ApiBackend, RequestedFormat, RequestedFormatType};

            let devices = nokhwa::query(ApiBackend::MediaFoundation).expect("枚举摄像头失败");
            for info in devices {
                eprintln!("== {} | {} | {:?}", info.human_name(), info.description(), info.index());
                let mut device = match nokhwa_bindings_windows::wmf::MediaFoundationDevice::new(info.index().clone()) {
                    Ok(device) => device,
                    Err(error) => {
                        eprintln!("   打不开：{error}");
                        continue;
                    }
                };
                let list = match device.compatible_format_list() {
                    Ok(list) => list,
                    Err(error) => {
                        eprintln!("   列格式失败：{error}");
                        continue;
                    }
                };
                if list.is_empty() {
                    eprintln!("   没有任何 nokhwa 能解码的格式（多半只有 I420 / H264）");
                }
                for format in &list {
                    eprintln!(
                        "   {:?} {}x{}@{}",
                        format.format(),
                        format.resolution().x(),
                        format.resolution().y(),
                        format.frame_rate()
                    );
                }
                for (label, kind) in [
                    ("AbsoluteHighestFrameRate", RequestedFormatType::AbsoluteHighestFrameRate),
                    ("AbsoluteHighestResolution", RequestedFormatType::AbsoluteHighestResolution),
                    ("None", RequestedFormatType::None),
                ] {
                    let request = RequestedFormat::new::<RgbFormat>(kind);
                    match request.fulfill(&list) {
                        Some(chosen) => eprintln!(
                            "   策略 {label} -> {:?} {}x{}@{}",
                            chosen.format(),
                            chosen.resolution().x(),
                            chosen.resolution().y(),
                            chosen.frame_rate()
                        ),
                        None => eprintln!("   策略 {label} -> 无解"),
                    }
                }
            }
        }

        /// 诊断用：按标题抓本程序的窗口一张 PNG。
        /// `cargo test --lib -- --ignored capture_app_window_png --nocapture`
        #[test]
        #[ignore]
        fn capture_app_window_png() {
            let window = xcap::Window::all()
                .expect("枚举窗口失败")
                .into_iter()
                .find(|window| window.title().is_ok_and(|title| title.contains("LANShare")))
                .expect("没找到 LANShare 窗口");
            let image = window.capture_image().expect("抓窗口失败");
            std::fs::create_dir_all("D:/tmp/cast-e2e/data/shots").ok();
            image.save("D:/tmp/cast-e2e/data/shots/app-window.png").expect("存 PNG 失败");
        }

        /// 诊断用：整屏抓一张 PNG，用来确认系统通知气泡真的弹出来了。
        /// `cargo test --lib -- --ignored capture_desktop_png --nocapture`
        #[test]
        #[ignore]
        fn capture_desktop_png() {
            let monitor = xcap::Monitor::all().expect("枚举显示器失败").into_iter().next().expect("没有显示器");
            let image = monitor.capture_image().expect("抓屏失败");
            std::fs::create_dir_all("D:/tmp/cast-e2e/data/shots").ok();
            image.save("D:/tmp/cast-e2e/data/shots/desktop.png").expect("存 PNG 失败");
        }

        /// 诊断用：直接问 Media Foundation 每台摄像头报的 native media type 是什么。
        #[test]
        #[ignore]
        fn probe_mf_native_types() {
            use windows::Win32::Media::MediaFoundation::{
                IMFActivate, IMFMediaSource, IMFSourceReader, MFCreateAttributes, MFCreateSourceReaderFromMediaSource,
                MFEnumDeviceSources, MFStartup, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
                MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFSTARTUP_NOSOCKET, MF_VERSION,
            };

            /// 前 4 字节就是 fourcc（小端）。
            fn fourcc(guid: windows::core::GUID) -> String {
                guid.data1
                    .to_le_bytes()
                    .iter()
                    .map(|b| if b.is_ascii_graphic() { *b as char } else { '.' })
                    .collect()
            }

            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).expect("MFStartup");
                let mut attributes = None;
                MFCreateAttributes(&mut attributes, 1).expect("MFCreateAttributes");
                let attributes = attributes.expect("属性对象为空");
                attributes
                    .SetGUID(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                    )
                    .expect("SetGUID");
                let mut devices: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;
                MFEnumDeviceSources(&attributes, &mut devices, &mut count).expect("MFEnumDeviceSources");
                eprintln!("发现 {count} 个视频采集设备");
                let list = std::slice::from_raw_parts(devices, count as usize);
                for (index, device) in list.iter().enumerate() {
                    let Some(device) = device else { continue };
                    eprintln!("-- 设备 {index}");
                    let source: IMFMediaSource = match device.ActivateObject() {
                        Ok(source) => source,
                        Err(error) => {
                            eprintln!("   ActivateObject 失败：{error}");
                            continue;
                        }
                    };
                    let reader: IMFSourceReader = match MFCreateSourceReaderFromMediaSource(&source, None) {
                        Ok(reader) => reader,
                        Err(error) => {
                            eprintln!("   建 SourceReader 失败：{error}");
                            continue;
                        }
                    };
                    let mut type_index = 0u32;
                    loop {
                        let Ok(media) =
                            reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, type_index)
                        else {
                            break;
                        };
                        type_index += 1;
                        let label = media.GetGUID(&MF_MT_SUBTYPE).map(fourcc).unwrap_or_default();
                        let subtype = match media.GetGUID(&MF_MT_SUBTYPE) {
                            Ok(guid) => format!("{label} [{guid:?}]"),
                            Err(error) => format!("读取失败 {error}"),
                        };
                        let size = media.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or_default();
                        let rate = media.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default();
                        eprintln!(
                            "   #{type_index} {subtype} {}x{} @{}/{}",
                            size >> 32,
                            size & 0xffff_ffff,
                            rate >> 32,
                            rate & 0xffff_ffff
                        );
                    }
                    if type_index == 0 {
                        eprintln!("   一个 native media type 都没报");
                    }
                }
            }
        }
    }
}

// ———————————————————————————— Linux ————————————————————————————

#[cfg(target_os = "linux")]
mod lin {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::web::cast::pipeline::{Captured, Mailbox, Pixels, Pump};
    use crate::web::cast::scale::BoxScaler;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, Value};

    /// 屏幕采集的两种模式：mutter 私有接口（主路径）或 xcap 逐帧抓屏（X11 兜底）。
    enum ScreenMode {
        Mutter { node: u32, connection: Connection },
        Xcap,
    }

    pub(super) fn capture(
        kind: Kind,
        front: bool,
        channel: &Arc<Channel>,
        generation: u64,
        stop: &Arc<AtomicBool>,
        engine: &Arc<Engine>,
    ) -> Result<(), String> {
        let _ = engine;
        crate::utils::trace_log::trace(&format!("cast start kind={} front={front}", kind.label()));
        if std::env::var_os("LANSHARE_CAST_TEST").is_some() {
            return pipeline::test_pattern(channel, generation, stop);
        }
        match kind {
            Kind::Screen => screen(channel, generation, stop),
            Kind::Camera => camera(front, channel, generation, stop),
        }
    }

    // —————————————————————— 分辨率与显示器探测 ——————————————————————

    fn parse_mode(text: &str) -> Option<(u32, u32)> {
        // DRM `modes` 与 xrandr 都可能出现 "2560x1440"。取第一段 WxH。
        for token in text.split(|c: char| !(c.is_ascii_digit() || c == 'x' || c == 'X')) {
            if token.is_empty() || !(token.contains('x') || token.contains('X')) {
                continue;
            }
            let mut it = token.split(|c: char| c == 'x' || c == 'X');
            let w = it.next()?.parse::<u32>().ok()?;
            let h = it.next()?.parse::<u32>().ok()?;
            if w >= 320 && h >= 240 {
                return Some((w, h));
            }
        }
        None
    }

    /// 从 sysfs DRM 找已连接显示器里面积最大的一块：返回 (connector, w, h)。
    ///
    /// Wayland 下没有 X11 那种「问服务器」的口径，sysfs 是谁都能读的真相机。
    fn drm_monitor() -> Option<(String, u32, u32)> {
        let dir = std::fs::read_dir("/sys/class/drm").ok()?;
        let mut best: Option<(String, u32, u32)> = None;
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // 只看 cardN-CONNECTOR，跳过 renderD* / version。
            let (_, connector) = match name.split_once('-') {
                Some(pair) => pair,
                None => continue,
            };
            let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
            if status.trim() != "connected" {
                continue;
            }
            let modes = std::fs::read_to_string(entry.path().join("modes")).unwrap_or_default();
            let (w, h) = match parse_mode(modes.lines().next().unwrap_or("")) {
                Some(size) => size,
                None => continue,
            };
            if best.as_ref().map_or(true, |(_, bw, bh)| w as u64 * h as u64 > *bw as u64 * *bh as u64) {
                best = Some((connector.to_owned(), w, h));
            }
        }
        best
    }

    /// sysfs 读不到时（虚拟机 / 虚拟显示器）退回 `xrandr --current`。
    fn xrandr_monitor() -> Option<(String, u32, u32)> {
        let output = Command::new("xrandr").arg("--current").output().ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let connector = match parts.next() {
                Some(name) => name,
                None => continue,
            };
            if parts.next() != Some("connected") {
                continue;
            }
            // 常见形态：  Meta-0 connected primary 2560x1440+0+0 ...
            let rest: Vec<&str> = parts.filter(|s| *s != "primary").collect();
            let (w, h) = match rest.first().and_then(|token| parse_mode(token.split('+').next().unwrap_or(token))) {
                Some(size) => size,
                None => continue,
            };
            return Some((connector.to_owned(), w, h));
        }
        None
    }

    /// 探测结果：(connector, 宽, 高)。connector 为空表示退回 RecordVirtual。
    fn detect_monitor() -> (String, u32, u32) {
        if let Some(found) = drm_monitor().or_else(xrandr_monitor) {
            crate::utils::trace_log::trace(&format!(
                "cast screen 显示器: {} {}x{}",
                if found.0.is_empty() { "虚拟" } else { &found.0 },
                found.1,
                found.2
            ));
            return found;
        }
        crate::utils::trace_log::trace("cast screen 显示器: 探测不到，按 1920x1080 虚拟屏采集");
        (String::new(), 1920, 1080)
    }

    // —————————————————————— mutter ScreenCast ——————————————————————

    /// 建立 mutter ScreenCast 会话，返回 (PipeWire node id, 必须一直持有的 D-Bus connection)。
    ///
    /// connection 一断，mutter 立刻销毁 session、node 跟着消失——所以调用方要把
    /// 它一直持有到采集结束。GNOME 版本对不上、信号迟迟不来时，用 6 秒 watchdog
    /// 关掉「订阅信号那份 connection 的克隆」让阻塞迭代返回 None，不把线程挂死。
    ///
    /// 实测（GNOME 46）：PipeWireStreamAdded 是定向发给「建会话那条连接」的，
    /// 另开一条 connection 订阅收不到，必须用 `conn.clone()` 在原连接上加匹配规则。
    fn screen_cast_node(connector: &str) -> Result<(u32, Connection), String> {
        const DEST: &str = "org.gnome.Mutter.ScreenCast";
        const ROOT: &str = "/org/gnome/Mutter/ScreenCast";

        let conn = Connection::session().map_err(|error| format!("连接会话 D-Bus 失败：{error}"))?;
        let root = Proxy::new(&conn, DEST, ROOT, DEST).map_err(|error| format!("连 ScreenCast 接口失败：{error}"))?;

        // CreateSession(a{sv}) → /org/.../Session/uN。空字典的签名要对：用 &str 键 + Value。
        // 每次调用现造一份空字典——HashMap 不是 Copy，复用同一个变量会被 move 掉。
        let empty = || HashMap::<&str, Value>::new();
        let session_path: OwnedObjectPath = root
            .call("CreateSession", &(empty(),))
            .map_err(|error| format!("CreateSession 失败（mutter 版本过低？）：{error}"))?;
        let session = Proxy::new(&conn, DEST, session_path.as_str(), "org.gnome.Mutter.ScreenCast.Session")
            .map_err(|error| format!("建 Session 代理失败：{error}"))?;

        // RecordMonitor（单块显示器）优先；拿不到 connector 或旧版 mutter 没有该私有方法时
        // 退回 RecordVirtual("monitor")——它录整块虚拟屏，多显示器环境会合成一张。
        let stream_path: OwnedObjectPath = if connector.is_empty() {
            session
                .call("RecordVirtual", &("monitor", empty()))
                .map_err(|error| format!("RecordVirtual 失败：{error}"))?
        } else {
            match session.call("RecordMonitor", &(connector, empty())) {
                Ok(path) => path,
                Err(error) => {
                    crate::utils::trace_log::trace(&format!("cast screen RecordMonitor({connector}) 失败（{error}），退回 RecordVirtual"));
                    session
                        .call("RecordVirtual", &("monitor", empty()))
                        .map_err(|error| format!("RecordVirtual 失败：{error}"))?
                }
            }
        };

        // 必须先订阅信号再 Start，否则会漏掉 PipeWireStreamAdded。
        // 用同一份 connection 的克隆：mutter 把信号定向发给建会话的那条连接，
        // 另开一条 connection 是收不到的。watchdog 关掉这个克隆即可打断阻塞迭代。
        let watcher = conn.clone();
        let stream = Proxy::new(
            &watcher,
            DEST,
            stream_path.as_str(),
            "org.gnome.Mutter.ScreenCast.Stream",
        )
        .map_err(|error| format!("建 Stream 代理失败：{error}"))?;
        let mut signals = stream
            .receive_signal("PipeWireStreamAdded")
            .map_err(|error| format!("订阅 PipeWireStreamAdded 失败：{error}"))?;

        session.call_method("Start", &()).map_err(|error| format!("Start 失败：{error}"))?;

        // watchdog：6 秒后若信号还没来，关掉 watcher 的克隆，让 next() 返回 None。
        let watchdog_conn = watcher.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let watchdog_flag = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            for _ in 0..60 {
                if watchdog_flag.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = watchdog_conn.close();
        });

        let node = match signals.next() {
            Some(message) => {
                let body = message.body();
                let (node,): (u32,) = body.deserialize().map_err(|error| format!("解析 node id 失败：{error}"))?;
                node
            }
            None => return Err("等待 PipeWireStreamAdded 超时（6 秒）：mutter 版本可能不支持该接口".to_owned()),
        };
        cancelled.store(true, Ordering::Release);
        crate::utils::trace_log::trace(&format!("cast screen 采集模式: mutter ScreenCast + PipeWire node={node}"));
        Ok((node, conn))
    }

    // —————————————————————— 屏幕采集循环 ——————————————————————

    fn screen(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
        let (connector, source_w, source_h) = detect_monitor();
        let (width, height) = pipeline::target_size(source_w, source_h);
        let fps = pipeline::SCREEN_FPS;

        // 主路径不通就退回 xcap（只在真·X11 会话里有意义；Wayland 下会看到 Xwayland 根窗口）。
        let mode = match screen_cast_node(&connector) {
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
                let mut child = spawn_gst(node, width, height, fps)?;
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
                    let result = raw_frame_loop(stdout, &mail, &stop, None, None, width, height, "screen", "PipeWire");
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
        // 正常停帧时 stop 已经置位，pipewire_loop 会把这次 EOF 当成干净收工。
        if let Some(child) = gst.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let captured = capture.join().unwrap_or_else(|_| Err("采集线程异常退出".to_owned()));
        crate::utils::trace_log::trace(&format!("cast screen 收工: 编码侧 {result:?} 采集侧 {captured:?}"));
        result.and(captured)
    }

    /// 起 gst-launch 子进程：PipeWire node → BGRA 裸帧写到 stdout。
    ///
    /// videoscale 直接给出编码尺寸（add-borders=true，宽高比不符时补黑边不拉伸），
    /// queue 限 2 帧 + leaky=downstream 防止积压，videorate 稳住帧率。
    fn spawn_gst(node: u32, width: u32, height: u32, fps: u32) -> Result<Child, String> {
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
                    mail.publish(Captured { width, height, raw: frame.into_raw(), pixels: Pixels::Rgba });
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

    // —————————————————————— 相机（V4L2 + gst） ——————————————————————
    //
    // 为什么 Linux 上不用 nokhwa：它的 V4L2 后端（`V4LCaptureDevice::new`）会自己
    // 重建一份格式表——只收 fourcc 认得出的、离散帧间隔只收 `numerator == 1` 的、
    // `enum_frameintervals` 一报错就当空（`unwrap_or_default`）。Droidcam /
    // v4l2loopback 这类虚拟摄像头恰恰不实现帧间隔枚举，于是格式表**整张为空**，
    // `fulfill` 对每一种请求都返回 None（连 `RequestedFormatType::None` 都过不去），
    // 报 "Could not get device property CameraFormat: Failed to Fufill"。
    // 换协商策略救不回来，所以这里直接 V4L2 + gst：v4l2src 取流、jpegdec 解 MJPEG、
    // videoconvert 转 BGRA，裸帧从 stdout 出来，交给与屏幕共用的编码循环。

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

    fn camera(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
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
        let mut child = spawn_camera_gst(index, input_caps, jpegdec, width, height)?;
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
            raw_frame_loop(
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

    /// 起 gst 子进程：V4L2 设备 → BGRA 裸帧写到 stdout。
    fn spawn_camera_gst(
        index: u32,
        input_caps: Option<&str>,
        jpegdec: bool,
        width: u32,
        height: u32,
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
        let caps = format!("video/x-raw,format=BGRA,width={width},height={height},framerate={CAMERA_FPS}/1");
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
    fn raw_frame_loop(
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
                    mail.publish(Captured { width, height, raw: buf.clone(), pixels: Pixels::Bgra });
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
}

// ———————————————————————————— macOS ————————————————————————————

#[cfg(target_os = "macos")]
mod mac {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::web::cast::pipeline::{Captured, Mailbox, Pixels, Pump};
    use crate::web::cast::scale::BoxScaler;

    /// 两个后端都靠 TCC 授权，没授权时底层只回一句英文错误，网页端看不懂。
    const PERMISSION_HINT: &str =
        "（系统设置 → 隐私与安全性 → 屏幕录制 / 摄像头，给运行本程序的终端或应用授权后重试）";

    pub(super) fn capture(
        kind: Kind,
        front: bool,
        channel: &Arc<Channel>,
        generation: u64,
        stop: &Arc<AtomicBool>,
        engine: &Arc<Engine>,
    ) -> Result<(), String> {
        let _ = engine;
        crate::utils::trace_log::trace(&format!("cast start kind={} front={front}", kind.label()));
        if std::env::var_os("LANSHARE_CAST_TEST").is_some() {
            return pipeline::test_pattern(channel, generation, stop);
        }
        match kind {
            Kind::Screen => screen(channel, generation, stop),
            Kind::Camera => camera(front, channel, generation, stop),
        }
    }

    // —————————————————————— 屏幕采集 ——————————————————————

    fn screen(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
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
            .output_size(xcap::OutputSize::Logical);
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
                        raw: frame.raw,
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

    // —————————————————————— 相机 ——————————————————————

    fn camera(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
        use nokhwa::query;
        use nokhwa::utils::ApiBackend;

        let devices = query(ApiBackend::AVFoundation).map_err(|error| format!("枚举摄像头失败：{error}"))?;
        if devices.is_empty() {
            return Err("没有可用摄像头".to_owned());
        }
        // PC 没有「前置/后置」概念：`front=false`（网页初始值，手机上表示后置）取第一台，
        // `front=true` 取第二台；只有一台时切换就是重建同一个会话。
        let preferred = usize::from(front) % devices.len();
        let mut camera = None;
        let mut failure = String::new();
        for offset in 0..devices.len() {
            let index = (preferred + offset) % devices.len();
            match open_camera(index) {
                Ok(opened) => {
                    crate::utils::trace_log::trace(&format!(
                        "camera opened index={index} name={}",
                        devices[index].human_name()
                    ));
                    camera = Some(opened);
                    break;
                }
                Err(error) => failure = format!("{}：{error}", devices[index].human_name()),
            }
        }
        let Some(mut camera) = camera else {
            return Err(if failure.is_empty() {
                "没有可用摄像头".to_owned()
            } else {
                format!("打开摄像头 {failure}{PERMISSION_HINT}")
            });
        };
        pipeline::camera_loop(&mut camera, channel, generation, stop)
    }

    fn open_camera(index: usize) -> Result<nokhwa::Camera, String> {
        use nokhwa::pixel_format::RgbFormat;
        use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};

        // AVFoundation 自己会协商格式，不需要 Windows 那套「先问 Media Foundation」：
        // 先要最高帧率（投屏看的是流畅度），拿不到再退到最高分辨率。
        let mut failure = String::new();
        for kind in [
            RequestedFormatType::AbsoluteHighestFrameRate,
            RequestedFormatType::AbsoluteHighestResolution,
        ] {
            let request = RequestedFormat::new::<RgbFormat>(kind);
            let mut opened = match nokhwa::Camera::new(CameraIndex::Index(index as u32), request) {
                Ok(opened) => opened,
                Err(error) => {
                    failure = format!("打开失败：{error}");
                    continue;
                }
            };
            match opened.open_stream() {
                Ok(()) => return Ok(opened),
                Err(error) => failure = format!("启动失败：{error}"),
            }
        }
        Err(failure)
    }
}
