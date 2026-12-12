//! 投屏 / 远程相机的分发中心，对应 Android 端 `StreamManager`。
//!
//! 每条通道全局只有一个采集会话、多个网页客户端；任一客户端的 START/STOP 影响全体。
//! 每个客户端自带发送线程 + 有界队列，编码线程只入队、绝不直接写 socket——
//! 慢客户端丢帧，但不会把编码与其它网页请求一起拖住。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::lanshare::stream::Conn;
use crate::lanshare::Engine;
use crate::web::server::ws;

use super::access::{self, Phase};
use super::source;

// —— 线协议常量（与 assets/web/js/WSCmd.js 一致）——

pub const TYPE_VIDEO_INIT: u8 = 1;
pub const TYPE_VIDEO_FRAGMENT: u8 = 2;
pub const TYPE_AUDIO_INIT: u8 = 3;
pub const TYPE_AUDIO_FRAGMENT: u8 = 4;

pub const CMD_PING: i64 = 5;
pub const CMD_PONG: i64 = 6;
pub const CMD_SCREEN_START: i64 = 7;
pub const CMD_SCREEN_STOP: i64 = 8;
pub const CMD_SCREEN_STATUS: i64 = 9;
pub const CMD_CAMERA_START: i64 = 10;
pub const CMD_CAMERA_STOP: i64 = 11;
pub const CMD_CAMERA_STATUS: i64 = 12;
pub const CMD_CAMERA_SWITCH: i64 = 13;
pub const CMD_SCREEN_AUDIO: i64 = 14;

/// 每客户端队列上限：超过就直接清空，改为「只等下一个关键帧再续」。
///
/// 以前是「非关键帧超过 8 就丢这一帧」——那是花屏的根源：H.264 的 P 帧依赖前一帧，
/// 单独丢掉某一帧会让解码器的参考链错位，画面一直出方块，直到下一个 IDR 才恢复。
/// 现在改成整段丢弃 + 等关键帧，宁可黑一下，也不要花屏。
const QUEUE_SOFT_LIMIT: usize = 24;
const QUEUE_HARD_LIMIT: usize = 96;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Screen,
    Camera,
}

impl Kind {
    fn status_cmd(self) -> i64 {
        match self {
            Kind::Screen => CMD_SCREEN_STATUS,
            Kind::Camera => CMD_CAMERA_STATUS,
        }
    }

    fn is_camera(self) -> bool {
        self == Kind::Camera
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Screen => "网页投屏",
            Kind::Camera => "远程相机",
        }
    }
}

#[derive(Clone, Debug)]
enum Status {
    Idle,
    Starting,
    Streaming,
    Stopped,
    Error(String),
}

impl Status {
    fn name(&self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::Starting => "starting",
            Status::Streaming => "streaming",
            Status::Stopped => "stopped",
            Status::Error(_) => "error",
        }
    }
}

/// 当前采集/编码后端是否可用。Windows（DXGI + Media Foundation）、Linux
/// （mutter ScreenCast / X11 + V4L2）、macOS（ScreenCaptureKit + AVFoundation）都实现了，
/// 其它平台不下发菜单。
pub fn capture_supported() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

// —————————————————————— 客户端队列 ——————————————————————

enum Outgoing {
    Text(String),
    Binary(Vec<u8>),
}

/// 一个 WebSocket 客户端。状态文本与二进制片段走同一个队列，
/// 保证 init 片段一定排在对应的 `streaming` 状态之后。
pub struct Client {
    conn: Conn,
    /// 对端 IP（不带端口），弹「谁在看」的横幅时要用。
    peer: String,
    queue: Mutex<VecDeque<Outgoing>>,
    ready: Condvar,
    closed: AtomicBool,
    /// 已经断开参考链，必须等下一个关键帧才能继续送视频（见 `push_binary`）。
    await_key: AtomicBool,
    /// 与通道共享的「请立刻编一个 IDR」请求。
    idr: Arc<AtomicBool>,
}

impl Client {
    pub fn new(conn: Conn, idr: Arc<AtomicBool>) -> Arc<Self> {
        // 拿不到对端地址不影响推流，只让横幅正文退化成「一台设备」。
        let peer = conn.remote_addr().map(|address| address.ip().to_string()).unwrap_or_default();
        let client = Arc::new(Self {
            conn,
            peer,
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            // 新客户端一律「等第一个关键帧才收视频」：MSE 规定首个 append 的样本必须是
            // 关键帧，否则解码器拿到的第一帧就在引用它没见过的参考帧——直接花屏。
            await_key: AtomicBool::new(true),
            idr,
        });
        let worker = Arc::clone(&client);
        let _ = std::thread::Builder::new()
            .name("lanshare-cast-send".to_owned())
            .spawn(move || worker.sender_loop());
        client
    }

    /// 对端 IP；拿不到地址时返回 `None`（横幅正文退化成「一台设备」）。
    fn peer(&self) -> Option<&str> {
        (!self.peer.is_empty()).then_some(self.peer.as_str())
    }

    fn push_text(&self, text: String) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // 文本（状态）不参与软上限，和 Android 端 `sendText` 一致：状态丢了播放器会停在旧会话。
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(Outgoing::Text(text));
        self.ready.notify_one();
    }

    /// `typ` 是二进制帧首字节类型，`critical` 表示按关键帧待遇（init/音频/关键帧）。
    fn push_binary(&self, typ: u8, payload: &[u8], critical: bool) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let size = queue.len();
        // 视频片段只按「关键帧 / 非关键帧」两种身份处理，中间态没有意义。
        let video = typ == TYPE_VIDEO_FRAGMENT;
        if size >= QUEUE_HARD_LIMIT || (video && size >= QUEUE_SOFT_LIMIT) {
            // 慢客户端：整段作废，等下一个关键帧重新对齐。丢掉的是「连续一段」，
            // 不是随机一帧，所以解码器不会再解出花屏。
            queue.clear();
            if video {
                self.await_key.store(true, Ordering::Release);
                // 让编码器马上补一个 IDR，别让这个客户端干等一整个关键帧间隔。
                self.idr.store(true, Ordering::Release);
            }
        }
        if video && self.await_key.load(Ordering::Acquire) {
            if !critical {
                return;
            }
            self.await_key.store(false, Ordering::Release);
        }
        let mut data = Vec::with_capacity(payload.len() + 1);
        data.push(typ);
        data.extend_from_slice(payload);
        queue.push_back(Outgoing::Binary(data));
        drop(queue);
        self.ready.notify_one();
    }

    fn sender_loop(self: Arc<Self>) {
        loop {
            let item = {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() && !self.closed.load(Ordering::Acquire) {
                    queue = self.ready.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                if self.closed.load(Ordering::Acquire) && queue.is_empty() {
                    break;
                }
                queue.pop_front()
            };
            let Some(item) = item else { continue };
            let result = match item {
                Outgoing::Text(text) => ws::send_text(&self.conn, &text),
                Outgoing::Binary(data) => ws::write_frame(&self.conn, ws::OP_BINARY, &data),
            };
            if result.is_err() {
                break;
            }
        }
        self.close();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.ready.notify_all();
        // 唤醒可能还阻塞在读上的处理循环；写方向的超时见 serve_channel。
        self.conn.shutdown();
    }
}

// —————————————————————— 通道状态 ——————————————————————

struct Inner {
    status: Status,
    session: u32,
    front: bool,
    audio: bool,
    amime: Option<&'static str>,
    mime: Option<String>,
    width: u32,
    height: u32,
    rotate: i32,
    video_init: Option<Vec<u8>>,
    audio_init: Option<Vec<u8>>,
    clients: Vec<Arc<Client>>,
    /// 每次 START/切换/STOP 都 +1，旧采集线程的迟到事件据此丢弃。
    generation: u64,
    stop: Option<Arc<AtomicBool>>,
    /// 上一次对外通报的状态是不是「正在推流」。只在跨过这个边界时报访问事件，
    /// 否则切前后摄像头、重建编码器都会重复弹横幅。
    announced: bool,
}

impl Inner {
    fn new() -> Self {
        Self {
            status: Status::Idle,
            session: 0,
            front: false,
            audio: false,
            amime: None,
            mime: None,
            width: 0,
            height: 0,
            rotate: 0,
            video_init: None,
            audio_init: None,
            clients: Vec::new(),
            generation: 0,
            stop: None,
            announced: false,
        }
    }

    /// 已经在采集（含「启动中」）。必须把 `Starting` 算进来：从 `Starting` 到
    /// `Streaming` 有几百毫秒空窗，期间的第二个开始命令会再起一条采集线程，
    /// 两条 WGC 会话互相抢资源，结果是两边都出不了帧。
    fn capturing(&self) -> bool {
        matches!(self.status, Status::Starting | Status::Streaming)
    }

    fn clear_stream(&mut self) {
        self.mime = None;
        self.width = 0;
        self.height = 0;
        self.rotate = 0;
        self.video_init = None;
        self.audio_init = None;
        self.audio = false;
        self.amime = None;
    }
}

pub struct Channel {
    kind: Kind,
    inner: Mutex<Inner>,
    /// 「请立刻编一个 IDR」的请求位：新客户端加入、或某客户端队列被清空后置位，
    /// 编码侧每帧检查一次。否则新观众要等满一个关键帧间隔（1 秒）才有画面。
    idr: Arc<AtomicBool>,
}

impl Channel {
    fn bare(kind: Kind) -> Self {
        Self { kind, inner: Mutex::new(Inner::new()), idr: Arc::new(AtomicBool::new(false)) }
    }

    /// 取走一次「需要关键帧」的请求（取走即清零）。
    pub fn take_idr_request(&self) -> bool {
        self.idr.swap(false, Ordering::AcqRel)
    }

    /// 主机端主动停止（应用内横幅上的「停止共享」）。与网页发来的 STOP 命令走同一条路，
    /// 所以网页端也会立刻收到 `stopped` 状态、播放器自己收摊。返回「停之前是否在采集」。
    pub fn stop_now(&self) -> bool {
        let capturing = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.capturing()
        };
        // 没在采就不要走一遍 request_stop：那会把状态按到 `Stopped` 并广播一次，
        // 用户只是点了下横幅、没有观众，没必要惊动任何人。
        if capturing {
            self.request_stop();
        }
        capturing
    }
}

/// 主机端一键停掉所有正在进行的投屏 / 相机（应用内横幅的「停止共享」）。
///
/// 返回真停掉的通道数：0 表示点的时候其实已经没人在看了（横幅刚好过期一拍），
/// 调用方据此决定是报「已停止」还是「现在没有正在进行共享」。
pub fn stop_active() -> usize {
    [Kind::Screen, Kind::Camera].into_iter().filter(|kind| channel(*kind).stop_now()).count()
}

#[cfg(test)]
pub fn for_test(kind: Kind) -> Arc<Channel> {
    Arc::new(Channel::bare(kind))
}

static CHANNELS: OnceLock<(Arc<Channel>, Arc<Channel>)> = OnceLock::new();

pub fn channel(kind: Kind) -> Arc<Channel> {
    let pair = CHANNELS.get_or_init(|| {
        (Arc::new(Channel::bare(Kind::Screen)), Arc::new(Channel::bare(Kind::Camera)))
    });
    match kind {
        Kind::Screen => Arc::clone(&pair.0),
        Kind::Camera => Arc::clone(&pair.1),
    }
}

impl Channel {
    /// 状态跨过「正在推流」这个边界时报一条访问事件，主机端据此弹横幅。
    ///
    /// 只认 `Streaming` ↔ 其它 的边界：切前后摄像头、重建编码器都会短暂回到
    /// `Starting`，那不是「换了个人在看」，不能重复推。故 `Starting` 一律不报。
    fn announce(&self, inner: &mut Inner) {
        let streaming = matches!(inner.status, Status::Streaming);
        if streaming == inner.announced {
            return;
        }
        inner.announced = streaming;
        let peer = inner
            .clients
            .iter()
            .filter(|client| !client.is_closed())
            .find_map(|client| client.peer())
            .unwrap_or_default()
            .to_owned();
        let phase = if streaming { Phase::Started } else { Phase::Stopped };
        access::report(self.kind, phase, &peer, false);
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    fn status_text(&self, inner: &Inner) -> String {
        let mut body = json!({
            "cmd": self.kind.status_cmd(),
            "status": inner.status.name(),
            "session": inner.session,
        });
        if self.kind.is_camera() {
            body["front"] = json!(inner.front);
        } else {
            body["audio"] = json!(inner.audio);
            if let Some(amime) = inner.amime {
                body["amime"] = json!(amime);
            }
        }
        if let Status::Error(message) = &inner.status {
            body["message"] = json!(message);
        }
        if let Some(mime) = &inner.mime {
            body["mime"] = json!(mime);
            body["width"] = json!(inner.width);
            body["height"] = json!(inner.height);
            body["rotate"] = json!(inner.rotate);
        }
        body.to_string()
    }

    fn broadcast(&self, inner: &Inner) {
        let text = self.status_text(inner);
        for client in &inner.clients {
            client.push_text(text.clone());
        }
    }

    /// 新客户端加入：先当前状态，正在推流再补视频 init 与音频 init（严格按此顺序）。
    pub fn add_client(&self, conn: Conn) -> Arc<Client> {
        let client = Client::new(conn, Arc::clone(&self.idr));
        let rejoin = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.clients.push(Arc::clone(&client));
            client.push_text(self.status_text(&inner));
            if inner.capturing() {
                if let Some(init) = &inner.video_init {
                    client.push_binary(TYPE_VIDEO_INIT, init, true);
                }
                if inner.audio {
                    if let Some(init) = &inner.audio_init {
                        client.push_binary(TYPE_AUDIO_INIT, init, true);
                    }
                }
                // 新客户端从「半路」接入，后面收到的第一个片断必须自己就能解码，
                // 否则它拿到的是引用了没见过的帧的 P 帧 —— 直接花屏。
                self.idr.store(true, Ordering::Release);
            }
            inner.announced
        };
        // 通道本来就在推流，现在又多一台进来：这也是一次访问，得说一声，
        // 否则用户会以为还是刚才那一台在看。
        if rejoin {
            access::report(self.kind, Phase::Started, client.peer().unwrap_or_default(), true);
        }
        client
    }

    pub fn remove_client(&self, client: &Arc<Client>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.clients.retain(|entry| !Arc::ptr_eq(entry, client));
        client.close();
    }

    /// 网页发来的文本帧。未知命令、以及不属于本通道的命令一律静默忽略，不断开连接。
    pub fn on_command(self: &Arc<Self>, engine: &Arc<Engine>, client: &Arc<Client>, payload: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(payload) else { return };
        let Some(cmd) = value.get("cmd").and_then(Value::as_i64) else { return };
        match cmd {
            CMD_PING => client.push_text(json!({ "cmd": CMD_PONG }).to_string()),
            CMD_SCREEN_START if self.kind == Kind::Screen => self.request_start(engine),
            CMD_SCREEN_STOP if self.kind == Kind::Screen => self.request_stop(),
            CMD_SCREEN_AUDIO if self.kind == Kind::Screen => {
                let on = value.get("on").and_then(Value::as_bool).unwrap_or(false);
                self.request_audio(on);
            }
            CMD_CAMERA_START if self.kind == Kind::Camera => self.request_start(engine),
            CMD_CAMERA_STOP if self.kind == Kind::Camera => self.request_stop(),
            CMD_CAMERA_SWITCH if self.kind == Kind::Camera => self.request_switch(engine),
            _ => {}
        }
    }

    fn request_start(self: &Arc<Self>, engine: &Arc<Engine>) {
        let spawn = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.capturing() {
                // 已在推流：只重发当前状态，不重启采集
                crate::utils::trace_log::trace(&format!("cast {} start: 已在推流，仅重发状态", self.kind.label()));
                inner.status = Status::Streaming;
                self.broadcast(&inner);
                return;
            }
            crate::utils::trace_log::trace(&format!("cast {} start: 起采集线程", self.kind.label()));
            inner.status = Status::Starting;
            self.broadcast(&inner);
            let (generation, stop) = self.next_generation(&mut inner);
            Some((generation, stop, inner.front))
        };
        if let Some((generation, stop, front)) = spawn {
            self.spawn_capture(engine, generation, stop, front);
        }
    }

    fn request_stop(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        crate::utils::trace_log::trace(&format!(
            "cast {} stop: status={:?} generation={} stop_flag={}",
            self.kind.label(),
            inner.status,
            inner.generation,
            inner.stop.is_some()
        ));
        if let Some(stop) = inner.stop.take() {
            stop.store(true, Ordering::Release);
        }
        inner.generation = inner.generation.wrapping_add(1);
        inner.clear_stream();
        inner.status = Status::Stopped;
        self.announce(&mut inner);
        self.broadcast(&inner);
    }

    fn request_switch(self: &Arc<Self>, engine: &Arc<Engine>) {
        let spawn = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.front = !inner.front;
            if !inner.capturing() {
                // 未推流时只记住选择，回一条带新 front 的当前状态
                self.broadcast(&inner);
                return;
            }
            if let Some(stop) = inner.stop.take() {
                stop.store(true, Ordering::Release);
            }
            inner.clear_stream();
            inner.status = Status::Starting;
            self.broadcast(&inner);
            let (generation, stop) = self.next_generation(&mut inner);
            Some((generation, stop, inner.front))
        };
        if let Some((generation, stop, front)) = spawn {
            self.spawn_capture(engine, generation, stop, front);
        }
    }

    fn request_audio(&self, on: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // PC 端暂不采集系统声音。协议允许能力不足时放弃并回 audio=false，
        // 网页端会据此把「声音：开」纠正回「关」。
        inner.audio = false;
        inner.amime = None;
        inner.audio_init = None;
        let _ = on;
        self.broadcast(&inner);
    }

    fn next_generation(&self, inner: &mut Inner) -> (u64, Arc<AtomicBool>) {
        inner.generation = inner.generation.wrapping_add(1);
        let stop = Arc::new(AtomicBool::new(false));
        inner.stop = Some(Arc::clone(&stop));
        (inner.generation, stop)
    }

    fn spawn_capture(self: &Arc<Self>, engine: &Arc<Engine>, generation: u64, stop: Arc<AtomicBool>, front: bool) {
        let channel = Arc::clone(self);
        let engine = Arc::clone(engine);
        let kind = self.kind;
        let _ = std::thread::Builder::new()
            .name(format!("lanshare-cast-{}", kind.label()))
            .spawn(move || source::start(kind, front, channel, generation, stop, engine));
    }

    // ——— 采集线程回调 ———

    pub fn on_capture_started(
        &self,
        generation: u64,
        width: u32,
        height: u32,
        rotate: i32,
        mime: String,
        init: Vec<u8>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation {
            crate::utils::trace_log::trace(&format!(
                "cast {} 忽略过期 started: gen={generation} 当前={}",
                self.kind.label(),
                inner.generation
            ));
            return;
        }
        inner.width = width;
        inner.height = height;
        inner.rotate = rotate;
        inner.mime = Some(mime);
        inner.video_init = Some(init.clone());
        inner.status = Status::Streaming;
        inner.session = inner.session.wrapping_add(1);
        self.announce(&mut inner);
        self.broadcast(&inner);
        for client in &inner.clients {
            client.push_binary(TYPE_VIDEO_INIT, &init, true);
        }
    }

    pub fn on_frame(&self, generation: u64, fragment: &[u8], key_frame: bool) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation || !inner.capturing() {
            return;
        }
        for client in &inner.clients {
            client.push_binary(TYPE_VIDEO_FRAGMENT, fragment, key_frame);
        }
    }

    pub fn on_audio_started(&self, generation: u64, init: Vec<u8>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation {
            return;
        }
        inner.audio = true;
        inner.amime = Some(super::fmp4::AudioMp4Muxer::mime());
        inner.audio_init = Some(init.clone());
        self.broadcast(&inner);
        for client in &inner.clients {
            client.push_binary(TYPE_AUDIO_INIT, &init, true);
        }
    }

    pub fn on_audio_frame(&self, generation: u64, fragment: &[u8]) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation || !inner.audio {
            return;
        }
        for client in &inner.clients {
            client.push_binary(TYPE_AUDIO_FRAGMENT, fragment, true);
        }
    }

    pub fn on_capture_error(&self, generation: u64, message: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation {
            return;
        }
        if let Some(stop) = inner.stop.take() {
            stop.store(true, Ordering::Release);
        }
        inner.clear_stream();
        inner.status = Status::Error(message);
        self.announce(&mut inner);
        self.broadcast(&inner);
    }

    pub fn on_capture_stopped(&self, generation: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        crate::utils::trace_log::trace(&format!(
            "cast {} 采集线程退出: gen={generation} 当前={} status={:?}",
            self.kind.label(),
            inner.generation,
            inner.status
        ));
        if generation != inner.generation || !matches!(inner.status, Status::Starting | Status::Streaming) {
            return;
        }
        if let Some(stop) = inner.stop.take() {
            stop.store(true, Ordering::Release);
        }
        inner.clear_stream();
        inner.status = Status::Stopped;
        self.announce(&mut inner);
        self.broadcast(&inner);
    }

}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    use super::*;

    /// 一对回环 socket：一个给客户端发送线程写，另一个当「浏览器」读。
    fn socket_pair() -> (Conn, Conn) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        (Conn::new(server).unwrap(), Conn::new(peer).unwrap())
    }

    /// 应用内横幅上的「停止共享」：没有在采集时必须什么都不做（返回 false），
    /// 否则用户点一下就把状态按成 `Stopped` 并广播一遍，网页端会收到莫名其妙的停止。
    #[test]
    fn stopping_an_idle_channel_is_a_no_op() {
        assert!(!for_test(Kind::Screen).stop_now(), "没在采集时不能报告「停掉了」");
        assert!(!for_test(Kind::Camera).stop_now(), "相机通道同理");
    }

    /// 新客户端必须先拿到关键帧才能收 P 帧。否则它解的第一帧就在引用没见过的
    /// 参考帧——网页端看到的就是花屏。
    #[test]
    fn a_client_never_gets_a_p_frame_before_its_first_keyframe() {
        let (conn, peer) = socket_pair();
        let client = Client::new(conn, Arc::new(AtomicBool::new(false)));
        client.push_binary(TYPE_VIDEO_FRAGMENT, b"p-early", false);
        client.push_binary(TYPE_VIDEO_FRAGMENT, b"idr", true);
        client.push_binary(TYPE_VIDEO_FRAGMENT, b"p-late", false);
        std::thread::sleep(Duration::from_millis(150));

        let first = ws::read_frame(&peer).unwrap().unwrap();
        let second = ws::read_frame(&peer).unwrap().unwrap();
        assert_eq!(first.payload[0], TYPE_VIDEO_FRAGMENT);
        assert_eq!(&first.payload[1..], b"idr", "首个视频片段必须是关键帧");
        assert_eq!(&second.payload[1..], b"p-late");
    }

    /// 客户端跟不上时整段作废并请求 IDR，而不是「丢掉中间某一帧」——
    /// 丢单帧会让解码器一直解出错块，这是之前花屏的直接原因。
    #[test]
    fn a_backlogged_client_drops_the_whole_backlog_and_asks_for_a_keyframe() {
        let (conn, _peer) = socket_pair();
        let idr = Arc::new(AtomicBool::new(false));
        let client = Client::new(conn, Arc::clone(&idr));
        // 先用一个超大片段把发送线程堵在 socket 上（对端不读），队列才会真的堆起来。
        client.push_binary(TYPE_VIDEO_FRAGMENT, &vec![7u8; 4 * 1024 * 1024], true);
        for _ in 0..QUEUE_SOFT_LIMIT + 4 {
            client.push_binary(TYPE_VIDEO_FRAGMENT, b"p", false);
        }
        assert!(client.await_key.load(Ordering::Acquire), "溢出后应当改为等关键帧");
        assert!(idr.load(Ordering::Acquire), "溢出后应当向编码侧要一个 IDR");

        client.push_binary(TYPE_VIDEO_FRAGMENT, b"idr", true);
        assert!(!client.await_key.load(Ordering::Acquire));
    }

    #[test]
    fn status_text_carries_the_channel_specific_fields() {
        let channel = Channel::bare(Kind::Screen);
        let mut inner = channel.inner.lock().unwrap();
        inner.session = 3;
        inner.mime = Some("video/mp4; codecs=\"avc1.42C01F\"".into());
        inner.width = 576;
        inner.height = 1280;
        let value: Value = serde_json::from_str(&channel.status_text(&inner)).unwrap();
        assert_eq!(value["cmd"], 9);
        assert_eq!(value["status"], "idle");
        assert_eq!(value["session"], 3);
        assert_eq!(value["audio"], false);
        assert_eq!(value["width"], 576);

        let camera = Channel::bare(Kind::Camera);
        let mut ci = camera.inner.lock().unwrap();
        ci.front = true;
        let value: Value = serde_json::from_str(&camera.status_text(&ci)).unwrap();
        assert_eq!(value["cmd"], 12);
        assert_eq!(value["front"], true);
        assert!(value.get("audio").is_none());
    }

    #[test]
    fn error_status_has_a_message() {
        let channel = Channel::bare(Kind::Screen);
        let mut inner = channel.inner.lock().unwrap();
        inner.status = Status::Error("camera error 1".into());
        let value: Value = serde_json::from_str(&channel.status_text(&inner)).unwrap();
        assert_eq!(value["status"], "error");
        assert_eq!(value["message"], "camera error 1");
    }
}
