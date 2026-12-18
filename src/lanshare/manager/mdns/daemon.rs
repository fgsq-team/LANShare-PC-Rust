//! 通道主体：一个套接字 + 本机服务 + 已发现的实例，负责答人、收人、按租约收放设备。
//!
//! 状态机照安卓 `NsdDiscoverer`：PTR 只给出实例名，要等 SRV/TXT/A 凑齐才拼得出设备，所以
//! 先攒进 `entries`；解析出的设备置 `can_remove = false`，下线由「记录租约到期」与退出时的
//! good-bye 包负责，而不是 UDP 那条 20 秒心跳超时。

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use super::schema::{NAME_PREFIX_LOWER, RECORD_TTL, Service, build_device};
use super::transport::{PORT, multicast, pin_iface};
use super::wire::{Question, TYPE_A, TYPE_AAAA, TYPE_PTR, TYPE_SRV, TYPE_TXT, query_bytes, read_questions, read_records};
use crate::lanshare::manager::device::{Device, now_ms};
use crate::lanshare::manager::Engine;
use crate::utils::trace_log;

/// 主动查询周期。一石二鸟：既把别人问出来，也让对端收到本机记录、给它们的缓存续租。
const ANNOUNCE: Duration = Duration::from_secs(5);
/// 定期重报已发现设备刷新心跳，同安卓 `refreshTask` 的 15 秒。
const REFRESH: Duration = Duration::from_secs(15);
/// 租约上下界：太短会被一次丢包挤掉，太长会让已离线的设备赖着不走。
const LEASE_MIN: u32 = 30;
const LEASE_MAX: u32 = 120;
/// 单个数据报上限，与 UDP 通道取同一个保守值（mDNS 自身允许到 9000）。
pub(super) const MAX_DATAGRAM: usize = 4096;

/// 一个浏览到的服务实例。PTR 只给名字，SRV/TXT/A 到齐才拼得出设备，所以先攒着。
struct Entry {
    host: Option<String>,
    port: Option<u16>,
    address: Option<String>,
    txt: Vec<(String, String)>,
    /// 已上报的设备，下线时按它从在线表摘除。
    device: Option<Device>,
    /// 记录租约到期时刻，任何一条相关记录都会把它往后推。
    deadline: Instant,
}

/// 一条已凑齐地址与端口的实例：`(实例名, SRV 端口, IPv4, TXT)`。
type Resolved = (String, u16, String, Vec<(String, String)>);
/// mDNS 通道的工作状态：一个 socket、一份本机服务、一堆已发现的实例。
pub(super) struct Daemon {
    pub(super) socket: UdpSocket,
    pub(super) service: Service,
    /// 加进组播的网卡地址，第一块作为对外默认值。
    addrs: Vec<Ipv4Addr>,
    entries: BTreeMap<String, Entry>,
    /// 主机名 → IPv4。A 记录的属主是 SRV target 而不是实例名，且未必和 SRV 同包到达，
    /// 所以先攒着，凑齐两头再拼设备。
    hosts: BTreeMap<String, (String, Instant)>,
    next_poll: Instant,
    next_refresh: Instant,
}

impl Daemon {
    pub(super) fn new(socket: UdpSocket, service: Service, addrs: Vec<Ipv4Addr>) -> Self {
        Self {
            socket,
            service,
            addrs,
            entries: BTreeMap::new(),
            hosts: BTreeMap::new(),
            // 首轮立刻发查询，别让刚启动的一端干等 5 秒
            next_poll: Instant::now(),
            next_refresh: Instant::now() + REFRESH,
        }
    }

    /// 该回给对端哪个本机地址。多网卡时 A 记录写错子网，对方拿到也连不上，所以优先挑
    /// 与对端同网段的那块；挑不到就退回第一块加过组播的网卡。
    fn address_for(&self, engine: &Engine, peer: SocketAddr) -> Ipv4Addr {
        let fallback = self.addrs.first().copied().unwrap_or(Ipv4Addr::UNSPECIFIED);
        let std::net::IpAddr::V4(v4) = peer.ip() else { return fallback };
        // `pick_local` 本身就是「同网段优先，否则拿第一块」，和 TCP 连出去选的是同一块网卡
        let chosen = engine.pick_local(&v4.to_string()).and_then(|local| local.ip.parse::<Ipv4Addr>().ok());
        match chosen {
            // 只回真加过组播的网卡，否则等于把对方引到一条听不到 mDNS 的链路上
            Some(addr) if self.addrs.contains(&addr) => addr,
            _ => fallback,
        }
    }

    /// 收到一个数据报：源端口 5353 的查询要回答，其余都当应答收下。
    ///
    /// 「只从 5353 引入新实例」是关键那道闸：任意主机用临时端口单播一条伪造 PTR，
    /// 就能往在线表里塞设备，所以补全记录只对已经在跟进的实例开放。
    pub(super) fn on_datagram(&mut self, buf: &[u8], from: SocketAddr, engine: &Engine) {
        let native = from.port() == PORT;
        let questions = read_questions(buf);
        if native && !questions.is_empty() {
            self.answer(&questions, from, engine);
            return;
        }
        self.ingest(buf, engine, native);
    }

    fn answer(&mut self, questions: &[Question], from: SocketAddr, engine: &Engine) {
        let (ptr, instance, host, unicast) = self.service.wants(questions);
        if !(ptr || instance || host) {
            return;
        }
        if unicast || from.port() != PORT {
            let address = self.address_for(engine, from);
            let message = self.service.reply(ptr, instance, host, RECORD_TTL, address);
            self.send(&message, from);
            return;
        }
        self.broadcast_records(|iface| self.service.reply(ptr, instance, host, RECORD_TTL, iface));
    }

    /// 收下应答里的记录。
    fn ingest(&mut self, buf: &[u8], engine: &Engine, trusted: bool) {
        let mut fresh = Vec::new();
        for record in read_records(buf) {
            let deadline = Instant::now() + Duration::from_secs(u64::from(record.ttl.clamp(LEASE_MIN, LEASE_MAX)));
            match record.kind {
                TYPE_PTR => {
                    let name = record.target;
                    if name == self.service.instance_key || !name.starts_with(NAME_PREFIX_LOWER) || !name.ends_with(&self.service.regtype) {
                        continue;
                    }
                    // 单播来源只能补全已在跟进的实例，不能凭空引入新设备
                    if !trusted && !self.entries.contains_key(&name) {
                        continue;
                    }
                    let known = self.entries.contains_key(&name);
                    self.entries
                        .entry(name.clone())
                        .and_modify(|entry| entry.deadline = deadline)
                        .or_insert_with(|| Entry { host: None, port: None, address: None, txt: Vec::new(), device: None, deadline });
                    if !known {
                        fresh.push(name);
                    }
                }
                TYPE_SRV => {
                    let Some(entry) = self.entries.get_mut(&record.name) else { continue };
                    entry.host = Some(record.target);
                    entry.port = Some(record.port);
                    entry.deadline = deadline;
                }
                TYPE_TXT => {
                    let Some(entry) = self.entries.get_mut(&record.name) else { continue };
                    entry.txt = record.txt;
                    entry.deadline = deadline;
                }
                TYPE_A | TYPE_AAAA => {
                    if record.name == self.service.host {
                        continue;
                    }
                    // 只认先到的 IPv4：这应用传的是同网段文件，链路本地 IPv6 少了 `%网卡` 后缀
                    // 根本连不上（实测那台 WGR-W09 就是 fe80::），全局 IPv6 又常是临时地址。
                    // 更要紧的是 UDP 那条通道报的是 IPv4，这里再存一个 IPv6 就成了同一台手机两行。
                    let keep_ipv4 = record.kind != TYPE_A && self.hosts.get(&record.name).is_some_and(|(old, _)| !old.contains(':'));
                    if !keep_ipv4 {
                        self.hosts.insert(record.name, (record.address, deadline));
                    }
                }
                _ => {}
            }
        }
        // A 记录可能先到也可能后到，两头各对一遍，不指望它们同包。已经填成 IPv6 的也算没填好，
        // 后面 IPv4 到了要换回来——`hosts` 里存的就是按这个偏好挑的
        let filled: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.address.as_ref().is_none_or(|ip| ip.contains(':')))
            .filter_map(|(name, entry)| {
                let (address, _) = entry.host.as_ref().and_then(|host| self.hosts.get(host))?;
                Some((name.clone(), address.clone()))
            })
            .collect();
        for (name, address) in filled {
            if let Some(entry) = self.entries.get_mut(&name) {
                entry.address = Some(address);
            }
        }
        let asks: Vec<(String, Option<String>)> = fresh.iter().map(|name| (name.clone(), self.entries.get(name).and_then(|e| e.host.clone()))).collect();
        for (instance, host) in asks {
            let questions = self.service.resolve(&instance, host.as_deref());
            let packet = query_bytes(&questions);
            self.broadcast_records(|_| packet.clone());
        }
        self.settle(engine);
    }

    /// 凑齐地址与端口的实例落成设备。TXT 比 SRV 晚到一步也没关系：晚到那轮会重拼一次，
    /// 设备名与类型随即被 `touch_device` 覆盖上。
    fn settle(&mut self, engine: &Engine) {
        let ready: Vec<Resolved> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.port.is_some() && entry.address.is_some())
            .map(|(name, entry)| (name.clone(), entry.port.unwrap_or(0), entry.address.clone().unwrap_or_default(), entry.txt.clone()))
            .collect();
        for (name, port, address, txt) in ready {
            let Some(device) = build_device(&self.service, &name, port, &address, &txt) else { continue };
            if let Some(entry) = self.entries.get_mut(&name) {
                entry.device = Some(device.clone());
            }
            engine.touch_device(device);
        }
    }

    /// 定时动作：重播查询、刷新心跳、按租约摘除下线设备。
    pub(super) fn tick(&mut self, engine: &Engine) {
        let now = Instant::now();
        if now >= self.next_poll {
            self.next_poll = now + ANNOUNCE;
            let questions = self.service.poll();
            let packet = query_bytes(&questions);
            self.broadcast_records(|_| packet.clone());
        }
        if now >= self.next_refresh {
            self.next_refresh = now + REFRESH;
            // 重报已发现设备，同安卓 `refreshTask`：让在线表的时间戳保持新鲜
            for entry in self.entries.values() {
                let Some(device) = &entry.device else { continue };
                let mut fresh = device.clone();
                fresh.last_seen = now_ms();
                engine.touch_device(fresh);
            }
            // 只收到 PTR 却一直补不全的，趁机再问一次
            let incomplete: Vec<(String, Option<String>)> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.address.is_none() || entry.port.is_none())
                .map(|(name, entry)| (name.clone(), entry.host.clone()))
                .collect();
            for (instance, host) in incomplete {
                let questions = self.service.resolve(&instance, host.as_deref());
                let packet = query_bytes(&questions);
                self.broadcast_records(|_| packet.clone());
            }
        }
        self.expire(engine, now);
    }

    /// 租约到期的实例直接删，已上报过的顺带从在线表摘掉。安卓靠 `onServiceLost`，
    /// 对端不发 good-bye 时，这条就是唯一的下线途径。
    fn expire(&mut self, engine: &Engine, now: Instant) {
        self.hosts.retain(|_, (_, deadline)| *deadline > now);
        let gone: Vec<String> = self.entries.iter().filter(|(_, entry)| entry.deadline <= now).map(|(name, _)| name.clone()).collect();
        for name in gone {
            let Some(entry) = self.entries.remove(&name) else { continue };
            if let Some(device) = entry.device {
                engine.forget_device(&device);
            }
        }
    }

    /// 退出时广播 TTL=0 的同一组记录（RFC 6762 §10.1 的 good-bye），对端立刻摘除本机，
    /// 不用等满 120 秒租约。安卓端由 `NsdManager.unregisterService` 代劳，这里自己发。
    fn goodbye(&mut self) {
        self.broadcast_records(|iface| self.service.reply(true, false, false, 0, iface));
    }

    /// 往组播地址发一份带本机地址的包（应答与 good-bye）：每张加过组播的网卡各发一次，A 记录写
    /// 哪块网卡就必须从哪块网卡发出去——写错子网，对端拿到的地址根本连不上。
    ///
    /// 非 Windows 钉不住出口（见 `pin_iface`），从同一块网卡重复发只是刷流量，所以只发第一块。
    fn broadcast_records(&self, build: impl Fn(Ipv4Addr) -> Vec<u8>) {
        let to = multicast();
        let chosen: &[Ipv4Addr] = if cfg!(windows) { &self.addrs } else { &self.addrs[..1] };
        for iface in chosen {
            pin_iface(&self.socket, *iface);
            self.send(&build(*iface), to);
        }
    }

    fn send(&self, buf: &[u8], to: SocketAddr) {
        if let Err(error) = self.socket.send_to(buf, to) {
            trace_log::trace(&format!("mDNS 发往 {to} 失败: {error}"));
        }
    }
}

pub(super) fn run(engine: &Engine, socket: UdpSocket, service: Service, addrs: Vec<Ipv4Addr>) {
    let mut daemon = Daemon::new(socket, service, addrs);
    let mut buffer = vec![0u8; MAX_DATAGRAM];
    while engine.is_running() && engine.mdns_channel_on() {
        daemon.tick(engine);
        match daemon.socket.recv_from(&mut buffer) {
            Ok((size, from)) => daemon.on_datagram(&buffer[..size], from, engine),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            // 套接字出错或被关，这条通道就到此为止
            Err(_) => break,
        }
    }
    daemon.goodbye();
    // 本通道发现的设备 `can_remove == false`，不主动摘就会永远赖在在线列表里
    for entry in daemon.entries.values() {
        if let Some(device) = &entry.device {
            engine.forget_device(device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{idle_daemon, phone_packet, phone_v6_packet, service};
    use super::super::wire::{Message, TYPE_PTR, name_rdata};
    use super::*;
    use crate::lanshare::config::Config;
    use crate::lanshare::manager::device::MODE_ANDROID;
    use std::net::Ipv6Addr;

    /// AAAA 先到也得让位给后来的 A：同网段传输靠 IPv4，UDP 那条通道报的也是 IPv4，
    /// 留着 IPv6 就成了同一台手机两行，而设备表按 uuid 去重时「新键覆盖旧键」会把能用的那条踢掉。
    #[test]
    fn a_record_pushes_the_ipv6_out_of_the_way() {
        let engine = Engine::for_test(Config::default());
        let mut daemon = idle_daemon();
        let link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x9022, 0xa3ff, 0xfe45, 0x97e3);
        daemon.ingest(&phone_v6_packet("ffee", link_local), &engine, true);
        let rows = engine.devices();
        assert_eq!(rows.len(), 1, "只有 AAAA 时也该先落一条，别等满 120 秒");
        assert!(rows[0].ip.contains(':'), "此时只认识 IPv6：{}", rows[0].ip);
        daemon.ingest(&phone_packet("ffee", "MI%2010", "10.0.0.9", 5856, MODE_ANDROID), &engine, true);
        let merged = engine.devices();
        assert_eq!(merged.len(), 1, "补上 A 记录后仍然只该有一条");
        assert_eq!(merged[0].ip, "10.0.0.9");
        assert_eq!(merged[0].name, "MI 10");
    }
    #[test]
    fn foreign_service_and_self_are_not_ingested() {
        let service = service();
        // 别的服务类型：名字压根不带我们的后缀
        let mut other = Message::default();
        other.push("_printer._tcp.local", TYPE_PTR, 120, &name_rdata("x._printer._tcp.local"), true);
        let records = read_records(&other.build());
        assert_eq!(records.len(), 1);
        assert!(!records[0].target.ends_with(&service.regtype), "打印机不该被当成 LANShare");
        // 自己的实例名会进同一条判定分支，被排除掉
        let mut mine = Message::default();
        mine.push(&service.regtype, TYPE_PTR, 120, &name_rdata(&service.instance), true);
        let records = read_records(&mine.build());
        assert_eq!(records[0].target, service.instance_key);
    }
}
