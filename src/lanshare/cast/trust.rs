//! 被控端对「投屏授权」的本地记忆，对应安卓 `utils/CastAuth.java` 里设备白名单那半张表。
//!
//! 安卓那半张（录屏保活时长）是 MediaProjection 专属——Windows 抓屏不需要系统授权，
//! 没有可保留的东西，所以这里只搬白名单。规则照抄：
//! - 按 `Device.uuid` 存，不按 IP：IP 会被 DHCP 改，uuid 才是稳定身份；uuid 为空（老版本、
//!   手输 IP 加的设备）一律不记，宁可下次再问一遍；
//! - 带 30 天有效期，不会因为很久以前点过一次同意就永久放行；
//! - 断开连接不清授权，撤销只能在设置页手动做。
//!
//! 存放位置是 `Config::dir()/cast_trusted_devices.json`，形如
//! `{"<uuid>":{"n":"设备名","e":1700000000000}}`——**不塞进 `Config`**：设置对话框读写的是
//! 整份配置快照，用户在界面里点一次取消就会把运行期新加的授权一起冲掉。
//!
//! 整份文件读写（不是增量），所以任何一次写都是「读—改—写」，用一把全局锁串起来，
//! 免得两条投屏请求同时到、后写的把先写的覆盖掉。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::lanshare::config::Config;
use crate::lanshare::manager::device::now_ms;

/// 白名单有效期：与安卓 `CastAuth.TRUST_TTL_MS` 同值。
const TRUST_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// 一条授权记录（磁盘形态，字段名照安卓那两个字母，保持两边文件可对读）。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Entry {
    #[serde(rename = "n", default)]
    name: String,
    #[serde(rename = "e", default)]
    expire_at: i64,
}

/// 设置页显示用的一条授权。
#[derive(Debug, Clone, PartialEq)]
pub struct Granted {
    pub uuid: String,
    pub name: String,
    pub expire_at: i64,
}

impl Granted {
    /// 还剩几天过期（向上取整至少 1 天，与安卓 `Math.max(1, …)` 一致）。
    pub fn days_left(&self) -> i64 {
        ((self.expire_at - now_ms()) / (24 * 60 * 60 * 1000)).max(1)
    }
}

type Ledger = BTreeMap<String, Entry>;

fn lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 落盘位置。单元测试里换到临时目录，理由同 `Config::save` 那句：测试不能把真用户机器上
/// 已经勾好的名单覆盖掉。
fn file() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("lanshare-trust-test-{}.json", std::process::id()));
    }
    Config::dir().join("cast_trusted_devices.json")
}

/// 坏 JSON 与缺失文件都当空表：授权表读不出来最多是重新问一次，不能让投屏功能整体炸掉。
fn read(path: &Path) -> Ledger {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text).unwrap_or_default(),
        _ => Ledger::new(),
    }
}

fn write(path: &Path, ledger: &Ledger) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_string(ledger).unwrap_or_else(|_| "{}".to_owned()))
}

/// 删掉过期项，返回是否有改动（照安卓：读表时顺手清理，不额外跑定时任务）。
fn prune(ledger: &mut Ledger, now: i64) -> bool {
    let before = ledger.len();
    ledger.retain(|_, entry| entry.expire_at > now);
    ledger.len() != before
}

/// 这台设备此前授权过且还在有效期内；顺带把过期项落盘清掉。
pub fn is_trusted(uuid: &str) -> bool {
    if uuid.is_empty() {
        return false;
    }
    let _serial = lock().lock().unwrap_or_else(|error| error.into_inner());
    let path = file();
    let now = now_ms();
    let mut ledger = read(&path);
    let trusted = ledger.get(uuid).map(|entry| entry.expire_at > now).unwrap_or(false);
    if prune(&mut ledger, now) {
        let _ = write(&path, &ledger);
    }
    trusted
}

/// 记住这台设备，30 天内不再弹确认。uuid 为空不记。
pub fn trust(uuid: &str, name: &str) {
    if uuid.is_empty() {
        return;
    }
    let _serial = lock().lock().unwrap_or_else(|error| error.into_inner());
    let path = file();
    let mut ledger = read(&path);
    ledger.insert(uuid.to_owned(), Entry { name: name.to_owned(), expire_at: now_ms() + TRUST_TTL_MS });
    if let Err(error) = write(&path, &ledger) {
        crate::utils::trace_log::trace(&format!("投屏授权写盘失败: {error}"));
    }
}

/// 撤销一台。
pub fn revoke(uuid: &str) {
    if uuid.is_empty() {
        return;
    }
    let _serial = lock().lock().unwrap_or_else(|error| error.into_inner());
    let path = file();
    let mut ledger = read(&path);
    if ledger.remove(uuid).is_some() {
        let _ = write(&path, &ledger);
    }
}

/// 清空全部授权（设置页那条「清空全部授权」）。
pub fn clear() {
    let _serial = lock().lock().unwrap_or_else(|error| error.into_inner());
    let _ = std::fs::remove_file(file());
}

/// 已授权设备，按到期时间从近到远（安卓 `list` 同序），过期项顺手清掉。
pub fn list() -> Vec<Granted> {
    let _serial = lock().lock().unwrap_or_else(|error| error.into_inner());
    let path = file();
    let mut ledger = read(&path);
    if prune(&mut ledger, now_ms()) {
        let _ = write(&path, &ledger);
    }
    let mut out: Vec<Granted> = ledger
        .into_iter()
        .map(|(uuid, entry)| Granted { uuid, name: entry.name, expire_at: entry.expire_at })
        .collect();
    out.sort_by_key(|entry| std::cmp::Reverse(entry.expire_at));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 落在同一份临时文件上，测试之间串行跑，免得互相清掉名单。
    static SERIAL: Mutex<()> = Mutex::new(());

    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("lanshare-trust-{}-{tag}.json", std::process::id()))
    }

    #[test]
    fn expired_entries_are_pruned_on_read() {
        let mut ledger = Ledger::new();
        ledger.insert("活的".to_owned(), Entry { name: "手机".to_owned(), expire_at: now_ms() + TRUST_TTL_MS });
        ledger.insert("过期的".to_owned(), Entry { name: "旧平板".to_owned(), expire_at: now_ms() - 1 });
        let before = ledger.len();
        assert!(prune(&mut ledger, now_ms()));
        assert_eq!(ledger.len(), before - 1);
        assert!(ledger.contains_key("活的"));
        assert!(!prune(&mut ledger, now_ms()), "没有过期项就不该报改动，免得白写一次盘");
    }

    /// 磁盘形态与安卓那份 JSON 一致，字段名不能漂。
    #[test]
    fn entry_json_matches_android_shape() {
        let path = temp_file("shape");
        let _ = std::fs::remove_file(&path);
        let mut ledger = Ledger::new();
        ledger.insert("uuid-1".to_owned(), Entry { name: "小米 10".to_owned(), expire_at: 1_700_000_000_000 });
        write(&path, &ledger).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"uuid-1\""), "{text}");
        assert!(text.contains("\"n\":\"小米 10\""), "{text}");
        assert!(text.contains("\"e\":1700000000000"), "{text}");
        assert_eq!(read(&path).get("uuid-1").map(|entry| entry.expire_at), Some(1_700_000_000_000));
        let _ = std::fs::remove_file(&path);
    }

    /// 文件被人手改坏、或者压根不存在，都不能panic——授权表读不出来只是再问一次。
    #[test]
    fn a_broken_file_reads_as_empty() {
        let path = temp_file("broken");
        std::fs::write(&path, "{ 这不是 JSON").unwrap();
        assert!(read(&path).is_empty());
        let missing = temp_file("missing");
        let _ = std::fs::remove_file(&missing);
        assert!(read(&missing).is_empty());
        let _ = std::fs::remove_file(&path);
    }

    /// 没有稳定标识的对端不记授权（安卓同理：拿不到 deviceKey 就干脆不画勾选行）。
    #[test]
    fn an_empty_uuid_is_never_recorded() {
        trust("", "无名设备");
        assert!(!is_trusted(""));
    }

    /// 公开接口那一层在测试里落在进程临时文件上（见 `file`），这里走完整条链：
    /// 记 → 查 → 列 → 撤 → 清。用自有串行锁，不能去拿模块那把——公开函数自己会再加一次。
    #[test]
    fn granting_a_device_survives_a_round_trip() {
        let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        trust("uuid-甲", "小米 10");
        assert!(is_trusted("uuid-甲"), "刚勾过就该免确认");
        assert!(!is_trusted("uuid-乙"), "没授权过的另一台不该跟着放行");
        let granted = list();
        assert_eq!(granted.iter().map(|entry| entry.uuid.as_str()).collect::<Vec<_>>(), ["uuid-甲"]);
        assert_eq!(granted[0].name, "小米 10");
        revoke("uuid-甲");
        assert!(!is_trusted("uuid-甲"));
        trust("uuid-丙", "平板");
        clear();
        assert!(list().is_empty(), "清空之后不该留任何一台");
    }

    /// 重启进程后（= 重新读盘）授权还在，这是「总是同意这台设备」的全部意义。
    #[test]
    fn a_grant_is_read_back_from_disk() {
        let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        clear();
        trust("uuid-丁", "老笔记本");
        let path = file();
        let reopened = read(&path);
        assert_eq!(reopened.get("uuid-丁").map(|entry| entry.name.as_str()), Some("老笔记本"));
        assert!(reopened["uuid-丁"].expire_at > now_ms());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn days_left_never_reports_zero() {
        assert_eq!(Granted { uuid: "u".to_owned(), name: String::new(), expire_at: now_ms() + 1000 }.days_left(), 1);
        assert_eq!(Granted { uuid: "u".to_owned(), name: String::new(), expire_at: now_ms() + 3 * 24 * 3600 * 1000 }.days_left(), 3);
    }
}
