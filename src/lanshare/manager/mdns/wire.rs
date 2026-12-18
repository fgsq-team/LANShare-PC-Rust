//! DNS 报文编解码：RFC 1035 的名字与记录格式，加上 RFC 6762 在 5353 上的实际用法，不含 LANShare 语义。
//!
//! 解包一律「解不出来就丢」：`read_*` 全程 `Option` 配边界检查，畸形包最多让那一条记录消失，
//! 不许 panic，也不许把读偏移推向越界。发包侧（`Message` 与 `*_rdata`）只按格式写字节，
//! 「该回什么」是 `schema` 的事。

use std::net::{Ipv4Addr, Ipv6Addr};

// DNS 记录类型（RFC 1035 分配表里 DNS-SD 用得上的几个）。
pub(super) const TYPE_A: u16 = 1;
pub(super) const TYPE_PTR: u16 = 12;
pub(super) const TYPE_TXT: u16 = 16;
pub(super) const TYPE_AAAA: u16 = 28;
pub(super) const TYPE_SRV: u16 = 33;
/// 对端问 `*` 相当于什么都想要，按最宽的匹配处理。
pub(super) const TYPE_ANY: u16 = 255;

pub(super) const CLASS_IN: u16 = 1;
const FLAG_QR: u16 = 0x8000;
/// 权威应答位：这些记录就是本机拥有的，回答得理直气壮。
const FLAG_AA: u16 = 0x0400;
/// 记录属主置 class 高位（cache-flush，RFC 6762 §10.1），告诉对端「冲突就覆盖，别并列」。
const CACHE_FLUSH: u16 = 0x8000;
/// 查询方置 class 同一位表示「请单播回我」（unicast-response）。
const UNICAST_QUERY: u16 = 0x8000;

/// 点分域名写成 DNS 标签序列（含结尾空标签）。DNS 单段上限 63 字节，超长截断而不是发畸形包。
pub(super) fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name.split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let size = bytes.len().min(63);
        out.push(size as u8);
        out.extend_from_slice(&bytes[..size]);
    }
    out.push(0);
}

/// 按偏移取一段包体，越界返回 `None` 让上层丢弃记录，而不是把解析推向 panic。
fn slice_at(buf: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    let end = at.checked_add(len)?;
    buf.get(at..end)
}

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(<[u8; 2]>::try_from(slice_at(buf, at, 2)?).ok()?))
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(<[u8; 4]>::try_from(slice_at(buf, at, 4)?).ok()?))
}

/// 从 `pos` 读一个域名，支持压缩指针，返回 `(小写域名, 该字段在流里的结束偏移)`。
///
/// 指针只在第一次遇到时决定「字段终点」，之后的跳转只用于拼名字。指针一律只许指向更早的
/// 偏移，再加跳数上限，畸形包也转不出圈。
pub(super) fn read_name(buf: &[u8], pos: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut cursor = pos;
    let mut end: Option<usize> = None;
    let mut hops = 0;
    loop {
        let len = *buf.get(cursor)?;
        if len & 0xC0 == 0xC0 {
            let low = *buf.get(cursor + 1)?;
            end.get_or_insert(cursor + 2);
            let target = (usize::from(len & 0x3F)) << 8 | usize::from(low);
            if target >= cursor {
                return None;
            }
            cursor = target;
            hops += 1;
            if hops > 8 {
                return None;
            }
            continue;
        }
        cursor += 1;
        if len == 0 {
            return Some((out, end.unwrap_or(cursor)));
        }
        let stop = cursor.checked_add(usize::from(len))?;
        let raw = buf.get(cursor..stop)?;
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(raw).to_ascii_lowercase());
        cursor = stop;
    }
}

/// 报文头：`(标志位, [问题数, 应答数, 权威数, 附加数])`。
fn read_header(buf: &[u8]) -> Option<(u16, [u16; 4])> {
    let flags = u16_at(buf, 2)?;
    let mut counts = [0u16; 4];
    for (index, slot) in counts.iter_mut().enumerate() {
        *slot = u16_at(buf, 4 + index * 2)?;
    }
    Some((flags, counts))
}

/// 一条查询：问题域名、类型、是否要求单播应答。
#[derive(Debug, Clone)]
pub(super) struct Question {
    pub(super) name: String,
    pub(super) kind: u16,
    pub(super) unicast: bool,
}

/// 解出查询段。应答报文（QR=1）返回空表，上层据此把「答人」与「收人」分开。
pub(super) fn read_questions(buf: &[u8]) -> Vec<Question> {
    let Some((flags, counts)) = read_header(buf) else { return Vec::new() };
    if flags & FLAG_QR != 0 {
        return Vec::new();
    }
    let mut pos = 12;
    let mut out = Vec::new();
    for _ in 0..counts[0] {
        let Some((name, after)) = read_name(buf, pos) else { break };
        let Some(kind) = u16_at(buf, after) else { break };
        let Some(class) = u16_at(buf, after + 2) else { break };
        pos = after + 4;
        out.push(Question { name, kind, unicast: class & UNICAST_QUERY != 0 });
    }
    out
}

/// 一条已解出的资源记录。按 `kind` 各取所需，用不到的字段留空。
#[derive(Debug)]
pub(super) struct Record {
    /// 记录属主名（小写）。
    pub(super) name: String,
    pub(super) kind: u16,
    pub(super) ttl: u32,
    /// PTR / SRV 的目标域名。
    pub(super) target: String,
    pub(super) port: u16,
    pub(super) address: String,
    pub(super) txt: Vec<(String, String)>,
}

/// 解出一个 mDNS **应答**里的全部资源记录。
///
/// 应答、权威、附加三段一起收：DNS-SD 习惯把 SRV/TXT/A 放在附加段凑成「一条记录包」，
/// 只读应答段就会漏掉地址。查询包返回空表。
pub(super) fn read_records(buf: &[u8]) -> Vec<Record> {
    let Some((flags, counts)) = read_header(buf) else { return Vec::new() };
    if flags & FLAG_QR == 0 {
        return Vec::new();
    }
    let mut pos = 12;
    for _ in 0..counts[0] {
        let Some((_, after)) = read_name(buf, pos) else { return Vec::new() };
        pos = after + 4;
    }
    let total = usize::from(counts[1]) + usize::from(counts[2]) + usize::from(counts[3]);
    let mut out = Vec::new();
    for _ in 0..total {
        let Some((name, after)) = read_name(buf, pos) else { break };
        let Some(kind) = u16_at(buf, after) else { break };
        let Some(ttl) = u32_at(buf, after + 4) else { break };
        let Some(size) = u16_at(buf, after + 8) else { break };
        let size = usize::from(size);
        let data = after + 10;
        let Some(body) = slice_at(buf, data, size) else { break };
        pos = data + size;
        let mut record = Record { name, kind, ttl, target: String::new(), port: 0, address: String::new(), txt: Vec::new() };
        match kind {
            TYPE_PTR => {
                let Some((target, _)) = read_name(buf, data) else { continue };
                record.target = target;
            }
            TYPE_SRV => {
                let Some(port) = u16_at(buf, data + 4) else { continue };
                let Some((target, _)) = read_name(buf, data + 6) else { continue };
                record.port = port;
                record.target = target;
            }
            TYPE_TXT => record.txt = read_txt(body),
            TYPE_A => {
                let Some(bytes) = slice_at(body, 0, 4) else { continue };
                record.address = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string();
            }
            TYPE_AAAA => {
                let Some(bytes) = slice_at(body, 0, 16) else { continue };
                let Ok(octets) = <[u8; 16]>::try_from(bytes) else { continue };
                record.address = Ipv6Addr::from(octets).to_string();
            }
            // A6/NSEC/OPT 这些对「找到一台 LANShare」没有意义，跳过
            _ => continue,
        }
        out.push(record);
    }
    out
}

/// 解 TXT RDATA：一串 `[长度][字节]` 的 character-string，安卓端每项写一个 `k=v`。
pub(super) fn read_txt(mut body: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Some(size) = body.first().copied() {
        body = &body[1..];
        let Some((item, rest)) = body.split_at_checked(usize::from(size)) else { break };
        body = rest;
        let text = String::from_utf8_lossy(item);
        let (key, value) = match text.split_once('=') {
            Some((key, value)) => (key, value),
            None => (text.as_ref(), ""),
        };
        if !key.is_empty() {
            out.push((key.to_ascii_lowercase(), value.to_string()));
        }
    }
    out
}

/// 攒一个应答报文：先把资源记录写进缓冲，收尾时按条数补 12 字节头。
#[derive(Default)]
pub(super) struct Message {
    pub(super) body: Vec<u8>,
    answers: u16,
    additionals: u16,
}

impl Message {
    /// `answer=true` 进应答段，否则进附加段。本机记录的 class 一律带 cache-flush 位。
    pub(super) fn push(&mut self, name: &str, kind: u16, ttl: u32, rdata: &[u8], answer: bool) {
        self.push_class(name, kind, ttl, rdata, answer, CLASS_IN | CACHE_FLUSH);
    }

    /// 服务类型下的 PTR 是 **shared 记录**：同一个名字允许任意多台机器各自挂一条，
    /// 所以按 RFC 6762 §10.1 不能带 cache-flush 位——带了就等于宣称「这名字归我」，
    /// 对端会拿它把别人的 PTR 一起冲掉。安卓自己发的 PTR 也不带（抓包 class=0x0001）。
    pub(super) fn push_shared(&mut self, name: &str, kind: u16, ttl: u32, rdata: &[u8], answer: bool) {
        self.push_class(name, kind, ttl, rdata, answer, CLASS_IN);
    }

    fn push_class(&mut self, name: &str, kind: u16, ttl: u32, rdata: &[u8], answer: bool, class: u16) {
        let Ok(size) = u16::try_from(rdata.len()) else { return };
        encode_name(&mut self.body, name);
        self.body.extend_from_slice(&kind.to_be_bytes());
        self.body.extend_from_slice(&class.to_be_bytes());
        self.body.extend_from_slice(&ttl.to_be_bytes());
        self.body.extend_from_slice(&size.to_be_bytes());
        self.body.extend_from_slice(rdata);
        if answer {
            self.answers += 1;
        } else {
            self.additionals += 1;
        }
    }

    /// 拼成完整报文。mDNS 不用事务 id 配对（认的是源端口 5353），所以查询 id 写 0。
    pub(super) fn build(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.body.len());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&(FLAG_QR | FLAG_AA).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&self.answers.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&self.additionals.to_be_bytes());
        out.extend_from_slice(&self.body);
        out
    }
}

/// 只含一条名字的 RDATA（PTR 的目标）。
pub(super) fn name_rdata(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_name(&mut out, name);
    out
}

/// SRV RDATA：`[优先级][权重][端口][目标名]`。同服务只有一条时优先级与权重都写 0。
pub(super) fn srv_rdata(port: u16, target: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + target.len());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&port.to_be_bytes());
    encode_name(&mut out, target);
    out
}

/// TXT RDATA，每项一条 `[长度][k=v]`。单条上限 255 字节，超了按字符边界截断——拆成多条
/// character-string 虽然合法，但安卓 `NsdServiceInfo` 按条逐个还原属性，半截 `k=` 反而不如少几个字。
pub(super) fn txt_rdata(items: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in items {
        let mut text = format!("{key}={value}");
        if text.len() > 255 {
            let mut end = 255;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        out.push(text.len() as u8);
        out.extend_from_slice(text.as_bytes());
    }
    out
}

/// 查询报文：问题数写在头里，标志位与其余三段计数全 0。
pub(super) fn query_bytes(questions: &[Question]) -> Vec<u8> {
    let mut out = vec![0u8; 12];
    let mut count = 0u16;
    for question in questions {
        encode_name(&mut out, &question.name);
        out.extend_from_slice(&question.kind.to_be_bytes());
        out.extend_from_slice(&(CLASS_IN | if question.unicast { UNICAST_QUERY } else { 0 }).to_be_bytes());
        count += 1;
    }
    out[4..6].copy_from_slice(&count.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_codec_round_trips() {
        let mut wire = Vec::new();
        encode_name(&mut wire, "_lanshare._tcp.local");
        let (name, end) = read_name(&wire, 0).expect("自己编的域名必须能解回来");
        assert_eq!(name, "_lanshare._tcp.local");
        assert_eq!(end, wire.len());
    }

    #[test]
    fn long_label_is_truncated_instead_of_malformed() {
        let mut wire = Vec::new();
        encode_name(&mut wire, &"x".repeat(200));
        assert_eq!(wire[0], 63, "DNS 单段上限 63 字节");
        let (name, _) = read_name(&wire, 0).expect("可解");
        assert_eq!(name.len(), 63);
    }

    /// 压缩指针是 mDNS 应答的常态，解不开就等于对端设备永远补不全。
    #[test]
    fn compressed_pointer_reuses_an_earlier_name() {
        let mut wire = Vec::new();
        encode_name(&mut wire, "lan_10._udp.local");
        let head = wire.len();
        wire.extend_from_slice(&[0xC0, 0x00]);
        let (name, end) = read_name(&wire, head).expect("指针要能跟回去");
        assert_eq!(name, "lan_10._udp.local");
        assert_eq!(end, head + 2, "指针之后的位置才是字段终点");
    }

    /// 前向指针会让解析原地转圈，必须拒掉。
    #[test]
    fn forward_pointer_is_rejected() {
        let mut wire = vec![0xC0, 0x09, 0x03, b'a', b'b', b'c', 0x00];
        wire.extend_from_slice(&[0x00, 0x00, 0x00]);
        assert_eq!(read_name(&wire, 0), None);
    }
    /// 服务类型 PTR 走 `push_shared`（class 不带 0x8000），实例/主机记录照旧带 cache-flush。
    /// 抓安卓自己的通告包对过：`_lanshare._tcp.local PTR` 的 class 是 0x0001，SRV/TXT/A 是 0x8001。
    #[test]
    fn only_the_shared_ptr_omits_the_cache_flush_bit() {
        let mut message = Message::default();
        message.push_shared("_lanshare._tcp.local", TYPE_PTR, 120, b"x", true);
        message.push("host.local", TYPE_A, 120, &[10, 0, 0, 2], true);
        let body = &message.body;
        // `_lanshare._tcp.local` 编码后 22 字节，其后两字节是类型，再两字节才是 class
        let ptr_class = 22 + 2;
        let srv_start = ptr_class + 2 + 4 + 2 + 1;
        // `host.local` 编码后 12 字节
        let a_class = srv_start + 12 + 2;
        assert_eq!(&body[ptr_class..ptr_class + 2], &[0x00, 0x01], "shared 记录不许带 cache-flush");
        assert_eq!(&body[a_class..a_class + 2], &[0x80, 0x01], "自己拥有的记录要带");
    }
    #[test]
    fn truncated_rdata_stops_parsing_without_panicking() {
        let mut message = Message::default();
        message.push("x.local", TYPE_TXT, 120, b"ok=1", true);
        let full = message.build();
        assert_eq!(read_records(&full).len(), 1);
        // 报文被截短，rdata 读不满就整条丢弃，不许 panic
        assert!(read_records(&full[..full.len() - 2]).is_empty());
        // rdlength 谎报成比包体还长
        let rdlength = 12 + 9 + 8;
        let mut lied = full.clone();
        lied[rdlength..rdlength + 2].copy_from_slice(&4000u16.to_be_bytes());
        assert!(read_records(&lied).is_empty());
    }

    #[test]
    fn half_a_txt_string_is_dropped() {
        // 长度声明 4 却只给到 3 个字节：整条丢弃，不交出半截的 `k=`
        assert!(read_txt(&[4, b'a', b'=', b'b']).is_empty());
        // 丢掉半截之前，前面完整的那条要留下
        let records = read_txt(&[2, b'a', b'=', 5, b'b', b'=']);
        assert_eq!(records, vec![("a".to_string(), String::new())]);
    }
}
