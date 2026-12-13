//! 基准与诊断：全部标了 `#[ignore]`，只有显式 `--ignored` 才会跑。
//!
//! 单独一个文件、且整个模块只在测试构建里编译——正式产物里这些函数和它们拉进来的
//! openh264 内部类型一个字节都不会有。

use std::time::Instant;

use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;

use crate::web::cast::fmp4::{collect_config, to_avcc_sample, H264Mp4Muxer};
use crate::web::cast::pipeline;
use crate::web::cast::scale::BoxScaler;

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
