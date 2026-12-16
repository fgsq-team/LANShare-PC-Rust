//! V5 直连投屏的帧编解码：`[i32BE 类型][i32BE 长度][载荷]`。
//!
//! 对应安卓 `ScreenCastProtocol` 的写帧/读帧，与文件流那套 `CustomDataStream` 字段语义相同
//! （裸大端、不混淆），但**帧头只有 8 字节、没有 count 位**，且一帧就是一整个媒体访问单元：
//! 视频载荷是带起始码的 Annex-B，不切 SPS/PPS、不封装 fMP4——手机端拿它直接喂 MediaCodec，
//! 电脑端拿 openh264 解，两侧都不需要容器时间线。
//!
//! 类型号两端共用一套，`5/7/9/10/11/12/13` 只允许观看端 → 被控端，`1/2/3/4/8` 只允许被控端 → 观看端，
//! `6`（结束）双向。收到不认识的类型照长度跳过，这样新版本加帧不会拆掉旧会话的台。

use serde_json::json;

use super::super::stream::Conn;

// —— 帧类型 ————————————————————————————————————————————————

/// 被控端 → 观看端：`[i32 宽][i32 高][Annex-B SPS/PPS]`。
pub const TYPE_VIDEO_CONFIG: i32 = 1;
/// 被控端 → 观看端：`[u8 是否关键帧][i64 ptsUs][Annex-B AU]`。
pub const TYPE_VIDEO_FRAME: i32 = 2;
/// 被控端 → 观看端：`[i32 采样率][i32 声道][AudioSpecificConfig]`。
pub const TYPE_AUDIO_CONFIG: i32 = 3;
/// 被控端 → 观看端：`[i64 ptsUs][裸 AAC]`。
pub const TYPE_AUDIO_FRAME: i32 = 4;
/// 观看端 → 被控端：触控 JSON（`phase/id/x/y/dt/t/seq/pts`，被控端是电脑时另带 `btn` 键位号）。
pub const TYPE_TOUCH: i32 = 5;
/// 双向：结束会话，长度 0。
pub const TYPE_STOP: i32 = 6;
/// 观看端 → 被控端：要一个关键帧，长度 0（安卓侧按 500ms 限流）。
pub const TYPE_KEY_FRAME_REQUEST: i32 = 7;
/// 被控端 → 观看端：`{"enabled":bool,"input":"touch"|"cursor"|...,"kb":"ime"|"node"|"none"|...}`，
/// 状态变化或每 3 秒推一次。`input` 是本机的指针输入模型（与网页 `/initConfig` 同名同值），观看端据此
/// 决定该给触摸直点还是鼠标指针；`kb` 是对方的远程键盘通道（与网页状态命令同名同值），只用来提示
/// 「打字现在进不进得去」。老版本缺这两个字段，缺 `input` 按安卓默认的 `touch`、缺 `kb` 按可用处理。
pub const TYPE_CONTROL_STATUS: i32 = 8;
/// 观看端 → 被控端：`{"key":"home|back|recents"}`。
pub const TYPE_KEY: i32 = 9;
/// 观看端 → 被控端：`{"enabled":bool}`，要不要继续推音频。
///
/// 静音首先是本机的事（直接把 PCM 丢掉就行），这条帧是给**省对方**用的：关掉之后被控端
/// 可以停掉采集与编码，一次会话少 128kbps 上行和一颗常驻的 AAC 编码器。老版本不认识它
/// 也只是静音不生效，声音照旧推过来，链路不会断。
pub const TYPE_AUDIO_MUTE: i32 = 10;
/// 观看端 → 被控端：`{"x","y","dx","dy"}` 一段滚动，位移按**被控端屏**归一化（滚了零点几屏），
/// 正号 = 向上/向右，与网页 22 号 `CMD_SCREEN_SCROLL` 同一套字段和单位。
///
/// 为什么单独一条帧而不是塞进 `TYPE_TOUCH`：滚轮在 PC 上是独立设备（不动光标就能滚），在安卓
/// 上得折成手势；混在触控里就得分不清这一笔是「手指在屏上滑」还是「滚轮滚了一格」。
pub const TYPE_SCROLL: i32 = 11;
/// 观看端 → 被控端：`{"text":"一段文本"}`，直接进对方当前输入框。
///
/// 中文、假名、emoji、Shift 后的大小写与符号都走这一条：这些值系统已经算好（Windows 侧就是
/// `WM_CHAR`），自己按键码反推只会推出英文布局。字段与安卓 `ScreenCastProtocol.TYPE_TEXT`、
/// 网页 20 号 `CMD_SCREEN_TEXT` 逐字相同，被控端两条路共用一份 `RemoteKeyboard.sendText`。
pub const TYPE_TEXT: i32 = 12;
/// 观看端 → 被控端：`{"type":"down","code":"ArrowUp","key":"","mods":1}`。
///
/// 用于不产生字符的键（回车、退格、方向键、翻页）和带 Ctrl/Alt/Win 的组合键。`code` 是网页
/// `KeyboardEvent.code` 那套键位名（安卓 `WebKeyMap` 只认这个），`mods` 是 1=Ctrl/2=Alt/
/// 4=Shift/8=Win 的掩码。只发 down：安卓侧不维护按下状态，长按连发由本机的按键重复驱动。
pub const TYPE_KEY_EVENT: i32 = 13;

/// 反向控制帧上限：触摸 JSON 只有一两百字节，超了就是帧错位，继续读只会把后面所有帧读歪。
pub const MAX_CONTROL_FRAME: i32 = 64 * 1024;
/// 正向媒体帧上限：1080p 关键帧在 8Mbps 下也不过几百 KB，32MiB 是安卓观看端用的同一道闸。
pub const MAX_MEDIA_FRAME: i32 = 32 * 1024 * 1024;

/// 一帧：类型 + 已按长度读满的载荷。
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: i32,
    pub payload: Vec<u8>,
}

/// 写一帧：帧头与载荷合成一次写，避免「头到了、体还在内核里」的拆包。
pub fn write(conn: &Conn, kind: i32, payload: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(8 + payload.len());
    buf.extend_from_slice(&kind.to_be_bytes());
    buf.extend_from_slice(&(payload.len() as i32).to_be_bytes());
    buf.extend_from_slice(payload);
    conn.write_raw(&buf)
}

/// 读一帧。`Ok(None)` = 对端结束或链路断了，由调用方收尾；`Err` 里带上「帧长度非法」这类
/// 协议错位的原因，方便日志区分「对方停了」和「读歪了」。
///
/// `media` 决定长度闸：被控端读反向控制帧用 `false`（64KiB），观看端读媒体帧用 `true`（32MiB）。
pub fn read(conn: &Conn, media: bool) -> std::io::Result<Option<Frame>> {
    let limit = if media { MAX_MEDIA_FRAME } else { MAX_CONTROL_FRAME };
    let kind = match conn.read_i32() {
        Ok(kind) => kind,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    };
    let length = conn.read_i32()?;
    if length < 0 || length > limit {
        return Err(std::io::Error::other(format!("非法帧长度 {length}（类型 {kind}）")));
    }
    if length == 0 {
        return Ok(Some(Frame { kind, payload: Vec::new() }));
    }
    let mut payload = vec![0u8; length as usize];
    conn.read_into(&mut payload)?;
    Ok(Some(Frame { kind, payload }))
}

/// `[i32 宽][i32 高][Annex-B]`。
pub fn video_config(width: u32, height: u32, annexb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + annexb.len());
    out.extend_from_slice(&(width as i32).to_be_bytes());
    out.extend_from_slice(&(height as i32).to_be_bytes());
    out.extend_from_slice(annexb);
    out
}

/// 拆视频配置帧：宽高越界（0 或大到不像真的）按坏帧处理。
pub fn split_config(payload: &[u8]) -> Option<(u32, u32, &[u8])> {
    if payload.len() < 8 {
        return None;
    }
    let width = i32::from_be_bytes(payload[0..4].try_into().ok()?);
    let height = i32::from_be_bytes(payload[4..8].try_into().ok()?);
    if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
        return None;
    }
    Some((width as u32, height as u32, &payload[8..]))
}

/// `[u8 关键帧][i64 ptsUs][Annex-B AU]`。
pub fn video_frame(key_frame: bool, pts_us: i64, annexb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + annexb.len());
    out.push(u8::from(key_frame));
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(annexb);
    out
}

/// 拆视频帧：`bool` 位在安卓那边是按 `!= 0` 认的，这里同样不 restricted 到 0/1。
pub fn split_frame(payload: &[u8]) -> Option<(bool, i64, &[u8])> {
    if payload.len() < 9 {
        return None;
    }
    let key_frame = payload[0] != 0;
    let pts_us = i64::from_be_bytes(payload[1..9].try_into().ok()?);
    Some((key_frame, pts_us, &payload[9..]))
}

/// 拆音频配置帧：`[i32 采样率][i32 声道][AudioSpecificConfig]`（ASC 就是剩下的全部字节）。
///
/// 采样率与声道数拿来做样就能建解码器，越界一律按坏帧丢：手机只发 8/16/22.05/24/32/44.1/48k
/// 与 1/2 声道，出现别的值说明帧读歪了，喂进去只会得到一句底层错误。
/// ASC 短于 2 字节连 object type 都放不下，同样不算有效配置。
pub fn split_audio_config(payload: &[u8]) -> Option<(u32, u16, &[u8])> {
    if payload.len() < 10 {
        return None;
    }
    let rate = i32::from_be_bytes(payload[0..4].try_into().ok()?);
    let channels = i32::from_be_bytes(payload[4..8].try_into().ok()?);
    if !(8000..=96000).contains(&rate) || !(1..=2).contains(&channels) {
        return None;
    }
    Some((rate as u32, channels as u16, &payload[8..]))
}

/// 拆音频帧：`[i64 ptsUs][裸 AAC]`。`pts` 与视频同一时基（`System.nanoTime()/1000`），
/// 本机当前只用它记延迟、不做主从同步。
pub fn split_audio_frame(payload: &[u8]) -> Option<(i64, &[u8])> {
    if payload.len() < 9 {
        return None;
    }
    let pts_us = i64::from_be_bytes(payload[0..8].try_into().ok()?);
    Some((pts_us, &payload[8..]))
}

/// 要不要继续推音频（观看端 → 被控端）。
pub fn audio_mute(enabled: bool) -> Vec<u8> {
    json!({ "enabled": enabled }).to_string().into_bytes()
}

/// 一条实时触控采样，字段与安卓 `ScreenCastViewerActivity.sendTouchPoint` 一一对应：
/// 坐标归一化到 0..1，`dt` 是相对本次按下的毫秒偏移（被控端按它算每段注入时长，
/// 比墙钟稳，两机时钟不同步也不影响），`seq` 自增供对方自检丢点。
pub fn touch(phase: &str, id: i64, x: f64, y: f64, dt: i64, now_ms: i64, seq: i64) -> Vec<u8> {
    json!({ "phase": phase, "id": id, "x": x, "y": y, "dt": dt, "t": now_ms, "seq": seq }).to_string().into_bytes()
}

/// 一个系统按键（桌面 / 返回 / 最近任务）——只有被控端是安卓时才有意义。
pub fn key(name: &str) -> Vec<u8> {
    json!({ "key": name }).to_string().into_bytes()
}

/// 一段滚动：`(x, y)` 是滚动发生处（归一化，安卓按它定手势起点），`(dx, dy)` 是位移，
/// 按被控端屏归一化、正号 = 向上/向右。字段与网页 22 号命令逐字相同，两端注入共用一份解析。
pub fn scroll(x: f64, y: f64, dx: f64, dy: f64) -> Vec<u8> {
    json!({ "x": x, "y": y, "dx": dx, "dy": dy }).to_string().into_bytes()
}

/// 一段文本：中文、符号、Shift 后的大小写都由系统算好了，整段送进对方当前输入框。
pub fn text(value: &str) -> Vec<u8> {
    json!({ "text": value }).to_string().into_bytes()
}

/// 一次按键。`code` 是网页 `KeyboardEvent.code` 那套键位名（对方 `WebKeyMap` 只认它），
/// `mods` 为 1=Ctrl、2=Alt、4=Shift、8=Win。
///
/// `key` 恒为空：会走到这一帧的只有不产生字符的键和带 Ctrl/Alt/Win 的组合键，两种情况对方都不读
/// `key`（可打印字符另有 [`text`] 那条路）。字段保留是为了与网页 21 号命令同形，少一份解析分支。
pub fn key_event(code: &str, mods: u8) -> Vec<u8> {
    json!({ "type": "down", "code": code, "key": "", "mods": mods }).to_string().into_bytes()
}

/// 控制状态：`enabled` 之外再报本机输入模型，`None` 就不带这个字段（老版本形态不变）。
pub fn status(enabled: bool, input: Option<&str>) -> Vec<u8> {
    match input {
        Some(model) => json!({ "enabled": enabled, "input": model }).to_string().into_bytes(),
        None => json!({ "enabled": enabled }).to_string().into_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    fn pair() -> (Conn, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (Conn::new(server).unwrap(), client)
    }

    #[test]
    fn frames_round_trip() {
        let (conn, mut peer) = pair();
        write(&conn, TYPE_VIDEO_FRAME, b"\x01\x00\x00\x00\x00\x00\x01\x00\x00abc").unwrap();
        let mut head = [0u8; 8];
        peer.read_exact(&mut head).unwrap();
        assert_eq!(i32::from_be_bytes(head[0..4].try_into().unwrap()), TYPE_VIDEO_FRAME);
        assert_eq!(i32::from_be_bytes(head[4..8].try_into().unwrap()), 12);
    }

    /// 长度非法（负数、超过本方向上限）必须断会话：继续读会把后面每一帧都读歪。
    #[test]
    fn oversized_frame_is_rejected_without_reading_the_body() {
        let (conn, mut peer) = pair();
        peer.write_all(&TYPE_VIDEO_FRAME.to_be_bytes()).unwrap();
        peer.write_all(&(MAX_MEDIA_FRAME + 1).to_be_bytes()).unwrap();
        peer.flush().unwrap();
        let error = read(&conn, true).expect_err("超限长度要报错");
        assert!(error.to_string().contains("非法帧长度"), "{error}");
    }

    #[test]
    fn clean_eof_reads_as_none() {
        let (conn, peer) = pair();
        drop(peer);
        assert!(read(&conn, true).unwrap().is_none(), "对端关了不该算协议错误");
    }

    #[test]
    fn video_payloads_layout() {
        let config = video_config(1080, 1920, &[0, 0, 0, 1, 67]);
        assert_eq!(split_config(&config), Some((1080, 1920, &[0, 0, 0, 1, 67][..])));
        // 只给了宽高没有配置：仍然是合法配置帧（安卓允许空 csd，靠 IDR 自带 SPS/PPS）
        assert_eq!(split_config(&video_config(640, 480, &[])), Some((640, 480, &[][..])));

        let frame = video_frame(true, -5, &[0, 0, 1, 41]);
        assert_eq!(split_frame(&frame), Some((true, -5, &[0, 0, 1, 41][..])));
        assert_eq!(split_frame(&video_frame(false, 1, &[])), Some((false, 1, &[][..])));
        assert_eq!(split_frame(&[0, 0, 0]), None, "不足 9 字节帧头就是坏帧");
        assert_eq!(split_config(&[0, 0, 0, 0]), None);
        // 负宽度（含 -1）与超大宽度都按坏帧丢掉：拿它建解码器只会拿到一句底层错误
        let broken = video_config(0, 1, &[]);
        assert_eq!(split_config(&broken), None);
        let mut broken = (-1i32).to_be_bytes().to_vec();
        broken.extend_from_slice(&720i32.to_be_bytes());
        broken.extend_from_slice(&[0, 0, 0, 1]);
        assert_eq!(split_config(&broken), None);
    }

    /// 触控 JSON 的键名与安卓侧逐字对齐：写错一个键，被控端只是「点了没反应」，很难查。
    #[test]
    fn touch_json_matches_android_keys() {
        let value: serde_json::Value =
            serde_json::from_slice(&touch("begin", 3, 0.25, 0.75, 0, 1234, 9)).unwrap();
        assert_eq!(value["phase"], "begin");
        assert_eq!(value["id"], 3);
        assert_eq!(value["x"], 0.25);
        assert_eq!(value["y"], 0.75);
        assert_eq!(value["dt"], 0);
        assert_eq!(value["t"], 1234);
        assert_eq!(value["seq"], 9);
        assert_eq!(value.as_object().unwrap().len(), 7);
    }

    #[test]
    fn key_json() {
        let value: serde_json::Value = serde_json::from_slice(&key("home")).unwrap();
        assert_eq!(value["key"], "home");
    }

    /// 文本与按键 JSON 的键名要和安卓 `RemoteKeyboard`（以及网页 20/21 号命令）逐字对齐：
    /// 写错一个键，表现只是「打字没反应」，最难查。
    #[test]
    fn text_and_key_event_json_match_android() {
        let value: serde_json::Value = serde_json::from_slice(&text("你好")).unwrap();
        assert_eq!(value["text"], "你好");
        assert_eq!(value.as_object().unwrap().len(), 1);

        let arrow: serde_json::Value = serde_json::from_slice(&key_event("ArrowUp", 0)).unwrap();
        assert_eq!(arrow["type"], "down");
        assert_eq!(arrow["code"], "ArrowUp");
        assert_eq!(arrow["key"], "");
        assert_eq!(arrow["mods"], 0);
        // 组合键的修饰掩码按安卓 WebKeyMap 的位：1=Ctrl 2=Alt 4=Shift 8=Win，Ctrl+Shift+Z = 5
        let combo: serde_json::Value = serde_json::from_slice(&key_event("KeyZ", 1 | 4)).unwrap();
        assert_eq!(combo["mods"], 5);
        assert_eq!(combo.as_object().unwrap().len(), 4);
    }

    /// 滚轮与状态 JSON 同样要和安卓逐字对齐：`dy` 符号弄反，表现是「往上滑却往下滚」。
    #[test]
    fn scroll_and_status_json() {
        let value: serde_json::Value = serde_json::from_slice(&scroll(0.5, 0.4, 0.0, -0.12)).unwrap();
        assert_eq!(value["x"], 0.5);
        assert_eq!(value["y"], 0.4);
        assert_eq!(value["dx"], 0.0);
        assert_eq!(value["dy"], -0.12);
        assert_eq!(value.as_object().unwrap().len(), 4);

        let with_model: serde_json::Value = serde_json::from_slice(&status(true, Some("cursor"))).unwrap();
        assert_eq!(with_model["enabled"], true);
        assert_eq!(with_model["input"], "cursor");
        // 没有输入模型（网页侧还没实现的那台机器）时不发这个字段，老观看端看到的仍是旧形态
        let plain: serde_json::Value = serde_json::from_slice(&status(false, None)).unwrap();
        assert_eq!(plain["enabled"], false);
        assert!(plain.get("input").is_none());
    }

    /// 音频帧布局与安卓 `ScreenCastSender.onAudioConfig/onAudioFrame` 逐字节对齐：
    /// 写错一个偏移，声音就变成「连上了但一句都不响」，最难查。
    #[test]
    fn audio_payload_layout() {
        let mut config = Vec::new();
        config.extend_from_slice(&48000i32.to_be_bytes());
        config.extend_from_slice(&2i32.to_be_bytes());
        config.extend_from_slice(&[0x11, 0x90]); // AAC-LC 48k 双声道的 AudioSpecificConfig
        assert_eq!(split_audio_config(&config), Some((48000, 2, &[0x11, 0x90][..])));

        let frame = [0i64.to_be_bytes().to_vec(), b"audi".to_vec()].concat();
        assert_eq!(split_audio_frame(&frame), Some((0, &b"audi"[..][..])));
        assert_eq!(split_audio_frame(&[0, 0, 0]), None);
        // 缺 ASC 的配置帧、声道数离谱（0 / 3）、采样率不像真的，都按坏帧丢
        assert_eq!(split_audio_config(&config[..8]), None);
        let mut mono_plus = config.clone();
        mono_plus[7] = 3;
        assert_eq!(split_audio_config(&mono_plus), None);
        let mut bogus = config.clone();
        bogus[7] = 0;
        assert_eq!(split_audio_config(&bogus), None);
        let mut huge = config.clone();
        huge[0..4].copy_from_slice(&200000i32.to_be_bytes());
        assert_eq!(split_audio_config(&huge), None);
    }

    #[test]
    fn audio_mute_json() {
        let value: serde_json::Value = serde_json::from_slice(&audio_mute(false)).unwrap();
        assert_eq!(value["enabled"], false);
        assert_eq!(value.as_object().unwrap().len(), 1);
    }
}
