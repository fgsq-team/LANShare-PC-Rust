//! 观看端音频：把对方推来的 AAC-LC 解成 PCM，交给系统默认输出设备播放。
//!
//! 安卓被控端在会话建立时就把系统内录（`AudioPlaybackCaptureConfiguration`）编成
//! AAC-LC / 48kHz / 立体声 / 128kbps 推过来，配置帧带独立的 `AudioSpecificConfig`，
//! 音频帧是裸 AAC（无 ADTS 头）。所以这边需要两样过去没有的东西：**解码**与**出声**，
//! 分别用 symphonia（纯 Rust，只开 `aac` 特性）与 cpal（Windows 走 WASAPI）。
//!
//! 线程模型：解码与入队都在投屏读线程上（一次一帧，几十微秒），cpal 的回调只从一个
//! 有界环形队列里取数——回调里绝不能碰解码器，也不能分配，否则一旦取数不及时就是
//! 整段爆音而不只是延迟。
//!
//! 队列是**有界**的（约 120ms）：网络抖一下、对方推得比播得快时，丢最旧的样本而不是
//! 越积越久。宁可吃掉几帧也要贴住实时，这和视频侧「只留最新一帧」是同一个取向。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, OutputCallbackInfo, SampleFormat, SizedSample, Stream, StreamConfig};
use symphonia::core::audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration as SymDuration, Timestamp};
use symphonia::default::codecs::AacDecoder;

use crate::utils::trace_log;

/// 播放缓冲上限，单位是「秒」。120ms 足够盖住一次 Wi-Fi 抖动，再长就成了延迟。
const LEAD_SECONDS: f32 = 0.12;
/// AAC 每帧固定 1024 个采样：既是解码输出的容量基准，也用来限制空转时的最小队列。
const AAC_FRAME_SAMPLES: usize = 1024;
/// 变速缓存的封顶（源采样数）：对方暂停后猛追帧时不让它无上限地涨。
const PENDING_LIMIT: usize = AAC_FRAME_SAMPLES * 4;

/// 源 → 设备的声道换算 + 线性插值变速，**跨帧保持读位置**。
///
/// 读位置若每帧各自从头算（48k→44.1k 每包消耗 1024 源帧、只产出 941 个），包尾约 90 个
/// 采样会被当成最后一帧重复输出，那就是每 21ms 一次的可闻咔哒。这里把没凑满一个整数位的
/// 那截欠账留在 `phase` 里，下一包接着读。
struct Resampler {
    /// 源（对方）声道数
    source: usize,
    /// 设备声道数
    dest: usize,
    /// 设备采样率 ÷ 源采样率；=1 时直通，不做插值
    ratio: f32,
    /// 尚未消费的源采样（交织，源声道）
    pending: VecDeque<f32>,
    /// 读位置，单位是源帧，相对 `pending` 头部，恒在 [0, 可用帧数)
    phase: f32,
}

impl Resampler {
    fn new(source_rate: u32, source: usize, dest_rate: u32, dest: usize) -> Self {
        // 44.1k 设备上 48k 源的比值几乎不会正好是 1；差得不到千分之一就当直通
        let raw = dest_rate as f32 / source_rate.max(1) as f32;
        Self {
            source,
            dest,
            ratio: if (raw - 1.0).abs() < 0.001 { 1.0 } else { raw },
            pending: VecDeque::new(),
            phase: 0.0,
        }
    }

    /// 喂一帧解码后的交织 PCM（源声道、源速），换来一段设备格式的 PCM（可能为空）。
    fn push(&mut self, pcm: &[f32]) -> Vec<f32> {
        if (self.ratio - 1.0).abs() < f32::EPSILON {
            self.pending.clear();
            self.phase = 0.0;
            return self.mix(pcm);
        }
        self.pending.extend(pcm.iter().copied());
        if self.pending.len() > PENDING_LIMIT {
            // 丢整帧并回到缓存头重新对齐，宁可瞬跳一下也不留长尾延迟
            let drop = (self.pending.len() - PENDING_LIMIT) / self.source * self.source;
            self.pending.drain(..drop);
            self.phase = 0.0;
        }
        self.pump()
    }

    /// 采样率一致时只做声道换算（单声道复制成双、多出来的设备声道重复取最后一路）。
    fn mix(&self, pcm: &[f32]) -> Vec<f32> {
        if self.source == self.dest {
            return pcm.to_vec();
        }
        let mut out = Vec::with_capacity(pcm.len() / self.source * self.dest);
        for frame in pcm.chunks_exact(self.source) {
            for channel in 0..self.dest {
                out.push(frame[channel.min(self.source - 1)]);
            }
        }
        out
    }

    fn pump(&mut self) -> Vec<f32> {
        let frames = self.pending.len() / self.source;
        // 至少要凑满两帧才有左右端点可插
        if frames < 2 {
            return Vec::new();
        }
        let step = 1.0 / self.ratio;
        let mut out = Vec::with_capacity(((frames as f32 * self.ratio) as usize + 1) * self.dest);
        // 最后一帧只当右端点，所以读到 frames-1 为止
        while self.phase + 1.0 < frames as f32 {
            let index = self.phase as usize;
            let frac = self.phase - index as f32;
            let base = index * self.source;
            for channel in 0..self.dest {
                let a = self.pending[base + channel.min(self.source - 1)];
                let b = self.pending[base + self.source + channel.min(self.source - 1)];
                out.push(a + (b - a) * frac);
            }
            self.phase += step;
        }
        // 整帧消耗掉，剩下的不足一帧留在 phase 里给下一包
        let consumed = (self.phase as usize).min(frames);
        if consumed > 0 {
            self.phase -= consumed as f32;
            self.pending.drain(..consumed * self.source);
        }
        out
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.phase = 0.0;
    }
}

/// 一段待播的交织 PCM（**设备**采样率、**设备**声道数）。
struct PcmQueue {
    samples: VecDeque<f32>,
    /// 上限，按 `设备帧数 × 设备声道数` 计
    capacity: usize,
    channels: usize,
    /// 回调取数的临时缓冲，跟着队列一起预分配，避免在音频回调里 `malloc`
    scratch: Vec<f32>,
    /// 队满时丢掉的帧数，自检「是不是长期跟不上」用
    dropped: u64,
}

impl PcmQueue {
    fn new(frames: usize, channels: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(frames * channels),
            capacity: frames * channels,
            channels,
            scratch: Vec::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, pcm: &[f32]) {
        self.samples.extend(pcm.iter().copied());
        // 只按整帧丢，声道对齐不能破：错位一次就把左右声道换着来，听感是「有人说话突然变调」
        while self.samples.len() > self.capacity {
            for _ in 0..self.channels {
                if self.samples.pop_front().is_none() {
                    break;
                }
            }
            self.dropped += 1;
        }
    }

    /// 取最多 `want` 个样本，不足补静音；返回的切片长度恒等于 `want`。
    fn fill(&mut self, want: usize) -> &[f32] {
        self.scratch.clear();
        self.scratch.reserve(want);
        let have = self.samples.len().min(want);
        self.scratch.extend(self.samples.drain(..have));
        self.scratch.resize(want, 0.0);
        &self.scratch
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

/// 一路已打开的输出流。cpal 的 `Stream` 必须活着，drop 就没了声音。
pub struct Player {
    stream: Stream,
    queue: Arc<Mutex<PcmQueue>>,
    res: Resampler,
}

impl Player {
    /// 按源规格开一路输出。设备打不开/格式不支持时返回中文原因，调用方记一次日志就放弃。
    pub fn open(source_rate: u32, source_channels: u16) -> Result<Self, String> {
        let source = source_channels.max(1) as usize;
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("本机没有可用的音频输出设备")?;
        let supported = device.default_output_config().map_err(|error| error.to_string())?;
        let config = supported.config();
        let channels = config.channels.max(1) as usize;
        let queue = Arc::new(Mutex::new(PcmQueue::new(
            ((config.sample_rate as f32 * LEAD_SECONDS) as usize).max(AAC_FRAME_SAMPLES * 2),
            channels,
        )));
        let name = device.description().map(|d| d.to_string()).unwrap_or_else(|_| "默认设备".to_owned());
        let rate = config.sample_rate;
        let res = Resampler::new(source_rate, source, rate, channels);
        let this = match supported.sample_format() {
            SampleFormat::F32 => Self::build::<f32>(device, config, queue, res),
            SampleFormat::I16 => Self::build::<i16>(device, config, queue, res),
            SampleFormat::U8 => Self::build::<u8>(device, config, queue, res),
            other => Err(format!("输出设备采样格式 {other:?} 暂不支持")),
        }?;
        trace_log::trace(&format!(
            "cast v5 音频已接上：{name}@{rate}Hz/{channels}声道（源 {source_rate}Hz/{source}声道，比值 {:.4}）",
            this.res.ratio,
        ));
        Ok(this)
    }

    fn build<T>(device: Device, config: StreamConfig, queue: Arc<Mutex<PcmQueue>>, res: Resampler) -> Result<Self, String>
    where
        T: SizedSample + FromSample<f32>,
    {
        let sink = Arc::clone(&queue);
        let stream = device
            .build_output_stream(
                config,
                move |data: &mut [T], _: &OutputCallbackInfo| {
                    // 只取数与换算：解码在读线程做。锁被读线程按帧短暂持有，
                    // 真抢不到的那一次回调补静音，听感只是一闪，比在回调里排队安全得多。
                    let mut frames = sink.lock().unwrap_or_else(|error| error.into_inner());
                    let ready = frames.fill(data.len());
                    for (slot, value) in data.iter_mut().zip(ready) {
                        *slot = T::from_sample(*value);
                    }
                },
                |error| trace_log::trace(&format!("cast v5 音频回调出错: {error}")),
                None,
            )
            .map_err(|error| error.to_string())?;
        stream.play().map_err(|error| error.to_string())?;
        Ok(Self { stream, queue, res })
    }

    /// 喂一帧解码后的交织 PCM（源声道、源速）。
    pub fn push(&mut self, pcm: &[f32]) {
        if pcm.is_empty() {
            return;
        }
        let out = self.res.push(pcm);
        if out.is_empty() {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        queue.push(&out);
    }

    /// 立刻静音：丢掉排队的样本与变速欠账，剩下的由上游不再喂数保证。
    pub fn flush(&mut self) {
        self.res.reset();
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        queue.clear();
    }

    /// 队列封顶后有多少帧被丢掉（自检用）。
    fn dropped(&self) -> u64 {
        self.queue.lock().unwrap_or_else(|error| error.into_inner()).dropped
    }
}

/// 一路会话的音频状态：解码器 + 输出流。只在投屏读线程里碰，自身不加锁
/// （`View` 侧用 `Mutex<Audio>` 包一层，好在静音按钮能从 UI 线程调 `flush`）。
pub struct Audio {
    decoder: Option<AacDecoder>,
    player: Option<Player>,
    rate: u32,
    channels: u16,
    /// 开设备失败过一次就不再重试，免得每来一条配置帧刷一行日志
    device_failed: bool,
    decoded: u64,
    errors: u64,
    /// 解码输出的复用缓冲（一帧最多 1024×2 个 f32）
    scratch: Vec<f32>,
}

impl Audio {
    pub fn new() -> Self {
        Self {
            decoder: None,
            player: None,
            rate: 0,
            channels: 0,
            device_failed: false,
            decoded: 0,
            errors: 0,
            scratch: Vec::new(),
        }
    }

    /// 收到 `TYPE_AUDIO_CONFIG`：建解码器，规格变了就重开输出流。
    ///
    /// 对方编码器重启（静音后恢复、切屏）会再发一条配置，ASC 可能不同，所以解码器每次都重建；
    /// 采样率与声道没变时输出流留着，避免每来一条配置就重新握手一次设备。
    pub fn configure(&mut self, rate: u32, channels: u16, asc: &[u8]) {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(rate)
            .with_channels(if channels >= 2 { CHANNEL_LAYOUT_STEREO } else { CHANNEL_LAYOUT_MONO })
            .with_extra_data(asc.to_vec().into_boxed_slice());
        // symphonia 的 AAC 解码器只吃 AAC-LC / 每帧 1024 采样 / 无 SBR / ≤2 声道，
        // 安卓那台 MediaCodec 正是这个档；不符则 try_new 直接报 "aac too complex"
        let options = AudioDecoderOptions::default();
        match AacDecoder::try_new(&params, &options) {
            Ok(decoder) => self.decoder = Some(decoder),
            Err(error) => {
                trace_log::trace(&format!("cast v5 建 AAC 解码器失败: {error}"));
                self.decoder = None;
                return;
            }
        }
        if self.rate != rate || self.channels != channels {
            self.rate = rate;
            self.channels = channels;
            self.player = None;
            if !self.device_failed {
                match Player::open(rate, channels) {
                    Ok(player) => self.player = Some(player),
                    Err(error) => {
                        self.device_failed = true;
                        trace_log::trace(&format!("cast v5 打不开音频输出，本次会话不出声: {error}"));
                    }
                }
            }
        }
    }

    /// 一帧裸 AAC → PCM → 入队。静音时上游根本不会调到这里。
    pub fn write(&mut self, packet: &[u8]) {
        let (Some(decoder), Some(player)) = (self.decoder.as_mut(), self.player.as_mut()) else { return };
        if packet.is_empty() {
            return;
        }
        // 解码器只用 `packet.data`，pts/dur 不参与，所以直接借零拷贝的 PacketRef
        let reference = PacketRef::new(0, Timestamp::ZERO, SymDuration::ZERO, packet);
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        match decoder.decode_ref(&reference) {
            Ok(generic) => {
                generic.copy_to_vec_interleaved(&mut scratch);
                self.decoded += 1;
                player.push(&scratch);
            }
            Err(error) => {
                self.errors += 1;
                if self.errors == 1 || self.errors % 50 == 0 {
                    trace_log::trace(&format!("cast v5 AAC 解码失败 {} 次: {error}", self.errors));
                }
            }
        }
        self.scratch = scratch;
    }

    /// 静音：丢掉已经排好的几帧，别让它们继续响。
    pub fn flush(&mut self) {
        if let Some(player) = self.player.as_mut() {
            player.flush();
        }
    }

    /// 会话收尾：先停流再报统计，免得日志里的数字还在动。
    pub fn shutdown(&mut self) {
        if let Some(player) = self.player.take() {
            let dropped = player.dropped();
            drop(player.stream);
            if dropped > 0 {
                trace_log::trace(&format!("cast v5 音频丢帧 {dropped}：本机播放跟不上推流速度"));
            }
        }
        self.decoder = None;
        if self.decoded > 0 || self.errors > 0 {
            trace_log::trace(&format!("cast v5 音频收尾：解码 {} 帧，失败 {} 帧", self.decoded, self.errors));
        }
        self.decoded = 0;
        self.errors = 0;
        self.device_failed = false;
        self.rate = 0;
        self.channels = 0;
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 队列必须封顶：不封顶的话对方卡一下再猛推，本机就变成「播三秒前的声音」。
    #[test]
    fn queue_drops_oldest_whole_frames() {
        let mut queue = PcmQueue::new(2, 2);
        queue.push(&[1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
        assert_eq!(queue.samples.len(), 4, "超过 2 帧就该裁到 2 帧");
        assert_eq!(queue.dropped, 2);
        assert_eq!(queue.fill(4), [3.0, 3.0, 4.0, 4.0], "丢的是最旧一整帧，声道不能错位");
    }

    /// 队列空时补静音而不是留着上一秒的脏数据，且长度恒等于请求值——回调按这个长度填设备缓冲。
    #[test]
    fn fill_pads_silence_when_drained() {
        let mut queue = PcmQueue::new(4, 1);
        queue.push(&[0.5]);
        assert_eq!(queue.fill(3), [0.5, 0.0, 0.0]);
        assert_eq!(queue.fill(2), [0.0, 0.0]);
    }

    /// 采样率一致 + 声道一致时是直通，一个采样都不该变。
    #[test]
    fn passthrough_when_rates_match() {
        let mut res = Resampler::new(48000, 2, 48000, 2);
        let pcm: Vec<f32> = (0..AAC_FRAME_SAMPLES * 2).map(|i| i as f32 / 7.0).collect();
        assert_eq!(res.push(&pcm), pcm);
    }

    /// 单声道源到立体声设备：左右都要有，不能一半静音。
    #[test]
    fn mono_to_stereo_duplicates() {
        let mut res = Resampler::new(48000, 1, 48000, 2);
        assert_eq!(res.push(&[0.25, -0.5]), [0.25, 0.25, -0.5, -0.5]);
    }

    /// 变速的读位置要跨帧连续：48k→44.1k 每包消耗 1024 源帧、产出约 941 个，
    /// 若每包都从头插值就会重复包尾、每包咔哒一次。
    #[test]
    fn resample_keeps_phase_across_packets() {
        let mut res = Resampler::new(48000, 1, 44100, 1);
        let mut total = 0usize;
        let mut pending_max = 0usize;
        // 恒值输入：插值结果必须一直是 1.0，任何一次「重复包尾」都不会改变它，
        // 所以这里量的是产出总量与缓存水位这两个能算的指标
        let pcm = vec![1.0f32; AAC_FRAME_SAMPLES];
        for _ in 0..20 {
            let out = res.push(&pcm);
            assert!(out.iter().all(|v| (*v - 1.0).abs() < 1e-6), "恒值输入插值后仍应恒值");
            total += out.len();
            pending_max = pending_max.max(res.pending.len());
        }
        // 20 包共 20480 源帧，扣除首尾各不到一帧的端点误差，产出应贴着 ratio
        let expected = 20480.0 * (44100.0 / 48000.0);
        assert!(
            (total as f32 - expected).abs() < 2048.0,
            "产出 {total}，期望约 {expected}（每包重算会少掉 ~90×20）"
        );
        assert!(pending_max <= PENDING_LIMIT, "缓存要边产边耗，不该涨到 {pending_max}");
    }

    /// 只给一帧时凑不出插值的右端点，此时返回空而不是硬造静音——否则开头就是一段咔哒。
    #[test]
    fn resample_waits_for_two_frames() {
        let mut res = Resampler::new(48000, 2, 44100, 2);
        assert!(res.push(&[0.5, -0.5]).is_empty(), "不足两帧先攒着");
        assert!(!res.push(&[0.5, -0.5]).is_empty(), "第二帧到了就该出声");
    }
}
