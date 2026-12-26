//! 套接字层：在人家的 5353 底下共享绑定、逐块网卡加入组播、把组播出口钉到指定网卡。
//!
//! 这三件事 std 都办不到或者办得不一样，是这个模块存在的唯一理由；报文本身在 `wire` / `schema`，
//! 收发节奏在 `daemon`。

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

use crate::lanshare::manager::Engine;
use crate::utils::trace_log;

/// mDNS 组播地址与端口（RFC 6762 §3）。
pub(super) const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub(super) const PORT: u16 = 5353;
/// 读包轮询周期，与 UDP 通道同值：让线程定时回来查停止标志。
const POLL: Duration = Duration::from_millis(300);

/// 组播目的地，应答与查询都发到这里。
pub(super) fn multicast() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(GROUP, PORT))
}


/// 把组播出口钉到某块网卡（`IP_MULTICAST_IF`，值是 4 字节网络序 in_addr）。
///
/// std 没有这个开关（只有 `join_multicast_v4` 和 `set_multicast_ttl_v4`，钉出口要 `socket2`），
/// 但 Windows 上句柄本来就是我们裸建的，`AsRawSocket` 取回来调一次即可。不钉的实测后果：三块网卡
/// 的机器上组播全从 VMware 的 172.16.229.1 出去，真 LAN 10.0.0.2 上的手机一个字都收不到。
#[cfg(windows)]
pub(super) fn pin_iface(socket: &UdpSocket, iface: Ipv4Addr) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{IPPROTO_IP, IP_MULTICAST_IF, SOCKET, setsockopt};
    let raw = SOCKET(socket.as_raw_socket() as usize);
    if unsafe { setsockopt(raw, IPPROTO_IP.0, IP_MULTICAST_IF, Some(&iface.octets())) } != 0 {
        trace_log::trace(&format!("mDNS 把出口钉到 {iface} 失败: {}", std::io::Error::last_os_error()));
    }
}

/// Linux 用 `IP_MULTICAST_IF`（socket2 的 `set_multicast_if_v4`）把出口钉到指定网卡，
/// 与 Windows 同一语义：多网卡机器上不钉就会从默认路由那块出去，别的子网收不到。
#[cfg(target_os = "linux")]
pub(super) fn pin_iface(socket: &UdpSocket, iface: Ipv4Addr) {
    use socket2::SockRef;
    if let Err(error) = SockRef::from(socket).set_multicast_if_v4(&iface) {
        trace_log::trace(&format!("mDNS 把出口钉到 {iface} 失败: {error}"));
    }
}

/// 非 Windows、非 Linux 没有可裸调的选项，只能让路由表挑出口网卡。
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn pin_iface(_socket: &UdpSocket, _iface: Ipv4Addr) {}
/// 建一个能与别人共用 5353 的 UDP 套接字。
///
/// Windows 上必须裸调 WinSock，实测本机（`netstat -ano -p UDP`）有 svchost（系统 mDNS 应答器）、
/// chrome、msedge、QQ、百度网盘、NVIDIA Overlay、adb、Qoder 共 10 个进程各以 `SO_REUSEADDR`
/// 占着 5353。而 std 只在 `TcpListener::bind` 里设这个选项（还明确跳过 Windows，见 std
/// `sys/net/connection/socket/mod.rs` 的 `#[cfg(not(windows))]`），UDP 走裸 `bind`，于是
/// `UdpSocket::bind(0.0.0.0:5353)` 直接吃 10048「每个套接字地址只允许使用一次」——整条通道白写。
///
/// 自己设完 `SO_REUSEADDR` 再绑就能共存，且 Windows 会把组播包发给**每一个**加入该组的套接字，
/// 既不抢别人的流量，也收得到别人的应答。代价是别人的单播流量只会投递给其中一个套接字，所以本
/// 模块的查询一律不带 QU 位（见 `Service::resolve`），让应答从组播回来。
///
/// 句柄所有权交给 `from_raw_socket`，std 负责 `closesocket`；绑定失败的路径自己收尾，不漏内核对象。
#[cfg(windows)]
pub(super) fn shared_bind() -> Result<UdpSocket, String> {
    use std::os::windows::io::FromRawSocket;
    use windows::Win32::Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, INADDR_ANY, IPPROTO_UDP, SOL_SOCKET, SO_REUSEADDR, SOCKADDR_IN, SOCK_DGRAM, WSADATA, WSAStartup, bind as win_bind,
        closesocket, htons, setsockopt, socket,
    };

    unsafe {
        let mut data: WSADATA = core::mem::zeroed();
        if WSAStartup(0x0202, &mut data) != 0 {
            return Err("初始化 WinSock 失败".to_string());
        }
        let raw = socket(AF_INET.0 as i32, SOCK_DGRAM, IPPROTO_UDP.0).map_err(|error| format!("创建套接字失败：{error}"))?;
        let wildcard = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: htons(PORT),
            sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: INADDR_ANY } },
            sin_zero: [0; 8],
        };
        let ready = setsockopt(raw, SOL_SOCKET, SO_REUSEADDR, Some(&1i32.to_ne_bytes())) == 0
            && win_bind(raw, (&wildcard as *const SOCKADDR_IN).cast(), size_of::<SOCKADDR_IN>() as i32) == 0;
        if !ready {
            let error = std::io::Error::last_os_error();
            let _ = closesocket(raw);
            return Err(format!("共享绑定 5353 失败：{error}"));
        }
        // 这里刻意不留 `SOCKET` 的第二个持有者：下面一旦成功，关闭责任就转到 std 身上
        Ok(FromRawSocket::from_raw_socket(raw.0 as u64))
    }
}

/// Linux 桌面上 5353 几乎总有主：avahi-daemon（Ubuntu/Fedora 桌面默认装）和
/// systemd-resolved 都开着 mDNS 应答器，且都以 `SO_REUSEADDR`（有的还带 `SO_REUSEPORT`）
/// 绑在 `0.0.0.0:5353`。std 的 `UdpSocket::bind` 不给 UDP 设复用选项，裸绑直接
/// `EADDRINUSE`，于是整条 mDNS 通道在桌面发行版上默默缺席（只剩 UDP 广播那条腿）。
///
/// 这里自己用 socket2 建套接字，绑之前先开 `SO_REUSEADDR` 与 `SO_REUSEPORT`；Linux 会把
/// 组播包复制给所有加入该组的套接字，既不影响 avahi，也能收到对端的组播查询与应答。
/// （单播包只会落到其中一个套接字，所以本模块的查询一律不带 QU 位，见 `schema::Service::resolve`。）
#[cfg(target_os = "linux")]
pub(super) fn shared_bind() -> Result<UdpSocket, String> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|error| format!("创建 UDP 套接字失败：{error}"))?;
    socket.set_reuse_address(true).map_err(|error| format!("设置 SO_REUSEADDR 失败：{error}"))?;
    // SO_REUSEPORT 在部分老内核/容器里可能不支持，失败不致命：只要两边都开了 REUSEADDR，
    // Linux 的 UDP 共享绑定就成立（实测 avahi 在场时单开 REUSEADDR 也能绑上）。
    let _ = socket.set_reuse_port(true);
    let target: SocketAddr = (Ipv4Addr::UNSPECIFIED, PORT).into();
    socket.bind(&SockAddr::from(target)).map_err(|error| format!("共享绑定 5353 失败：{error}"))?;
    Ok(socket.into())
}

/// 其余 Unix（macOS 等）仍只能指望 5353 空着：mDNSResponder 同样用 `SO_REUSEADDR` 共享该端口，
/// 而 std 不给 UDP 设这个选项。要在它手底下共存得自己写 `sockaddr_in` 的 FFI（BSD 多一个
/// `sin_len` 字节，与 Linux 布局不同），本机没有对应平台可验证，所以先不猜——绑不上就退回
/// UDP 广播那条通道，功能面与加 mDNS 之前一致。
#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn shared_bind() -> Result<UdpSocket, String> {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)).map_err(|error| format!("绑定 5353 失败：{error}"))
}

/// 绑 5353 后**逐块**网卡加入组播，收齐所有加成功的接口。
///
/// 入向每张网卡都收得到；出向上 Windows 会把组播出口一块块钉过去（见 `pin_iface`），
/// 其余平台只能交给默认路由，那块网卡之外的子网就靠「对端自己也在周期浏览」被双向发现。
pub(super) fn bind(engine: &Engine) -> Result<(UdpSocket, Vec<Ipv4Addr>), String> {
    let socket = shared_bind()?;
    socket.set_read_timeout(Some(POLL)).map_err(|error| format!("设置读超时失败：{error}"))?;
    socket.set_write_timeout(Some(POLL)).map_err(|error| format!("设置写超时失败：{error}"))?;
    // RFC 6762 §11.1 要求 mDNS 的包一律以 IP TTL 255 发出。抓包实测这台网络里每个应答器
    // （三部安卓、Windows 自带的 mDNS）都是 255，而 std 组播默认只有 1——我们发出去的包
    // 手机收到了却完全不解析，先把这条对齐。
    socket.set_multicast_ttl_v4(255).map_err(|error| format!("设置组播 TTL 失败：{error}"))?;
    socket.set_ttl(255).map_err(|error| format!("设置单播 TTL 失败：{error}"))?;
    let mut addrs = Vec::new();
    let mut reason = String::from("没有可用的 IPv4 网卡");
    for local in engine.local_devices() {
        let Ok(iface) = local.ip.parse::<Ipv4Addr>() else { continue };
        match socket.join_multicast_v4(&GROUP, &iface) {
            Ok(()) => addrs.push(iface),
            Err(error) => reason = format!("加组播失败（网卡 {}）：{error}", local.name),
        }
    }
    if addrs.is_empty() {
        return Err(reason);
    }
    Ok((socket, addrs))
}
