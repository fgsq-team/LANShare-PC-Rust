//! 单元测试共用的造包工具，只在 `cfg(test)` 下编译：一份本机服务、几份模拟对端的应答。

use std::net::{Ipv4Addr, Ipv6Addr, UdpSocket};

use super::daemon::Daemon;
use super::schema::{Service, LOCAL_SUFFIX, NAME_PREFIX};
use super::wire::{Message, TYPE_A, TYPE_AAAA, TYPE_PTR, TYPE_SRV, TYPE_TXT, name_rdata, srv_rdata, txt_rdata};
use crate::lanshare::config::Config;

/// 测试里当本机网卡用。`Service` 自己不存地址，回哪个地址是发的时候定的。
pub(super) const HERE: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 7);

pub(super) fn service() -> Service {
    let config = Config {
        unique_uuid: "a1b2c3d4".to_string(),
        client_name: "小张的电脑".to_string(),
        tcp_port: 5856,
        ..Default::default()
    };
    Service::new(&config)
}

/// 造一份对端应答，模拟安卓 NSD 回的「PTR + SRV + TXT + A」记录包。
pub(super) fn phone_packet(uuid: &str, name: &str, ip: &str, port: u16, mode: i32) -> Vec<u8> {
    let ours = service();
    let instance = format!("{NAME_PREFIX}{uuid}.{}", ours.regtype);
    let host = format!("mi10{LOCAL_SUFFIX}");
    let octets: Vec<u8> = ip.split('.').map(|part| part.parse::<u8>().unwrap_or(0)).collect();
    let mode = mode.to_string();
    let mut message = Message::default();
    message.push(&ours.regtype, TYPE_PTR, 120, &name_rdata(&instance), true);
    message.push(&instance, TYPE_SRV, 120, &srv_rdata(port, &host), false);
    message.push(&instance, TYPE_TXT, 120, &txt_rdata(&[("uuid", uuid), ("name", name), ("ver", "5"), ("mode", &mode)]), false);
    message.push(&host, TYPE_A, 120, &octets, false);
    message.build()
}

/// 同一台手机只发 AAAA 的版本——真机两条都发，先后顺序还不定（实测那台 WGR-W09 只给了 fe80::）。
pub(super) fn phone_v6_packet(uuid: &str, addr: Ipv6Addr) -> Vec<u8> {
    let ours = service();
    let instance = format!("{NAME_PREFIX}{uuid}.{}", ours.regtype);
    let host = format!("mi10{LOCAL_SUFFIX}");
    let mut message = Message::default();
    message.push(&ours.regtype, TYPE_PTR, 120, &name_rdata(&instance), true);
    message.push(&instance, TYPE_SRV, 120, &srv_rdata(5856, &host), false);
    message.push(&instance, TYPE_TXT, 120, &txt_rdata(&[("uuid", uuid), ("name", "MI%2010"), ("ver", "5"), ("mode", "1")]), false);
    message.push(&host, TYPE_AAAA, 120, &addr.octets(), false);
    message.build()
}

/// `Daemon` 非得带个套接字，绑个回环临时端口就行——这组用例只喂包，既不收也不发。
pub(super) fn idle_daemon() -> Daemon {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("回环临时端口总绑得上");
    Daemon::new(socket, service(), vec![HERE])
}
