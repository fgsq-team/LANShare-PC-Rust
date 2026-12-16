//! 观看端：本机看对方（连过去、解码 H.264、把指针动作发回去）。
//!
//! 三条职责，互不阻塞：
//! - `View::open` 在发起线程上同步走完握手（要等对方用户点同意，最长约 100 秒），
//!   同意之后才交回句柄；拒绝、超时、链路错误都以 `Err(中文原因)` 的形式回给 UI；
//! - 一条读线程把 `TYPE_VIDEO_*` 帧喂进 openh264，转成 RGBA、按界面画布的实际尺寸
//!   等比缩小之后放进**单槽**最新帧——界面画不过来时旧帧直接覆盖，宁可少一帧也绝不越看越延迟；
//! - UI 侧按需写 `TYPE_TOUCH` / `TYPE_KEY` / `TYPE_TEXT` / `TYPE_KEY_EVENT` /
//!   `TYPE_KEY_FRAME_REQUEST` / `TYPE_AUDIO_MUTE`，并在每次重排后回灌画布尺寸（[`View::set_display_size`]）。
//!
//! 缩放放在解码线程而不是 UI 线程，是因为上屏那步（`windui::render::Image::from_rgba`）
//! 是逐像素预乘、只能在 UI 线程做：平板原始 1348x2160 要 11.8ms/帧，缩到窗口实际尺寸
//! （674x1080）只要 2.8ms。缩放的单价见 `BoxScaler`，只缩不放，全屏看时照样吃原始分辨率。
//!
//! 音频帧（`3/4`）走 [`super::audio`]：解成 PCM 直接放本机默认输出设备，界面上的声音按钮
//! （`TYPE_AUDIO_MUTE`）关掉时不再解码入队，同时告诉对方停掉采集与编码。同时看多台时只放
//! 一路声音（见 `super::dial` 与 `mute_others`），否则每台都在往同一块声卡灌流，CPU 与耳朵都吵。

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openh264::decoder::Decoder;

use super::audio::Audio;
use super::frame;
use super::finish_outgoing;
use crate::lanshare::device::Device;
use crate::lanshare::stream::Conn;
use crate::lanshare::Engine;
use crate::utils::trace_log;
use crate::web::cast::scale::BoxScaler;

/// 等对方点同意的上限：比本机自己给的同意窗口（90 秒）再宽一点，
/// 免得两边同时按各自的倒计时收尾，把「对方还在想」读成「对方拒绝」。
const RESPONSE: Duration = Duration::from_secs(100);
/// 关键帧请求的最小间隔：与安卓观看端同一道闸，断线重连抖动时不至于把对方刷屏。
const KEY_REQUEST_GAP: Duration = Duration::from_millis(500);
/// 对方 `TYPE_CONTROL_STATUS` 里 `kb` 的编码：`ime`→1、`node`→2、`none`→3，没报=0。
/// 界面只关心「打字现在进不进得去」，所以只把 `none` 单独拎出来当常量。
const KB_NONE: u8 = 3;

/// 解码好的一帧画面（RGBA 紧排），投屏窗按 `seq` 判断是不是新帧。
/// 尺寸是**发给界面的那份**，可能已按画布缩过（见 `decode_to_picture`），不一定等于对方屏幕。
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub rgba: Vec<u8>,
}

/// 一条「本机看对方」的会话。
pub struct View {
    device: Device,
    conn: Conn,
    stop: Arc<AtomicBool>,
    /// 单槽最新帧。解码快过绘制时旧帧被覆盖，不排队、不积延迟。
    latest: Mutex<Option<Picture>>,
    /// 对方是否开放反向控制，由 `TYPE_CONTROL_STATUS` 刷新（默认关，等对方报状态）。
    control: AtomicBool,
    /// 对方的远程键盘通道（见 `KB_NONE`），同样由 `TYPE_CONTROL_STATUS` 的 `kb` 刷新。
    keyboard: AtomicU8,
    /// 触控采样自增序号：对方按它自检丢点。
    seq: AtomicI64,
    started: Instant,
    /// 上一次请求关键帧的时刻，按 `KEY_REQUEST_GAP` 限流。
    keyed_at: Mutex<Instant>,
    /// 解码 + 输出流，只在读线程里动；UI 调 `set_audio` 时借锁 flush 一次。
    audio: Mutex<Audio>,
    /// 声音开关（默认开）。关掉之后本机不解码不入队，并通知对方停采集。
    audio_on: AtomicBool,
    /// 界面画布当前的物理尺寸（`(0, 0)` = 还不知道，先按原始分辨率发）。读线程每帧取一次，
    /// 用它把画面缩到「上屏正好 1:1」，见模块注释。
    display: Mutex<(u32, u32)>,
    /// 对方 `TYPE_VIDEO_CONFIG` 报来的**原始**画面尺寸（`(0, 0)` = 还没收到参数集）。
    /// 窗口该竖着开还是横着开只能问它：槽里的帧是「取走」语义，而且已按画布缩过，
    /// 首帧到达前更是什么都没有。转屏时它也是最早到的那条线索。
    source: Mutex<(u32, u32)>,
}

impl View {
    /// 连过去、发投屏请求并等对方同意；同意后起读线程，句柄即可用于取帧与注入。
    ///
    /// `audio` = 这条会话一建立就要不要出声。同时看多台时只让最新那台出声，其余静音：
    /// 静音会在握手后立刻补一帧 `TYPE_AUDIO_MUTE`，让对方连内录和编码都省掉。
    pub(super) fn open(engine: &Arc<Engine>, device: &Device, audio: bool) -> Result<Arc<Self>, String> {
        let from = engine.pick_local(&device.ip).ok_or_else(|| "没有可用网卡".to_owned())?;
        let conn = crate::lanshare::tcp::connect(device).map_err(|error| format!("连接对方失败：{error}"))?;
        conn.write_i32(crate::lanshare::proto::NEW_VERSION_5)
            .and_then(|_| conn.write_str(&from.handshake_json()))
            .and_then(|_| conn.write_i32(crate::lanshare::proto::FS_SCREEN_SHARE))
            .and_then(|_| conn.write_str(&request_json(&from)))
            .map_err(|error| format!("投屏请求写出失败：{error}"))?;
        conn.set_read_timeout(Some(RESPONSE)).map_err(|error| error.to_string())?;
        let response = conn.read_i32().map_err(|error| format!("等对方确认失败：{error}"))?;
        conn.set_read_timeout(None).map_err(|error| error.to_string())?;
        if response != crate::lanshare::proto::FS_AGREE {
            conn.shutdown();
            return Err(if response == crate::lanshare::proto::FS_NOT_AGREE { "对方拒绝投屏".to_owned() } else { "对方答复异常".to_owned() });
        }
        let view = Arc::new(Self {
            device: device.clone(),
            conn,
            stop: Arc::new(AtomicBool::new(false)),
            latest: Mutex::new(None),
            control: AtomicBool::new(false),
            keyboard: AtomicU8::new(0),
            seq: AtomicI64::new(1),
            started: Instant::now(),
            keyed_at: Mutex::new(Instant::now() - KEY_REQUEST_GAP),
            audio: Mutex::new(Audio::new()),
            audio_on: AtomicBool::new(audio),
            display: Mutex::new((0, 0)),
            source: Mutex::new((0, 0)),
        });
        trace_log::trace(&format!("cast v5 已连上 {}", device.name));
        if !audio {
            // 一开就静音：不补这一帧，对方会一直内录 + 编码往这边灌，白烧两端的电。
            let _ = frame::write(&view.conn, frame::TYPE_AUDIO_MUTE, &frame::audio_mute(false));
            trace_log::trace(&format!("cast v5 {} 默认静音（同时在放别台的声音）", device.name));
        }
        let worker = {
            let view = Arc::clone(&view);
            std::thread::Builder::new().name("lanshare-cast-view".to_owned()).spawn(move || read_loop(view))
        };
        if let Err(error) = worker {
            view.conn.shutdown();
            return Err(format!("接收线程起不来: {error}"));
        }
        Ok(view)
    }

    pub fn device(&self) -> Device {
        self.device.clone()
    }

    /// 对方是否开放了反向控制（只用来驱动徽标和按键提示：触摸照发，让对方自己弹授权引导）。
    pub fn control_enabled(&self) -> bool {
        self.control.load(Ordering::Acquire)
    }

    /// 对方现在的键盘通道能不能吃下打字。对方没报过 `kb`（老版本）时按可用处理——
    /// 这时候瞎提示一句「对方键盘未就绪」只会让人以为是本机的问题。
    pub fn keyboard_usable(&self) -> bool {
        self.keyboard.load(Ordering::Acquire) != KB_NONE
    }

    /// 取走当前最新一帧：没有新画面就返回 `None`，界面保持上一帧不清空。
    pub fn take_frame(&self) -> Option<Picture> {
        self.latest.lock().unwrap_or_else(|error| error.into_inner()).take()
    }

    /// 当前槽位里那帧的尺寸（没画面时是 0,0）。注意 `take_frame` 取走即空，界面要量画面
    /// 得用自己手里那张位图，别拿这个当「上一帧多大」用。
    pub fn size(&self) -> (u32, u32) {
        let guard = self.latest.lock().unwrap_or_else(|error| error.into_inner());
        match guard.as_ref() {
            Some(picture) => (picture.width, picture.height),
            None => (0, 0),
        }
    }

    /// 会话是否还活着（读线程退了就算断）。
    pub fn alive(&self) -> bool {
        !self.stop.load(Ordering::Acquire)
    }

    /// 界面那块画布的实际物理尺寸，变了就报一次（`(0, 0)` = 还没量到 / 不要缩）。
    /// 读线程下一帧就会按它重算缩放，缩放器跟着重建，代价是几毫秒的一次性建表。
    pub fn set_display_size(&self, width: u32, height: u32) {
        let mut guard = self.display.lock().unwrap_or_else(|error| error.into_inner());
        if (width, height) != *guard {
            *guard = (width, height);
        }
    }

    fn display_size(&self) -> (u32, u32) {
        *self.display.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 对方报来的原始画面尺寸（还没收到参数集时是 `(0, 0)`）。窗口朝向只认它——
    /// 转屏后新尺寸一到就能判断，不必等第一帧解出来（那一帧还要走缩放与上屏）。
    pub fn source_size(&self) -> (u32, u32) {
        *self.source.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// 发一个触控采样。`dt` 是相对本次按下的毫秒偏移——对方按它算每段注入时长，
    /// 比墙钟稳（两机时钟不同步也不影响）。
    pub fn touch(&self, phase: &str, id: i64, x: f64, y: f64, dt: i64) -> std::io::Result<()> {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel);
        let payload = frame::touch(phase, id, x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), dt, self.elapsed_ms(), seq);
        frame::write(&self.conn, frame::TYPE_TOUCH, &payload)
    }

    /// 安卓导航键（桌面 / 返回 / 最近任务）：只有被控端是安卓时才有意义。
    pub fn key(&self, name: &str) -> std::io::Result<()> {
        frame::write(&self.conn, frame::TYPE_KEY, &frame::key(name))
    }

    /// 一段文本送进对方当前输入框（中文、符号、Shift 后的大小写都在这条路上）。
    pub fn text(&self, value: &str) -> std::io::Result<()> {
        frame::write(&self.conn, frame::TYPE_TEXT, &frame::text(value))
    }

    /// 一次按键：`code` 用网页 `KeyboardEvent.code` 的键位名，`mods` 是 1=Ctrl/2=Alt/4=Shift/8=Win。
    pub fn key_event(&self, code: &str, mods: u8) -> std::io::Result<()> {
        frame::write(&self.conn, frame::TYPE_KEY_EVENT, &frame::key_event(code, mods))
    }

    /// 要一个关键帧（画面花了、或刚切到新解码器时），按 500ms 限流。
    pub fn request_key_frame(&self) {
        let mut last = self.keyed_at.lock().unwrap_or_else(|error| error.into_inner());
        if last.elapsed() < KEY_REQUEST_GAP {
            return;
        }
        *last = Instant::now();
        let _ = frame::write(&self.conn, frame::TYPE_KEY_FRAME_REQUEST, &[]);
    }

    fn elapsed_ms(&self) -> i64 {
        self.started.elapsed().as_millis() as i64
    }

    /// 当前是否在放声音（界面按钮的初始态）。
    pub fn audio_enabled(&self) -> bool {
        self.audio_on.load(Ordering::Acquire)
    }

    /// 声音开关。本机先静音（丢队列、后续帧不再解码），再发 `TYPE_AUDIO_MUTE` 让对方省掉
    /// 内录与编码的上行带宽；对方是不认这帧的老版本时，声音照推过来，本机依然不出声。
    pub fn set_audio(&self, on: bool) -> std::io::Result<()> {
        self.audio_on.store(on, Ordering::Release);
        if !on {
            self.audio.lock().unwrap_or_else(|error| error.into_inner()).flush();
        }
        let result = frame::write(&self.conn, frame::TYPE_AUDIO_MUTE, &frame::audio_mute(on));
        trace_log::trace(&format!("cast v5 本机声音{}", if on { "开" } else { "关" }));
        result
    }

    /// 关掉会话：`shutdown` 让读线程立刻从阻塞读里出来，顺手清掉音频尾巴，免得窗关了声音还在放。
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = frame::write(&self.conn, frame::TYPE_STOP, &[]);
        self.conn.shutdown();
        self.audio.lock().unwrap_or_else(|error| error.into_inner()).flush();
    }
}

/// 请求 JSON：字段与安卓 `ScreenCastProtocol` 一致。`audio` 只是本机意愿，
/// 实际有没有声音由对方（被控端）的采集能力决定；`highQuality` 让安卓侧走高档位。
fn request_json(from: &Device) -> String {
    serde_json::json!({ "audio": true, "name": from.name, "highQuality": true }).to_string()
}

/// 读帧 → 解码 → 单槽发布，直到停止、对端结束或连续解不开。
fn read_loop(view: Arc<View>) {
    let mut decoder = match Decoder::new() {
        Ok(decoder) => decoder,
        Err(error) => {
            trace_log::trace(&format!("cast v5 解码器初始化失败: {error}"));
            view.stop();
            return;
        }
    };
    let mut seq = 0u64;
    let mut decode_failures = 0u32;
    // 解码线程自用：原始 RGBA 的落地缓冲 + 按需建的缩放器（见 `decode_to_picture`）
    let mut raw: Vec<u8> = Vec::new();
    let mut scaler: Option<BoxScaler> = None;
    let mut scaled_for = (0u32, 0u32, 0u32, 0u32);
    let mut reason = "本机主动停";
    while !view.stop.load(Ordering::Acquire) {
        let unit = match frame::read(&view.conn, true) {
            Ok(None) => {
                reason = if view.stop.load(Ordering::Acquire) { "本机主动停" } else { "连接被对方关闭（读尽）" };
                break;
            }
            Ok(Some(unit)) => unit,
            Err(error) => {
                trace_log::trace(&format!("cast v5 收帧中断: {error}"));
                reason = "收帧报错";
                break;
            }
        };
        match unit.kind {
            // 新参数集 = 新分辨率（转屏 / 换屏）：解码器必须重建，否则拿旧 SPS 解新画面必然花
            frame::TYPE_VIDEO_CONFIG => {
                let Some((width, height, csd)) = frame::split_config(&unit.payload) else {
                    trace_log::trace("cast v5 视频配置帧非法，忽略");
                    continue;
                };
                decoder = match Decoder::new() {
                    Ok(decoder) => decoder,
                    Err(error) => {
                        trace_log::trace(&format!("cast v5 解码器重建失败: {error}"));
                        reason = "解码器重建失败";
                        break;
                    }
                };
                decode_failures = 0;
                // 源尺寸变了（转屏 / 换屏），缩放键就废了，下一帧重建表
                scaled_for = (0, 0, 0, 0);
                // 记给对方窗：它按这个原始比例决定自己竖着开还是横着开（见 `views::cast`）
                *view.source.lock().unwrap_or_else(|error| error.into_inner()) = (width, height);
                if !csd.is_empty() {
                    let _ = decoder.decode(csd);
                }
                trace_log::trace(&format!("cast v5 对方画面 {width}x{height}"));
            }
            frame::TYPE_VIDEO_FRAME => {
                let Some((_, _, annexb)) = frame::split_frame(&unit.payload) else {
                    trace_log::trace("cast v5 视频帧头不完整，忽略");
                    continue;
                };
                if annexb.is_empty() {
                    continue;
                }
                match decode_to_picture(&mut decoder, annexb, seq, view.display_size(), &mut raw, &mut scaler, &mut scaled_for) {
                    Ok(Some(picture)) => {
                        seq += 1;
                        decode_failures = 0;
                        *view.latest.lock().unwrap_or_else(|error| error.into_inner()) = Some(picture);
                    }
                    // 解不出画面只是「这一帧还没攒够」，等下一帧即可；连续失败才认为是流歪了
                    Ok(None) => {}
                    Err(error) => {
                        decode_failures += 1;
                        if decode_failures == 1 || decode_failures % 30 == 0 {
                            trace_log::trace(&format!("cast v5 解码失败 {decode_failures} 次: {error}"));
                            view.request_key_frame();
                        }
                        if decode_failures >= 120 {
                            trace_log::trace("cast v5 连续解不开画面，结束会话");
                            reason = "连续解不开画面";
                            break;
                        }
                    }
                }
            }
            frame::TYPE_CONTROL_STATUS => {
                let status = serde_json::from_slice::<serde_json::Value>(&unit.payload).ok();
                let enabled = status
                    .as_ref()
                    .and_then(|value| value.get("enabled").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false);
                view.control.store(enabled, Ordering::Release);
                // 键盘通道只用来决定要不要提示「打字进不去」：`none` 之外（含对方没发这个字段
                // 的老版本、以及认不出的新取值）一律按可用记，宁可少提示也不要误报
                let blocked = status
                    .as_ref()
                    .and_then(|value| value.get("kb").and_then(serde_json::Value::as_str))
                    == Some("none");
                view.keyboard.store(if blocked { KB_NONE } else { 0 }, Ordering::Release);
            }
            frame::TYPE_STOP => {
                reason = "对方发了 STOP";
                break;
            }
            // 声音：配置帧建解码器（并按需开输出设备），音频帧解码入队。静音时只把帧读完丢掉，
            // 不碰解码器——队列里已经排好的那点尾巴在 set_audio 里就清了。
            frame::TYPE_AUDIO_CONFIG => {
                if view.audio_on.load(Ordering::Acquire) {
                    let Some((rate, channels, asc)) = frame::split_audio_config(&unit.payload) else {
                        trace_log::trace("cast v5 音频配置帧非法，忽略");
                        continue;
                    };
                    view.audio.lock().unwrap_or_else(|error| error.into_inner()).configure(rate, channels, asc);
                }
            }
            frame::TYPE_AUDIO_FRAME => {
                if view.audio_on.load(Ordering::Acquire) {
                    let Some((_, aac)) = frame::split_audio_frame(&unit.payload) else {
                        trace_log::trace("cast v5 音频帧头不完整，忽略");
                        continue;
                    };
                    view.audio.lock().unwrap_or_else(|error| error.into_inner()).write(aac);
                }
            }
            // 新版本可能加帧型：不认识也要按长度跳过，旧会话才不会被新帧拆歪
            other => trace_log::trace(&format!("cast v5 忽略未知帧 {other}")),
        }
    }
    trace_log::trace(&format!("cast v5 会话结束({reason}): {}", view.device().name));
    view.stop.store(true, Ordering::Release);
    view.conn.shutdown();
    view.audio.lock().unwrap_or_else(|error| error.into_inner()).shutdown();
    finish_outgoing(&view);
}

/// 一帧码流喂进解码器，出画面就转 RGBA，再按界面报上来的画布尺寸等比缩小（只缩不放）。
///
/// `None` = 这次没有可显示的帧。`raw` / `scaler` / `scaled_for` 是读线程自用的复用件：
/// 前者省掉每帧一次大块重新分配，后两者省掉每次重建那张 Q8 权重表。
/// 缩放键 = 源尺寸 + 目标尺寸：转屏或拖窗口时才会变。
fn decode_to_picture(
    decoder: &mut Decoder,
    annexb: &[u8],
    seq: u64,
    box_size: (u32, u32),
    raw: &mut Vec<u8>,
    scaler: &mut Option<BoxScaler>,
    scaled_for: &mut (u32, u32, u32, u32),
) -> Result<Option<Picture>, String> {
    use openh264::formats::YUVSource;

    let Some(frame) = decoder.decode(annexb).map_err(|error| error.to_string())? else { return Ok(None) };
    let (width, height) = frame.dimensions();
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let (source_w, source_h) = (width as u32, height as u32);
    raw.clear();
    raw.resize(width * height * 4, 0);
    frame.write_rgba8(raw);
    let (target_w, target_h) = fit_size(source_w, source_h, box_size.0, box_size.1);
    if (target_w, target_h) == (source_w, source_h) {
        *scaler = None;
        *scaled_for = (0, 0, 0, 0);
        return Ok(Some(Picture { width: source_w, height: source_h, seq, rgba: raw.clone() }));
    }
    let key = (source_w, source_h, target_w, target_h);
    if scaler.is_none() || *scaled_for != key {
        *scaler = Some(BoxScaler::new(target_w, target_h));
        *scaled_for = key;
    }
    let scaler = scaler.as_mut().expect("上面刚保证有");
    scaler.resize(source_w, source_h, raw).map_err(|error| format!("缩放失败：{error}"))?;
    Ok(Some(Picture { width: target_w, height: target_h, seq, rgba: scaler.buffer().to_vec() }))
}

/// 把源画面按比例塞进 `box_w × box_h`：放不下才缩，放得下原样发（缩放了会上屏发糊）。
/// 结果取偶数，跟 `BoxScaler` 的 4 通道整行读写对齐，也方便对方尺寸再变时复用表。
fn fit_size(source_w: u32, source_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if source_w == 0 || source_h == 0 || box_w == 0 || box_h == 0 {
        return (source_w, source_h);
    }
    let scale = (box_w as f64 / source_w as f64).min(box_h as f64 / source_h as f64);
    if scale >= 1.0 {
        return (source_w, source_h);
    }
    let width = ((source_w as f64 * scale).round() as u32).max(2);
    let height = ((source_h as f64 * scale).round() as u32).max(2);
    (width - width % 2, height - height % 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 请求 JSON 的键名与安卓侧逐字对齐：写错一个键，对端只是走不到高档位，很难查。
    #[test]
    fn request_json_matches_android_keys() {
        let from = Device { name: "电脑".into(), ..Default::default() };
        let value: serde_json::Value = serde_json::from_str(&request_json(&from)).unwrap();
        assert_eq!(value["audio"], true);
        assert_eq!(value["name"], "电脑");
        assert_eq!(value["highQuality"], true);
        assert_eq!(value.as_object().unwrap().len(), 3);
    }

    /// 还没解出画面时取帧返回 `None`、尺寸为 0，界面据此显示「等待画面」而不是白屏。
    #[test]
    fn an_empty_slot_reads_as_no_picture() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let view = Arc::new(View {
            device: Device::default(),
            conn: Conn::new(server).unwrap(),
            stop: Arc::new(AtomicBool::new(false)),
            latest: Mutex::new(None),
            control: AtomicBool::new(false),
            keyboard: AtomicU8::new(0),
            seq: AtomicI64::new(1),
            started: Instant::now(),
            keyed_at: Mutex::new(Instant::now()),
            audio: Mutex::new(Audio::new()),
            audio_on: AtomicBool::new(true),
            display: Mutex::new((0, 0)),
            source: Mutex::new((0, 0)),
        });
        assert!(view.take_frame().is_none());
        assert_eq!(view.size(), (0, 0));
        assert_eq!(view.source_size(), (0, 0), "没收到参数集前不该假装知道对方朝向");
        assert!(!view.control_enabled());
        assert!(view.alive());
        assert!(view.audio_enabled(), "默认出声，按钮初始态据此画");
        drop(client);
    }

    /// 真跑一遍：编码出来的 Annex-B 喂回自己的解码器，必须能转出 RGBA 画面。
    /// 这条通了，投屏窗才有东西可画。
    #[test]
    fn encoder_output_decodes_back_to_rgba() {
        use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode};
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        use openh264::OpenH264API;

        let mut encoder = Encoder::with_api_config(
            OpenH264API::from_source(),
            EncoderConfig::new()
                .rate_control_mode(RateControlMode::Bitrate)
                .bitrate(BitRate::from_bps(1_500_000))
                .max_frame_rate(FrameRate::from_hz(30.0))
                .intra_frame_period(IntraFramePeriod::from_num_frames(30))
                .skip_frames(true),
        )
        .unwrap();
        encoder.force_intra_frame();
        let mut rgba = vec![0u8; 64 * 64 * 4];
        for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            pixel[0] = (index % 255) as u8;
            pixel[1] = 120;
            pixel[3] = 255;
        }
        let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&rgba, (64, 64)));
        let bitstream = encoder.encode(&yuv).unwrap().to_vec();
        assert!(!bitstream.is_empty());

        let mut decoder = Decoder::new().unwrap();
        // 参数集单独喂一次（对应 TYPE_VIDEO_CONFIG），再喂整帧（对应 TYPE_VIDEO_FRAME）
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        crate::web::cast::fmp4::collect_config(&bitstream, &mut sps, &mut pps);
        let mut csd = Vec::new();
        for nal in sps.iter().chain(pps.iter()) {
            csd.extend_from_slice(&[0, 0, 0, 1]);
            csd.extend_from_slice(nal);
        }
        let _ = decoder.decode(&csd);
        let mut raw = Vec::new();
        let mut scaler = None;
        let mut scaled_for = (0u32, 0u32, 0u32, 0u32);
        let picture = decode_to_picture(&mut decoder, &bitstream, 3, (0, 0), &mut raw, &mut scaler, &mut scaled_for)
            .unwrap()
            .expect("关键帧该出画面");
        assert_eq!((picture.width, picture.height), (64, 64));
        assert_eq!(picture.rgba.len(), 64 * 64 * 4);
        assert_eq!(picture.seq, 3);
        assert!(scaler.is_none(), "画布比画面还大时不该建缩放器");

        // 同一帧再按小画布走一遍：发出去的必须是缩小后的尺寸，UI 才不必给全尺寸预乘
        let (mut raw, mut scaler, mut scaled_for) = (Vec::new(), None, (0u32, 0u32, 0u32, 0u32));
        let mut decoder = Decoder::new().unwrap();
        let _ = decoder.decode(&csd);
        let small = decode_to_picture(&mut decoder, &bitstream, 4, (32, 32), &mut raw, &mut scaler, &mut scaled_for)
            .unwrap()
            .expect("缩放后照样有画面");
        assert_eq!((small.width, small.height), (32, 32));
        assert_eq!(small.rgba.len(), 32 * 32 * 4);
        assert_eq!(scaled_for, (64, 64, 32, 32), "缩放键要记下源尺寸，转屏时才知道该重建");
        assert_eq!(raw.len(), 64 * 64 * 4, "原始缓冲留下复用，别每帧重新分配");
    }

    /// 只缩不放、结果取偶数：这两条决定了上屏是不是 1:1，也决定了缩放表能不能复用。
    #[test]
    fn fit_size_only_shrinks_and_stays_even() {
        assert_eq!(fit_size(1348, 2160, 0, 0), (1348, 2160), "还没量到画布就原样发");
        assert_eq!(fit_size(64, 64, 320, 480), (64, 64), "放得下就别动，缩了会上屏发糊");
        assert_eq!(fit_size(1348, 2160, 480, 900), (480, 768), "按更挤的一边等比，且取偶");
        assert_eq!(fit_size(1347, 2161, 480, 900).1 % 2, 0, "高度取偶");
        assert_eq!(fit_size(4000, 100, 10, 10), (10, 2), "极端细长也不能缩到 0");
    }

    /// 量化观看端一帧的开销：软解、RGBA 转换、逐帧分配各占多少。
    /// 只在排查卡顿时手动跑：`cargo test --release --lib cast::viewer -- --ignored bench_view_frame_cost`
    #[test]
    #[ignore]
    fn bench_view_frame_cost() {
        use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode};
        use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
        use openh264::OpenH264API;

        // (标签, 宽, 高)：1348 是平板实测值（%8=4），1344 只是把宽对齐到 8
        let cases = [("平板 1348x2160", 1348, 2160), ("对齐 1344x2160", 1344, 2160), ("手机 1080x2400", 1080, 2400)];
        for (label, width, height) in cases {
            let mut encoder = Encoder::with_api_config(
                OpenH264API::from_source(),
                EncoderConfig::new()
                    .rate_control_mode(RateControlMode::Bitrate)
                    .bitrate(BitRate::from_bps(8_000_000))
                    .max_frame_rate(FrameRate::from_hz(30.0))
                    .intra_frame_period(IntraFramePeriod::from_num_frames(300))
                    .skip_frames(false),
            )
            .unwrap();
            encoder.force_intra_frame();
            let mut stream = Vec::new();
            for n in 0..40u32 {
                let mut rgba = vec![0u8; (width * height * 4) as usize];
                for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
                    let x = (index / height as usize) as u32;
                    let shifted = (x + n * 7) % width as u32;
                    pixel[0] = (shifted & 0xff) as u8;
                    pixel[1] = ((index * 3) & 0xff) as u8;
                    pixel[2] = ((n * 11) & 0xff) as u8;
                    pixel[3] = 255;
                }
                stream.push(encoder.encode(&YUVBuffer::from_rgba8_source(RgbaSliceU8::new(&rgba, (width as usize, height as usize)))).unwrap().to_vec());
            }
            let csd = {
                let mut sps = Vec::new();
                let mut pps = Vec::new();
                crate::web::cast::fmp4::collect_config(&stream[0], &mut sps, &mut pps);
                let mut bytes = Vec::new();
                for nal in sps.iter().chain(pps.iter()) {
                    bytes.extend_from_slice(&[0, 0, 0, 1]);
                    bytes.extend_from_slice(nal);
                }
                bytes
            };

            // 只解码，不转 RGBA
            let mut decoder = Decoder::new().unwrap();
            let _ = decoder.decode(&csd);
            let began = Instant::now();
            for unit in &stream {
                let _ = decoder.decode(unit).unwrap();
            }
            let decode_only = began.elapsed().as_secs_f64() * 1000.0 / stream.len() as f64;

            // 解码 + 逐帧新建 RGBA 缓冲（现网写法）
            let mut decoder = Decoder::new().unwrap();
            let _ = decoder.decode(&csd);
            let began = Instant::now();
            let mut total = 0usize;
            for unit in &stream {
                let frame = decoder.decode(unit).unwrap().expect("每帧都出图");
                let mut rgba = vec![0u8; frame.rgba8_len()];
                frame.write_rgba8(&mut rgba);
                total += rgba[0] as usize;
            }
            let with_convert = began.elapsed().as_secs_f64() * 1000.0 / stream.len() as f64;

            // 解码 + 复用同一块 RGBA 缓冲（省掉每帧 malloc + 清零）
            let mut decoder = Decoder::new().unwrap();
            let _ = decoder.decode(&csd);
            let mut rgba = Vec::new();
            let began = Instant::now();
            for unit in &stream {
                let frame = decoder.decode(unit).unwrap().expect("每帧都出图");
                rgba.clear();
                rgba.resize(frame.rgba8_len(), 0);
                frame.write_rgba8(&mut rgba);
            }
            let reused = began.elapsed().as_secs_f64() * 1000.0 / stream.len() as f64;

            // 现网写法（改后）：解码线程转 RGBA + 缩到画布尺寸，UI 只处理小图
            let target = fit_size(width as u32, height as u32, 720, 1350);
            let mut decoder = Decoder::new().unwrap();
            let mut raw = Vec::new();
            let mut scaler = None;
            let mut scaled_for = (0u32, 0u32, 0u32, 0u32);
            let _ = decoder.decode(&csd);
            let began = Instant::now();
            for (index, unit) in stream.iter().enumerate() {
                let _ = decode_to_picture(&mut decoder, unit, index as u64, target, &mut raw, &mut scaler, &mut scaled_for).unwrap();
            }
            let pipelined = began.elapsed().as_secs_f64() * 1000.0 / stream.len() as f64;
            println!(
                "bench {label}: 解码 {decode_only:.2}ms · +转换逐帧分配 {with_convert:.2}ms · +转换复用缓冲 {reused:.2}ms · 缩到 {}x{} 后整条 {pipelined:.2}ms · 校验 {total}",
                target.0, target.1
            );
        }
    }

    /// UI 线程构 `Image`（逐像素预乘）的真实单价：投屏窗每拍都要付一次。
    #[test]
    #[ignore]
    fn bench_image_upload_cost() {
        for (width, height) in [(1348usize, 2160usize), (674, 1080), (1080, 2400)] {
            let rgba = vec![77u8; width * height * 4];
            let began = Instant::now();
            let mut sum = 0u32;
            for _ in 0..20 {
                let image = windui::render::Image::from_rgba(width as u32, height as u32, &rgba).unwrap();
                sum += image.width();
            }
            let each = began.elapsed().as_secs_f64() * 1000.0 / 20.0;
            println!("bench Image::from_rgba {width}x{height}: {each:.2}ms/帧 · 校验 {sum}");
            std::hint::black_box(sum);
        }
    }
}
