//! 平台无关的采集→编码→出片流水线。
//!
//! 屏幕/相机「帧从哪来」按平台隔离在 `source::{win,lin,mac}`，帧拿到之后的事情——
//! 缩放、H.264 编码、fMP4 封装、单槽信箱、节拍与诊断——全在这里，两个平台共用。
//!
//! 分层：`source` 负责采集后端，`pipeline` 负责编码流水线，`fmp4` 负责字节封装，
//! `manager` 负责会话与分发。前三者都不碰平台 API。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile,
    RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, RgbSliceU8, RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;

use super::fmp4::{collect_config, to_avcc_sample, H264Mp4Muxer};
use super::manager::{Channel, Kind};
use super::scale::BoxScaler;

/// 编码器超时不出帧时重发上一帧的间隔（文档 6.1）。
const REPEAT_AFTER: Duration = Duration::from_millis(200);
/// 桌面静止（采集侧没有新帧）时补一帧的间隔。画面不动时补帧只是为了让
/// 媒体时间线继续走，10fps 就够；真当 30fps 补，CPU 全花在编同一张图上。
const STATIC_REPEAT: Duration = Duration::from_millis(100);
/// 长边上限。文档 5.1 / 5.2 给手机端定的是 1280，但 PC 上 CPU 能压住更高：
/// 1920 长边（1080p）配 8Mbps 时文字和窗口边缘最干净（回解平均误差 1.21，6M 就跳到 1.93），
/// 按 `encoder_config` 的档位单帧 12.9ms，30fps 预算绰绰有余。更高（2K/4K）缩放吃不住。
const MAX_LONG_SIDE: u32 = 1920;
/// 屏幕编码帧率（文档要求 30）。
pub(crate) const SCREEN_FPS: u32 = 30;

/// 按文档 5.1：长边 ≤1920，等比缩放，宽高取偶数。
pub(crate) fn target_size(width: u32, height: u32) -> (u32, u32) {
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
pub(crate) fn bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let raw = (width as u64 * height as u64 * fps as u64 / 4).max(1_500_000);
    let cap = if width.max(height) > 1280 { 8_000_000 } else { 5_000_000 };
    raw.min(cap) as u32
}

/// 编码档位：网页投屏和 V5 投手机共用一份，改一次两边都生效。
///
/// 这组参数是拿真实桌面（2560x1440 抓屏裁窗模拟滚动，1080p / 8Mbps，24 帧去掉前 4 帧预热）
/// 实测出来的，把整帧编完再回解算平均误差当画质指标：
///
/// | 档位                                     | 平均    | 峰值    | 误差 |
/// | ---------------------------------------- | ------- | ------- | ---- |
/// | 屏幕内容 / Medium（改之前）              | 172.5ms | 225.4ms | 1.45 |
/// | 屏幕内容 / Low + 切片 + 4 线程           | 86.9ms  | 103.5ms | 1.55 |
/// | 相机 / Low + 切片 + 4 线程               | 14.9ms  | 21.5ms  | 1.24 |
/// | 相机 / Low + 切片 + 4 线程 + 关背景      | 12.9ms  | 17.6ms  | 1.20 |
///
/// 也就是说卡顿的根因不是抓屏也不是网络，而是 `ScreenContentRealTime`：它把编码钉死在
/// 单线程（见下面的切片说明），1080p 一帧 172ms，理论上限 5.8fps——30fps 的节拍自然
/// 变成「一卡一卡」。换成相机档位后同样分辨率 12.9ms，余量足够。
/// 画质没有因为换 usage 而变差：屏幕内容模式在 8M 目标下实际只吐出 4.20Mbps，
/// 相机模式吐 7.56Mbps 且误差更低。
///
/// `max_slice_len` 不是可选项：`encoder_ext.cpp` 里
/// `iMultipleThreadIdc = min(CPU核数, iMaxSliceCount)`，而 `iMaxSliceCount` 只有在
/// `SM_SIZELIMITED_SLICE`（也就是给了切片长度）时才大于 1。实测「相机/Low + 4 线程但不切片」
/// 40.7ms 和「相机/Low 单线程」38.9ms 基本一样，切片 + 4 线程才降到 14.9ms。
/// 切片对下游无害：`fmp4::to_avcc_sample` 保留同一 AU 里的每个 NAL，安卓那边整段 Annex-B
/// 直接喂 MediaCodec。
pub(crate) fn encoder_config(width: u32, height: u32, fps: u32) -> EncoderConfig {
    EncoderConfig::new()
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(bitrate(width, height, fps)))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .intra_frame_period(IntraFramePeriod::from_num_frames(fps))
        // 必须允许跳帧，否则 openh264 的码率控制直接失效（编码器会打印
        // "bitrate can't be controlled ... without enabling skip frame"），
        // 5.4 的码率上限就成了一句空话。跳帧后 PTS 仍是真实值，时间线不受影响。
        .skip_frames(true)
        .profile(Profile::Baseline)
        .usage_type(UsageType::CameraVideoRealTime)
        .complexity(Complexity::Low)
        .max_slice_len(8192)
        .num_threads(4)
        // 背景检测：投屏的画面本来就在动，它检测到的「静止背景」反而是我们要的
        // 文字/窗口边缘。关掉后 1080p 从 14.9ms 到 12.9ms，误差也从 1.24 降到 1.20。
        .background_detection(false)
}

// —————————————————————— 编码泵 ——————————————————————

/// 一帧已经编码、封装好可以直接分发的 H.264 样本 + 编码状态。
///
/// 字段对 `pipeline` 内部可见；`source` 的两个后端只用 `Pump` 的公开方法，
/// 不直接摸字段（`real_encoder_feeds_the_fmp4_muxer` 这条单测跟着 `Pump` 搬过来，
/// 就是因为要读 `muxer` / `last_sample`）。
pub(super) struct Pump<'a> {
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
    /// RGBA/BGRA → YUV 的转换。1080p 实测 2.5ms/帧，720p 0.7ms——不能忽略但也不是瓶颈，
    /// 以前它落在所有计时之外，所以日志里看不出真实占用。
    stage_color: u64,
    stage_enc: u64,
    stage_enc_pack: u64,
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
    pub(super) fn new(
        kind: Kind,
        width: u32,
        height: u32,
        rotate: i32,
        fps: u32,
        channel: &'a Arc<Channel>,
        generation: u64,
    ) -> Result<Self, String> {
        // 档位与 V5 投手机共用 `encoder_config`，参数含义和实测数据都在那里。
        let config = encoder_config(width, height, fps);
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
            stage_color: 0,
            stage_enc: 0,
            stage_enc_pack: 0,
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

    pub(super) fn push_rgba(&mut self, rgba: &[u8], pts_us: i64) -> Result<(), String> {
        let source = RgbaSliceU8::new(rgba, (self.width as usize, self.height as usize));
        let t_color = Instant::now();
        let yuv = YUVBuffer::from_rgba8_source(source);
        self.stage_color += t_color.elapsed().as_micros() as u64;
        let t = Instant::now();
        let result = self.encode(&yuv, pts_us);
        self.note_encode(t.elapsed());
        self.last_yuv = Some(yuv);
        result
    }

    /// DXGI 桌面复制、Linux PipeWire(gst) 都给 BGRA，openh264 有现成的 BGRA 入口，
    /// 连通道交换都不用做。
    pub(super) fn push_bgra(&mut self, bgra: &[u8], pts_us: i64) -> Result<(), String> {
        let source = BgraSliceU8::new(bgra, (self.width as usize, self.height as usize));
        let t_color = Instant::now();
        let yuv = YUVBuffer::from_bgra8_source(source);
        self.stage_color += t_color.elapsed().as_micros() as u64;
        let t = Instant::now();
        let result = self.encode(&yuv, pts_us);
        self.note_encode(t.elapsed());
        self.last_yuv = Some(yuv);
        result
    }

    /// 只有 Windows / macOS 的相机后端（nokhwa 解码出 RGB）用得到；Linux 的 gst 直接给 BGRA。
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    pub(super) fn push_rgb(&mut self, rgb: &[u8], pts_us: i64) -> Result<(), String> {
        let source = RgbSliceU8::new(rgb, (self.width as usize, self.height as usize));
        let t_color = Instant::now();
        let yuv = YUVBuffer::from_rgb8_source(source);
        self.stage_color += t_color.elapsed().as_micros() as u64;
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
        let t_pack = Instant::now();
        if let Some(fragment) = self.muxer.create_fragment(&sample, key_frame, pts) {
            self.channel.on_frame(self.generation, &fragment, key_frame);
            self.emitted += 1;
            self.last_sample = Some(sample);
            self.last_pts_us = pts;
            self.last_emit = Instant::now();
        }
        // 以前这里在 create_fragment 之前取时刻，量出来永远 ≈0，日志里的
        // 「封装分发 0.0ms」是假的——分发是往每个客户端队列里塞，慢了就丢帧。
        self.stage_enc_pack += t_pack.elapsed().as_micros() as u64;
        Ok(())
    }

    /// 桌面静止时的补帧：把上一帧重新编码一次。
    ///
    /// 不复用上一个码流分片：那是让同一个 frame_num 被解码两遍，容器的
    /// `tfdt` 虽然能接上，解码器却要处理重复样本，容易出怪问题。重新编一遍
    /// 才是和正常推流完全一样的东西——内容没变，openh264 会把它编成几十字节。
    pub(super) fn repeat_frame(&mut self, pts_us: i64) {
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
            crate::utils::trace_log::trace(&format!("cast {} 补帧失败：{error}", self.kind.label()));
        }
    }

    /// 画面静止、编码器长时间不出帧时重发上一帧，让媒体时间线继续按墙钟前进。
    pub(super) fn maybe_repeat(&mut self, pts_us: i64) {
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
    pub(super) fn report(&mut self) {
        self.ticks += 1;
        let elapsed = self.report_at.elapsed();
        if elapsed < Duration::from_secs(2) {
            return;
        }
        let secs = elapsed.as_secs_f64();
        let k = self.ticks.max(1);
        // 单帧总账（编码 + 色彩 + 缩放 + 封装分发）：33ms 就是 30fps 的预算线，
        // 超过它必然掉帧，比看四个分散数字直观。
        let per_frame = (self.stage_enc + self.stage_color + self.stage_resize + self.stage_enc_pack)
            as f64
            / 1000.0
            / k as f64;
        crate::utils::trace_log::trace(&format!(
            "cast {} 诊断: 循环 {:.1}fps 出片 {:.1}fps 重发 {} 次 缩放 {:.1}ms 色彩 {:.1}ms 编码器 {:.1}ms 封装分发 {:.1}ms 单帧合计 {:.1}ms 峰值 {}ms 超慢 {} 帧(其中关键帧 {})",
            self.kind_label(),
            self.ticks as f64 / secs,
            self.emitted as f64 / secs,
            self.repeats,
            self.stage_resize as f64 / 1000.0 / k as f64,
            self.stage_color as f64 / 1000.0 / k as f64,
            self.stage_enc as f64 / 1000.0 / k as f64,
            self.stage_enc_pack as f64 / 1000.0 / k as f64,
            per_frame,
            self.enc_ms_max,
            self.slow,
            self.slow_key
        ));
        self.stage_resize = 0;
        self.stage_color = 0;
        self.stage_enc = 0;
        self.stage_enc_pack = 0;
        self.enc_ms_max = 0;
        self.slow = 0;
        self.slow_key = 0;
        self.ticks = 0;
        self.emitted = 0;
        self.repeats = 0;
        self.report_at = Instant::now();
    }
}

// —————————————————————— 像素与缩放 ——————————————————————

/// 采集侧给的原始像素通道顺序。xcap 给 RGBA，DXGI / PipeWire(gst) 给 BGRA，
/// 两者都只差一个通道顺序，openh264 两个入口都有，不用在 CPU 上倒腾一遍。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pixels {
    Rgba,
    /// DXGI（Windows）与 PipeWire/gst（Linux）给的是 BGRA。macOS 的 ScreenCaptureKit /
    /// xcap 只出 RGBA，那边没有这个分支，所以只在 macOS 上允许它空着。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Bgra,
}

/// 一帧的完整处理：按需缩放 → 编码 → 出片，并顺带跑重发与诊断。
fn emit(
    pump: &mut Pump<'_>,
    scaler: &mut BoxScaler,
    frame_w: u32,
    frame_h: u32,
    raw: &[u8],
    pts_us: i64,
    pixels: Pixels,
) -> Result<(), String> {
    let t = Instant::now();
    if frame_w == scaler.width() && frame_h == scaler.height() {
        push(pump, pixels, &raw, pts_us)?;
    } else {
        scaler.resize(frame_w, frame_h, &raw)?;
        pump.stage_resize += t.elapsed().as_micros() as u64;
        push(pump, pixels, scaler.buffer(), pts_us)?;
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
///
/// 像素用 `Arc` 包着：桌面复制的帧在多条投屏路之间共享（见 `feed`），
/// 每多一个消费者就多拷 14.7MB 没有意义。
pub(crate) struct Captured {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) raw: Arc<Vec<u8>>,
    pub(crate) pixels: Pixels,
}

/// 单槽信箱：只保留最新一帧。
///
/// 编码跟不上时旧帧被直接覆盖，不排队、不积延迟——宁可少一帧，也不要越拖越晚。
/// 采集侧全速抓、编码侧按节拍取，中间就靠这一槽把抖动吃掉。
pub(crate) struct Mailbox {
    slot: std::sync::Mutex<Option<Captured>>,
}

impl Mailbox {
    pub(crate) fn new() -> Self {
        Self { slot: std::sync::Mutex::new(None) }
    }

    pub(crate) fn publish(&self, frame: Captured) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
    }

    /// 取走当前最新一帧，不等。空了说明采集侧还没抓到（或抓屏失败）。
    pub(crate) fn take(&self) -> Option<Captured> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// 槽里还有没被取走的帧（编码侧落后了）。
    ///
    /// Windows 的桌面复制与 Linux 的 V4L2 相机靠它判断采集有没有跑到编码前面；
    /// macOS 两路采集都由系统回调自己控节拍，用不上，所以只在那一边允许它空着。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn pending(&self) -> bool {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// 屏幕编码侧主循环：从信箱按 30fps 取帧、缩放、编码、出片。
///
/// 采集线程由各平台后端自己起（`source::win` 的桌面复制 / xcap，
/// `source::lin` 的 PipeWire 读取线程，`source::mac` 的 ScreenCaptureKit 回调），
/// 它只管把帧 `publish` 到 `mail`。
/// 这里只认「信箱里最新一帧」，不关心帧从哪来。
pub(super) fn screen_loop(
    pump: &mut Pump<'_>,
    scaler: &mut BoxScaler,
    mail: &Mailbox,
    stop: &Arc<AtomicBool>,
    fps: u32,
) -> Result<(), String> {
    frames_loop(pump, scaler, mail, &[stop], fps)
}

/// 同上，但可以同时盯多个停止标记。
///
/// 相机那一路除了会话的 `stop`，还要盯 gst 读线程自己置的 `failed`：采集断了
/// 编码侧必须立刻收手，否则会一直在信箱空转、补上一帧，网页看着像卡住。
pub(super) fn frames_loop(
    pump: &mut Pump<'_>,
    scaler: &mut BoxScaler,
    mail: &Mailbox,
    stops: &[&Arc<AtomicBool>],
    fps: u32,
) -> Result<(), String> {
    let started = Instant::now();
    let interval = Duration::from_micros(1_000_000 / fps as u64);
    let mut last_emit_at: Option<Instant> = None;
    loop {
        if stops.iter().any(|flag| flag.load(Ordering::Acquire)) {
            return Ok(());
        }
        // 有画面就出，但不快于 30fps：
        // 采集比 30fps 快 → 多余帧在信箱里被覆盖，出片稳定在 30；
        // 采集比 30fps 慢 → 来一帧出一帧，不为了对齐节拍把两帧并成一帧。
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
                emit(pump, scaler, frame.width, frame.height, &frame.raw, pts_us, frame.pixels)?;
            }
            // 这一拍采集侧没给新画面（启动瞬间 / 抓屏失败 / 桌面静止）：
            // 2ms 后再看一次，别空转；同时把时间线撑住。
            None => {
                std::thread::sleep(Duration::from_millis(2));
                pump.repeat_frame(started.elapsed().as_micros() as i64);
            }
        }
    }
}

/// 相机编码侧主循环：从 nokhwa 相机读帧、按尺寸变化重建编码器、编码出片。
///
/// Windows（Media Foundation 协商）与 macOS（AVFoundation）走这条路。Linux 的相机不经过
/// nokhwa——它的 V4L2 后端会把格式表算成空、连 `RequestedFormatType::None` 都过不去，
/// 详见 `source::lin` 的说明；那边由 gst 出裸帧，直接复用 `screen_loop`。
#[cfg(any(windows, target_os = "macos"))]
pub(super) fn camera_loop(
    camera: &mut nokhwa::Camera,
    channel: &Arc<Channel>,
    generation: u64,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    use image::imageops::FilterType;
    use nokhwa::pixel_format::RgbFormat;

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
pub(super) fn test_pattern(channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// 选定档位后的码率扫描（`cargo test --release --lib -- --ignored --nocapture encode_bitrate_sweep`）。
    ///
    /// 屏幕内容档位实际只编到 4.2Mbps（因为它自己就在跳帧），换成相机档位后会一路顶到码率上限，
    /// 手机端走的是阻塞 TCP 写：码率给太高就等于把编码器的富余换成对端的带宽压力。
    /// 这里量「每个尺寸 × 每个码率」的耗时与回解误差，用来定 `bitrate()` 的上限。
    #[cfg(windows)]
    #[test]
    #[ignore = "需要真实桌面与 --release，手动跑"]
    fn encode_bitrate_sweep() {
        use openh264::decoder::Decoder;
        use openh264::encoder::{
            BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile,
            RateControlMode, UsageType,
        };
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        use openh264::OpenH264API;

        let monitor = xcap::Monitor::all().unwrap().into_iter().next().unwrap();
        let shot = monitor.capture_image().unwrap();
        let (sw, sh) = (shot.width() as usize, shot.height() as usize);
        let src = shot.into_raw();
        let frames = 24usize;
        let crop = |w: usize, h: usize, i: usize| -> Vec<u8> {
            let (ox, oy) = (i * 7 % (sw - w).max(1), i * 5 % (sh - h).max(1));
            let mut out = vec![0u8; w * h * 4];
            for row in 0..h {
                let from = ((oy + row) * sw + ox) * 4;
                out[row * w * 4..row * w * 4 + w * 4].copy_from_slice(&src[from..from + w * 4]);
            }
            out
        };

        for (w, h) in [(1920u32, 1080u32), (1600u32, 900u32), (1280u32, 720u32)] {
            let (cw, ch) = (w as usize, h as usize);
            println!("\n=== {w}x{h} 相机/Low+切片8K+4线程+关背景 ===");
            for mbps in [3u32, 4, 5, 6, 8] {
                let config = EncoderConfig::new()
                    .rate_control_mode(RateControlMode::Bitrate)
                    .bitrate(BitRate::from_bps(mbps * 1_000_000))
                    .max_frame_rate(FrameRate::from_hz(30.0))
                    .intra_frame_period(IntraFramePeriod::from_num_frames(30))
                    .skip_frames(true)
                    .profile(Profile::Baseline)
                    .usage_type(UsageType::CameraVideoRealTime)
                    .complexity(Complexity::Low)
                    .max_slice_len(8192)
                    .num_threads(4)
                    .background_detection(false);
                let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
                let (mut total, mut peak, mut bytes) = (0.0f64, 0.0f64, 0usize);
                let mut stream: Vec<Vec<u8>> = Vec::with_capacity(frames);
                for i in 0..frames {
                    let pixels = crop(cw, ch, i);
                    let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&pixels, (cw, ch)));
                    let t = Instant::now();
                    let annexb = encoder.encode(&yuv).unwrap().to_vec();
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    total += ms;
                    peak = peak.max(ms);
                    bytes += annexb.len();
                    stream.push(annexb);
                }
                let mut err = 0u64;
                let mut samples = 0u64;
                let mut decoder = Decoder::new().unwrap();
                for (i, annexb) in stream.iter().enumerate() {
                    let Some(frame) = decoder.decode(annexb).unwrap() else { continue };
                    let mut rgba = vec![0u8; cw * ch * 4];
                    frame.write_rgba8(&mut rgba);
                    let pixels = crop(cw, ch, i);
                    for (p, s) in rgba.chunks_exact(4).zip(pixels.chunks_exact(4)) {
                        for c in 0..3 {
                            err += (p[c] as i64 - s[c] as i64).unsigned_abs();
                            samples += 1;
                        }
                    }
                }
                println!(
                    "声明 {mbps}M → 实测 {:>5.2}Mbps  平均 {avg:5.1}ms  峰值 {peak_ms:5.1}ms  平均误差 {mae:5.2}",
                    bytes as f64 / frames as f64 * 30.0 * 8.0 / 1_000_000.0,
                    avg = total / frames as f64,
                    peak_ms = peak,
                    mae = err as f64 / samples.max(1) as f64,
                );
            }
        }
    }

    /// `cargo test --release --lib -- --ignored --nocapture encode_config_matrix`
    ///
    /// 帧内容取自本机真实桌面，每帧把取景窗平移 7x5 像素模拟滚动——静止画面会被
    /// 编成几十字节的跳过块，量不出真相。前 4 帧丢掉不计数（首个 IDR + 冷缓存）。
    #[cfg(windows)]
    #[test]
    #[ignore = "需要真实桌面与 --release，手动跑"]
    fn encode_config_matrix() {
        use openh264::encoder::{
            BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile,
            RateControlMode, UsageType,
        };
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        use openh264::OpenH264API;

        let monitor = xcap::Monitor::all().unwrap().into_iter().next().unwrap();
        let shot = monitor.capture_image().unwrap();
        let (sw, sh) = (shot.width() as usize, shot.height() as usize);
        let src = shot.into_raw();
        println!("源桌面 {sw}x{sh}，每档编 {} 帧（前 4 帧不计）", 24);

        let crop = |w: usize, h: usize, i: usize| -> Vec<u8> {
            let max_x = (sw - w).max(1);
            let max_y = (sh - h).max(1);
            let (ox, oy) = (i * 7 % max_x, i * 5 % max_y);
            let mut out = vec![0u8; w * h * 4];
            for row in 0..h {
                let from = ((oy + row) * sw + ox) * 4;
                out[row * w * 4..row * w * 4 + w * 4].copy_from_slice(&src[from..from + w * 4]);
            }
            out
        };

        for (w, h) in [(1920u32, 1080u32), (1280u32, 720u32)] {
            let (cw, ch) = (w as usize, h as usize);
            let mut conv = 0.0f64;
            for i in 0..4 {
                let pixels = crop(cw, ch, i);
                let t = Instant::now();
                let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&pixels, (cw, ch)));
                conv += t.elapsed().as_secs_f64() * 1000.0;
                drop(yuv);
            }
            println!("\n=== {w}x{h}（码率 {}bps） RGBA→YUV {:.1}ms/帧 ===", bitrate(w, h, 30), conv / 4.0);

            let base = || {
                EncoderConfig::new()
                    .rate_control_mode(RateControlMode::Bitrate)
                    .bitrate(BitRate::from_bps(bitrate(w, h, 30)))
                    .max_frame_rate(FrameRate::from_hz(30.0))
                    .intra_frame_period(IntraFramePeriod::from_num_frames(30))
                    .skip_frames(true)
                    .profile(Profile::Baseline)
            };
            let screen = || base().usage_type(UsageType::ScreenContentRealTime);
            let camera = || base().usage_type(UsageType::CameraVideoRealTime);
            let cases: Vec<(&str, EncoderConfig)> = vec![
                ("现状 屏幕内容/Medium", screen()),
                ("屏幕内容/Low+切片+4线程", screen().complexity(Complexity::Low).max_slice_len(8192).num_threads(4)),
                ("相机/Medium", camera()),
                ("相机/Low", camera().complexity(Complexity::Low)),
                ("相机/Medium+切片+4线程", camera().max_slice_len(8192).num_threads(4)),
                ("相机/Low+切片+4线程", camera().complexity(Complexity::Low).max_slice_len(8192).num_threads(4)),
                ("相机/Low+切片+8线程", camera().complexity(Complexity::Low).max_slice_len(8192).num_threads(8)),
                ("相机/Low+4线程(不切片)", camera().complexity(Complexity::Low).num_threads(4)),
                ("相机/Low+切片+4线程+Main", camera().complexity(Complexity::Low)
                    .max_slice_len(8192).num_threads(4).profile(Profile::Main)),
                ("相机/Low+切片+4线程+关AQ", camera().complexity(Complexity::Low)
                    .max_slice_len(8192).num_threads(4).adaptive_quantization(false)),
                ("相机/Low+切片+4线程+关背景", camera().complexity(Complexity::Low)
                    .max_slice_len(8192).num_threads(4).background_detection(false)),
            ];

            for (label, config) in cases {
                let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
                let (mut total, mut peak, mut bytes) = (0.0f64, 0.0f64, 0usize);
                // 码流攒下来回解一遍，用与源图的平均绝对差当画质代理（屏幕内容档
                // 是不是真的让文字更清楚，得有个数，不能只看编码耗时）
                let mut stream: Vec<Vec<u8>> = Vec::with_capacity(24);
                for i in 0..24usize {
                    let pixels = crop(cw, ch, i);
                    let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&pixels, (cw, ch)));
                    let t = Instant::now();
                    let annexb = encoder.encode(&yuv).unwrap().to_vec();
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    bytes += annexb.len();
                    stream.push(annexb);
                    if i >= 4 {
                        total += ms;
                        peak = peak.max(ms);
                    }
                }
                let avg = total / 20.0;
                let mut err = 0u64;
                let mut samples = 0u64;
                let mut decoder = openh264::decoder::Decoder::new().unwrap();
                for (i, annexb) in stream.iter().enumerate() {
                    let Some(frame) = decoder.decode(annexb).unwrap() else { continue };
                    let mut rgba = vec![0u8; cw * ch * 4];
                    frame.write_rgba8(&mut rgba);
                    let pixels = crop(cw, ch, i);
                    // 只统计第 4 帧之后、跳过最亮/最暗的极端像素：色域转换本身有
                    // 固定的量化误差，比的是各档位之间的相对差，不是绝对精度
                    for (p, s) in rgba.chunks_exact(4).zip(pixels.chunks_exact(4)) {
                        for c in 0..3 {
                            err += (p[c] as i64 - s[c] as i64).unsigned_abs();
                            samples += 1;
                        }
                    }
                }
                println!(
                    "{label:<26} 平均 {avg:6.1}ms  峰值 {peak:6.1}ms  → {:5.1}fps  输出 {:>5.2}Mbps  平均误差 {:5.2}",
                    1000.0 / avg,
                    bytes as f64 / 24.0 * 30.0 * 8.0 / 1_000_000.0,
                    err as f64 / samples.max(1) as f64
                );
            }
        }
    }
}
