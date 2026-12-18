//! mDNS / DNS-SD 设备发现通道，对应安卓端 `service/discovery/NsdDiscoverer.java`。
//!
//! 安卓走系统 `NsdManager`，桌面端没有可依赖的系统 API（Windows 上要么装 Bonjour、要么
//! 引库），所以这里按 RFC 6762/6763 自己收发：组播 `224.0.0.251:5353`，服务类型
//! `_lanshare._tcp`，实例名 `LANShare-<uuid>`，TXT 四个键 `uuid`/`name`/`ver`/`mode`
//! 与安卓端一字不差，两端因此能互相发现。
//!
//! 生命周期也照安卓：解析出的设备置 `can_remove = false`，不参与 UDP 那条 20 秒心跳超时
//! 清理，改由「记录租约到期」（RFC 6762 §10）与退出时的 TTL=0 good-bye 包下线。
//!
//! Windows 上还有一道必须先跨过去的坎：5353 早被系统应答器、Chrome、QQ 等一大把程序用
//! `SO_REUSEADDR` 共享着，而 std 建 UDP 套接字不设该选项，裸绑直接 10048。所以套接字自己用
//! WinSock 建，见 `transport::shared_bind`。
//!
//! 只做 IPv4：`std::net::UdpSocket` 加组播在三个平台上都以本机 IPv4 地址为参数，而链路本地
//! IPv6 还要另取接口索引并处理 `%scope`（安卓端为此专门把它剥掉）。同网段文件传输用 IPv4
//! 已经够用，为了这点场景引入 `socket2`/`if-addrs` 不值。
//!
//! 文件分工：`wire` 只管 DNS 报文怎么读怎么写，`schema` 只管 LANShare 这套服务描述与还原，
//! `transport` 只管套接字（共享绑定、加组播、钉出口），`daemon` 是收发节奏与在线表的联动，
//! 本文件只做装配。

mod daemon;
#[cfg(test)]
mod fixture;
mod schema;
mod transport;
mod wire;

use std::sync::Arc;
use std::thread::JoinHandle;

use crate::lanshare::manager::Engine;
use crate::utils::trace_log;

/// 拉起 mDNS 通道。端口被占（Windows 上常见是 Bonjour 独占 5353）或者一块能加组播的网卡都没有，
/// 就返回空线程表，UDP 广播通道照常工作——两条本来就是并行的。
pub fn spawn(engine: Arc<Engine>) -> Vec<JoinHandle<()>> {
    let (socket, addrs) = match transport::bind(&engine) {
        Ok(bound) => bound,
        Err(reason) => {
            trace_log::trace(&format!("mDNS 通道未启用：{reason}"));
            return Vec::new();
        }
    };
    let service = schema::Service::new(&engine.config());
    let worker = Arc::clone(&engine);
    vec![std::thread::spawn(move || daemon::run(&worker, socket, service, addrs))]
}

#[cfg(test)]
mod tests {
    use super::daemon::{Daemon, MAX_DATAGRAM};
    use super::schema::Service;
    use super::transport::bind;
    use crate::lanshare::config::Config;
    use crate::lanshare::manager::Engine;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 真机探针，不进常规回归：`cargo test --lib manager::mdns::tests::probe_binds_5353 -- --ignored --nocapture`
    ///
    /// 要验的是两件在单元测试里看不到的事：一是 Windows 自带的 mDNS 应答器会不会独占 5353
    /// 让我们根本绑不上（绑不上则整条通道自动缺席，只剩 UDP 广播）；二是同网段的手机能不能真被
    /// 发现。`LANSHARE_MDNS_SECONDS` 可调观察时长，默认 15 秒。
    #[test]
    #[ignore]
    fn probe_binds_5353_and_discovers_peers() {
        let seconds = std::env::var("LANSHARE_MDNS_SECONDS").ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(15);
        let config = Config {
            save_path: std::env::temp_dir().join(format!("lanshare-mdns-{}", std::process::id())).to_string_lossy().into_owned(),
            unique_uuid: "probe-uuid".to_string(),
            client_name: "探针电脑".to_string(),
            tcp_port: 5856,
            ..Default::default()
        };
        let engine = Arc::new(Engine::for_test(config));
        engine.refresh_local();
        let (socket, addrs) = bind(&engine).expect("这台机器绑不住 5353 或加不了组播，mDNS 通道上不了");
        let mut daemon = Daemon::new(socket, Service::new(&engine.config()), addrs.clone());
        println!("probe 绑住 5353 · 加组播网卡 {addrs:?} · 注册名 {}", daemon.service.instance);
        let mut buffer = vec![0u8; MAX_DATAGRAM];
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut packets = 0usize;
        while Instant::now() < deadline {
            daemon.tick(&engine);
            if let Ok((size, from)) = daemon.socket.recv_from(&mut buffer) {
                packets += 1;
                daemon.on_datagram(&buffer[..size], from, &engine);
            }
        }
        let found = engine.devices();
        println!("probe {seconds}s 收到 {packets} 个数据报 · 发现 {} 台：{found:?}", found.len());
        assert!(packets > 0, "连自己回的包都收不到，说明组播没通");
    }
}
