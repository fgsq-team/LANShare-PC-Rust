//! LANShare 移植的核心引擎：线协议、加密、设备表、网络服务与调度。
//!
//! `Engine` 是被 `Arc` 共享的中心对象，网络线程通过事件队列向 UI 汇报，
//! UI 的出站动作（发消息、发文件、取消、接受/拒绝接收）直接调方法，不绕消息队列。

pub mod config;
pub mod crypto;
pub mod db;
pub mod proto;
pub mod stream;
pub mod walk;

// 分层子模块：设备/协议管理与各版本收发
pub mod cast;
pub mod manager;
pub mod version;

// 兼容旧扁平路径：本文件与外部仍以 device/tcp/udp/legacy/nets、fsend4/fsrv4/… 直呼其名
pub use manager::{device, legacy, mdns, nets, tcp, udp};
pub use version::{fsend4, fsend5, fsrv4, fsrv5, resume};

use std::collections::{HashMap, VecDeque};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use config::Config;
use db::{Entry, HistoryDb, TYPE_FILE, TYPE_TEXT};
use manager::device::{Device, DeviceTable, now_ms};
use manager::device::MODE_WIN;
use proto::{DATA_VERSION, UDP_MESSAGE, UDP_MESSAGE_TO_CLIPBOARD};
use stream::Conn;
use walk::{TransferMeta, size_str, to_items};

/// 一条传输的标识与展示信息，`id` 就是协议里的 `fileId`。
#[derive(Debug, Clone)]
pub struct TransferInfo {
    pub id: String,
    pub device: Device,
    pub name: String,
    pub length: i64,
    pub is_dir: bool,
    /// true = 本机发出，false = 接收。
    pub sending: bool,
}

/// 等待用户确认的接收请求。
#[derive(Debug, Clone)]
pub struct ReceiveOffer {
    pub key: u64,
    pub device: Device,
    pub names: Vec<String>,
    pub total: i64,
}

/// 引擎向 UI 汇报的事件。
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// 在线设备表快照（增删改后整体推送，UI 直接替换列表）。
    Devices(Vec<Device>),
    Message { device: Device, text: String, clipboard: bool, incoming: bool },
    Receive(ReceiveOffer),
    Start(TransferInfo),
    Progress { id: String, progress: i32 },
    Finish { id: String, ok: bool, path: String },
    /// 网页客户端请求授权，UI 弹确认框（对应原版的 `websockets` 授权弹框）。
    WebGrant { token: String, ip: String },
    /// 对端的 V5 直连投屏请求，UI 弹确认框；`key` 交回 [`cast::resolve`]。
    CastOffer { key: u64, device: Device },
    /// 本机发起的投屏有了结果：对方同意就带 `ok=true`（UI 按 `device` 找 `cast::outgoing_for`
    /// 取句柄开投屏窗），被拒或连不上带回原因。
    CastOpened { device: Device, ok: bool, error: String },
    /// 本机在看的那台转屏了，画面比例和现有投屏窗反了：由主窗按新朝向重开一扇
    /// （windui 改不了已开窗口的尺寸）。不开新窗也不会错，只是横画面挤在竖窗中间一条。
    CastReshape { device: Device },
}

/// 挂起等待用户确认的接收上下文。
struct PendingAccept {
    conn: Conn,
    from: Device,
    kind: Pending,
}

/// 待确认接收的两种协议形态。
enum Pending {
    /// 新版（V4/V5）：按 `fileTransferJson` 接收。`resume` 取自首帧魔数（`-3` 为 V5），
    /// 与原版一致：Java 手机发的 V5 JSON 里并没有 `resume` 字段，只能靠魔数分流。
    Modern { enc_data: bool, meta: TransferMeta, resume: bool },
    /// 旧版（V1~V3）：按分帧描述接收。
    Legacy { enc_data: bool, files: Vec<legacy::LegacyFile> },
}

/// 共享中心对象。
pub struct Engine {
    config: RwLock<Config>,
    devices: Mutex<DeviceTable>,
    local: Mutex<Vec<Device>>,
    events: Mutex<VecDeque<NetEvent>>,
    arrive: Condvar,
    stopping: (Mutex<bool>, Condvar),
    udp: Mutex<Option<Arc<UdpSocket>>>,
    /// IPv6 专用 UDP socket（Linux 双栈主 socket 已涵盖，这里为空）；Windows/macOS 下与 IPv4 各一条。
    udp6: Mutex<Option<Arc<UdpSocket>>>,
    /// 「设备搜索模式」里 UDP 那条通道该不该跑。与 `stopping` 分开：切模式只拆一条通道，
    /// 程序本身还在；两个标志任一为假，收包与心跳广播线程就收工。
    udp_channel: Mutex<bool>,
    /// 同上，mDNS 那条通道。
    mdns_channel: Mutex<bool>,
    /// 上一次真正落到通道上的搜索模式。配置里的当前值拿不到「旧值」（`set_config` 已经写进去了），
    /// 所以单独记一份，用它判断是否要清在线表。
    applied_mode: Mutex<i32>,
    listener: Mutex<Option<Arc<std::net::TcpListener>>>,
    pending: Mutex<HashMap<u64, PendingAccept>>,
    offer_seq: AtomicU64,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// 正在进行的传输，传输结束时按它向网页播报（原版是在收发代码里就地推 WS）。
    active: Mutex<HashMap<String, TransferInfo>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    /// 两条发现通道各自的线程句柄，单独放着：切模式要能只拆这一条再重起。
    udp_workers: Mutex<Vec<JoinHandle<()>>>,
    mdns_workers: Mutex<Vec<JoinHandle<()>>>,
    history: Mutex<Option<HistoryDb>>,
}

impl Engine {
    fn with_config(config: Config) -> Self {
        let mode = config::normalize_discovery_mode(config.discovery_mode);
        Self {
            config: RwLock::new(config),
            devices: Mutex::new(DeviceTable::new()),
            local: Mutex::new(Vec::new()),
            events: Mutex::new(VecDeque::new()),
            arrive: Condvar::new(),
            stopping: (Mutex::new(false), Condvar::new()),
            udp: Mutex::new(None),
            udp6: Mutex::new(None),
            // 开关按配置里的模式预置：这样「仅 mDNS」下 `udp::send_*` 会直接拒发，而单元测试
            // 用默认配置（混合）搭场景时照旧能发，不必先把通道拉起来。
            udp_channel: Mutex::new(config::discovery_uses_udp(mode)),
            mdns_channel: Mutex::new(config::discovery_uses_mdns(mode)),
            applied_mode: Mutex::new(mode),
            listener: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            offer_seq: AtomicU64::new(1),
            cancels: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            workers: Mutex::new(Vec::new()),
            udp_workers: Mutex::new(Vec::new()),
            mdns_workers: Mutex::new(Vec::new()),
            history: Mutex::new(None),
        }
    }

    /// 不起服务的引擎，只给单元测试搭场景用。
    #[doc(hidden)]
    pub fn for_test(config: Config) -> Self {
        Self::with_config(config)
    }

    /// 读配置、打开历史库、拉起 UDP 发现与 TCP 服务。
    pub fn start(config: Config) -> Arc<Self> {
        let engine = Arc::new(Self::with_config(config));
        if engine.config().save_message {
            let opened = HistoryDb::open(&Config::db_path()).ok();
            *engine.history.lock().expect("历史库锁未被污染") = opened;
        }
        resume::ResumeStore::new(&engine.config().save_path).cleanup_expired();
        // 开了网页服务就先后台扫一遍图库：原版也是 `detach` 一个线程去扫「我的图片」，
        // 因为几万张文件不能挡在启动路径上
        if engine.config().web_service {
            crate::web::media::spawn_scan(crate::web::media::default_roots());
        }
        engine.refresh_local();
        // 句柄先落地再收线程，别让 workers 的锁跨到返回处
        let mode = engine.config().discovery_mode;
        {
            let mut workers = engine.workers.lock().expect("线程表锁未被污染");
            // UDP 既管发现也管局域网消息，「仅 mDNS」那档整条停掉（口径同安卓）
            if config::discovery_uses_udp(mode) {
                let mut handles = engine.udp_workers.lock().expect("UDP 线程表锁未被污染");
                handles.extend(udp::spawn(Arc::clone(&engine)));
            }
            // mDNS 与 UDP 并行，对应安卓端默认的 `HYBRID` 模式：两条通道发现的是同一批设备，
            // 按 uuid 归并，任一条不通还有另一条兜着（绑不上 5353 时本通道自动缺席）。
            if config::discovery_uses_mdns(mode) {
                let mut handles = engine.mdns_workers.lock().expect("mDNS 线程表锁未被污染");
                handles.extend(mdns::spawn(Arc::clone(&engine)));
            }
            workers.extend(tcp::spawn(Arc::clone(&engine)));
        }
        engine
    }

    /// 停线程、关套接字，供窗口退出时调用。
    pub fn shutdown(&self) {
        // 先踢掉网页会话：那些线程正阻在 `read_frame` 上，不 shutdown 就 join 不回来
        crate::web::sessions::close_all();
        // V5 直连投屏的两条会话也要收摊：推流线程阻在写/读上，不 shutdown 就退不回来
        cast::stop_all();
        // 先告诉所有在线设备本机下线，再拆服务
        for device in self.devices() {
            let _ = udp::notice_offline(self, &device.ip);
        }
        {
            let mut flag = self.stopping.0.lock().expect("停止标志锁未被污染");
            *flag = true;
        }
        self.stopping.1.notify_all();
        // UDP 套接字没有 shutdown：收包线程按 300ms 读超时回来查停止标志
        *self.udp.lock().expect("UDP 锁未被污染") = None;
        *self.udp6.lock().expect("UDP6 锁未被污染") = None;
        // 收包线程带着读超时轮询停止标志，这里逐个 join；先取出句柄避免握锁等待
        let mut handles = std::mem::take(&mut *self.workers.lock().expect("线程表锁未被污染"));
        handles.append(&mut std::mem::take(&mut *self.udp_workers.lock().expect("UDP 线程表锁未被污染")));
        handles.append(&mut std::mem::take(&mut *self.mdns_workers.lock().expect("mDNS 线程表锁未被污染")));
        for handle in handles {
            let _ = handle.join();
        }
    }

    pub fn is_running(&self) -> bool {
        !*self.stopping.0.lock().expect("停止标志锁未被污染")
    }

    /// 可中断等待：正常睡 `ms` 毫秒后返回 true，收到停止信号立刻返回 false。
    pub fn wait_stop(&self, ms: u64) -> bool {
        let guard = self.stopping.0.lock().expect("停止标志锁未被污染");
        if *guard {
            return false;
        }
        let (guard, _) = self.stopping.1.wait_timeout(guard, Duration::from_millis(ms)).expect("停止等待锁未被污染");
        !*guard
    }

    // —— 配置 ——————————————————————————————————————————————

    pub fn config(&self) -> Config {
        self.config.read().expect("配置读锁未被污染").clone()
    }

    /// 换配置并落盘；端口变更需要重启服务才生效。
    pub fn set_config(&self, config: Config) {
        let theme_changed = self.config().theme != config.theme;
        let _ = config.save();
        *self.config.write().expect("配置写锁未被污染") = config;
        // 主题变了才推，免得每次保存设置都刷一遍网页
        if theme_changed {
            crate::web::sessions::push_theme(&self.config().theme);
        }
    }

    pub fn unique_uuid(&self) -> String {
        self.config().unique_uuid
    }

    // —— 发现通道（对齐安卓 `DiscoveryManager.applyMode`）——————————————————

    /// UDP 通道是否处于「应当运行」状态。收包、心跳广播、发消息都看这一位。
    pub fn udp_channel_on(&self) -> bool {
        *self.udp_channel.lock().expect("UDP 通道开关锁未被污染")
    }

    /// mDNS 通道是否处于「应当运行」状态。
    pub fn mdns_channel_on(&self) -> bool {
        *self.mdns_channel.lock().expect("mDNS 通道开关锁未被污染")
    }

    /// 把两条发现通道对齐到配置里的 `discovery_mode`，语义照安卓 `DiscoveryManager.applyMode`：
    /// 模式真变了才整体清空在线表（旧通道攒下的条目——尤其 mDNS 那批 `can_remove == false`、
    /// 不受 20 秒心跳超时约束的——不清就会永远赖在列表里），再幂等启停：已经合状态的那条不动，
    /// 不因为反复点保存就把套接字拆了重来。
    ///
    /// 返回模式是否发生变化。收包线程最多 300ms 轮询一次标志，join 很快，UI 线程直接等得起。
    pub fn sync_discovery(self: &Arc<Self>) -> bool {
        let mode = config::normalize_discovery_mode(self.config().discovery_mode);
        let changed = {
            let mut applied = self.applied_mode.lock().expect("搜索模式记录锁未被污染");
            let changed = *applied != mode;
            *applied = mode;
            changed
        };
        if changed {
            self.clear_devices();
        }
        let want_udp = config::discovery_uses_udp(mode);
        if self.udp_channel_on() != want_udp {
            self.set_udp_channel(want_udp);
        }
        let want_mdns = config::discovery_uses_mdns(mode);
        if self.mdns_channel_on() != want_mdns {
            self.set_mdns_channel(want_mdns);
        }
        if changed {
            // 文案与安卓 `设备搜索模式已应用: N` 保持一致，两端日志好对照
            crate::utils::trace_log::trace(&format!("设备搜索模式已应用: {mode}"));
        }
        changed
    }

    /// 关：先落标志（线程下一轮读超时就会自己收工），join 干净，再收回套接字——套接字一没，
    /// `udp::send_*` 也发不出去，正是「仅 mDNS」那档要的效果。
    /// 开：先置标志再起线程，反过来的话新线程一进门看到旧标志就直接退出了。
    fn set_udp_channel(self: &Arc<Self>, on: bool) {
        *self.udp_channel.lock().expect("UDP 通道开关锁未被污染") = on;
        let stale = std::mem::take(&mut *self.udp_workers.lock().expect("UDP 线程表锁未被污染"));
        for handle in stale {
            let _ = handle.join();
        }
        if on {
            *self.udp_workers.lock().expect("UDP 线程表锁未被污染") = udp::spawn(Arc::clone(self));
            return;
        }
        *self.udp.lock().expect("UDP 锁未被污染") = None;
        *self.udp6.lock().expect("UDP6 锁未被污染") = None;
    }

    /// mDNS 那条通道同上；关闭时线程退出会自己广播 good-bye 并摘掉本通道发现的设备。
    fn set_mdns_channel(self: &Arc<Self>, on: bool) {
        *self.mdns_channel.lock().expect("mDNS 通道开关锁未被污染") = on;
        let stale = std::mem::take(&mut *self.mdns_workers.lock().expect("mDNS 线程表锁未被污染"));
        for handle in stale {
            let _ = handle.join();
        }
        if on {
            *self.mdns_workers.lock().expect("mDNS 线程表锁未被污染") = mdns::spawn(Arc::clone(self));
        }
    }

    // —— 事件队列 ——————————————————————————————————————————

    pub fn publish(&self, event: NetEvent) {
        // 在线表变了就顺手推给网页：原版也是在设备上下线的地方直接 `sendDeviceList()`，
        // 不等 UI 泵跑一圈回来
        if let NetEvent::Devices(list) = &event {
            crate::web::sessions::push_devices(list);
        }
        {
            let mut queue = self.events.lock().expect("事件锁未被污染");
            queue.push_back(event);
        }
        self.arrive.notify_all();
    }

    /// 取走当前全部事件；队列为空时最多等 `timeout`。
    pub fn take_events(&self, timeout: Duration) -> Vec<NetEvent> {
        let mut queue = self.events.lock().expect("事件锁未被污染");
        if queue.is_empty() && self.is_running() {
            let (guard, _) = self.arrive.wait_timeout(queue, timeout).expect("事件等待锁未被污染");
            queue = guard;
        }
        queue.drain(..).collect()
    }

    // —— 本机与设备表 ——————————————————————————————————————

    /// 重新枚举本机网卡，并把唯一码补进设备信息。
    pub fn refresh_local(&self) -> Vec<Device> {
        let config = self.config();
        let mut list = nets::local_devices(&config.client_name, config.tcp_port);
        for device in list.iter_mut() {
            device.uuid = config.unique_uuid.clone();
        }
        *self.local.lock().expect("本机房锁未被污染") = list.clone();
        list
    }

    pub fn local_devices(&self) -> Vec<Device> {
        self.local.lock().expect("本机房锁未被污染").clone()
    }

    /// 选一块与对端同网段的网卡（原版 `subNet` 匹配失败时用第一块）。
    pub fn pick_local(&self, peer_ip: &str) -> Option<Device> {
        let list = self.local.lock().expect("本机房锁未被污染");
        for device in list.iter() {
            let len = nets::mask_len(&device.net_mask);
            if len > 0 && nets::same_subnet(len, &device.ip, peer_ip) {
                return Some(device.clone());
            }
        }
        list.first().cloned()
    }

    /// 收到自己发的包是否要过滤掉（同机双实例测试时放开）。
    pub fn is_local_ip(&self, ip: &str) -> bool {
        if self.config().allow_same_host_test {
            return false;
        }
        self.local_devices().iter().any(|device| device.ip == ip) || nets::is_local_ip(ip)
    }

    pub fn devices(&self) -> Vec<Device> {
        self.devices.lock().expect("设备表锁未被污染").list()
    }

    pub fn device_at(&self, ip: &str, port: i32) -> Option<Device> {
        self.devices.lock().expect("设备表锁未被污染").get(ip, port).cloned()
    }

    /// 加入或刷新设备，变化时推送设备表。
    pub fn touch_device(&self, device: Device) {
        let changed = self.devices.lock().expect("设备表锁未被污染").add(device);
        if changed {
            self.publish(NetEvent::Devices(self.devices()));
        }
    }

    pub fn forget_device(&self, device: &Device) {
        if self.devices.lock().expect("设备表锁未被污染").remove(device) {
            self.publish(NetEvent::Devices(self.devices()));
        }
    }

    /// 清空整张在线表并播报空列表，对应安卓 `DeviceManager.clearOnLineDevices`。
    /// 切搜索模式时调用：新旧通道发现的设备不保证还能续上，整表重来得最干净。
    pub fn clear_devices(&self) {
        if self.devices.lock().expect("设备表锁未被污染").clear() {
            self.publish(NetEvent::Devices(self.devices()));
        }
    }

    /// 心跳超时清理，返回被移除的设备。
    pub fn cleanup_expired(&self) -> Vec<Device> {
        let removed = self.devices.lock().expect("设备表锁未被污染").cleanup_expired(now_ms());
        if !removed.is_empty() {
            self.publish(NetEvent::Devices(self.devices()));
        }
        removed
    }

    // —— 套接字 ————————————————————————————————————————————

    pub fn set_udp(&self, socket: Arc<UdpSocket>) {
        *self.udp.lock().expect("UDP 锁未被污染") = Some(socket);
    }

    pub fn udp(&self) -> Option<Arc<UdpSocket>> {
        self.udp.lock().expect("UDP 锁未被污染").clone()
    }

    pub fn set_udp6(&self, socket: Arc<UdpSocket>) {
        *self.udp6.lock().expect("UDP6 锁未被污染") = Some(socket);
    }

    pub fn udp6(&self) -> Option<Arc<UdpSocket>> {
        self.udp6.lock().expect("UDP6 锁未被污染").clone()
    }

    pub fn set_listener(&self, listener: std::net::TcpListener) -> std::io::Result<()> {
        listener.set_nonblocking(true)?;
        *self.listener.lock().expect("监听锁未被污染") = Some(Arc::new(listener));
        Ok(())
    }

    pub fn listener(&self) -> Option<Arc<std::net::TcpListener>> {
        self.listener.lock().expect("监听锁未被污染").clone()
    }

    // —— 取消与确认 ————————————————————————————————————————

    /// 登记一个取消标记（收发两端都用 `fileId` 作键）。
    ///
    /// 已经登记过就沿用旧的那份：接收线程重建气泡时不能把用户刚点下的取消抹掉。
    pub fn register_cancel(&self, id: &str) -> Arc<AtomicBool> {
        let mut table = self.cancels.lock().expect("取消表锁未被污染");
        let flag = table.entry(id.to_string()).or_insert_with(|| Arc::new(AtomicBool::new(false)));
        Arc::clone(flag)
    }

    pub fn cancel(&self, id: &str) {
        if let Some(flag) = self.cancels.lock().expect("取消表锁未被污染").get(id) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn cancelled(&self, id: &str) -> bool {
        self.cancels.lock().expect("取消表锁未被污染").get(id).is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub fn release_cancel(&self, id: &str) {
        self.cancels.lock().expect("取消表锁未被污染").remove(id);
    }

    /// 挂起一个新版（V4/V5）待确认接收；开了自动接收就直接开始收。`resume` 来自首帧魔数。
    pub fn offer_receive(self: &Arc<Self>, conn: Conn, from: Device, enc_data: bool, meta: TransferMeta, resume: bool) {
        let names = meta.files.iter().map(|file| file.name.clone()).collect();
        let total: i64 = meta.files.iter().map(|file| file.length).sum();
        self.offer_or_start(conn, from, Pending::Modern { enc_data, meta, resume }, names, total);
    }

    /// 挂起一个旧版（V1~V3）待确认接收。
    pub fn offer_legacy_receive(self: &Arc<Self>, conn: Conn, from: Device, enc_data: bool, files: Vec<legacy::LegacyFile>) {
        let names = files.iter().map(|file| file.name.clone()).collect();
        let total: i64 = files.iter().map(|file| file.length).sum();
        self.offer_or_start(conn, from, Pending::Legacy { enc_data, files }, names, total);
    }

    /// 需要用户确认时挂起并发事件，配置成自动接收时直接开工（与原版 `acceptRecvFiles` 一致）。
    fn offer_or_start(self: &Arc<Self>, conn: Conn, from: Device, kind: Pending, names: Vec<String>, total: i64) {
        if self.config().accept_recv_files {
            self.start_receive(conn, from, kind);
            return;
        }
        let key = self.offer_seq.fetch_add(1, Ordering::SeqCst);
        let pending = PendingAccept { conn, from: from.clone(), kind };
        self.pending.lock().expect("待确认表锁未被污染").insert(key, pending);
        self.publish(NetEvent::Receive(ReceiveOffer { key, device: from, names, total }));
    }

    /// 用户点了接受/拒绝。
    pub fn resolve_receive(self: &Arc<Self>, key: u64, accept: bool) {
        let taken = self.pending.lock().expect("待确认表锁未被污染").remove(&key);
        let Some(PendingAccept { conn, from, kind }) = taken else { return };
        if !accept {
            self.reject(conn, kind);
            return;
        }
        self.start_receive(conn, from, kind);
    }

    /// 接收当前挂起的全部请求（或全部拒绝），供批量确认的对话框使用。
    pub fn resolve_all(self: &Arc<Self>, accept: bool) {
        let keys: Vec<u64> = self.pending.lock().expect("待确认表锁未被污染").keys().copied().collect();
        for key in keys {
            self.resolve_receive(key, accept);
        }
    }

    /// 在新的工作线程里继续读流接收。
    fn start_receive(self: &Arc<Self>, conn: Conn, from: Device, kind: Pending) {
        // 对方没带 fileId 时先补上，保证气泡键与失败收尾用的一致
        let kind = match kind {
            Pending::Modern { enc_data, meta, resume } => {
                let mut meta = meta;
                for file in meta.files.iter_mut() {
                    file.file_id = receive_id(&file.file_id);
                }
                Pending::Modern { enc_data, meta, resume }
            }
            other => other,
        };
        // 失败收尾只按顶层 id 广播，先把键扫出来（kind 会被搬进接收函数）
        let ids: Vec<String> = ids_of(&kind);
        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let result = match kind {
                Pending::Modern { enc_data, meta, resume } => {
                    // 魔数是分流的第一依据（原版 Java/Qt 都靠 -2/-3）；JSON 带 `resume` 作兼容兑底
                    if resume || meta.resume_enabled() {
                        fsrv5::receive(&engine, conn, from, enc_data, meta)
                    } else {
                        fsrv4::receive(&engine, conn, from, enc_data, meta)
                    }
                }
                Pending::Legacy { enc_data, files } => legacy::receive(&engine, conn, from, enc_data, files),
            };
            if let Err(error) = result {
                // 走到这里说明流已经断了，只能按顶层 id 统一收尾
                for id in ids.iter() {
                    engine.publish_finish(id, false, "", &error.to_string());
                }
            }
        });
    }

    /// 拒绝对方的文件发送：新版回 `1103`，旧版回一帧 `FS_NOT_AGREE`。
    fn reject(self: &Arc<Self>, conn: Conn, kind: Pending) {
        for id in ids_of(&kind) {
            self.publish_finish(&id, false, "", "对方拒绝接收");
        }
        let written = match &kind {
            Pending::Modern { .. } => conn.write_i32(proto::FS_NOT_AGREE),
            Pending::Legacy { .. } => conn.write_raw(&proto::Packet::new(proto::FS_NOT_AGREE, 0).plain()),
        };
        let _ = written;
        conn.shutdown();
    }

    // —— 出站动作 ——————————————————————————————————————————

    /// 发文本消息：短消息走 UDP，超过 700 字节走 TCP 旧式帧（与原版一致）。
    ///
    /// 桌面发出的消息会同步推给网页（原版 `broadcastMessage` 里 `shareWS=true` 的那一次），
    /// 且只在真正发出去之前推一次。
    pub fn send_message(&self, ip: &str, port: i32, text: &str, clipboard: bool) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let to = self.device_at(ip, port).ok_or_else(|| std::io::Error::other("设备不在线"))?;
        self.push_outgoing(text, clipboard);
        self.deliver(&to, text, clipboard)?;
        let from = self.pick_local(ip).unwrap_or_default();
        self.publish(NetEvent::Message { device: to.clone(), text: text.to_string(), clipboard, incoming: false });
        self.note_text(text, &to, &from, false, clipboard);
        Ok(())
    }

    /// 广播文本消息到全部在线设备：向网页也只推一次，与原版 `shareWS` 的位置一致。
    pub fn broadcast_message(&self, text: &str, clipboard: bool) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.push_outgoing(text, clipboard);
        for device in self.devices() {
            let _ = self.deliver(&device, text, clipboard);
            let from = self.pick_local(&device.ip).unwrap_or_default();
            self.publish(NetEvent::Message { device: device.clone(), text: text.to_string(), clipboard, incoming: false });
            self.note_text(text, &device, &from, false, clipboard);
        }
        Ok(())
    }

    /// 只负责把一条文本送上网络，不碰历史、事件与网页推送。
    fn deliver(&self, to: &Device, text: &str, clipboard: bool) -> std::io::Result<()> {
        let config = self.config();
        let enc = crypto::enc_message(text, &config.message_key);
        if text.as_bytes().len() > 700 {
            tcp::send_legacy_message(self, to, &enc)
        } else {
            udp::send_message(self, to, &enc, if clipboard { UDP_MESSAGE_TO_CLIPBOARD } else { UDP_MESSAGE })
        }
    }

    /// 本机发的消息推给网页：气泡靠右（原版第 7 参 `false`），`devName` 是本机名。
    ///
    /// `isClip` 原版写的是常量 `false`，这里保持不映射（否则网页那边的气泡样式会跟桌面不一致）。
    fn push_outgoing(&self, text: &str, _clipboard: bool) {
        crate::web::sessions::push_message(text, &self.config().client_name, "", 0, MODE_WIN, "", false, false, false);
    }

    /// 发送文件/文件夹，返回每条顶层条目的信息（UI 用它建气泡）。
    pub fn send_files(self: &Arc<Self>, ip: &str, port: i32, paths: &[std::path::PathBuf]) -> std::io::Result<Vec<TransferInfo>> {
        let to = self.device_at(ip, port).ok_or_else(|| std::io::Error::other("设备不在线"))?;
        let from = self.pick_local(ip).ok_or_else(|| std::io::Error::other("没有可用网卡"))?;
        let mut items = to_items(paths);
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let resume = to.data_version >= DATA_VERSION;
        fsend5::prepare_ids(&mut items, &from, &to, resume);
        let infos: Vec<TransferInfo> = items
            .iter()
            .map(|item| TransferInfo {
                id: item.file_id.clone(),
                device: to.clone(),
                name: item.name.clone(),
                length: item.length,
                is_dir: item.is_dir,
                sending: true,
            })
            .collect();
        for (info, item) in infos.iter().zip(items.iter()) {
            self.register_cancel(&info.id);
            self.note_active(info);
            self.publish(NetEvent::Start(info.clone()));
            // 发送侧把源文件路径一并落库：中途退出后重开，「重新发送」才找得到原件
            self.note_file(info, false, 0, &item.path.to_string_lossy());
        }
        let engine = Arc::clone(self);
        let meta = TransferMeta::build(&items, &from, &to, resume);
        // 线程里只用副本广播失败，返回给 UI 的 infos 仍然完整
        let tracker = infos.clone();
        std::thread::spawn(move || {
            let result = if resume {
                fsend5::send(&engine, &from, &to, &items, &meta)
            } else {
                fsend4::send(&engine, &from, &to, &items, &meta)
            };
            if let Err(error) = result {
                for info in tracker.iter() {
                    engine.publish_finish(&info.id, false, "", &error.to_string());
                }
            }
        });
        Ok(infos)
    }

    /// 传输结束：广播事件，成功时把历史行补成已完成，并向网页播报。
    ///
    /// 落库放在这里而不是 `finish()`：发出侧的 V4 / V5 / legacy 三条成功收尾最后都
    /// 汇到这里（`finish()` 只有接收侧在调）。此前发出侧只广播不落库，行上的
    /// `completed` 永远是 0，重启后从库里重建就成了「发送失败」。
    pub fn publish_finish(&self, id: &str, ok: bool, path: &str, _error: &str) {
        self.release_cancel(id);
        let tracked = self.forget_active(id);
        // 路径为空时不动库里的 filePath：发送侧那一列存的是源文件路径，抹掉会让
        // 「重新发送」找不到原件
        if let (true, Some(info)) = (ok, tracked.as_ref()) {
            if !path.is_empty() {
                self.note_file_done(info, path);
            }
        }
        self.publish(NetEvent::Finish { id: id.to_string(), ok, path: path.to_string() });
        // 原版只在**成功**时推 WS，而且 V4/V5 一律不带本机路径（网页看不到本机文件系统）、
        // `messageType` 恒为 2（文件）；`isLeft` 由收发方向决定气泡靠哪边
        if let (true, Some(info)) = (ok, tracked) {
            crate::web::sessions::push_message(&info.name, &info.device.name, "", 2, info.device.mode, &size_str(info.length), !info.sending, false, false);
        }
    }

    /// 一条传输的完整收尾。落库已并入 `publish_finish`，这里只留一个语义入口。
    pub fn finish(&self, info: &TransferInfo, ok: bool, path: &str) {
        self.publish_finish(&info.id, ok, path, "");
    }

    /// 接收开始：登记取消标记与网页播报、广播气泡、写一条进度为 0 的历史。
    pub fn begin_receive(&self, info: &TransferInfo) {
        self.register_cancel(&info.id);
        self.note_active(info);
        self.publish(NetEvent::Start(info.clone()));
        // 接收侧此时还没有落点，路径留空，收尾时由 `note_file_done` 补
        self.note_file(info, true, 0, "");
    }

    /// 登记一条要向网页播报的传输；`publish_finish` 会按 id 摘掉它。
    fn note_active(&self, info: &TransferInfo) {
        self.active.lock().expect("传输表锁未被污染").insert(info.id.clone(), info.clone());
    }

    fn forget_active(&self, id: &str) -> Option<TransferInfo> {
        self.active.lock().expect("传输表锁未被污染").remove(id)
    }

    // —— 网页端接口 ——————————————————————————————————

    /// 按 `ip:port` 找在线设备，与网页下拉里的 `address` 同一个键。
    pub fn device_by_key(&self, address: &str) -> Option<Device> {
        self.devices().into_iter().find(|device| device.key() == address)
    }

    /// 网页客户端借本机发消息：转发给某台设备（或全部在线设备），但**不**回推 WebSocket。
    ///
    /// 原版调的是 `broadcastMessage(..., shareWS=false)`：发消息的那位自己就是网页，
    /// 浏览器里已经画好气泡了。桌面端的气泡设备名带 `<- ip` 后缀，用来分清
    /// 「本机操作」与「网页代发」。选中的设备不在表里时原版也不报错，只是不发送。
    pub fn relay_from_web(&self, address: &str, text: &str, clipboard: bool, client_ip: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let mut label = "全部设备".to_string();
        if address.is_empty() {
            for device in self.devices() {
                let _ = self.deliver(&device, text, clipboard);
            }
        } else if let Some(device) = self.device_by_key(address) {
            label = device.name.clone();
            let _ = self.deliver(&device, text, clipboard);
        }
        let peer = Device { name: format!("{label} <- {client_ip}"), ip: client_ip.to_string(), mode: MODE_WIN, ..Default::default() };
        self.publish(NetEvent::Message { device: peer.clone(), text: text.to_string(), clipboard, incoming: false });
        self.note_text(text, &peer, &peer, false, clipboard);
        Ok(())
    }

    /// 网页上传到本机的文件：只在桌面长出「已收完」的气泡。
    ///
    /// 与原版 `sigReceiveFile` + `sigReceiveFileSuccess` 一致：不推 WebSocket（上传者
    /// 就是网页自己），也不登记到 `active`——那张表只给「真需要向网页播报」的传输用。
    pub fn note_web_upload(&self, name: &str, path: &str, size: i64) {
        let device = Device { name: "网页设备".to_string(), mode: MODE_WIN, ..Default::default() };
        let info = TransferInfo { id: crypto::new_id(), device, name: name.to_string(), length: size, is_dir: false, sending: false };
        self.register_cancel(&info.id);
        self.publish(NetEvent::Start(info.clone()));
        self.note_file(&info, true, 0, "");
        self.note_file_done(&info, path);
        self.release_cancel(&info.id);
        self.publish(NetEvent::Finish { id: info.id, ok: true, path: path.to_string() });
    }

    /// 用户在网页授权框里做了决定。同意才写库；`custom` 恒为 `false`，与原版
    /// `addToken(token, false, ip)` 一致（那个「本 IP 免确认」并没能从 UI 里勾上）。
    pub fn resolve_web_grant(&self, token: &str, ip: &str, accept: bool) {
        if !accept || token.is_empty() {
            return;
        }
        if let Some(db) = crate::web::tokens::shared() {
            let _ = db.add(token, false, ip);
        }
    }

    // —— 历史库 ————————————————————————————————————————————

    fn note_text(&self, text: &str, peer: &Device, from: &Device, incoming: bool, _clipboard: bool) {
        let entry = Entry {
            id: crypto::new_id(),
            kind: TYPE_TEXT,
            message: text.to_string(),
            device_name: peer.name.clone(),
            device_id: peer.uuid.clone(),
            data_version: peer.data_version as i64,
            to_user: if incoming { from.name.clone() } else { peer.name.clone() },
            is_left: incoming,
            dev_mode: peer.mode as i64,
            time_stamp: now_ms(),
            completed: true,
            received: true,
            progress: 100,
            ..Default::default()
        };
        self.write_history(&entry);
    }

    /// 记录一条文件消息（发送与接收共用），进度与完成度随传输更新。
    /// `path` 是发送侧的源文件路径——中途退出后重开要靠它找回原件；接收侧传空串。
    pub fn note_file(&self, info: &TransferInfo, received: bool, progress: i32, path: &str) {
        let entry = Entry {
            id: info.id.clone(),
            kind: TYPE_FILE,
            message: info.name.clone(),
            device_name: info.device.name.clone(),
            device_id: info.device.uuid.clone(),
            data_version: info.device.data_version as i64,
            to_user: info.device.name.clone(),
            is_left: !info.sending,
            is_file: true,
            dev_mode: info.device.mode as i64,
            file_path: path.to_string(),
            completed: progress >= 100,
            received,
            file_size: info.length,
            size_str: size_str(info.length),
            time_stamp: now_ms(),
            progress: i64::from(progress.clamp(0, 99)),
            ..Default::default()
        };
        self.write_history(&entry);
    }

    /// 传输进度：广播事件，顺带刷新库里的进度列。
    pub fn publish_progress(&self, id: &str, progress: i32) {
        self.publish(NetEvent::Progress { id: id.to_string(), progress });
        self.update_progress(id, progress);
    }

    /// 只更新历史行的进度列（每跨 1% 才调一次，成本可忽略）。中途退出后重开，
    /// 未完成的传输能还原到断点进度，而不是永远停在 0。
    fn update_progress(&self, id: &str, progress: i32) {
        if !self.config().save_message {
            return;
        }
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.touch_progress(id, i64::from(progress.clamp(0, 99)));
        }
    }

    /// 完成时补路径与 100% 进度（发出、接收两侧共用）。
    ///
    /// `received` 只在接收侧置真：发送方的源文件被自己删掉不该在气泡上报「文件已被删除」。
    pub fn note_file_done(&self, info: &TransferInfo, path: &str) {
        let entry = Entry {
            id: info.id.clone(),
            kind: TYPE_FILE,
            message: info.name.clone(),
            device_name: info.device.name.clone(),
            device_id: info.device.uuid.clone(),
            data_version: info.device.data_version as i64,
            to_user: info.device.name.clone(),
            is_left: !info.sending,
            is_file: true,
            dev_mode: info.device.mode as i64,
            file_path: path.to_string(),
            completed: true,
            received: !info.sending,
            file_size: info.length,
            size_str: size_str(info.length),
            time_stamp: now_ms(),
            progress: 100,
            ..Default::default()
        };
        self.write_history_done(&entry);
    }

    fn write_history(&self, entry: &Entry) {
        if !self.config().save_message {
            return;
        }
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.insert(entry);
        }
    }

    /// 完成态写库：只改完成那几列，不动 `timeStamp`（历史按它排序，整行重写会把一条
    /// 长传输顶到会话末尾）。库里没有这行时退回插入。
    fn write_history_done(&self, entry: &Entry) {
        if !self.config().save_message {
            return;
        }
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.mark_done(entry);
        }
    }

    /// 读某台设备的历史（首屏加载），按设备 `uuid` 归属。
    pub fn history_of(&self, device_id: &str, limit: i64) -> Vec<Entry> {
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        match guard.as_mut() {
            Some(db) => db.recent(device_id, limit).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// 读某台设备**早于** `before_ts` 的一页历史（向上自动翻页），按设备 `uuid` 归属。
    pub fn history_before(&self, device_id: &str, before_ts: i64, limit: i64) -> Vec<Entry> {
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        match guard.as_mut() {
            Some(db) => db.older(device_id, before_ts, limit).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// 跨全部设备取最近 `limit` 条（合并流首屏），按时间正序。
    pub fn history_all(&self, limit: i64) -> Vec<Entry> {
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        match guard.as_mut() {
            Some(db) => db.recent_all(limit).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// 跨全部设备取**早于** `before_ts` 的一页历史（合并流向上翻页），按时间正序。
    pub fn history_before_all(&self, before_ts: i64, limit: i64) -> Vec<Entry> {
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        match guard.as_mut() {
            Some(db) => db.older_all(before_ts, limit).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// 软删某台设备的全部历史记录——「清空消息」要落库。
    ///
    /// 与原版 `on_actionClearAll_triggered` / `on_actionClearMessage_triggered` 同一口径：那两个
    /// 都是先 `MessageDB::delete*` 再清列表控件。只清内存的话，往上翻页和重启都会把
    /// 「已清空」的历史一页页拉回来。`device_id` 为空直接不办事：库里那批无主旧行不属于任何人。
    pub fn clear_history(&self, device_id: &str) {
        if device_id.is_empty() {
            return;
        }
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.remove_device(device_id);
        }
    }

    /// 软删单条历史记录（按协议 `fileId`）——「删除文件」连消息一起撤掉时要落库。
    /// 只清内存的话，往上翻页或重启都会把那条已经找不到文件的记录拉回来。
    pub fn remove_history(&self, file_id: &str) {
        if file_id.is_empty() {
            return;
        }
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.remove(file_id);
        }
    }

    /// 软删整个历史库——「清空所有消息」要连无主旧行一起清掉。
    pub fn clear_all_history(&self) {
        let mut guard = self.history.lock().expect("历史库锁未被污染");
        if let Some(db) = guard.as_mut() {
            let _ = db.clear();
        }
    }

    // —— UDP 命令字转发 ————————————————————————————————————

    /// 收到文本消息（UDP 与新式 TCP 共用）：解密、入历史、报事件。
    pub fn on_message(&self, device: Device, encoded: &str, clipboard: bool) {
        let key = self.config().message_key;
        let text = crypto::dec_message(encoded, &key).unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let from = self.pick_local(&device.ip).unwrap_or_default();
        self.publish(NetEvent::Message { device: device.clone(), text: text.clone(), clipboard, incoming: true });
        self.note_text(&text, &device, &from, true, clipboard);
        // 网页同步收到这一条（原版就在 UDP 收包处直接推 WS）；剪贴板消息不推，
        // 因为原版 `UDP_MESSAGE_TO_CLIPBOARD` 那个分支里根本没有 `sendWebSocketMessage`
        if !clipboard {
            crate::web::sessions::push_message(&text, &device.name, "", 0, device.mode, "", true, false, false);
        }
    }
}

/// 待确认接收里各顶层条目的展示键。
fn ids_of(kind: &Pending) -> Vec<String> {
    match kind {
        Pending::Modern { meta, .. } => meta.files.iter().map(|file| receive_id(&file.file_id)).collect(),
        Pending::Legacy { files, .. } => files.iter().map(|file| file.id.clone()).collect(),
    }
}

/// 新版接收的展示键：对方没带 `fileId` 时自己生一个，保证气泡有唯一归属。
pub fn receive_id(file_id: &str) -> String {
    if file_id.is_empty() { crypto::new_id() } else { file_id.to_string() }
}

/// 由接收元数据拼出展示用的传输信息（`sending` 恒为 `false`）。
pub fn receive_info(meta: &walk::WireFile, id: &str, from: &Device) -> TransferInfo {
    TransferInfo {
        id: id.to_string(),
        device: from.clone(),
        name: meta.name.clone(),
        length: meta.length,
        is_dir: meta.file_type == proto::FILE_TYPE_FOLDER,
        sending: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> Arc<Engine> {
        let mut config = Config::default();
        config.save_path = std::env::temp_dir().join(format!("lanshare-engine-{}", std::process::id())).to_string_lossy().into_owned();
        config.unique_uuid = "uuid-test".to_string();
        config.allow_same_host_test = true;
        let engine = Arc::new(Engine::for_test(config));
        engine
    }

    /// 切「设备搜索模式」的三条语义，逐条对着安卓 `DiscoveryManager.applyMode`：
    /// 值变了才清在线表、按目标状态幂等启停通道、同值重复应用是空操作。
    #[test]
    fn switching_discovery_mode_rearranges_channels_and_clears_the_list() {
        let engine = engine();
        let seed = || Device { ip: "10.0.0.9".to_string(), port: 5856, uuid: "phone".to_string(), ..Default::default() };
        engine.touch_device(seed());
        assert_eq!(engine.devices().len(), 1);
        let mut next = engine.config();
        next.discovery_mode = config::DISCOVERY_UDP;
        engine.set_config(next);
        assert!(engine.sync_discovery(), "模式变了要报出来");
        assert!(engine.devices().is_empty(), "换模式先清空在线表，靠新通道重找");
        assert!(engine.udp_channel_on() && !engine.mdns_channel_on(), "仅 UDP 就该把 mDNS 那条拆掉");
        // 用户再点一次保存：模式没变，既不该报变化，也不该把刚发现的设备又清一遍
        engine.touch_device(seed());
        assert!(!engine.sync_discovery(), "同值重复应用是空操作");
        assert_eq!(engine.devices().len(), 1, "没变化就别清用户的在线表");
        assert!(!engine.mdns_channel_on());
    }

    /// 三档各自的通道开关（`for_test` 不起线程，所以这里只看标志位）。
    #[test]
    fn each_discovery_mode_marks_only_its_own_channels() {
        for (mode, udp, mdns) in [
            (config::DISCOVERY_UDP, true, false),
            (config::DISCOVERY_MDNS, false, true),
            (config::DISCOVERY_HYBRID, true, true),
            // 手改坏的 ini 值由 `with_config` 归一，最差也不该两条一起关
            (7, true, true),
        ] {
            let mut config = Config::default();
            config.discovery_mode = mode;
            let engine = Arc::new(Engine::for_test(config));
            assert_eq!((engine.udp_channel_on(), engine.mdns_channel_on()), (udp, mdns), "mode={mode}");
        }
    }

    /// 切模式的端到端探针，不进常规回归（要真绑套接字、真发组播）：
    /// `cargo test --lib lanshare::tests::probe_discovery_mode_switch -- --ignored --nocapture`
    ///
    /// 单元测试只看标志位，这条验的是三件只有跑起来才知道的事：关掉的通道线程真的退出、
    /// UDP 套接字真的被收回（`udp()` 为空即消息发不出去）、重开的通道真的又能收发。
    #[test]
    #[ignore]
    fn probe_discovery_mode_switch() {
        let mut config = Config::default();
        config.save_path = std::env::temp_dir().join(format!("lanshare-mdns-mode-{}", std::process::id())).to_string_lossy().into_owned();
        config.unique_uuid = "mode-probe".to_string();
        // 用测试端口，别去抢正在跑的那个客户端
        config.tcp_port = 5959;
        config.udp_port = 5960;
        config.discovery_mode = config::DISCOVERY_MDNS;
        let engine = Engine::start(config);
        assert!(engine.mdns_channel_on() && !engine.udp_channel_on());
        assert!(engine.udp().is_none(), "仅 mDNS 时不该有 UDP 套接字");
        std::thread::sleep(Duration::from_millis(600));

        let switch = |mode: i32| {
            let mut next = engine.config();
            next.discovery_mode = mode;
            engine.set_config(next);
            engine.sync_discovery()
        };
        assert!(switch(config::DISCOVERY_HYBRID), "换档要报变化");
        assert!(engine.udp().is_some(), "混合模式得把 UDP 那条补回来");
        std::thread::sleep(Duration::from_millis(600));
        assert!(!switch(config::DISCOVERY_HYBRID), "同值重复应用是空操作");
        assert!(switch(config::DISCOVERY_UDP));
        assert!(engine.udp().is_some() && engine.udp_channel_on());
        assert!(!engine.mdns_channel_on(), "仅 UDP 时 mDNS 通道该关（线程退出前会广播 good-bye）");
        // 换档清过表，所以此刻在线表只剩别的通道重新发现的
        std::thread::sleep(Duration::from_millis(1_200));
        println!("探针结束 · 在线 {}", engine.devices().len());
        engine.shutdown();
    }

    #[test]
    fn events_are_queued_in_order_and_drained_once() {
        let engine = engine();
        engine.publish(NetEvent::Devices(Vec::new()));
        engine.publish(NetEvent::Progress { id: "a".into(), progress: 1 });
        let list = engine.take_events(Duration::from_millis(10));
        assert_eq!(list.len(), 2);
        assert!(engine.take_events(Duration::from_millis(10)).is_empty());
    }

    #[test]
    fn take_events_wakes_up_when_an_event_arrives() {
        let engine = engine();
        let other = Arc::clone(&engine);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            other.publish(NetEvent::Progress { id: "late".into(), progress: 50 });
        });
        let list = engine.take_events(Duration::from_secs(2));
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn cancel_flags_are_isolated_per_file_id() {
        let engine = engine();
        let flag = engine.register_cancel("f1");
        engine.register_cancel("f2");
        assert!(!engine.cancelled("f1"));
        engine.cancel("f1");
        assert!(flag.load(Ordering::SeqCst));
        assert!(engine.cancelled("f1"));
        assert!(!engine.cancelled("f2"));
        engine.release_cancel("f1");
        assert!(!engine.cancelled("f1"));
    }

    #[test]
    fn clear_all_history_includes_orphan_rows() {
        let engine = engine();
        let path = std::env::temp_dir().join(format!("lanshare-clear-all-{}-{}.db", std::process::id(), now_ms()));
        let db = HistoryDb::open(&path).unwrap();
        for (id, device_id) in [("a", "uuid-a"), ("b", "uuid-b"), ("orphan", "")] {
            db.insert(&Entry {
                id: id.into(),
                kind: TYPE_TEXT,
                message: format!("消息-{id}"),
                device_id: device_id.into(),
                time_stamp: now_ms(),
                ..Default::default()
            })
            .unwrap();
        }
        *engine.history.lock().unwrap() = Some(db);
        assert_eq!(engine.history_all(10).len(), 3);

        engine.clear_all_history();

        assert!(engine.history_all(10).is_empty(), "按设备清空会漏掉无主旧行");
        *engine.history.lock().unwrap() = None;
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn device_table_updates_are_published() {
        let engine = engine();
        let device = Device { ip: "10.0.0.9".into(), port: 5856, name: "手机".into(), ..Default::default() };
        engine.touch_device(device.clone());
        assert_eq!(engine.devices().len(), 1);
        let list = engine.take_events(Duration::from_millis(10));
        assert!(matches!(list.first(), Some(NetEvent::Devices(_))));
        // 完全相同的设备不再重复推送
        engine.touch_device(device);
        assert!(engine.take_events(Duration::from_millis(10)).is_empty());
    }

    #[test]
    fn pick_local_prefers_the_matching_interface() {
        let engine = engine();
        let uuid = engine.unique_uuid();
        let matched = Device {
            ip: "192.168.1.2".into(),
            net_mask: "255.255.255.0".into(),
            port: 5856,
            uuid: uuid.clone(),
            ..Default::default()
        };
        let other = Device { ip: "10.0.0.2".into(), net_mask: "255.0.0.0".into(), port: 5856, uuid, ..Default::default() };
        *engine.local.lock().unwrap() = vec![other, matched.clone()];
        assert_eq!(engine.pick_local("192.168.1.7").expect("有匹配网卡").ip, matched.ip);
        // 匹配不到时退回第一块网卡，与原版一致
        assert_eq!(engine.pick_local("172.16.0.1").expect("有兜底网卡").ip, "10.0.0.2");
    }

    #[test]
    fn expired_devices_are_reported_removed() {
        let engine = engine();
        let mut device = Device { ip: "10.0.0.9".into(), port: 5856, ..Default::default() };
        device.last_seen = now_ms() - 30_000;
        engine.touch_device(device);
        let removed = engine.cleanup_expired();
        assert_eq!(removed.len(), 1);
        assert!(engine.devices().is_empty());
    }

    /// 只起 TCP 的一台引擎：端口交给系统分配，UDP 不参与（测试不该往局域网广播心跳）。
    /// 网卡手工写成环回，保证不依赖真机的网络环境。
    fn serving(tag: &str, uid: &str, accept: bool) -> (Arc<Engine>, u16) {
        let mut config = Config::default();
        config.save_path = std::env::temp_dir().join(format!("lanshare-e2e-{tag}")).to_string_lossy().into_owned();
        let _ = std::fs::remove_dir_all(&config.save_path);
        config.unique_uuid = uid.to_string();
        config.client_name = tag.to_string();
        config.tcp_port = 0;
        config.udp_port = 0;
        // 不碰 %LOCALAPPDATA% 里的历史库
        config.save_message = false;
        config.accept_recv_files = accept;
        config.allow_same_host_test = true;
        // 端到端顺带验证数据块混淆
        config.enc_data = true;
        let engine = Arc::new(Engine::for_test(config));
        let workers = tcp::spawn(Arc::clone(&engine));
        let port = engine.listener().expect("监听已就绪").local_addr().expect("读得到端口").port();
        *engine.local.lock().expect("本机房锁未被污染") = vec![Device {
            name: tag.to_string(),
            ip: "127.0.0.1".into(),
            net_mask: "255.0.0.0".into(),
            port: port as i32,
            mode: device::MODE_WIN,
            uuid: uid.to_string(),
            data_version: DATA_VERSION,
            ..Default::default()
        }];
        *engine.workers.lock().expect("线程表锁未被污染") = workers;
        (engine, port)
    }

    /// 攒事件直到出现指定 id 的收尾：传输跑在工作线程里，一次 `take_events` 收不齐。
    fn wait_finish(engine: &Engine, id: &str, ok: bool) -> bool {
        for _ in 0..100 {
            for event in engine.take_events(Duration::from_millis(50)) {
                if let NetEvent::Finish { id: done, ok: flag, .. } = &event {
                    if done == id && *flag == ok {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 攒事件直到收到指定文本的入站消息。
    fn wait_message(engine: &Engine, text: &str) -> bool {
        for _ in 0..100 {
            for event in engine.take_events(Duration::from_millis(50)) {
                if let NetEvent::Message { text: got, incoming: true, .. } = &event {
                    if got == text {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 端到端：同机两个引擎，V5 发一个文件夹过去，再用旧版 TCP 帧发一条长文本。
    #[test]
    fn two_engines_exchange_a_folder_and_a_long_message() {
        let (receiver, receive_port) = serving("recv", "uuid-recv", true);
        let (sender, send_port) = serving("send", "uuid-send", true);
        // 真机上这一步是 UDP 心跳干的，测试里直接登记
        sender.touch_device(Device {
            name: "recv".into(),
            ip: "127.0.0.1".into(),
            port: receive_port as i32,
            mode: device::MODE_WIN,
            uuid: "uuid-recv".into(),
            data_version: DATA_VERSION,
            ..Default::default()
        });

        let dir = std::env::temp_dir().join("lanshare-e2e-src");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("相册/子")).unwrap();
        std::fs::write(dir.join("相册/a.txt"), b"alpha").unwrap();
        std::fs::write(dir.join("相册/子/b.txt"), b"beta-content").unwrap();

        let infos = sender.send_files("127.0.0.1", receive_port as i32, &[dir.join("相册")]).expect("设备在线就能发");
        assert_eq!(infos.len(), 1, "一个文件夹就是一条气泡");
        let id = infos[0].id.clone();
        assert!(!id.is_empty(), "V5 的 fileId 必须由发送端生成");
        assert!(wait_finish(&sender, &id, true), "发送端要看到收尾");
        assert!(wait_finish(&receiver, &id, true), "接收端沿用同一个 fileId");

        let saved = receiver.config().save_path;
        let root = std::path::Path::new(&saved);
        assert_eq!(std::fs::read(root.join("相册/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(root.join("相册/子/b.txt")).unwrap(), b"beta-content", "子目录要按相对路径建出来");
        assert!(!receiver.cancelled(&id), "收尾后取消标记要释放");
        // 握手 JSON 里的 ip:port 让接收端也把发送端登记进表
        assert!(receiver.device_at("127.0.0.1", send_port as i32).is_some(), "{:#?}", receiver.devices());

        // 超过 700 字节的消息走旧版 TCP 帧
        let text = "甲".repeat(800);
        sender.send_message("127.0.0.1", receive_port as i32, &text, false).expect("长消息走 TCP 旧式帧");
        assert!(wait_message(&receiver, &text), "接收端要能解密出原文");

        sender.shutdown();
        receiver.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(root);
    }

    /// 端到端：接收端要用户确认时，拒绝应当让两端都以失败收尾。
    #[test]
    fn a_refused_transfer_fails_on_both_sides() {
        let (receiver, receive_port) = serving("deny-recv", "uuid-deny-recv", false);
        let (sender, _) = serving("deny-send", "uuid-deny-send", true);
        sender.touch_device(Device {
            ip: "127.0.0.1".into(),
            port: receive_port as i32,
            uuid: "uuid-deny-recv".into(),
            data_version: DATA_VERSION,
            ..Default::default()
        });
        let dir = std::env::temp_dir().join("lanshare-e2e-deny");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();

        let infos = sender.send_files("127.0.0.1", receive_port as i32, &[dir.join("a.txt")]).expect("设备在线就能发");
        let id = infos[0].id.clone();
        // 接收端弹出确认框：文件名与总大小都要给 UI 看
        let mut offer = None;
        for _ in 0..100 {
            offer = receiver.take_events(Duration::from_millis(50)).into_iter().find_map(|event| match event {
                NetEvent::Receive(offer) => Some(offer),
                _ => None,
            });
            if offer.is_some() {
                break;
            }
        }
        let offer = offer.expect("关了自动接收就该等用户确认");
        assert_eq!(offer.names, vec!["a.txt".to_string()]);
        assert_eq!(offer.total, 5);
        receiver.resolve_receive(offer.key, false);
        assert!(wait_finish(&receiver, &id, false), "接收端要按失败收尾");
        assert!(wait_finish(&sender, &id, false), "发送端读到 1103 也要失败");
        let saved = receiver.config().save_path;
        assert!(!std::path::Path::new(&saved).join("a.txt").exists(), "拒绝了就不该落盘");

        sender.shutdown();
        receiver.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&saved);
    }

    /// 端到端：接收端留着半截分段时，重发要跳过已完成的字节并拼出完整文件。
    ///
    /// 这条测的是「发送端稳定 ID → 接收端偏移量表 → 发送端 seek 续推」整条链，
    /// 等价于真机上中途杀进程再重发的场景，只是把「杀进程」换成了预先写好分段。
    #[test]
    fn a_half_finished_part_resumes_over_the_real_stream() {
        let (receiver, receive_port) = serving("resume-recv", "uuid-resume-recv", true);
        let (sender, _) = serving("resume-send", "uuid-resume-send", true);
        let to = Device {
            name: "resume-recv".into(),
            ip: "127.0.0.1".into(),
            port: receive_port as i32,
            mode: device::MODE_WIN,
            uuid: "uuid-resume-recv".into(),
            data_version: DATA_VERSION,
            ..Default::default()
        };
        sender.touch_device(to.clone());

        let dir = std::env::temp_dir().join("lanshare-e2e-resume");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();

        // 用与 `send_files` 完全相同的方式取 ID：稳定 ID 是分段能被命中的前提
        let from = sender.pick_local("127.0.0.1").expect("测试里备好了环回网卡");
        let path = dir.join("a.txt");
        let mut items = to_items(&[path.clone()]);
        fsend5::prepare_ids(&mut items, &from, &to, true);
        let id = items[0].file_id.clone();
        let store = resume::ResumeStore::new(&receiver.config().save_path);
        std::fs::write(store.file_part(&id), b"123").expect("写入半截分段");

        let infos = sender.send_files("127.0.0.1", receive_port as i32, &[path]).expect("设备在线就能发");
        assert_eq!(infos[0].id, id, "重发同一条内容必须落在同一个 fileId 上");
        assert!(wait_finish(&sender, &id, true), "发送端要从断点推完");
        assert!(wait_finish(&receiver, &id, true), "接收端要收到剩下的两个字节");

        let saved = receiver.config().save_path;
        let root = std::path::Path::new(&saved);
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"12345", "拼接后不能被截断或重复");
        assert!(!store.file_part(&id).exists(), "续传完成后分段要被搬走");

        sender.shutdown();
        receiver.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(root);
    }
    /// 发出侧收尾必须落库成「已完成」：只广播不落库的话，重启后历史里就成了发送失败。
    #[test]
    fn a_successful_send_marks_the_history_row_done() {
        let engine = engine();
        let path = std::env::temp_dir().join(format!("lanshare-sent-done-{}-{}.db", std::process::id(), now_ms()));
        let _ = std::fs::remove_file(&path);
        *engine.history.lock().expect("历史库锁未被污染") = Some(HistoryDb::open(&path).unwrap());

        let device = Device { name: "手机".into(), uuid: "uuid-phone".into(), ..Default::default() };
        let info = TransferInfo {
            id: "s1".into(),
            device,
            name: "报错截图.png".into(),
            length: 5,
            is_dir: false,
            sending: true,
        };
        // 与 `send_files` 一致：开始时登记待播报表并落一行进度 0 的历史
        engine.note_active(&info);
        engine.note_file(&info, false, 0, r"C:\Shots\报错截图.png");
        engine.publish_progress(&info.id, 99);
        let started_at = engine.history_of("uuid-phone", 10)[0].time_stamp;

        // 发出侧的成功收尾只走 `publish_finish`（V4/V5/legacy 三条路都一样）
        engine.publish_finish(&info.id, true, r"C:\Shots\报错截图.png", "");

        let rows = engine.history_of("uuid-phone", 10);
        assert_eq!(rows.len(), 1, "收尾是原地改写，不能多出一行");
        assert!(rows[0].completed, "completed 落库为真，重启后才不会显示发送失败");
        assert_eq!(rows[0].progress, 100);
        assert_eq!(rows[0].file_path, r"C:\Shots\报错截图.png", "源路径要留住，重新发送才找得到原件");
        assert_eq!(rows[0].time_stamp, started_at, "收尾不能改时间戳，否则气泡会跳到会话末尾");

        *engine.history.lock().expect("历史库锁未被污染") = None;
        let _ = std::fs::remove_file(&path);
    }
}
