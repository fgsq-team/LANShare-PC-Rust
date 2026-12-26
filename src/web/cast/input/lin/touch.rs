//! Linux 真触摸注入：GNOME mutter 私有的 `org.gnome.Mutter.RemoteDesktop` 接口。
//!
//! 网页的输入模型是「光标」（`cursor`），但手机 App 选「触摸映射」时帧里会带
//! `via:"touch"`，意思是「把这一下当成手指点在屏幕上」，对应 Windows 侧的
//! `InjectTouchInput`。XTest 没有触摸能力，所以 Linux 走 mutter 给远程桌面用的那套
//! 虚拟触摸屏：
//!
//! 1. `RemoteDesktop.CreateSession` → 读 `SessionId`；
//! 2. `ScreenCast.CreateSession({"remote-desktop-session-id": id})` 并录一条流；
//!    mutter 要求「有一条在投屏的流」才接受注入（否则回 `No screen cast active`），
//!    这条流和网页采集那条互不相干，自己开一条；
//! 3. `RemoteDesktop.Session.Start()` 会连带启动绑定的投屏流；
//! 4. `NotifyTouchDown/Motion(stream, slot, x, y)`、`NotifyTouchUp(slot)`。
//!
//! **坐标是流坐标（像素），不是 0~1**：mutter 的 `transform_position` 直接拿
//! `x / scale` 去加显示器在舞台里的偏移（见 `meta-screen-cast-monitor-stream.c`），
//! 所以这里用 `normalize * (宽-1)` 还原成被录显示器的物理像素——宽高跟采集端共用
//! `monitor::detect()`，多屏/缩放时才不会点偏。
//!
//! 会话是惰性的：第一次收到带 `via:"touch"` 的帧才建，控制结束（`release_all`）时
//! 连同 D-Bus 连接一起关掉，mutter 会顺手清掉那条多余的投屏流。建不起来（X11 会话、
//! KDE 等没有 mutter 私有接口的环境）就记成不支持，后续帧全部退回 XTest 鼠标。

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, OnceLock};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

use crate::utils::trace_log;

const RD_DEST: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_ROOT: &str = "/org/gnome/Mutter/RemoteDesktop";
const RD_IFACE: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_DEST: &str = "org.gnome.Mutter.ScreenCast";
const SC_ROOT: &str = "/org/gnome/Mutter/ScreenCast";
const SC_IFACE: &str = "org.gnome.Mutter.ScreenCast.Session";

/// 和 Windows 侧一致：手机端最多十指。
const TOUCH_MAX: u32 = 10;

/// 一次触摸会话。字段顺序即析构顺序：先释放代理再断连接，连接一断 mutter 就销毁
/// session 和绑定在它上面的投屏流。
struct Session {
    rd: Proxy<'static>,
    /// 必须一直持有：连接断了 mutter 立刻回收会话，后面的注入全报未知对象。
    _conn: Connection,
    /// `NotifyTouch*` 要带的流对象路径。
    stream: OwnedObjectPath,
    /// 被录显示器的像素宽高，归一化坐标按它还原成流坐标。
    width: f64,
    height: f64,
    /// 还按在屏上的 slot，抬起和收尾时逐个 `NotifyTouchUp`。
    live: BTreeSet<u32>,
    /// 上一次注入失败的原文：60Hz 的 move 不该逐帧刷同一条日志。
    reported: Option<String>,
}

enum State {
    /// 还没用过，或上次收尾时已把会话关掉。
    Idle,
    Active(Session),
    /// 本机没有 mutter RemoteDesktop（X11 会话、KDE 等）：以后不再试，直接退回鼠标。
    Unsupported,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn lock() -> MutexGuard<'static, State> {
    let slot = STATE.get_or_init(|| Mutex::new(State::Idle));
    slot.lock().unwrap_or_else(|error| error.into_inner())
}

/// 一帧触摸该发什么。手机端丢包/重连会让 begin/end 对不上号，规则和 Windows 侧一致：
/// 没登记的手指按「移动」补成落下；没落过的抬起直接丢掉；同一根手指重复落下当移动。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Down,
    Motion,
    Up,
    Cancel,
    Ignore,
}

fn plan(phase: &str, live: bool) -> Step {
    match phase {
        "end" if live => Step::Up,
        "end" => Step::Ignore,
        "cancel" => Step::Cancel,
        // begin / move / 其它未知 phase：按 XTest 通路把未知 phase 当 move 的约定处理
        _ if live => Step::Motion,
        _ => Step::Down,
    }
}

/// 归一化坐标 → 流像素坐标。取 `宽-1`，右边缘那一像素也点得到。
fn stream_point(nx: f64, ny: f64, width: f64, height: f64) -> (f64, f64) {
    let x = nx.clamp(0.0, 1.0) * (width - 1.0).max(0.0);
    let y = ny.clamp(0.0, 1.0) * (height - 1.0).max(0.0);
    (x, y)
}

fn open_session() -> Result<Session, String> {
    let conn = Connection::session().map_err(|error| format!("连接会话 D-Bus 失败：{error}"))?;

    // 1) RemoteDesktop 会话。
    let rd_root = Proxy::new(&conn, RD_DEST, RD_ROOT, RD_DEST)
        .map_err(|error| format!("连 RemoteDesktop 接口失败（非 GNOME/Wayland 会话？）：{error}"))?;
    let rd_path: OwnedObjectPath = rd_root
        .call("CreateSession", &())
        .map_err(|error| format!("RemoteDesktop.CreateSession 失败：{error}"))?;
    let rd = Proxy::new_owned(conn.clone(), RD_DEST, rd_path.into_inner(), RD_IFACE)
        .map_err(|error| format!("建 RemoteDesktop.Session 代理失败：{error}"))?;
    let session_id: String = rd
        .get_property("SessionId")
        .map_err(|error| format!("读 SessionId 失败：{error}"))?;

    // 2) ScreenCast 会话并绑定到上面这个 RD 会话；mutter 只在「有投屏流」时才收注入。
    let sc_root = Proxy::new(&conn, SC_DEST, SC_ROOT, SC_DEST)
        .map_err(|error| format!("连 ScreenCast 接口失败：{error}"))?;
    let mut props = HashMap::<&str, Value>::new();
    props.insert("remote-desktop-session-id", Value::from(session_id.as_str()));
    let sc_path: OwnedObjectPath = sc_root
        .call("CreateSession", &(props,))
        .map_err(|error| format!("ScreenCast.CreateSession（绑定 RD 会话）失败：{error}"))?;
    let sc = Proxy::new_owned(conn.clone(), SC_DEST, sc_path.into_inner(), SC_IFACE)
        .map_err(|error| format!("建 ScreenCast.Session 代理失败：{error}"))?;

    // 3) 录采集端同一块屏：connector 与宽高都来自 monitor::detect()，归一化坐标还原成
    //    像素后才和投屏画面一一对应。探测器拿不到真 connector 或 RecordMonitor 被旧版
    //    mutter 拒绝时退回 RecordVirtual（整块虚拟屏）。
    let (connector, width, height) = crate::web::cast::source::lin::monitor::detect();
    let empty = || HashMap::<&str, Value>::new();
    let stream: OwnedObjectPath = if connector.is_empty() {
        sc.call("RecordVirtual", &(empty(),))
            .map_err(|error| format!("RecordVirtual 失败：{error}"))?
    } else {
        let recorded: Result<OwnedObjectPath, zbus::Error> =
            sc.call("RecordMonitor", &(connector.as_str(), empty()));
        match recorded {
            Ok(path) => path,
            Err(error) => {
                trace_log::trace(&format!(
                    "input 触摸流 RecordMonitor({connector}) 失败（{error}），退回 RecordVirtual"
                ));
                sc.call("RecordVirtual", &(empty(),))
                    .map_err(|error| format!("RecordVirtual 失败：{error}"))?
            }
        }
    };

    // 4) 启动 RD 会话会连带启动绑定的投屏流；返回时流已就绪，可以立刻注入（GNOME 46 实测）。
    rd.call_method("Start", &()).map_err(|error| format!("RemoteDesktop.Start 失败：{error}"))?;

    trace_log::trace(&format!(
        "input 触摸注入就绪（mutter RemoteDesktop，流 {}，{}x{}）",
        stream.as_str(),
        width,
        height
    ));
    Ok(Session {
        rd,
        _conn: conn,
        stream,
        width: f64::from(width),
        height: f64::from(height),
        live: BTreeSet::new(),
        reported: None,
    })
}

impl Session {
    /// 逐个抬起还按着的手指。失败也继续抬其余的，最后把登记表清空。
    fn lift_all(&mut self) {
        let live: Vec<u32> = self.live.iter().copied().collect();
        for slot in &live {
            let _ = self.rd.call_method("NotifyTouchUp", &(*slot,));
        }
        self.live.clear();
        if !live.is_empty() {
            trace_log::trace(&format!("input 触摸收尾 抬起 {} 指", live.len()));
        }
    }

    fn report(&mut self, phase: &str, slot: u32, error: &zbus::Error) {
        let text = error.to_string();
        if self.reported.as_deref() != Some(text.as_str()) {
            trace_log::trace(&format!("input 触摸注入被拒 phase={phase} slot={slot}：{text}"));
            self.reported = Some(text);
        }
    }
}

/// 注入一帧真触摸。返回 `true` = 这一帧已在触摸通路处理完；`false` = 没做成（本机不支持
/// 或这一帧被 mutter 拒了），调用方该按 XTest 鼠标通路补一次，别让手机的手指落到地上。
pub fn touch(phase: &str, id: u32, nx: f64, ny: f64) -> bool {
    let slot = id.min(TOUCH_MAX - 1);
    let mut guard = lock();
    match &*guard {
        State::Unsupported => return false,
        // 还没开会话时的空中抬起/不要为它专门建会话；取消交给调用方抬 XTest 鼠标键
        State::Idle if plan(phase, false) == Step::Ignore => return phase != "cancel",
        State::Idle => match open_session() {
            Ok(session) => *guard = State::Active(session),
            Err(error) => {
                trace_log::trace(&format!("input 触摸注入不可用（{error}），退回鼠标事件"));
                *guard = State::Unsupported;
                return false;
            }
        },
        State::Active(_) => {}
    }
    let State::Active(session) = &mut *guard else { return false };

    let step = plan(phase, session.live.contains(&slot));
    match step {
        Step::Ignore => return true,
        Step::Cancel => {
            session.lift_all();
            // 触摸帧里也可能夹着退回鼠标的帧，取消时把 XTest 还按着的键也抬掉
            super::release_pressed();
            return true;
        }
        _ => {}
    }

    let (px, py) = stream_point(nx, ny, session.width, session.height);
    let stream = session.stream.as_str();
    let result = match step {
        Step::Down => session.rd.call_method("NotifyTouchDown", &(stream, slot, px, py)),
        Step::Motion => session.rd.call_method("NotifyTouchMotion", &(stream, slot, px, py)),
        Step::Up => session.rd.call_method("NotifyTouchUp", &(slot,)),
        Step::Cancel | Step::Ignore => unreachable!(),
    };
    match result {
        Ok(_) => {
            match step {
                Step::Down => {
                    session.live.insert(slot);
                }
                Step::Up => {
                    session.live.remove(&slot);
                }
                _ => {}
            }
            session.reported = None;
            true
        }
        Err(error) => {
            if step == Step::Up {
                // 抬不起就当成已抬：留着只会让下一次 move 继续撞同一个错
                session.live.remove(&slot);
            }
            session.report(phase, slot, &error);
            false
        }
    }
}

/// 关闭控制 / 断开连接 / 停止投屏时调用：先抬起还贴着屏的手指，再关掉 RD 会话
/// （连接断了 mutter 一并回收会话和那条投屏流）。下次再开控制时重新按需建立。
pub fn release_all() {
    let mut guard = lock();
    if let State::Active(session) = &mut *guard {
        session.lift_all();
        *guard = State::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_plan_matches_the_windows_state_machine() {
        assert_eq!(plan("begin", false), Step::Down);
        assert_eq!(plan("begin", true), Step::Motion);
        assert_eq!(plan("move", false), Step::Down);
        assert_eq!(plan("move", true), Step::Motion);
        assert_eq!(plan("end", true), Step::Up);
        assert_eq!(plan("end", false), Step::Ignore);
        assert_eq!(plan("cancel", true), Step::Cancel);
        assert_eq!(plan("cancel", false), Step::Cancel);
        // 未知 phase 在 XTest 通路上按 move 处理，这里保持一致
        assert_eq!(plan("whatever", true), Step::Motion);
        assert_eq!(plan("whatever", false), Step::Down);
    }

    #[test]
    fn normalized_points_map_to_stream_pixels() {
        assert_eq!(stream_point(0.0, 0.0, 2560.0, 1440.0), (0.0, 0.0));
        assert_eq!(stream_point(1.0, 1.0, 2560.0, 1440.0), (2559.0, 1439.0));
        assert_eq!(stream_point(0.5, 0.5, 2560.0, 1440.0), (1279.5, 719.5));
        // 越界贴边，别把手指甩到别的显示器上
        assert_eq!(stream_point(-0.2, 1.5, 1920.0, 1080.0), (0.0, 1079.0));
        // 奇葩的 0 尺寸不至于算出负坐标
        assert_eq!(stream_point(0.5, 0.5, 0.0, 0.0), (0.0, 0.0));
    }

    /// 真机探针：在本机 GNOME Wayland 上建 RD+ScreenCast 会话，走一遍单指点击。
    /// 手跑：`cargo test --lib mutter_touch -- --ignored --nocapture`
    #[test]
    #[ignore = "需要带 mutter RemoteDesktop 接口的 GNOME Wayland 会话，会真的点一下屏幕"]
    fn mutter_touch_injection_round_trip() {
        assert!(touch("begin", 0, 0.25, 0.25), "真触摸注入失败（本机不是 GNOME Wayland？）");
        assert!(touch("move", 0, 0.5, 0.5));
        assert!(touch("end", 0, 0.5, 0.5));
        release_all();
    }

    /// 真机探针：真实场景下网页采集流先开着，手机再开触摸映射；mutter 要同时容得下
    /// 采集那条 ScreenCast 会话和触摸自己绑的那条。
    #[test]
    #[ignore = "需要带 mutter RemoteDesktop 接口的 GNOME Wayland 会话，会真的点一下屏幕"]
    fn mutter_touch_coexists_with_screencast_capture() {
        let (connector, _, _) = crate::web::cast::source::lin::monitor::detect();
        let capture = crate::web::cast::source::lin::screencast::open(&connector)
            .expect("采集侧 mutter ScreenCast 会话建立失败");
        assert!(touch("begin", 0, 0.4, 0.4));
        assert!(touch("move", 0, 0.45, 0.45));
        assert!(touch("end", 0, 0.45, 0.45));
        release_all();
        drop(capture);
    }
}
