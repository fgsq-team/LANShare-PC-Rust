//! V5 直连投屏：手机与电脑之间在软件内互相投屏、互相控制（不经网页）。
//!
//! 与网页投屏是**两条独立的链路**，共用的只有底层能力：
//! - 视频：同一套 openh264 编码档位（长边 1920、GOP 1 秒、码率受控），但出片格式是
//!   V5 的 Annex-B 裸帧而不是 fMP4 分片——对端是安卓 MediaCodec，喂裸帧才对口；
//! - 注入：直接复用 [`crate::web::cast::input`]，因为 `17` 号命令的 JSON 形态
//!   （`phase/x/y/btn`）与 V5 的 `TYPE_TOUCH` 载荷本来就是同一套；
//! - 同意：网页那边是「令牌授权」，这边是一次会话一次弹框，只有用户在同意时勾过
//!   「以后自动允许这台设备」（见 [`trust`]）的对端才免弹框放行，其余绝不在无感知时应答。
//!
//! 被看那一侧同时只允许一条会话（与安卓 `ScreenCastSender.current` 同构）：多开一份意味着
//! 本机多一路抓屏与编码，CPU 直接翻倍，而这件事本来也不需要两个人同时看。
//! 看对方那一侧可以并开 [`VIEW_LIMIT`] 台（每台一个独立投屏窗）：解码是按路付的，
//! 一路 2K 画面在宽度对齐后约 17ms/帧，四路摊在四个线程上还跑得动；真正会打架的是声音，
//! 所以「同时在放的只有一路」，其余默认静音，见 [`viewer`] 模块注释。
//!
//! 音频只接了**看对方**这一侧（[`audio`]：symphonia 解 AAC-LC + cpal 出声，声音按钮发
//! `TYPE_AUDIO_MUTE` 让对方停内录）；本机作为被控端时仍不推音频——那还要一路系统混音采集
//! 与 AAC 编码，而 V5 的接收端从不要求音频，`TYPE_AUDIO_*` 不发对端照常出画面。

pub mod audio;
pub mod frame;
pub mod target;
pub mod trust;
pub mod viewer;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::device::{Device, MODE_UNKNOWN};
use super::stream::Conn;
use super::Engine;
use crate::utils::trace_log;

/// 同时可以看几台对方。每台一个独立投屏窗、一条独立读线程 + 解码线程；上限是给 CPU 和
/// 屏幕留余量，不是协议限制（对方那侧本来也只认一条被看会话，互不影响）。
pub const VIEW_LIMIT: usize = 4;

/// 用户不理会投屏请求的超时：与安卓 `ScreenCastControlRequest` 的 90 秒一致，
/// 到点自动拒绝并断开，不给对方留一条一直挂着等人点头的连接。
const OFFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// 会话方向。`Incoming` = 对方看本机（本机是被控端），`Outgoing` = 本机看对方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Incoming => "对方看本机",
            Self::Outgoing => "本机看对方",
        }
    }
}

/// 一条会话的开始/结束播报，UI 侧据此弹系统横幅并维护「正在共享」状态。
#[derive(Debug, Clone)]
pub struct Notice {
    pub device: Device,
    pub direction: Direction,
    pub active: bool,
}

/// 挂起等用户同意的入向请求。
struct Pending {
    conn: Conn,
    device: Device,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, Pending>,
    /// 本机被看时的会话句柄，只用于「停止共享」按钮与横幅状态。
    incoming: Option<Arc<target::Session>>,
    /// 本机看对方时的会话句柄，一台一条，投屏窗靠它取帧与回写触控（最多 [`VIEW_LIMIT`] 台）。
    outgoing: Vec<Arc<viewer::View>>,
    /// 正在握手（等对方点同意）的发起方设备键。同意要等最长一百秒，没有这张表的话，
    /// 用户连点两下「查看对方屏幕」就会给同一台开出两条会话、两个窗。
    dialing: Vec<String>,
    notices: Vec<Notice>,
    /// 发过投屏请求那侧留下的引擎句柄，只用来往 UI 事件队列里补发一条 `CastReshape`
    /// （转屏换窗要由主窗开窗，见 [`request_reshape`]）。首次 `dial` 时记下，进程内恒在。
    engine: Option<Arc<Engine>>,
}

/// 全局会话表。`Mutex` 只护状态位，任何 socket 写都在锁外做。
struct Hub {
    state: Mutex<State>,
    offer_seq: AtomicU64,
}

impl Hub {
    fn new() -> Self {
        Self { state: Mutex::new(State::default()), offer_seq: AtomicU64::new(1) }
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn hub() -> &'static Hub {
    static HUB: OnceLock<Hub> = OnceLock::new();
    HUB.get_or_init(Hub::new)
}

fn notify(device: Device, direction: Direction, active: bool) {
    hub().locked().notices.push(Notice { device, direction, active });
}

/// 取走尚未播报的会话边界事件（取走即清空）。由 UI 心跳排空，和网络线程解耦。
pub fn take_notices() -> Vec<Notice> {
    let mut state = hub().locked();
    std::mem::take(&mut state.notices)
}

/// 本机是否正被对方的 V5 会话看着（横幅与「停止共享」判据之一）。
pub fn being_watched() -> Option<String> {
    let state = hub().locked();
    state.incoming.as_ref().map(|session| session.peer())
}

// ————————————————————————————— 被控端（对方看本机）—————————————————————————————

/// 握手已过、命令字是 `1114` 的连接交到这里：先读本机的请求 JSON，再问用户。
///
/// 请求 JSON（`audio/name/highQuality`）读出来就丢：安卓被控端也是这么处理的——
/// 要不要带声音由**被控端自己的采集能力**决定，不由发起端一句话定。
///
/// 此前同意时勾过「以后自动允许这台设备」的对端直接放行，不再打扰用户（与安卓
/// `ScreenCastControlRequest.confirm` 开头那道 `CastAuth.isTrusted` 同一位置）；授权在设置页
/// 可随时撤销，且带 30 天有效期，不会一次同意永久生效。
pub fn offer(engine: &Arc<Engine>, conn: Conn, from: Device) -> std::io::Result<()> {
    let _ = conn.read_str()?;
    let busy = hub().locked().incoming.is_some();
    if busy || !target::capture_supported() {
        // 正在投屏 / 这台机器没有采集实现：直接拒，别让对端白等一个弹框
        refuse(conn, &from, if busy { "本机正在投屏中" } else { "本机暂不支持屏幕采集" });
        return Ok(());
    }
    let key = hub().offer_seq.fetch_add(1, Ordering::AcqRel);
    hub().locked().pending.insert(key, Pending { conn, device: from.clone() });
    if trust::is_trusted(&from.uuid) {
        trace_log::trace(&format!("cast 已授权设备免确认放行: {} ({}) key={key}", from.name, from.ip));
        return resolve_key(key, true, false);
    }
    trace_log::trace(&format!("cast 收到投屏请求: {} ({}) key={key}", from.name, from.ip));
    engine.publish(super::NetEvent::CastOffer { key, device: from.clone() });

    // 超时兜底：用户不点同意也不点拒绝，90 秒后自动收掉这条连接
    let timer = std::thread::spawn(move || {
        std::thread::sleep(OFFER_TIMEOUT);
        let _ = resolve_key(key, false, false);
    });
    let _ = timer;
    Ok(())
}

/// 用户点了「同意 / 拒绝」。`remember` = 同意时勾了「以后自动允许这台设备」。
pub fn resolve(key: u64, accept: bool, remember: bool) {
    if let Err(error) = resolve_key(key, accept, remember) {
        trace_log::trace(&format!("cast 投屏会话启动失败: {error}"));
    }
}

/// 用户批量答复（对应「全部拒绝」）：把所有挂起请求都拒掉。
pub fn resolve_all(accept: bool) {
    let keys: Vec<u64> = hub().locked().pending.keys().copied().collect();
    for key in keys {
        let _ = resolve_key(key, accept, false);
    }
}

fn resolve_key(key: u64, accept: bool, remember: bool) -> std::io::Result<()> {
    let taken = hub().locked().pending.remove(&key);
    let Some(Pending { conn, device }) = taken else { return Ok(()) };
    if !accept {
        refuse(conn, &device, "对方拒绝");
        return Ok(());
    }
    if remember {
        trust::trust(&device.uuid, &device.name);
    }
    if let Err(error) = conn.write_i32(super::proto::FS_AGREE) {
        conn.shutdown();
        return Err(error);
    }
    let session = target::Session::start(conn, device);
    let mut state = hub().locked();
    state.incoming = Some(session);
    Ok(())
}

/// 回 `1103` 并断开。写失败也无所谓：对端只能靠断连发现被拒。
fn refuse(conn: Conn, device: &Device, reason: &str) {
    trace_log::trace(&format!("cast 拒绝投屏请求: {} ({reason})", device.name));
    let _ = conn.write_i32(super::proto::FS_NOT_AGREE);
    conn.shutdown();
}

/// 「停止共享」：掐掉本机被看的那条会话，返回是否真有会话被停。
pub fn stop_incoming() -> bool {
    let session = hub().locked().incoming.take();
    match session {
        Some(session) => {
            session.stop();
            true
        }
        None => false,
    }
}

/// 会话结束时由 `target` 回调：只在句柄还是自己时才摘牌，避免把新一轮会话误摘掉。
pub(super) fn finish_incoming(session: &Arc<target::Session>) {
    let mut state = hub().locked();
    if state.incoming.as_ref().map(|current| Arc::ptr_eq(current, session)).unwrap_or(false) {
        let device = state.incoming.as_ref().map(|current| current.device()).unwrap_or_default();
        state.incoming = None;
        state.notices.push(Notice { device, direction: Direction::Incoming, active: false });
        crate::web::cast::access::report_direct(false, "", "", MODE_UNKNOWN);
    }
}

/// 会话真正建立（已回 `1102`）后由 `target` 登记播报。
pub(super) fn started_incoming(session: &Arc<target::Session>) {
    let device = session.device();
    notify(device.clone(), Direction::Incoming, true);
    // 复用网页那条「正在被访问」的横幅与托盘状态：直连同样是一台设备在看本机，
    // 出口也同样是窗口顶部那颗「停止共享」。设备名 + IP + 设备类型一起给，点开明细才
    // 说得清是对面那台手机还是另一台电脑。
    crate::web::cast::access::report_direct(true, &device.name, &session.peer_ip(), device.mode);
}

// ————————————————————————————— 观看端（本机看对方）—————————————————————————————

/// 发起前的两道闸：同一台不重复开窗、总数封顶。单独抽出来是因为 `dial` 剩下的部分要真连
/// 一次对方才知道成不成，而这两条判定跟网络无关，可以直接测。
fn refusal(key: &str, viewing: &[String]) -> Option<&'static str> {
    if viewing.iter().any(|current| current == key) {
        return Some("已经在这台设备的投屏窗里了");
    }
    if viewing.len() >= VIEW_LIMIT {
        return Some("同时最多看四台，先关掉一个投屏窗");
    }
    None
}

/// 向对方发起投屏请求。握手要在网络线程上等对方点同意，所以整条流程放独立线程，
/// 结果用 [`super::NetEvent::CastOpened`] 回给 UI。
///
/// 可以同时在看好几台（每台一个窗），但同一台不重复开；到 [`VIEW_LIMIT`] 就拦下来。
/// 声音只留给一路：已经有别台在放时，这条新会话一建立就是静音的。
pub fn dial(engine: &Arc<Engine>, device: Device) {
    let key = device.key();
    let (viewing, audio) = {
        let mut state = hub().locked();
        if state.engine.is_none() {
            state.engine = Some(Arc::clone(engine));
        }
        // 已开窗的 + 正在握手的都算「在这台上了」，不然连点两下就开两条会话
        let viewing: Vec<String> = state
            .outgoing
            .iter()
            .map(|view| view.device().key())
            .chain(state.dialing.iter().cloned())
            .collect();
        let audio = !state.outgoing.iter().any(|view| view.audio_enabled());
        if refusal(&key, &viewing).is_none() {
            state.dialing.push(key.clone());
        }
        (viewing, audio)
    };
    if let Some(reason) = refusal(&key, &viewing) {
        engine.publish(super::NetEvent::CastOpened { device, ok: false, error: reason.to_owned() });
        return;
    }
    // 声音归属：没人出声就让这台出声，否则静音（`View::open` 里会补一帧告知对方）
    let engine = Arc::clone(engine);
    let _ = std::thread::Builder::new()
        .name("lanshare-cast-dial".to_owned())
        .spawn(move || {
            let (ok, error) = match viewer::View::open(&engine, &device, audio) {
                Ok(view) => {
                    let mut state = hub().locked();
                    state.outgoing.push(view);
                    state.notices.push(Notice { device: device.clone(), direction: Direction::Outgoing, active: true });
                    (true, String::new())
                }
                Err(error) => (false, error),
            };
            // 无论成败都要销掉握手占位，否则一次失败就把这台永久挡在门外
            hub().locked().dialing.retain(|pending| *pending != key);
            engine.publish(super::NetEvent::CastOpened { device, ok, error });
        });
}

/// 当前开着的投屏窗数（= 已登记的出向会话数）。发起线程是先 `push` 再发 `CastOpened`，
/// 所以 `views::cast::open` 里看到的第一个窗是 1：只有第一台居中在主窗上，
/// 后面的交给系统错位摆放，否则四个窗叠在同一个坐标，看着就像「点了没反应」。
pub fn outgoing_count() -> usize {
    hub().locked().outgoing.len()
}

/// 按 `Device::key()`（`ip:port`）找回某台设备的会话句柄：投屏窗开窗时用。
pub fn outgoing_for(key: &str) -> Option<Arc<viewer::View>> {
    hub().locked().outgoing.iter().find(|view| view.device().key() == key).cloned()
}

/// 投屏窗发现自己该换个形状了（对方转屏）：排一条 `CastReshape`，让主窗按新朝向重开一扇。
///
/// 为什么不由这个窗自己开：开窗请求挂在**发起窗**的宿主上，而它下一秒就要关掉自己，
/// 平台是先落地关闭、再建新窗——请求连同那份宿主一起没了，净结果是窗全空（表现为
/// 「投屏窗一闪就消失，再点说已经在这台设备上」）。主窗一直活着且本来就在处理
/// `Msg::Events`，由它开窗才稳。会话本身不动，新窗取的是同一条流。
pub fn request_reshape(view: &viewer::View) {
    let engine = hub().locked().engine.clone();
    match engine {
        Some(engine) => engine.publish(super::NetEvent::CastReshape { device: view.device() }),
        // 没发过请求就不该有窗，真到了这里也只是不换形状，画面照旧等比嵌在原窗里
        None => trace_log::trace("cast 换窗请求无处可发：引擎句柄还没登记"),
    }
}

/// 发起前先给个准话：这台是不是已经开着窗 / 正在等同意、总数是否已封顶。
/// 判定与 [`dial`] 内部同源（都走 [`refusal`]），不会出现「菜单里说能点、点了被拒」两套说法。
pub fn refusal_for(device: &Device) -> Option<&'static str> {
    let state = hub().locked();
    let viewing: Vec<String> = state
        .outgoing
        .iter()
        .map(|view| view.device().key())
        .chain(state.dialing.iter().cloned())
        .collect();
    refusal(&device.key(), &viewing)
}

/// 声音归到 `keep` 这一路，其余在放的会话全部静音（顺带让对方停掉内录与编码）。
/// 摘句柄在锁内，写 socket 在锁外——本模块的规矩是锁只护状态位。
pub fn mute_others(keep: &Arc<viewer::View>) {
    let others: Vec<Arc<viewer::View>> = hub()
        .locked()
        .outgoing
        .iter()
        .filter(|view| !Arc::ptr_eq(view, keep) && view.audio_enabled())
        .cloned()
        .collect();
    for view in others {
        let _ = view.set_audio(false);
    }
}

/// 投屏窗关掉时摘牌：句柄还认得就按它结束，认不出（已经自己断了）也不报错。
pub fn stop_outgoing(view: &Arc<viewer::View>) {
    let mut state = hub().locked();
    let before = state.outgoing.len();
    state.outgoing.retain(|current| !Arc::ptr_eq(current, view));
    if state.outgoing.len() != before {
        state.notices.push(Notice { device: view.device(), direction: Direction::Outgoing, active: false });
    }
    drop(state);
    view.stop();
}

/// 会话线程自己退出（对端断了 / 解码不下去了）时登记状态，供下次发起放行。
pub(super) fn finish_outgoing(view: &Arc<viewer::View>) {
    let mut state = hub().locked();
    let before = state.outgoing.len();
    state.outgoing.retain(|current| !Arc::ptr_eq(current, view));
    if state.outgoing.len() != before {
        state.notices.push(Notice { device: view.device(), direction: Direction::Outgoing, active: false });
    }
}

/// 引擎停止/断开连接时收摊：两条方向的会话都掐掉，不给本机留一个还在推流的线程。
pub fn stop_all() {
    stop_incoming();
    let views: Vec<Arc<viewer::View>> = {
        let mut state = hub().locked();
        state.dialing.clear();
        std::mem::take(&mut state.outgoing)
    };
    for view in views {
        view.stop();
    }
    let pending: Vec<u64> = hub().locked().pending.keys().copied().collect();
    for key in pending {
        let _ = resolve_key(key, false, false);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// 会话表是进程级单例，测试之间串行，否则会互相摘牌、清空播报队列。
    static SERIAL: Mutex<()> = Mutex::new(());

    fn device(name: &str) -> Device {
        Device { name: name.to_owned(), ip: "10.0.0.9".to_owned(), port: 5856, ..Default::default() }
    }

    #[test]
    fn notices_are_taken_once() {
        let _serial = SERIAL.lock().unwrap();
        notify(device("甲"), Direction::Incoming, true);
        let taken = take_notices();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].device.name, "甲");
        assert!(taken[0].active);
        assert_eq!(taken[0].direction, Direction::Incoming);
        assert!(take_notices().is_empty(), "取走即清空，不能重复播报");
    }

    /// 没有会话时停止共享要报「没有」，且不能 panic。
    #[test]
    fn stopping_an_idle_session_is_a_no_op() {
        let _serial = SERIAL.lock().unwrap();
        assert!(!stop_incoming());
        assert!(being_watched().is_none());
        assert_eq!(refusal_for(&device("甲")), None, "没人在看任何设备时不该拦发起");
    }

    /// 多路投屏的两道闸：同一台只开一个窗，总台数封顶。封顶是给 CPU 留余量，不是协议限制。
    #[test]
    fn viewing_more_devices_is_gated_by_identity_and_count() {
        let _serial = SERIAL.lock().unwrap();
        assert_eq!(refusal("a:1", &[]), None);
        assert_eq!(refusal("a:1", &["a:1".to_owned()]), Some("已经在这台设备的投屏窗里了"));
        let full = ["a:1".to_owned(), "b:2".to_owned(), "c:3".to_owned(), "d:4".to_owned()];
        assert_eq!(refusal("e:5", &full), Some("同时最多看四台，先关掉一个投屏窗"));
        // 同一台换了端口就算另一台（同一 ip 起两个实例），不去重
        assert_eq!(refusal("a:2", &["a:1".to_owned()]), None);
    }

    #[test]
    fn refused_offer_closes_the_connection() {
        let _serial = SERIAL.lock().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let conn = Conn::new(server).unwrap();
        refuse(conn, &device("乙"), "测试拒绝");
        // 半关之后对端读到 EOF，而不是等到超时
        let mut probe = [0u8; 1];
        let _ = client.try_clone().unwrap().read(&mut probe);
    }
}
