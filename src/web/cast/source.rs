//! 采集与编码后端。协议层只认 `Channel` 的几个回调，采集怎么来与它无关。
//!
//! 目前只有 Windows 实现：屏幕走 xcap(GDI/WGC)，相机走 nokhwa(Media Foundation)，
//! 编码统一用 openh264（从源码编译，不需要系统装 FFmpeg）。Linux / macOS 回一个
//! `error` 状态，网页端会把按钮文字显示成「失败：…」，不会假装能推流。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::lanshare::Engine;

use super::manager::{Channel, Kind};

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
    #[cfg(not(windows))]
    {
        let _ = (front, stop, engine);
        channel.on_capture_error(generation, format!("{} 采集暂未在此平台实现", kind.label()));
    }
}

#[cfg(windows)]
mod win {
    use std::time::{Duration, Instant};

    use openh264::encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, RateControlMode, UsageType,
    };
    use openh264::formats::{BgraSliceU8, RgbSliceU8, RgbaSliceU8, YUVBuffer};
    use openh264::OpenH264API;

    use super::*;
    use crate::web::cast::fmp4::{collect_config, to_avcc_sample, H264Mp4Muxer};
    use crate::web::cast::scale::BoxScaler;

    /// 编码器超时不出帧时重发上一帧的间隔（文档 6.1）。
    const REPEAT_AFTER: Duration = Duration::from_millis(200);
    /// 桌面静止（DXGI 没有新帧）时补一帧的间隔。画面不动时补帧只是为了让
    /// 媒体时间线继续走，10fps 就够；真当 30fps 补，CPU 全花在编同一张图上。
    const STATIC_REPEAT: Duration = Duration::from_millis(100);
    /// 长边上限。文档 5.1 / 5.2 给手机端定的是 1280，但 PC 上 CPU 能压住更高：
    /// 1920 长边（1080p）在 DXGI + 汇编 openh264 下单帧还在 30fps 预算内，
    /// 文字和窗口边缘明显比 720p 干净。更高（2K/4K）缩放和编码就吃不住了。
    const MAX_LONG_SIDE: u32 = 1920;
    /// 屏幕编码帧率（文档要求 30）。采集挪到 WGC 回调线程后，主循环只剩缩放+编码，
    /// 720p 上实测能压住 30fps，关键帧间隔（1 秒）也随之落在正确节奏上。
    const SCREEN_FPS: u32 = 30;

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
            return test_pattern(channel, generation, stop);
        }
        match kind {
            Kind::Screen => screen(channel, generation, stop),
            Kind::Camera => camera(front, channel, generation, stop),
        }
    }

    /// 按文档 5.1：长边 ≤1280，等比缩放，宽高取偶数。
    fn target_size(width: u32, height: u32) -> (u32, u32) {
        let long = width.max(height).max(1);
        let scale = (MAX_LONG_SIDE as f64 / long as f64).min(1.0);
        let w = ((width as f64 * scale) as u32) & !1u32;
        let h = ((height as f64 * scale) as u32) & !1u32;
        (w.max(2), h.max(2))
    }

    /// 码率公式（文档 5.4）：clamp(w*h*fps/4, 1.5M, 上限)。
    ///
    /// 上限随分辨率走：手机端 720p 的 5M 足够，但同样 5M 铺到 1080p（像素多 2.25 倍）
    /// 会明显发糊——提高分辨率却不给码率，等于把清晰度又还回去了。
    /// 1080p30 按公式是 15.5M，压到 8M 是「清晰度 / 局域网带宽」的折中。
    fn bitrate(width: u32, height: u32, fps: u32) -> u32 {
        let raw = (width as u64 * height as u64 * fps as u64 / 4).max(1_500_000);
        let cap = if width.max(height) > 1280 { 8_000_000 } else { 5_000_000 };
        raw.min(cap) as u32
    }

    // —————————————————————— 编码泵 ——————————————————————

    struct Pump<'a> {
        encoder: Encoder,
        muxer: H264Mp4Muxer,
        channel: &'a Arc<Channel>,
        generation: u64,
        width: u16,
        height: u16,
        rotate: i32,
        codec_config: Vec<u8>,
        last_sample: Option<Vec<u8>>,
        /// 上一帧的 YUV，供桌面静止时「重新编一次」用（1.4MB，比存 14.7MB 的 BGRA 省）。
        last_yuv: Option<YUVBuffer>,
        last_pts_us: i64,
        last_emit: Instant,
        first_pts_us: Option<i64>,
        /// 诊断用：循环次数 / 真正出片数，用来区分「抓屏慢」和「编码器跳帧」。
        kind: Kind,
        /// 诊断用：单帧编码耗时（全部 / 关键帧）与超慢帧计数。
        stage_resize: u64,
        stage_encode: u64,
        stage_enc: u64,
        stage_enc_pack: u64,
        enc_ms_total: u64,
        enc_ms_max: u64,
        slow: u64,
        slow_key: u64,
        last_key: bool,
        ticks: u64,
        emitted: u64,
        repeats: u64,
        report_at: Instant,
    }

    impl<'a> Pump<'a> {
        fn new(
            kind: Kind,
            width: u32,
            height: u32,
            rotate: i32,
            fps: u32,
            channel: &'a Arc<Channel>,
            generation: u64,
        ) -> Result<Self, String> {
            // 实测调参结论：openh264 的多线程（需切片配置）与复杂度档位在 720p 上
            // 几乎没有差别（33~36ms），真正决定速度的是「别让两条采集会话抢 CPU」。
            let config = EncoderConfig::new()
                .rate_control_mode(RateControlMode::Bitrate)
                .bitrate(BitRate::from_bps(bitrate(width, height, fps)))
                .max_frame_rate(FrameRate::from_hz(fps as f32))
                .intra_frame_period(IntraFramePeriod::from_num_frames(fps))
                // 必须允许跳帧，否则 openh264 的码率控制直接失效（编码器会打印
                // "bitrate can't be controlled ... without enabling skip frame"），
                // 5.4 的码率上限就成了一句空话。跳帧后 PTS 仍是真实值，时间线不受影响。
                .skip_frames(true)
                .profile(Profile::Baseline)
                .usage_type(match kind {
                    Kind::Screen => UsageType::ScreenContentRealTime,
                    Kind::Camera => UsageType::CameraVideoRealTime,
                });
            let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
                .map_err(|error| format!("H.264 编码器初始化失败：{error}"))?;
            Ok(Self {
                encoder,
                muxer: H264Mp4Muxer::new(width as u16, height as u16, fps),
                channel,
                generation,
                width: width as u16,
                height: height as u16,
                rotate,
                codec_config: Vec::new(),
                last_sample: None,
                last_yuv: None,
                last_pts_us: 0,
                last_emit: Instant::now(),
                first_pts_us: None,
                kind,
                stage_resize: 0,
                stage_encode: 0,
                stage_enc: 0,
                stage_enc_pack: 0,
                enc_ms_total: 0,
                enc_ms_max: 0,
                slow: 0,
                slow_key: 0,
                last_key: false,
                ticks: 0,
                emitted: 0,
                repeats: 0,
                report_at: Instant::now(),
            })
        }

        fn push_rgba(&mut self, rgba: &[u8], pts_us: i64) -> Result<(), String> {
            let source = RgbaSliceU8::new(rgba, (self.width as usize, self.height as usize));
            let yuv = YUVBuffer::from_rgba8_source(source);
            let t = Instant::now();
            let result = self.encode(&yuv, pts_us);
            self.note_encode(t.elapsed());
            self.last_yuv = Some(yuv);
            result
        }

        /// DXGI 桌面复制直接给 BGRA，openh264 有现成的 BGRA 入口，连通道交换都不用做。
        fn push_bgra(&mut self, bgra: &[u8], pts_us: i64) -> Result<(), String> {
            let source = BgraSliceU8::new(bgra, (self.width as usize, self.height as usize));
            let yuv = YUVBuffer::from_bgra8_source(source);
            let t = Instant::now();
            let result = self.encode(&yuv, pts_us);
            self.note_encode(t.elapsed());
            self.last_yuv = Some(yuv);
            result
        }

        fn push_rgb(&mut self, rgb: &[u8], pts_us: i64) -> Result<(), String> {
            let source = RgbSliceU8::new(rgb, (self.width as usize, self.height as usize));
            let yuv = YUVBuffer::from_rgb8_source(source);
            let t = Instant::now();
            let result = self.encode(&yuv, pts_us);
            self.note_encode(t.elapsed());
            self.last_yuv = Some(yuv);
            result
        }

        fn encode(&mut self, yuv: &YUVBuffer, pts_us: i64) -> Result<(), String> {
            // 有人需要关键帧（新客户端接入 / 某客户端刚清空队列）就立刻补一个 IDR，
            // 让它们不用等到下一个自然关键帧。
            if self.channel.take_idr_request() {
                self.encoder.force_intra_frame();
            }
            let t_inner = Instant::now();
            let (key_frame, data) = {
                let stream = self.encoder.encode(yuv).map_err(|error| format!("H.264 编码失败：{error}"))?;
                let key_frame = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
                (key_frame, stream.to_vec())
            };
            self.stage_enc += t_inner.elapsed().as_micros() as u64;
            self.last_key = key_frame;
            if data.is_empty() {
                return Ok(());
            }

            // 编码器会在关键帧里带上 SPS/PPS，攒齐后生成 init segment 并广播 streaming。
            if !self.muxer.is_ready() {
                let mut sps = Vec::new();
                let mut pps = Vec::new();
                collect_config(&data, &mut sps, &mut pps);
                for nal in sps.iter().chain(pps.iter()) {
                    self.codec_config.extend_from_slice(&[0, 0, 0, 1]);
                    self.codec_config.extend_from_slice(nal);
                }
                if !sps.is_empty() && !pps.is_empty() && self.muxer.set_codec_config(&self.codec_config) {
                    let mime = self.muxer.mime().unwrap_or_default().to_owned();
                    let init = self.muxer.init_segment().unwrap_or_default().to_vec();
                    self.channel.on_capture_started(
                        self.generation,
                        self.width as u32,
                        self.height as u32,
                        self.rotate,
                        mime,
                        init,
                    );
                }
            }
            if !self.muxer.is_ready() {
                return Ok(());
            }
            // 首帧必须是关键帧，否则新客户端要等更久才能解出画面。
            let Some(sample) = to_avcc_sample(&data) else { return Ok(()) };
            if self.first_pts_us.is_none() {
                if !key_frame {
                    return Ok(());
                }
                self.first_pts_us = Some(pts_us);
            }
            // 时间线就是墙钟本身：不量化、不取整，样本时长等于真实出片间隔。
            // （试过把 PTS 钉在 1/fps 网格上，结果 26fps 的采集被记成每帧 33ms，
            //  媒体时间比墙钟慢 20%，播放端缓冲一直见底 —— 顿得更厉害。）
            let pts = pts_us.max(self.last_pts_us + 1);
            let t_out = Instant::now();
            self.stage_enc_pack += t_out.elapsed().as_micros() as u64;
            if let Some(fragment) = self.muxer.create_fragment(&sample, key_frame, pts) {
                self.channel.on_frame(self.generation, &fragment, key_frame);
                self.emitted += 1;
                self.last_sample = Some(sample);
                self.last_pts_us = pts;
                self.last_emit = Instant::now();
            }
            Ok(())
        }

        /// 桌面静止时的补帧：把上一帧重新编码一次。
        ///
        /// 不复用上一个码流分片：那是让同一个 frame_num 被解码两遍，容器的
        /// `tfdt` 虽然能接上，解码器却要处理重复样本，容易出怪问题。重新编一遍
        /// 才是和正常推流完全一样的东西——内容没变，openh264 会把它编成几十字节。
        fn repeat_frame(&mut self, pts_us: i64) {
            if self.last_yuv.is_none() {
                self.maybe_repeat(pts_us);
                return;
            }
            if self.last_emit.elapsed() < STATIC_REPEAT {
                return;
            }
            let Some(yuv) = self.last_yuv.take() else { return };
            let t = Instant::now();
            let result = self.encode(&yuv, pts_us);
            self.note_encode(t.elapsed());
            self.last_yuv = Some(yuv);
            if let Err(error) = result {
                crate::utils::trace_log::trace(&format!("cast {} 补帧失败：{error}", self.kind_label()));
            }
        }

        /// 画面静止、编码器长时间不出帧时重发上一帧，让媒体时间线继续按墙钟前进。
        fn maybe_repeat(&mut self, pts_us: i64) {
            if self.last_emit.elapsed() < REPEAT_AFTER {
                return;
            }
            let Some(sample) = self.last_sample.clone() else { return };
            // 重发帧同样用墙钟时间戳：时间线一秒就是一秒，不会因为重发而走快走慢。
            let pts = pts_us.max(self.last_pts_us + 1);
            if let Some(fragment) = self.muxer.create_fragment(&sample, false, pts) {
                self.channel.on_frame(self.generation, &fragment, false);
                self.repeats += 1;
                self.last_pts_us = pts;
                self.last_emit = Instant::now();
            }
        }

        /// 记一帧编码耗时；>80ms 的帧单独计数，并区分是不是关键帧。
        fn note_encode(&mut self, elapsed: Duration) {
            let ms = elapsed.as_millis() as u64;
            self.enc_ms_total += ms;
            if ms > self.enc_ms_max {
                self.enc_ms_max = ms;
            }
            if ms > 80 {
                self.slow += 1;
                if self.last_key {
                    self.slow_key += 1;
                }
            }
        }

        fn kind_label(&self) -> &'static str {
            self.kind.label()
        }

        /// 每 2 秒记一行诊断：循环速率与真实出片速率分开看，
        /// 循环慢 = 抓屏/缩放慢，循环快但出片少 = 编码器跳帧。
        fn report(&mut self) {
            self.ticks += 1;
            let elapsed = self.report_at.elapsed();
            if elapsed < Duration::from_secs(2) {
                return;
            }
            let secs = elapsed.as_secs_f64();
            let _avg = if self.ticks > 0 { self.enc_ms_total / self.ticks } else { 0 };
            let k = self.ticks.max(1);
            crate::utils::trace_log::trace(&format!(
                "cast {} 诊断: 循环 {:.1}fps 出片 {:.1}fps 重发 {} 次 缩放 {:.1}ms 编码器 {:.1}ms 封装分发 {:.1}ms 峰值 {}ms 超慢 {} 帧(其中关键帧 {})",
                self.kind_label(),
                self.ticks as f64 / secs,
                self.emitted as f64 / secs,
                self.repeats,
                self.stage_resize as f64 / 1000.0 / k as f64,
                self.stage_enc as f64 / 1000.0 / k as f64,
                self.stage_enc_pack as f64 / 1000.0 / k as f64,
                self.enc_ms_max,
                self.slow,
                self.slow_key
            ));
            self.stage_resize = 0;
            self.stage_encode = 0;
            self.stage_enc = 0;
            self.stage_enc_pack = 0;
            self.enc_ms_total = 0;
            self.enc_ms_max = 0;
            self.slow = 0;
            self.slow_key = 0;
            self.ticks = 0;
            self.emitted = 0;
            self.repeats = 0;
            self.report_at = Instant::now();
        }
    }

    // —————————————————————— 屏幕 ——————————————————————

    /// 采集侧给的原始像素通道顺序。xcap 给 RGBA，DXGI 桌面复制给 BGRA，
    /// 两者都只差一个通道顺序，openh264 两个入口都有，不用在 CPU 上倒腾一遍。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Pixels {
        Rgba,
        Bgra,
    }

    /// 一帧的完整处理：按需缩放 → 编码 → 出片，并顺带跑重发与诊断。
    fn emit(
        pump: &mut Pump<'_>,
        scaler: &mut BoxScaler,
        frame_w: u32,
        frame_h: u32,
        raw: Vec<u8>,
        pts_us: i64,
        pixels: Pixels,
    ) -> Result<(), String> {
        let t = Instant::now();
        if frame_w == scaler.width() && frame_h == scaler.height() {
            push(pump, pixels, &raw, pts_us)?;
        } else {
            scaler.resize(frame_w, frame_h, &raw)?;
            pump.stage_resize += t.elapsed().as_micros() as u64;
            let t2 = Instant::now();
            push(pump, pixels, scaler.buffer(), pts_us)?;
            pump.stage_encode += t2.elapsed().as_micros() as u64;
        }
        pump.maybe_repeat(pts_us);
        pump.report();
        Ok(())
    }

    fn push(pump: &mut Pump<'_>, pixels: Pixels, raw: &[u8], pts_us: i64) -> Result<(), String> {
        match pixels {
            Pixels::Rgba => pump.push_rgba(raw, pts_us),
            Pixels::Bgra => pump.push_bgra(raw, pts_us),
        }
    }

    // —————————————————————— 采集/编码流水线 ——————————————————————

    /// 采集线程交给编码线程的一帧。
    struct Captured {
        width: u32,
        height: u32,
        raw: Vec<u8>,
        pixels: Pixels,
    }

    /// 单槽信箱：只保留最新一帧。
    ///
    /// 编码跟不上时旧帧被直接覆盖，不排队、不积延迟——宁可少一帧，也不要越拖越晚。
    /// 采集侧全速抓、编码侧按节拍取，中间就靠这一槽把抖动吃掉。
    struct Mailbox {
        slot: std::sync::Mutex<Option<Captured>>,
    }

    impl Mailbox {
        fn new() -> Self {
            Self { slot: std::sync::Mutex::new(None) }
        }

        fn publish(&self, frame: Captured) {
            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
        }

        /// 取走当前最新一帧，不等。空了说明采集侧还没抓到（或抓屏失败）。
        fn take(&self) -> Option<Captured> {
            self.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
        }

        /// 槽里还有没被取走的帧（编码侧落后了）。
        fn pending(&self) -> bool {
            self.slot.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        }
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

        let (mut count, mut stat_at) = (0u32, Instant::now());
        let mut reconnect = 0u32;
        while !stop.load(Ordering::Acquire) {
            // 编码侧还没消化上一帧，就不要再做一次 14.7MB 的 GPU→内存拷贝：
            // 桌面复制给帧比编码快得多（实测空转能到 100+ 帧/秒），不拦一下
            // 光是 memcpy 就吃掉半个核，反而拖慢编码。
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
    ///
    /// 不用 xcap 的 WGC 流式采集：那个接口只在「画面真的变了」时才出帧，
    /// 桌面静止时会彻底断流，而断流又会让网页播放器停住、屏幕更不变——
    /// 自我锁死。逐帧抓屏每次都返回当前桌面，帧率与画面内容无关。
    fn xcap_loop(index: usize, mail: Arc<Mailbox>, stop: Arc<AtomicBool>) -> Result<(), String> {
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
                    // 连续抓屏失败（锁屏、UAC 安全桌面、显示器重建）时别空转烧 CPU。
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
        let (width, height) = target_size(source_w, source_h);
        let fps = SCREEN_FPS;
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

        let started = Instant::now();
        let interval = Duration::from_micros(1_000_000 / fps as u64);
        let mut last_emit_at: Option<Instant> = None;
        let result = (|| -> Result<(), String> {
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                // 有画面就出，但不快于 30fps：
                // 采集比 30fps 快 → 多余帧在信箱里被覆盖，出片稳定在 30；
                // 采集比 30fps 慢（抓屏一帧就要 30~40ms）→ 来一帧出一帧，
                // 不会为了对齐节拍把两帧并成一帧、平白无故多出一个 66ms 的缝。
                match mail.take() {
                    Some(frame) => {
                        if let Some(at) = last_emit_at {
                            let wait = interval.saturating_sub(at.elapsed());
                            if !wait.is_zero() {
                                std::thread::sleep(wait);
                            }
                        }
                        last_emit_at = Some(Instant::now());
                        // 时间戳用输出侧墙钟，不用采集时间戳：采集那一刻到现在还隔着
                        // 覆盖、缩放、编码，播放端要的是「现在播出这一帧」的节奏。
                        let pts_us = started.elapsed().as_micros() as i64;
                        emit(&mut pump, &mut scaler, frame.width, frame.height, frame.raw, pts_us, frame.pixels)?;
                    }
                    // 这一拍采集侧没给新画面（启动瞬间 / 抓屏失败 / 桌面静止）：
                    // 2ms 后再看一次，别空转；同时把时间线撑住。
                    None => {
                        std::thread::sleep(Duration::from_millis(2));
                        pump.repeat_frame(started.elapsed().as_micros() as i64);
                    }
                }
            }
        })();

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
        use image::imageops::FilterType;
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

        let started = Instant::now();
        let mut pump: Option<Pump<'_>> = None;
        let mut pump_size = (0u32, 0u32);
        while !stop.load(Ordering::Acquire) {
            let buffer = camera.frame().map_err(|error| format!("读取摄像头帧失败：{error}"))?;
            let rgb = buffer.decode_image::<RgbFormat>().map_err(|error| format!("解码摄像头帧失败：{error}"))?;
            let (source_w, source_h) = rgb.dimensions();
            let (width, height) = target_size(source_w, source_h);
            if pump.is_none() || pump_size != (width, height) {
                // 网页端按 rotate 转正；PC 摄像头输出的已经是正向画面。
                // 分辨率中途变了（切设备/驱动重新协商）就重建编码器：编码器按像素尺寸初始化，
                // 拿旧尺寸吃新缓冲会直接越界。重建会让 muxer 重发 init，网页端按新 session 重连。
                pump = Some(Pump::new(Kind::Camera, width, height, 0, 20, channel, generation)?);
                pump_size = (width, height);
            }
            let pts_us = started.elapsed().as_micros() as i64;
            // 尺寸本来就等于编码尺寸时直接吃原缓冲：1080p 摄像头上再白白拷一遍
            // 全图（3MB）纯属浪费，`image::resize` 的标量实现一帧要十几毫秒。
            let scaled;
            let pixels = if (source_w, source_h) == (width, height) {
                rgb.as_raw()
            } else {
                scaled = image::imageops::resize(&rgb, width, height, FilterType::Triangle);
                scaled.as_raw()
            };
            if let Some(pump) = pump.as_mut() {
                pump.push_rgb(pixels, pts_us)?;
                pump.maybe_repeat(pts_us);
                pump.report();
            }
        }
        Ok(())
    }

    // —————————————————————— 验收用测试图 ——————————————————————

    /// `LANSHARE_CAST_TEST=1` 时不碰真实屏幕/摄像头，用一张纯色测试图推流，
    /// 用来在没有显示设备或摄像头的环境里验证线协议（验收清单前 7 项）。
    fn test_pattern(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
        let (width, height) = (640u32, 360u32);
        let mut pump = Pump::new(Kind::Screen, width, height, 0, 30, channel, generation)?;
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let started = Instant::now();
        let frame_time = Duration::from_micros(1_000_000 / 30);
        while !stop.load(Ordering::Acquire) {
            let pts_us = started.elapsed().as_micros() as i64;
            let phase = ((pts_us / 500_000) % 3) as u8;
            for pixel in rgba.chunks_exact_mut(4) {
                pixel[0] = 40 + phase * 60;
                pixel[1] = 80;
                pixel[2] = 160 - phase * 40;
                pixel[3] = 255;
            }
            pump.push_rgba(&rgba, pts_us)?;
            pump.maybe_repeat(pts_us);
            pump.report();
            std::thread::sleep(frame_time);
        }
        Ok(())
    }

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
            .bitrate(BitRate::from_bps(bitrate(w, h, 30)))
            .max_frame_rate(FrameRate::from_hz(30.0))
            .intra_frame_period(IntraFramePeriod::from_num_frames(30))
            .skip_frames(true)
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::Baseline)
            .usage_type(UsageType::ScreenContentRealTime);
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
        let mut scaler = BoxScaler::new(w, h);
        let (mut enc_us, mut conv_us, mut mux_us, mut n) = (0u128, 0u128, 0u128, 0u32);
        let mut muxer = crate::web::cast::fmp4::H264Mp4Muxer::new(w as u16, h as u16, 30);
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
            // 预热一次，把权重表和中间缓冲建好（真实运行时只发生一次）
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
            .bitrate(BitRate::from_bps(bitrate(w as u32, h as u32, 30)))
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
            // 造一块移动的方块 + 渐变底色，模拟真实屏幕变化量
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
        ///
        /// nokhwa 只把 NV12 / RGB24 / YUY2 / MJPEG 映射成自己能解码的格式，虚拟摄像头
        /// （DroidCam、OBS 虚拟相机）经常只给 I420，`compatible_format_list` 就是空的，
        /// 首启只会得到一句「Failed to fulfill requested format」。手动跑：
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

        /// 诊断用：按标题抓本程序的窗口一张 PNG。用 WGC 抓窗口，被别的窗口盖住也照样出
        /// 窗口自己的画面，所以不必先把窗口调到前台。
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
        ///
        /// 上面的 `list_camera_formats` 只能看到「nokhwa 认得的那几个」，全被过滤掉时
        /// 就什么也看不到。这一条拿的是原始 GUID 和帧率分数：`MFVideoFormat_I420` 之类的
        /// 平面 YUV 格式 nokhwa 映射不了，帧率分母不是 1（29.97）也会被它丢掉。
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

        /// 真的跑一遍 openh264：编码 → 抽 SPS/PPS → 生成 init → 产出 fMP4 分片。
        /// 这条通过了，网页端的 MSE 才有东西可 append。
        #[test]
        fn real_encoder_feeds_the_fmp4_muxer() {
            let channel = crate::web::cast::manager::for_test(Kind::Screen);
            let mut pump = Pump::new(Kind::Screen, 64, 64, 0, 30, &channel, 0).unwrap();
            let mut rgba = vec![0u8; 64 * 64 * 4];
            for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
                pixel[0] = (index % 255) as u8;
                pixel[1] = 90;
                pixel[2] = 160;
                pixel[3] = 255;
            }
            for frame in 0..8 {
                pump.push_rgba(&rgba, frame * 33_333).unwrap();
            }
            assert!(pump.muxer.is_ready(), "没从码流里抽到 SPS/PPS");
            let init = pump.muxer.init_segment().unwrap();
            assert!(init.len() > 100 && init.windows(4).any(|w| w == b"avcC"));
            assert!(pump.last_sample.is_some(), "没有产出可播放的 H.264 分片");
        }
    }
}
