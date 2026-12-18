//! LANShare 自己的 DNS-SD 约定：本机对外通告的那份记录，以及把对端记录还原成设备的规则。
//!
//! 字段全部照安卓端 `NsdDiscoverer.java` 的 `doRegister` / `handleResolved`：服务类型
//! `_lanshare._tcp`、实例名 `LANShare-<uuid>`、TXT 四键 `uuid`/`name`/`ver`/`mode`，设备名走
//! URL 编码（中文名靠它），两端写的和读的必须是同一套，否则谁都认不出谁。
//!
//! `Service` 这边只描述本机通告什么，不碰套接字也不碰在线表；`build_device` 则是反方向。

use std::net::Ipv4Addr;

use super::super::device::{Device, MODE_UNKNOWN, now_ms};
use super::super::proto::DATA_VERSION;
use super::wire::{Message, Question, TYPE_A, TYPE_ANY, TYPE_PTR, TYPE_SRV, TYPE_TXT, name_rdata, srv_rdata, txt_rdata};
use crate::lanshare::config::Config;

/// 服务类型，与安卓端 `SERVICE_TYPE` 完全一致；`.local` 由 NsdManager 自动补，这里自己补。
pub(super) const SERVICE_TYPE: &str = "_lanshare._tcp";
pub(super) const LOCAL_SUFFIX: &str = ".local";
/// 实例名前缀。发出的一方保留原大小写（安卓端 `onServiceFound` 按 `startsWith("LANShare-")`
/// 过滤），比对的一方一律小写，见 `NAME_PREFIX_LOWER`。
pub(super) const NAME_PREFIX: &str = "LANShare-";
const KEY_UUID: &str = "uuid";
const KEY_NAME: &str = "name";
const KEY_VER: &str = "ver";
const KEY_MODE: &str = "mode";

/// 本机记录的 TTL，对端按它算租约。
pub(super) const RECORD_TTL: u32 = 120;

/// 本机在 TXT `mode` 字段里的设备类型，取值与安卓 `Device.WINDOWS/LINUX/MAC_OS` 对齐。
#[cfg(windows)]
const SELF_MODE: i32 = super::super::device::MODE_WIN;
#[cfg(target_os = "macos")]
const SELF_MODE: i32 = super::super::device::MODE_MAC;
#[cfg(not(any(windows, target_os = "macos")))]
const SELF_MODE: i32 = super::super::device::MODE_LINUX;

/// 域名比对用的统一形态。DNS 名大小写不敏感（RFC 4343），而解出来的名字已转小写，
/// 所以凡是要和「收到的名字」比对的常量都得备一份小写。
pub(super) const NAME_PREFIX_LOWER: &str = "lanshare-";

/// 本机注册出去的 DNS-SD 服务，应答与 good-bye 都从它生成。
///
/// 这里**不存**要广播的 IP：多网卡机器上该回哪个地址取决于问的人在哪张网，所以由调用方
/// 按对端挑一份传进 `reply`，写死一份反而会把对端引到连不通的那块网卡上。
pub(super) struct Service {
    /// 实例全名，保留原大小写用于发出，如 `LANShare-xxxx._lanshare._tcp.local`。
    pub(super) instance: String,
    /// `instance` 的小写形态，用于和收到的名字比对。
    pub(super) instance_key: String,
    pub(super) regtype: String,
    /// 主机名（完整域名，已小写），作 SRV target。
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) uuid: String,
    txt: Vec<u8>,
}

impl Service {
    /// 字段照安卓 `doRegister`：uuid、URL 编码过的设备名、协议版本、设备类型。
    pub(super) fn new(config: &Config) -> Self {
        let uuid = config.unique_uuid.clone();
        let regtype = format!("{SERVICE_TYPE}{LOCAL_SUFFIX}");
        let instance = format!("{NAME_PREFIX}{uuid}.{regtype}");
        let txt = txt_rdata(&[
            (KEY_UUID, &uuid),
            (KEY_NAME, &crate::web::server::http::percent_encode(&config.client_name)),
            (KEY_VER, &DATA_VERSION.to_string()),
            (KEY_MODE, &SELF_MODE.to_string()),
        ]);
        Self {
            instance_key: instance.to_ascii_lowercase(),
            instance,
            regtype,
            host: host_name(&config.client_name),
            port: clamp_port(config.tcp_port),
            uuid,
            txt,
        }
    }

    /// 周期查询：问服务类型把别人问出来，顺带问自己的实例名与主机名——别人答不了，
    /// 但**本机自己**会照规则再组播一份应答，等于每 5 秒向全网重播记录给对端缓存续租。
    /// 这份查询从每块网卡各发一次（`broadcast_records`），不然多网卡机器上只有一个子网收得到。
    pub(super) fn poll(&self) -> Vec<Question> {
        vec![
            Question { name: self.regtype.clone(), kind: TYPE_PTR, unicast: false },
            Question { name: self.instance.clone(), kind: TYPE_SRV, unicast: false },
            Question { name: self.instance.clone(), kind: TYPE_TXT, unicast: false },
            Question { name: self.host.clone(), kind: TYPE_A, unicast: false },
        ]
    }

    /// 对某个实例补查 SRV/TXT/A。主机名要等 SRV 到手才知道，没查到就先别问 A。
    ///
    /// 一律不带 QU 位（宁可多一份组播流量）：5353 在本机是和别的程序共享的，而 Windows 对共享
    /// 端口上的**单播**包只投递给其中一个套接字，单播应答有概率被 Chrome 它们收走，我们这边
    /// 就永远凑不齐一台设备。走组播则每个加入该组的套接字都能收到一份。
    pub(super) fn resolve(&self, instance: &str, host: Option<&str>) -> Vec<Question> {
        let mut out = vec![
            Question { name: instance.to_string(), kind: TYPE_SRV, unicast: false },
            Question { name: instance.to_string(), kind: TYPE_TXT, unicast: false },
        ];
        if let Some(name) = host {
            out.push(Question { name: name.to_string(), kind: TYPE_A, unicast: false });
        }
        out
    }

    /// 一组查询问到本机记录的哪几样，返回 `(服务类型, 实例, 主机名, 是否单播回)`。
    ///
    /// 名字比对全走小写形态：解出来的域名已统一小写，而本机发出去的实例名保留安卓认的
    /// 大小写，两者直接相等永远对不上。非 5353 端口来的查询（老式解析器）也只能单播回。
    pub(super) fn wants(&self, questions: &[Question]) -> (bool, bool, bool, bool) {
        let mut ptr = false;
        let mut instance = false;
        let mut host = false;
        let mut unicast = false;
        for question in questions {
            unicast |= question.unicast;
            let all = question.kind == TYPE_ANY;
            if (all || question.kind == TYPE_PTR) && question.name == self.regtype {
                ptr = true;
            }
            if question.name == self.instance_key {
                instance = true;
            }
            if (all || question.kind == TYPE_A) && question.name == self.host {
                host = true;
            }
        }
        (ptr, instance, host, unicast)
    }

    /// 生成一份应答。问到服务类型回 PTR，问到实例回 SRV+TXT，问到主机名回 A，
    /// 其余记录按 DNS-SD 习惯放进附加段，让对端一个包就能凑齐一台设备。
    ///
    /// 域名不做压缩：这些包最多四条记录、三百来字节，离 512 的保守上限还有余量，
    /// 换来的是不必维护「偏移表」——那正是最容易写出越界的地方。
    pub(super) fn reply(&self, want_ptr: bool, want_instance: bool, want_host: bool, ttl: u32, address: Ipv4Addr) -> Vec<u8> {
        let mut message = Message::default();
        let srv = srv_rdata(self.port, &self.host);
        let a = address.octets().to_vec();
        if want_ptr {
            message.push_shared(&self.regtype, TYPE_PTR, ttl, &name_rdata(&self.instance), true);
            message.push(&self.instance, TYPE_SRV, ttl, &srv, false);
            message.push(&self.instance, TYPE_TXT, ttl, &self.txt, false);
            message.push(&self.host, TYPE_A, ttl, &a, false);
            return message.build();
        }
        if want_instance {
            message.push(&self.instance, TYPE_SRV, ttl, &srv, true);
            message.push(&self.instance, TYPE_TXT, ttl, &self.txt, true);
            message.push(&self.host, TYPE_A, ttl, &a, false);
            message.push_shared(&self.regtype, TYPE_PTR, ttl, &name_rdata(&self.instance), false);
            return message.build();
        }
        if want_host {
            message.push(&self.host, TYPE_A, ttl, &a, true);
        }
        message.build()
    }
}

/// 由设备名推一个纯 ASCII 的主机名。安卓端这活儿是系统给的，桌面端只能自造，
/// 而 DNS 标签放非 ASCII 会踩到各家不同的编码实现，所以只留字母数字，其余换成 `-`。
fn host_name(client: &str) -> String {
    let cleaned: String = client
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '-' })
        .collect();
    let base = cleaned.trim_matches('-');
    let base = if base.is_empty() { "lanshare" } else { base };
    format!("{base}{LOCAL_SUFFIX}")
}

fn clamp_port(port: i32) -> u16 {
    port.clamp(0, i32::from(u16::MAX)) as u16
}

/// 取 TXT 里某个键的值（键名解出来时已统一小写）。
fn txt_value<'a>(txt: &'a [(String, String)], key: &str) -> Option<&'a str> {
    txt.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
}

fn txt_int(txt: &[(String, String)], key: &str, default: i32) -> i32 {
    txt_value(txt, key).and_then(|value| value.trim().parse::<i32>().ok()).unwrap_or(default)
}

/// 从实例名里取 uuid：`LANShare-<uuid>._lanshare._tcp.local`。两种大小写的前缀都认，
/// 因为解出来的名字已统一小写，而测试里手写的名字保留原样。
fn instance_uuid(instance: &str) -> Option<&str> {
    let tail = instance.strip_prefix(NAME_PREFIX_LOWER).or_else(|| instance.strip_prefix(NAME_PREFIX))?;
    tail.split('.').next().filter(|value| !value.is_empty())
}

/// 把攒齐的实例拼成设备，取值规则照安卓 `handleResolved`：uuid 优先读 TXT，老版本没有 TXT
/// 时退回实例名前缀后面那段；和本机同 uuid 的一律丢掉（那是自己）。
pub(super) fn build_device(service: &Service, instance: &str, port: u16, address: &str, txt: &[(String, String)]) -> Option<Device> {
    let uuid = match txt_value(txt, KEY_UUID).filter(|value| !value.is_empty()) {
        Some(value) => value.to_string(),
        None => instance_uuid(instance)?.to_string(),
    };
    if uuid == service.uuid {
        return None;
    }
    let name = match txt_value(txt, KEY_NAME) {
        Some(value) => url_decode(value),
        None => String::from("LANShare"),
    };
    Some(Device {
        name: if name.is_empty() { String::from("LANShare") } else { name },
        ip: address.to_string(),
        // 端口取 SRV，为 0 时退回本机 TCP 端口——和安卓那行三元一个意思
        port: if port > 0 { i32::from(port) } else { i32::from(service.port) },
        mode: txt_int(txt, KEY_MODE, MODE_UNKNOWN),
        data_version: txt_int(txt, KEY_VER, DATA_VERSION),
        uuid,
        // mDNS 设备由本通道负责下线，不能被 UDP 的 20 秒心跳超时连带清掉
        can_remove: false,
        last_seen: now_ms(),
        ..Default::default()
    })
}

/// 单字符的十六进制值，`%XX` 转字节要用。
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 反 URL 编码，和安卓 `URLEncoder`/`URLDecoder`（UTF-8）配对：`+` 是空格，`%XX` 是一个字节，
/// 认不出来的原样留着。设备名靠这条通道传中文，解错了就成了乱码。
fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let step = if byte == b'+' {
            out.push(b' ');
            1
        } else if byte == b'%' && index + 2 < bytes.len() {
            match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high << 4 | low);
                    3
                }
                _ => {
                    out.push(byte);
                    1
                }
            }
        } else {
            out.push(byte);
            1
        };
        index += step;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{phone_packet, service, HERE};
    use super::super::wire::{query_bytes, read_questions, read_records};
    use super::*;
    use crate::lanshare::manager::device::{MODE_ANDROID, MODE_WIN};

    #[test]
    fn reply_advertises_the_android_schema() {
        let service = service();
        let records = read_records(&service.reply(true, false, false, RECORD_TTL, HERE));
        let kinds: Vec<u16> = records.iter().map(|record| record.kind).collect();
        assert_eq!(kinds, vec![TYPE_PTR, TYPE_SRV, TYPE_TXT, TYPE_A], "对端一个包就该拿到全部四样");
        assert_eq!(records[0].name, "_lanshare._tcp.local");
        assert_eq!(records[0].target, "lanshare-a1b2c3d4._lanshare._tcp.local");
        assert_eq!(records[1].port, 5856);
        assert_eq!(records[1].target, "lanshare.local", "设备名不是 ASCII 时主机名退化成兜底值");
        assert_eq!(txt_value(&records[2].txt, KEY_UUID), Some("a1b2c3d4"));
        assert_eq!(txt_value(&records[2].txt, KEY_VER), Some("5"));
        assert_eq!(txt_value(&records[2].txt, KEY_MODE), Some(MODE_WIN.to_string().as_str()));
        assert_eq!(records[3].address, "192.168.1.7");
    }

    /// 收到的域名是小写，本机名保留原大小写，比对必须走 `instance_key`——这条一旦写错，
    /// PC 就答不了手机的 resolve 查询，手机永远拿不到 PC 的端口。
    #[test]
    fn lowercase_query_matches_the_mixed_case_registration() {
        let service = service();
        assert!(service.instance.starts_with(NAME_PREFIX), "发出去的名字要保留安卓认的大小写");
        assert_ne!(service.instance, service.instance_key);
        let questions = [
            Question { name: service.instance_key.clone(), kind: TYPE_SRV, unicast: true },
            Question { name: service.host.clone(), kind: TYPE_A, unicast: false },
        ];
        let (ptr, instance, host, unicast) = service.wants(&questions);
        assert!(!ptr, "没问服务类型就不必回 PTR");
        assert!(instance && host);
        assert!(unicast, "任一条问题要求单播，整份应答就单播回去");
        // 大小写不同的另一份名字不该被当成别人对打印机服务的查询
        assert_eq!(service.wants(&[Question { name: "_printer._tcp.local".into(), kind: TYPE_PTR, unicast: false }]), (false, false, false, false));
    }

    #[test]
    fn good_bye_zeroes_every_ttl() {
        for record in read_records(&service().reply(true, true, true, 0, HERE)) {
            assert_eq!(record.ttl, 0, "good-bye 必须把每条记录都压成 0：{record:?}");
        }
    }

    #[test]
    fn query_packet_is_not_an_answer() {
        let service = service();
        let bytes = query_bytes(&service.poll());
        assert!(read_records(&bytes).is_empty(), "查询不能被当成应答");
        let back = read_questions(&bytes);
        assert_eq!(back.len(), 4);
        assert_eq!(back[0].name, service.regtype);
        assert_eq!(back[0].kind, TYPE_PTR);
        assert!(!back[0].unicast, "周期查询走组播，让全网都听到");
    }
    #[test]
    fn resolved_device_takes_the_txt_fields() {
        let service = service();
        let records = read_records(&phone_packet("ffee", "%E6%89%8B%E6%9C%BA", "10.0.2.56", 5856, MODE_ANDROID));
        assert_eq!(records.len(), 4);
        let device = build_device(&service, &records[0].target, records[1].port, &records[3].address, &records[2].txt)
            .expect("对端设备要拼得出来");
        assert_eq!(device.ip, "10.0.2.56");
        assert_eq!(device.port, 5856);
        assert_eq!(device.uuid, "ffee");
        assert_eq!(device.name, "手机", "TXT 里的 URL 编码要还原成中文");
        assert_eq!(device.mode, MODE_ANDROID);
        assert_eq!(device.data_version, DATA_VERSION);
        assert_eq!(device.battery, -1, "mDNS 不带电量，别写成 0 让界面显示没电");
        assert!(!device.can_remove, "mDNS 设备不能被 UDP 心跳超时连带清理");
    }

    /// 老版本只登记了实例名、没有 TXT：uuid 从 `LANShare-` 后面取，名字给个兜底。
    #[test]
    fn uuid_falls_back_to_the_instance_name() {
        let service = service();
        let instance = format!("{NAME_PREFIX}cafe.{}", service.regtype);
        let device = build_device(&service, &instance, 0, "10.0.2.7", &[]).expect("无 TXT 也要能成设备");
        assert_eq!(device.uuid, "cafe");
        assert_eq!(device.name, "LANShare");
        assert_eq!(device.port, i32::from(service.port), "SRV 端口缺失时退回本机 TCP 端口");
        assert_eq!(device.mode, MODE_UNKNOWN);
    }

    #[test]
    fn own_uuid_is_excluded() {
        let service = service();
        let instance = format!("{NAME_PREFIX}{}.{}", service.uuid, service.regtype);
        let txt = vec![(KEY_UUID.to_string(), service.uuid.clone())];
        assert!(build_device(&service, &instance, 5856, "192.168.1.7", &txt).is_none(), "TXT 里认出是自己");
        // 没有 TXT 时靠实例名后缀也一样要丢掉，否则同机双实例会把自己列成对端
        assert!(build_device(&service, &instance, 5856, "192.168.1.7", &[]).is_none());
    }

    #[test]
    fn url_decode_handles_plus_and_bad_escapes() {
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("%E4%B8%AD"), "中");
        assert_eq!(url_decode("100%zz"), "100%zz", "解不了的百分号原样留着");
        assert_eq!(url_decode(""), "");
    }
    #[test]
    fn reply_keeps_the_service_type_ptr_shared() {
        let service = service();
        let packet = service.reply(true, true, true, RECORD_TTL, HERE);
        // 头 12 字节 + `_lanshare._tcp.local`（9+4+5 加三个长度字节和结尾空标签 = 22）+ 类型 2 = class 在 36
        assert_eq!(&packet[36..38], &[0x00, 0x01], "通告里的 PTR 不能声明独占这个名字");
        let records = read_records(&packet);
        assert_eq!(records.iter().map(|r| r.kind).collect::<Vec<_>>(), vec![TYPE_PTR, TYPE_SRV, TYPE_TXT, TYPE_A]);
    }
    #[test]
    fn host_name_is_dns_label_safe() {
        assert_eq!(host_name("DESKTOP-9F2A"), "desktop-9f2a.local");
        assert_eq!(host_name("中文机器"), "lanshare.local");
        assert_eq!(host_name(""), "lanshare.local");
    }
}
