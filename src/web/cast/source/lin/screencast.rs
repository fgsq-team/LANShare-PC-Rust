//! mutter 私有 ScreenCast 接口：`CreateSession` → `RecordMonitor` → `Start`，
//! 再从 `PipeWireStreamAdded` 信号里读 PipeWire node id。
//!
//! 为什么绕开 `xdg-desktop-portal`：那条路的 `SelectSources` / `Start` 必须用户在系统
//! 弹窗里点一下确认，从网页触发时没法自动过。代价是只对 GNOME 有效——KDE 要另接
//! KWin 的 zkde-screencast，未实现。
//!
//! 返回的 connection 必须一直被持有：它是 session 的宿主，连接一断，mutter 立刻销毁
//! session，PipeWire 那边的 node 也跟着没了。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

/// 建立 mutter ScreenCast 会话，返回 (PipeWire node id, 必须一直持有的 D-Bus connection)。
///
/// connection 一断，mutter 立刻销毁 session、node 跟着消失——所以调用方要把
/// 它一直持有到采集结束。GNOME 版本对不上、信号迟迟不来时，用 6 秒 watchdog
/// 关掉「订阅信号那份 connection 的克隆」让阻塞迭代返回 None，不把线程挂死。
///
/// 实测（GNOME 46）：PipeWireStreamAdded 是定向发给「建会话那条连接」的，
/// 另开一条 connection 订阅收不到，必须用 `conn.clone()` 在原连接上加匹配规则。
pub(super) fn open(connector: &str) -> Result<(u32, Connection), String> {
    const DEST: &str = "org.gnome.Mutter.ScreenCast";
    const ROOT: &str = "/org/gnome/Mutter/ScreenCast";

    let conn = Connection::session().map_err(|error| format!("连接会话 D-Bus 失败：{error}"))?;
    let root = Proxy::new(&conn, DEST, ROOT, DEST).map_err(|error| format!("连 ScreenCast 接口失败：{error}"))?;

    // CreateSession(a{sv}) → /org/.../Session/uN。空字典的签名要对：用 &str 键 + Value。
    // 每次调用现造一份空字典——HashMap 不是 Copy，复用同一个变量会被 move 掉。
    let empty = || HashMap::<&str, Value>::new();
    let session_path: OwnedObjectPath = root
        .call("CreateSession", &(empty(),))
        .map_err(|error| format!("CreateSession 失败（mutter 版本过低？）：{error}"))?;
    let session = Proxy::new(&conn, DEST, session_path.as_str(), "org.gnome.Mutter.ScreenCast.Session")
        .map_err(|error| format!("建 Session 代理失败：{error}"))?;

    // RecordMonitor（单块显示器）优先；拿不到 connector 或旧版 mutter 没有该私有方法时
    // 退回 RecordVirtual("monitor")——它录整块虚拟屏，多显示器环境会合成一张。
    let stream_path: OwnedObjectPath = if connector.is_empty() {
        session
            .call("RecordVirtual", &("monitor", empty()))
            .map_err(|error| format!("RecordVirtual 失败：{error}"))?
    } else {
        match session.call("RecordMonitor", &(connector, empty())) {
            Ok(path) => path,
            Err(error) => {
                crate::utils::trace_log::trace(&format!("cast screen RecordMonitor({connector}) 失败（{error}），退回 RecordVirtual"));
                session
                    .call("RecordVirtual", &("monitor", empty()))
                    .map_err(|error| format!("RecordVirtual 失败：{error}"))?
            }
        }
    };

    // 必须先订阅信号再 Start，否则会漏掉 PipeWireStreamAdded。
    // 用同一份 connection 的克隆：mutter 把信号定向发给建会话的那条连接，
    // 另开一条 connection 是收不到的。watchdog 关掉这个克隆即可打断阻塞迭代。
    let watcher = conn.clone();
    let stream = Proxy::new(
        &watcher,
        DEST,
        stream_path.as_str(),
        "org.gnome.Mutter.ScreenCast.Stream",
    )
    .map_err(|error| format!("建 Stream 代理失败：{error}"))?;
    let mut signals = stream
        .receive_signal("PipeWireStreamAdded")
        .map_err(|error| format!("订阅 PipeWireStreamAdded 失败：{error}"))?;

    session.call_method("Start", &()).map_err(|error| format!("Start 失败：{error}"))?;

    // watchdog：6 秒后若信号还没来，关掉 watcher 的克隆，让 next() 返回 None。
    let watchdog_conn = watcher.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let watchdog_flag = Arc::clone(&cancelled);
    std::thread::spawn(move || {
        for _ in 0..60 {
            if watchdog_flag.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = watchdog_conn.close();
    });

    let node = match signals.next() {
        Some(message) => {
            let body = message.body();
            let (node,): (u32,) = body.deserialize().map_err(|error| format!("解析 node id 失败：{error}"))?;
            node
        }
        None => return Err("等待 PipeWireStreamAdded 超时（6 秒）：mutter 版本可能不支持该接口".to_owned()),
    };
    cancelled.store(true, Ordering::Release);
    crate::utils::trace_log::trace(&format!("cast screen 采集模式: mutter ScreenCast + PipeWire node={node}"));
    Ok((node, conn))
}
