//! fMP4 分片封装，逐字节照 Android 端 `H264Mp4Muxer` / `AudioMp4Muxer` 翻写。
//!
//! 那两个类是纯 Java、不依赖任何 Android API，但 PC 侧是 Rust，不能直接复制，
//! 只能按 `docs/cast-protocol.md` 第 4 章的 box 规范重写。这里只做封装，
//! 编码与分发分别在 `source` / `manager`。
//!
//! 关键不变量（文档第 6 章）：帧时长取相邻两帧编码器真实 PTS 之差，钳在
//! `[750, 180000]`（90kHz）；`tfdt` 是本会话累计时长，绝不用固定帧率伪造。

/// 视频时间刻度。
pub const TIMESCALE: i64 = 90_000;
/// 帧时长下限（约 8.3ms）。
const MIN_SAMPLE_DURATION: i64 = TIMESCALE / 120;
/// 帧时长上限（2 秒），静止画面重发时别撑出巨大空档。
const MAX_SAMPLE_DURATION: i64 = TIMESCALE * 2;

// —————————————————————— 字节工具 ——————————————————————

#[derive(Default)]
struct Builder(Vec<u8>);

impl Builder {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn zeros(&mut self, count: usize) {
        self.0.resize(self.0.len() + count, 0);
    }

    fn ascii(&mut self, value: &str) {
        self.0.extend_from_slice(value.as_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.0.extend_from_slice(value);
    }

    fn build(self) -> Vec<u8> {
        self.0
    }
}

fn u32_bytes(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

fn u64_bytes(value: u64) -> [u8; 8] {
    value.to_be_bytes()
}

/// 普通 box：`[size][type][payload…]`。
fn mp4box(kind: &str, payloads: &[&[u8]]) -> Vec<u8> {
    let size: usize = 8 + payloads.iter().map(|part| part.len()).sum::<usize>();
    let mut out = Builder::default();
    out.u32(size as u32);
    out.ascii(kind);
    for part in payloads {
        out.bytes(part);
    }
    out.build()
}

/// FullBox：`[size][type][version][flags:3][payload…]`。
fn full_box(kind: &str, version: u8, flags: u32, payloads: &[&[u8]]) -> Vec<u8> {
    let mut head = Builder::default();
    head.u8(version);
    head.u8((flags >> 16) as u8);
    head.u8((flags >> 8) as u8);
    head.u8(flags as u8);
    let head = head.build();
    let mut parts = vec![head.as_slice()];
    parts.extend_from_slice(payloads);
    mp4box(kind, &parts)
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// 单位矩阵，mvhd / tkhd 共用。
fn matrix(out: &mut Builder) {
    for value in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        out.u32(value);
    }
}

// —————————————————————— H.264 → fMP4 ——————————————————————

/// 把 H.264 码流封装成 MSE 可追加的 fMP4 分片。
pub struct H264Mp4Muxer {
    width: u16,
    height: u16,
    sample_duration: i64,
    sps: Vec<u8>,
    pps: Vec<u8>,
    init_segment: Option<Vec<u8>>,
    mime: Option<String>,
    sequence_number: u32,
    /// 上一帧 PTS（90kHz 刻度），-1 表示会话首帧。
    last_pts: i64,
    /// 本会话累计 sample 时长，用作 tfdt。
    elapsed: i64,
}

impl H264Mp4Muxer {
    pub fn new(width: u16, height: u16, fps: u32) -> Self {
        Self {
            width,
            height,
            sample_duration: (TIMESCALE / fps.max(1) as i64).max(1),
            sps: Vec::new(),
            pps: Vec::new(),
            init_segment: None,
            mime: None,
            sequence_number: 0,
            last_pts: -1,
            elapsed: 0,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.init_segment.is_some()
    }

    pub fn init_segment(&self) -> Option<&[u8]> {
        self.init_segment.as_deref()
    }

    pub fn mime(&self) -> Option<&str> {
        self.mime.as_deref()
    }

    /// 用编码器的 codec config（SPS/PPS，AVCC 或 Annex B 均可）生成 init segment。
    /// 会重置本会话的序号与时间线。
    pub fn set_codec_config(&mut self, data: &[u8]) -> bool {
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        collect_config(data, &mut sps, &mut pps);
        if sps.is_empty() || pps.is_empty() || sps[0].len() < 4 {
            return false;
        }
        self.sps = sps.remove(0);
        self.pps = pps.remove(0);
        self.mime = Some(format!(
            "video/mp4; codecs=\"avc1.{:02X}{:02X}{:02X}\"",
            self.sps[1], self.sps[2], self.sps[3]
        ));
        let ftyp = self.build_ftyp();
        let moov = self.build_moov();
        self.init_segment = Some(concat(&[&ftyp, &moov]));
        self.sequence_number = 0;
        self.last_pts = -1;
        self.elapsed = 0;
        true
    }

    /// 生成一片 `moof + mdat`。`sample` 必须是 AVCC（4 字节长度前缀）码流。
    pub fn create_fragment(&mut self, sample: &[u8], key_frame: bool, pts_us: i64) -> Option<Vec<u8>> {
        if self.init_segment.is_none() {
            return None;
        }
        self.sequence_number = self.sequence_number.wrapping_add(1);
        let duration = self.next_duration(pts_us);
        let decode_time = self.elapsed;
        self.elapsed += duration as i64;

        let seq = u32_bytes(self.sequence_number);
        let tid = u32_bytes(1);
        let decode = u64_bytes(decode_time as u64);
        let mfhd = full_box("mfhd", 0, 0, &[&seq]);
        let tfhd = full_box("tfhd", 0, 0x020000, &[&tid]);
        let tfdt = full_box("tfdt", 1, 0, &[&decode]);

        let mut trun_payload = Builder::default();
        trun_payload.u32(1); // sample_count
        trun_payload.u32(0); // data_offset 占位，稍后回填
        trun_payload.u32(duration as u32);
        trun_payload.u32(sample.len() as u32);
        trun_payload.u32(if key_frame { 0x0200_0000 } else { 0x0101_0000 });
        trun_payload.u32(0); // composition_time_offset
        let trun_payload = trun_payload.build();
        let mut trun = full_box("trun", 1, 0x000F01, &[&trun_payload]);

        // moof = 8 + mfhd + 8(traf 头) + tfhd + tfdt + trun
        let moof_size = 8 + mfhd.len() + 8 + tfhd.len() + tfdt.len() + trun.len();
        let data_offset = (moof_size + 8) as u32;
        trun[16..20].copy_from_slice(&data_offset.to_be_bytes());

        let traf = mp4box("traf", &[&tfhd, &tfdt, &trun]);
        let moof = mp4box("moof", &[&mfhd, &traf]);
        let mdat = mp4box("mdat", &[sample]);
        Some(concat(&[&moof, &mdat]))
    }

    fn next_duration(&mut self, pts_us: i64) -> i64 {
        if pts_us <= 0 {
            return self.sample_duration;
        }
        let pts = pts_us.saturating_mul(TIMESCALE) / 1_000_000;
        let delta = if self.last_pts < 0 { self.sample_duration } else { pts - self.last_pts };
        self.last_pts = pts;
        delta.clamp(MIN_SAMPLE_DURATION, MAX_SAMPLE_DURATION)
    }

    fn build_ftyp(&self) -> Vec<u8> {
        let mut body = Builder::default();
        body.ascii("isom");
        body.u32(0x200);
        body.ascii("isom");
        body.ascii("iso2");
        body.ascii("avc1");
        body.ascii("mp41");
        mp4box("ftyp", &[&body.build()])
    }

    fn build_moov(&self) -> Vec<u8> {
        let mut mvhd = Builder::default();
        mvhd.u32(0); // creation_time
        mvhd.u32(0); // modification_time
        mvhd.u32(1000); // timescale
        mvhd.u32(0); // duration
        mvhd.u32(0x0001_0000); // rate
        mvhd.u16(0x0100); // volume
        mvhd.u16(0);
        mvhd.u32(0);
        mvhd.u32(0);
        matrix(&mut mvhd);
        mvhd.zeros(24);
        mvhd.u32(2); // next_track_ID

        let mut tkhd = Builder::default();
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(1); // track_ID
        tkhd.u32(0);
        tkhd.u32(0); // duration
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u16(0); // layer
        tkhd.u16(0); // alternate_group
        tkhd.u16(0); // volume
        tkhd.u16(0);
        matrix(&mut tkhd);
        tkhd.u32((self.width as u32) << 16);
        tkhd.u32((self.height as u32) << 16);

        let mut mdhd = Builder::default();
        mdhd.u32(0);
        mdhd.u32(0);
        mdhd.u32(TIMESCALE as u32);
        mdhd.u32(0);
        mdhd.u16(0x55C4); // language "und"
        mdhd.u16(0);

        let mut hdlr = Builder::default();
        hdlr.u32(0);
        hdlr.ascii("vide");
        hdlr.zeros(12);
        hdlr.ascii("VideoHandler");
        hdlr.u8(0);

        let mut vmhd = Builder::default();
        vmhd.u16(0);
        vmhd.u16(0);
        vmhd.u16(0);
        vmhd.u16(0);

        let count = u32_bytes(1);
        let dref = full_box("dref", 0, 0, &[&count, &full_box("url ", 0, 1, &[])]);
        let dinf = mp4box("dinf", &[&dref]);

        let mut stsd = Builder::default();
        stsd.u32(1);
        let avc1 = self.build_avc1();
        stsd.bytes(&avc1);
        let zero = u32_bytes(0);
        let stbl = mp4box(
            "stbl",
            &[
                &full_box("stsd", 0, 0, &[&stsd.build()]),
                &full_box("stts", 0, 0, &[&zero]),
                &full_box("stsc", 0, 0, &[&zero]),
                &full_box("stsz", 0, 0, &[&zero, &zero]),
                &full_box("stco", 0, 0, &[&zero]),
            ],
        );

        let minf = mp4box("minf", &[&full_box("vmhd", 0, 1, &[&vmhd.build()]), &dinf, &stbl]);
        let mdia = mp4box(
            "mdia",
            &[&full_box("mdhd", 0, 0, &[&mdhd.build()]), &full_box("hdlr", 0, 0, &[&hdlr.build()]), &minf],
        );
        let trak = mp4box("trak", &[&full_box("tkhd", 0, 3, &[&tkhd.build()]), &mdia]);

        let mut trex = Builder::default();
        trex.u32(1); // track_ID
        trex.u32(1); // default_sample_description_index
        trex.u32(0);
        trex.u32(0);
        trex.u32(0);
        let mvex = mp4box("mvex", &[&full_box("trex", 0, 0, &[&trex.build()])]);

        mp4box("moov", &[&full_box("mvhd", 0, 0, &[&mvhd.build()]), &trak, &mvex])
    }

    fn build_avc1(&self) -> Vec<u8> {
        let mut body = Builder::default();
        body.zeros(6);
        body.u16(1); // data_reference_index
        body.u16(0);
        body.u16(0);
        body.zeros(12);
        body.u16(self.width);
        body.u16(self.height);
        body.u32(0x0048_0000); // horizontal resolution 72dpi
        body.u32(0x0048_0000);
        body.u32(0);
        body.u16(1); // frame_count
        body.zeros(32);
        body.u16(0x0018); // depth
        body.u16(0xFFFF);
        let avcc = self.build_avcc();
        body.bytes(&avcc);
        mp4box("avc1", &[&body.build()])
    }

    fn build_avcc(&self) -> Vec<u8> {
        let mut body = Builder::default();
        body.u8(1); // configurationVersion
        body.u8(self.sps[1]); // AVCProfileIndication
        body.u8(self.sps[2]); // profile_compatibility
        body.u8(self.sps[3]); // AVCLevelIndication
        body.u8(0xFF); // lengthSizeMinusOne = 3
        body.u8(0xE1); // numOfSequenceParameterSets = 1
        body.u16(self.sps.len() as u16);
        body.bytes(&self.sps);
        body.u8(1); // numOfPictureParameterSets = 1
        body.u16(self.pps.len() as u16);
        body.bytes(&self.pps);
        mp4box("avcC", &[&body.build()])
    }
}

// —————————————————————— NAL 解析 ——————————————————————

/// 解析 Annex B 或 AVCC 码流，返回全部 NAL 单元（含 1 字节 NAL 头）。
pub fn parse_nal_units(data: &[u8]) -> Vec<Vec<u8>> {
    if data.len() < 2 {
        return Vec::new();
    }
    // AVCC 的 4 字节长度前缀可能正好是 00 00 01 xx，先按 AVCC 严格校验。
    let avcc = parse_avcc(data);
    if !avcc.is_empty() {
        return avcc;
    }
    parse_annex_b(data)
}

fn parse_annex_b(data: &[u8]) -> Vec<Vec<u8>> {
    let mut nals = Vec::new();
    let mut start: Option<usize> = None;
    let mut i = 0;
    while i < data.len() {
        let mut code_len = 0;
        if i + 3 <= data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            code_len = 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            code_len = 4;
        }
        if code_len > 0 {
            if let Some(from) = start {
                if i > from {
                    nals.push(data[from..i].to_vec());
                }
            }
            start = Some(i + code_len);
            i += code_len;
        } else {
            i += 1;
        }
    }
    if let Some(from) = start {
        if from < data.len() {
            nals.push(data[from..].to_vec());
        }
    }
    nals
}

fn parse_avcc(data: &[u8]) -> Vec<Vec<u8>> {
    let mut nals = Vec::new();
    let mut pos = 0;
    while pos + 4 <= data.len() {
        let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if size == 0 || pos + 4 + size > data.len() {
            return Vec::new();
        }
        let header = data[pos + 4];
        let kind = header & 0x1F;
        if header & 0x80 != 0 || kind == 0 || kind > 20 {
            return Vec::new();
        }
        nals.push(data[pos + 4..pos + 4 + size].to_vec());
        pos += 4 + size;
    }
    if pos != data.len() {
        return Vec::new();
    }
    nals
}

/// 从 codec config 里挑出 SPS(7) / PPS(8)。
pub fn collect_config(data: &[u8], sps: &mut Vec<Vec<u8>>, pps: &mut Vec<Vec<u8>>) {
    for nal in parse_nal_units(data) {
        match nal[0] & 0x1F {
            7 => sps.push(nal),
            8 => pps.push(nal),
            _ => {}
        }
    }
}

/// 把一帧码流归一化为 AVCC，并剔除参数集 NAL。
pub fn to_avcc_sample(data: &[u8]) -> Option<Vec<u8>> {
    let nals = parse_nal_units(data);
    let mut out = Builder::default();
    let mut count = 0;
    for nal in nals {
        let kind = nal[0] & 0x1F;
        if kind == 7 || kind == 8 {
            continue;
        }
        out.u32(nal.len() as u32);
        out.bytes(&nal);
        count += 1;
    }
    (count > 0).then(|| out.build())
}

// —————————————————————— AAC → fMP4 ——————————————————————

/// AAC-LC 每帧采样数。
pub const AAC_SAMPLE_DURATION: u32 = 1024;

/// 独立的音频 fMP4 轨。PC 端目前不采集系统声音，但封装器按协议备好，
/// 等接入 AAC 编码器后无需再动协议层。
pub struct AudioMp4Muxer {
    sample_rate: u32,
    channels: u16,
    init_segment: Option<Vec<u8>>,
    sequence_number: u32,
    next_decode_time: i64,
    base_pts_us: i64,
}

impl AudioMp4Muxer {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self { sample_rate, channels, init_segment: None, sequence_number: 0, next_decode_time: 0, base_pts_us: -1 }
    }

    pub fn mime() -> &'static str {
        "audio/mp4; codecs=\"mp4a.40.2\""
    }

    pub fn set_base_pts_us(&mut self, pts_us: i64) {
        self.base_pts_us = pts_us;
        self.next_decode_time = 0;
    }

    pub fn init_segment(&self) -> Option<&[u8]> {
        self.init_segment.as_deref()
    }

    pub fn set_codec_config(&mut self, asc_data: Option<&[u8]>) {
        let asc = match asc_data {
            Some(data) if data.len() >= 2 => data.to_vec(),
            _ => self.default_asc(),
        };
        let ftyp = self.build_ftyp();
        let moov = self.build_moov(&asc);
        self.init_segment = Some(concat(&[&ftyp, &moov]));
        self.sequence_number = 0;
        self.next_decode_time = 0;
    }

    fn default_asc(&self) -> Vec<u8> {
        const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
        let index = RATES.iter().position(|rate| *rate == self.sample_rate).unwrap_or(4);
        let value = (2 << 11) | (index << 7) | ((self.channels as usize & 0x0F) << 3);
        vec![(value >> 8) as u8, value as u8]
    }

    pub fn create_fragment(&mut self, sample: &[u8], pts_us: i64) -> Option<Vec<u8>> {
        if self.init_segment.is_none() {
            return None;
        }
        self.sequence_number = self.sequence_number.wrapping_add(1);
        let mut decode_time = if pts_us > 0 && self.base_pts_us >= 0 {
            ((pts_us - self.base_pts_us).max(0) as i64) * self.sample_rate as i64 / 1_000_000
        } else {
            self.next_decode_time
        };
        decode_time = decode_time.max(self.next_decode_time);
        self.next_decode_time = decode_time + AAC_SAMPLE_DURATION as i64;

        let seq = u32_bytes(self.sequence_number);
        let tid = u32_bytes(1);
        let decode = u64_bytes(decode_time as u64);
        let mfhd = full_box("mfhd", 0, 0, &[&seq]);
        let tfhd = full_box("tfhd", 0, 0x020000, &[&tid]);
        let tfdt = full_box("tfdt", 1, 0, &[&decode]);

        let mut trun_payload = Builder::default();
        trun_payload.u32(1);
        trun_payload.u32(0);
        trun_payload.u32(AAC_SAMPLE_DURATION);
        trun_payload.u32(sample.len() as u32);
        trun_payload.u32(0x0200_0000);
        trun_payload.u32(0);
        let trun_payload = trun_payload.build();
        let mut trun = full_box("trun", 1, 0x000F01, &[&trun_payload]);
        let moof_size = 8 + mfhd.len() + 8 + tfhd.len() + tfdt.len() + trun.len();
        let data_offset = (moof_size + 8) as u32;
        trun[16..20].copy_from_slice(&data_offset.to_be_bytes());

        let traf = mp4box("traf", &[&tfhd, &tfdt, &trun]);
        let moof = mp4box("moof", &[&mfhd, &traf]);
        let mdat = mp4box("mdat", &[sample]);
        Some(concat(&[&moof, &mdat]))
    }

    fn build_ftyp(&self) -> Vec<u8> {
        let mut body = Builder::default();
        body.ascii("isom");
        body.u32(0x200);
        body.ascii("isom");
        body.ascii("iso2");
        body.ascii("mp41"); // 音频 ftyp 不含 avc1
        mp4box("ftyp", &[&body.build()])
    }

    fn build_moov(&self, asc: &[u8]) -> Vec<u8> {
        let mut mvhd = Builder::default();
        mvhd.u32(0);
        mvhd.u32(0);
        mvhd.u32(1000);
        mvhd.u32(0);
        mvhd.u32(0x0001_0000);
        mvhd.u16(0x0100);
        mvhd.u16(0);
        mvhd.u32(0);
        mvhd.u32(0);
        matrix(&mut mvhd);
        mvhd.zeros(24);
        mvhd.u32(2);

        let mut tkhd = Builder::default();
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(1);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u16(0);
        tkhd.u16(1); // alternate_group
        tkhd.u16(0x0100); // volume
        tkhd.u16(0);
        matrix(&mut tkhd);
        tkhd.u32(0);
        tkhd.u32(0);

        let mut mdhd = Builder::default();
        mdhd.u32(0);
        mdhd.u32(0);
        mdhd.u32(self.sample_rate);
        mdhd.u32(0);
        mdhd.u16(0x55C4);
        mdhd.u16(0);

        let mut hdlr = Builder::default();
        hdlr.u32(0);
        hdlr.ascii("soun");
        hdlr.zeros(12);
        hdlr.ascii("SoundHandler");
        hdlr.u8(0);

        let count = u32_bytes(1);
        let dref = full_box("dref", 0, 0, &[&count, &full_box("url ", 0, 1, &[])]);
        let dinf = mp4box("dinf", &[&dref]);

        let mut stsd = Builder::default();
        stsd.u32(1);
        let mp4a = self.build_mp4a(asc);
        stsd.bytes(&mp4a);
        let zero = u32_bytes(0);
        let stbl = mp4box(
            "stbl",
            &[
                &full_box("stsd", 0, 0, &[&stsd.build()]),
                &full_box("stts", 0, 0, &[&zero]),
                &full_box("stsc", 0, 0, &[&zero]),
                &full_box("stsz", 0, 0, &[&zero, &zero]),
                &full_box("stco", 0, 0, &[&zero]),
            ],
        );

        let smhd_zero = u32_bytes(0);
        let smhd = full_box("smhd", 0, 0, &[&smhd_zero]);
        let minf = mp4box("minf", &[&smhd, &dinf, &stbl]);
        let mdia = mp4box(
            "mdia",
            &[&full_box("mdhd", 0, 0, &[&mdhd.build()]), &full_box("hdlr", 0, 0, &[&hdlr.build()]), &minf],
        );
        let trak = mp4box("trak", &[&full_box("tkhd", 0, 3, &[&tkhd.build()]), &mdia]);

        let mut trex = Builder::default();
        trex.u32(1);
        trex.u32(1);
        trex.u32(0);
        trex.u32(0);
        trex.u32(0);
        let mvex = mp4box("mvex", &[&full_box("trex", 0, 0, &[&trex.build()])]);
        mp4box("moov", &[&full_box("mvhd", 0, 0, &[&mvhd.build()]), &trak, &mvex])
    }

    fn build_mp4a(&self, asc: &[u8]) -> Vec<u8> {
        let mut body = Builder::default();
        body.zeros(6);
        body.u16(1); // data_reference_index
        body.u16(0);
        body.u16(0);
        body.u32(0);
        body.u16(self.channels);
        body.u16(16); // samplesize
        body.u16(0);
        body.u16(0);
        body.u32(self.sample_rate << 16);
        let esds = self.build_esds(asc);
        body.bytes(&esds);
        mp4box("mp4a", &[&body.build()])
    }

    fn build_esds(&self, asc: &[u8]) -> Vec<u8> {
        let decoder_specific = descriptor(0x05, asc);
        let mut decoder_config = Builder::default();
        decoder_config.u8(0x40); // MPEG-4 Audio
        decoder_config.u8(0x15); // AudioStream
        decoder_config.zeros(3); // bufferSizeDB
        decoder_config.u32(128_000); // maxBitrate
        decoder_config.u32(128_000); // avgBitrate
        decoder_config.bytes(&decoder_specific);
        let decoder_config_descriptor = descriptor(0x04, &decoder_config.build());

        let mut es = Builder::default();
        es.u16(1); // ES_ID
        es.u8(0);
        es.bytes(&decoder_config_descriptor);
        es.bytes(&descriptor(0x06, &[0x02]));
        let es_descriptor = descriptor(0x03, &es.build());

        full_box("esds", 0, 0, &[&es_descriptor])
    }
}

/// ISO 14496-1 descriptor：4 字节扩展长度编码。
fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Builder::default();
    out.u8(tag);
    out.u8(0x80 | ((len >> 21) & 0x7F) as u8);
    out.u8(0x80 | ((len >> 14) & 0x7F) as u8);
    out.u8(0x80 | ((len >> 7) & 0x7F) as u8);
    out.u8((len & 0x7F) as u8);
    out.bytes(payload);
    out.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxes(data: &[u8]) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
            if size < 8 || pos + size > data.len() {
                break;
            }
            out.push((String::from_utf8_lossy(&data[pos + 4..pos + 8]).into_owned(), size as u32));
            pos += size;
        }
        out
    }

    fn fake_sps() -> Vec<u8> {
        vec![0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40]
    }

    fn fake_pps() -> Vec<u8> {
        vec![0x68, 0xCE, 0x3C, 0x80]
    }

    fn codec_config() -> Vec<u8> {
        let mut out = Vec::new();
        for nal in [fake_sps(), fake_pps()] {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(&nal);
        }
        out
    }

    #[test]
    fn init_segment_has_the_required_boxes_and_mime() {
        let mut muxer = H264Mp4Muxer::new(576, 1280, 30);
        assert!(muxer.set_codec_config(&codec_config()));
        let init = muxer.init_segment().unwrap();
        assert_eq!(boxes(init).iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["ftyp", "moov"]);
        assert_eq!(muxer.mime(), Some("video/mp4; codecs=\"avc1.42C01F\""));
        assert!(find_box(init, b"avcC"), "缺 avcC");
        assert!(find_box(init, b"mvex"), "分片模式必须有 mvex/trex");
    }

    fn find_box(data: &[u8], needle: &[u8; 4]) -> bool {
        data.windows(4).any(|w| w == needle)
    }

    #[test]
    fn fragment_offsets_point_at_mdat_payload() {
        let mut muxer = H264Mp4Muxer::new(640, 480, 30);
        assert!(muxer.set_codec_config(&codec_config()));
        let mut sample = Vec::new();
        let nal = [0x65u8, 0x88, 0x84, 0x00];
        sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        sample.extend_from_slice(&nal);
        let fragment = muxer.create_fragment(&sample, true, 33_333).unwrap();
        let kinds = boxes(&fragment);
        assert_eq!(kinds.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["moof", "mdat"]);
        let moof_size = kinds[0].1 as usize;
        // trun 里的 data_offset 必须正好指到 mdat 的载荷起点
        // "trun" 是 box 头里的 type 字段（box 起点 +4），往后 12 字节才是 data_offset
        let offset_pos = fragment.windows(4).position(|w| w == b"trun").unwrap() + 12;
        let data_offset = u32::from_be_bytes(fragment[offset_pos..offset_pos + 4].try_into().unwrap()) as usize;
        assert_eq!(data_offset, moof_size + 8, "data_offset 要等于 moof 长度 + mdat 头");
        assert_eq!(&fragment[data_offset..], sample.as_slice(), "mdat 载荷就是 AVCC 帧");
    }

    #[test]
    fn timeline_never_goes_backwards() {
        let mut muxer = H264Mp4Muxer::new(640, 480, 30);
        assert!(muxer.set_codec_config(&codec_config()));
        let sample = vec![0, 0, 0, 1, 0x65];
        for pts in [33_333i64, 66_666, 100_000, 2_000_000] {
            assert!(muxer.create_fragment(&sample, false, pts).is_some());
        }
        assert!(muxer.elapsed >= 4 * MIN_SAMPLE_DURATION);
        assert!(muxer.elapsed <= 4 * MAX_SAMPLE_DURATION);
    }

    #[test]
    fn parses_both_annexb_and_avcc() {
        let mut annexb = vec![0, 0, 0, 1];
        annexb.extend_from_slice(&fake_sps());
        annexb.extend_from_slice(&[0, 0, 1]);
        annexb.extend_from_slice(&[0x65, 0x88]);
        let nals = parse_nal_units(&annexb);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0][0] & 0x1F, 7);

        let avcc = codec_config();
        assert_eq!(parse_nal_units(&avcc).len(), 2);

        let sample = to_avcc_sample(&annexb).unwrap();
        assert_eq!(u32::from_be_bytes(sample[0..4].try_into().unwrap()) as usize, 2, "参数集要被剔除");
    }

    #[test]
    fn audio_init_has_esds_and_its_own_ftyp() {
        let mut muxer = AudioMp4Muxer::new(48000, 2);
        muxer.set_codec_config(None);
        let init = muxer.init_segment().unwrap();
        assert_eq!(boxes(init).iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["ftyp", "moov"]);
        assert!(find_box(init, b"mp4a") && find_box(init, b"esds"));
        assert!(!find_box(init, b"avc1"), "音频 ftyp/moov 不该有 avc1");
    }
}
