//! Ctrl+V 的统一入口：剪贴板里的文件列表或位图 → 一次 `Msg::SendPaths`。
//!
//! 三个触发点都汇到 [`from_clipboard`]：
//!
//! - 草稿框的 `on_paste_image`：焦点在输入框、剪贴板里是位图。位图没有文本可用，
//!   windui 的 Ctrl+V 分支就在控件内部把它交出来；
//! - `App::on_shortcut`：焦点不在任何输入控件，按键冒到应用层；
//! - [`spawn_watch`] 拉起的按键观察线程：焦点在输入框、剪贴板里是**文件**。
//!
//! 第三条是补一个框架洞。`TextInput` 的 Ctrl+V 分支不看内容一律 `return true`，按键
//! 到不了 `on_shortcut`；而它真正做事的只有两种情形——剪贴板有文本，或者挂了
//! `on_paste_image` 且剪贴板有位图。资源管理器里复制的文件两者都不是：`CF_HDROP` 既
//! 不是文本也不是位图，键被吞掉，界面上一点动静都没有。
//!
//! 为什么要在控件外面抓这一下：windui 0.33 的输入框没有文本粘贴拦截钩子（只有
//! `on_paste_image`），而需要补的只有「有文件」这一种剪贴板状态——该状态下输入框本来
//! 就不会有任何反应，补发与正常粘贴不打架。`GetAsyncKeyState` 只读键态，不装系统钩子
//! （`WH_KEYBOARD_LL` 那种会被杀软当键盘记录器），且只在本进程的窗口处于前台时才看。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windui::prelude::Sender;

use crate::app::Msg;
use crate::lanshare::config::Config;
use crate::utils::clipboard;
use crate::utils::trace_log::trace;

/// 同一次按键会被上面几个触发点先后看到（彼此只差几毫秒）：这段时间内的重复触发
/// 一律当同一次，避免「焦点不在输入框」时 `on_shortcut` 与观察线程各发一遍。
///
/// 取 250ms 而不是更长：连按两下 Ctrl+V 发同一批文件没有意义，但真按两下也得让第二下
/// 有自己的机会——把窗口压到一次按键的时长（典型 50~120ms）之上、人的连按间隔之下。
const SAME_PRESS: Duration = Duration::from_millis(250);
/// 按键观察的轮询间隔：一次按键通常按 50ms 以上，16ms 足够不丢；空闲时两次系统调用。
///
/// 只有 Windows 的观察线程（[`watch_loop`]）在按这个节拍轮询，其余平台没有这条通路。
#[cfg(windows)]
const POLL: Duration = Duration::from_millis(16);

/// 上一条路径真正发出去的时刻。
static LAST_SEND: Mutex<Option<Instant>> = Mutex::new(None);

/// 认领这一次粘贴：同一次按键只让第一个到的人过。
///
/// 中毒的锁按内层值取用——这把锁只护一个时间戳，为它 panic 没有任何意义。
fn claim() -> bool {
    let now = Instant::now();
    let mut slot = match LAST_SEND.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(last) = *slot {
        if now.duration_since(last) < SAME_PRESS {
            return false;
        }
    }
    *slot = Some(now);
    true
}

/// 把剪贴板里的文件/位图转成一次发送。
///
/// 返回 `true` 表示这个键被我们用掉（确实有东西要发，或者同一次按键已经发过了）；
/// 剪贴板里既没文件也没能解的位图就返回 `false`，让框架照旧处理，不无端吞键。
pub(crate) fn from_clipboard(tx: &Sender<Msg>) -> bool {
    let files = clipboard::read_files();
    if !files.is_empty() {
        // 先读到东西再认领：只按 Ctrl+V 粘纯文本时不该占掉这 250ms，否则紧接着真去
        // 粘文件会被当成同一次按键的重复而丢掉。
        if !claim() {
            return true;
        }
        trace(&format!("Ctrl+V: 剪贴板 {} 个文件，转发送", files.len()));
        let _ = tx.send(Msg::SendPaths(files));
        return true;
    }

    let Some(bitmap) = clipboard::read_image() else {
        trace("Ctrl+V: 剪贴板里既没有文件也没有可解的位图");
        return false;
    };
    if !claim() {
        return true;
    }
    let path = clipboard::clip_target(&Config::image_cache_dir());
    // 截图工具给的本来就是 PNG：原样落盘，省一次解码再编码；只有 DIB 才需要我们自己编。
    let saved = match bitmap.png.as_deref() {
        Some(bytes) => clipboard::save_png_bytes(bytes, &path),
        None => clipboard::save_png(&bitmap.rgba, bitmap.width, bitmap.height, &path),
    };
    match saved {
        Ok(()) => {
            trace(&format!(
                "Ctrl+V: 剪贴板位图 {}×{} -> {}",
                bitmap.width,
                bitmap.height,
                path.display()
            ));
            let _ = tx.send(Msg::SendPaths(vec![path]));
            true
        }
        Err(error) => {
            // 存不下来就没有可发的东西：不吞这个键，免得用户按了 Ctrl+V 却毫无动静。
            trace(&format!("Ctrl+V: 位图落盘失败：{error}"));
            false
        }
    }
}

/// 拉起「Ctrl+V 发文件」的按键观察线程。
///
/// 只在 Windows 有实现；其余平台没有这条通路，`spawn_watch` 是个空操作——
/// 那边本就读不到 `CF_HDROP`，观察线程也无可补。
pub(crate) fn spawn_watch(tx: Sender<Msg>) {
    #[cfg(windows)]
    {
        let spawned = std::thread::Builder::new()
            .name("paste-watch".into())
            .spawn(move || watch_loop(tx));
        if let Err(error) = spawned {
            trace(&format!("paste-watch 线程起不来：{error}（输入框聚焦时 Ctrl+V 发文件不可用）"));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = tx;
    }
}

/// 观察线程主体：本进程窗口在前台时抓 Ctrl+V 的按下沿，只认「剪贴板里有文件」。
///
/// 位图有输入框的 `on_paste_image` 兜着、文本归输入框自己粘，这里都不碰——多插一手只
/// 会让同一次按键发两遍。UI 关了（消息发不出去）就退出。
#[cfg(windows)]
fn watch_loop(tx: Sender<Msg>) {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_V};

    let me = unsafe { GetCurrentProcessId() };
    let mut was_down = false;
    loop {
        std::thread::sleep(POLL);
        // 前台不是本进程时连键态都不读：两跳里省掉两次 `GetAsyncKeyState`，也避免把
        // 别的窗口里的 Ctrl+V 记进 `was_down`。落到后台的那一刻清掉边沿状态，切回来
        // 不会把「切回来之前就按着」当成一次新按下。
        if !foreground_is_ours(me) {
            was_down = false;
            continue;
        }
        let down = key_down(VK_V.0 as i32);
        let edge = down && !was_down;
        was_down = down;
        // 边沿而不是「按住」：按住 Ctrl+V 的自动重复只该发一次。
        if !edge || !key_down(VK_CONTROL.0 as i32) {
            continue;
        }
        let files = clipboard::read_files();
        // 有文本就不插手：输入框会自己把它粘进草稿，这不是本线程要补的那个洞。
        if files.is_empty() || clipboard::has_text() || !claim() {
            continue;
        }
        trace(&format!("Ctrl+V（观察线程）: 剪贴板 {} 个文件，转发送", files.len()));
        if tx.send(Msg::SendPaths(files)).is_err() {
            return;
        }
    }
}

/// 某个虚拟键当前是否按着（`GetAsyncKeyState` 的高位）。
#[cfg(windows)]
fn key_down(vk: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    // SAFETY: 纯查询，无参数无所有权。
    (unsafe { GetAsyncKeyState(vk) } as u16) & 0x8000 != 0
}

/// 前台窗口是否属于本进程。
///
/// 按进程号而不是窗口句柄判：windui 不对外给 HWND，而本进程的窗口不止主窗
/// （对话框、图片预览都算），只要前台是「我们家的」就认。
#[cfg(windows)]
fn foreground_is_ours(me: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: 句柄来自系统，进程号写在本栈上的 `pid` 里。
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid == me
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 同一次按键的两个触发点只该有一个过：紧接着的第二次认领必须被挡住。
    ///
    /// 不sleep 等窗口过期——250ms 的空转在单测里既慢又不稳，这里只断言「立即重复被挡」。
    #[test]
    fn the_same_press_is_claimed_only_once() {
        assert!(claim(), "第一次认领该通过");
        assert!(!claim(), "紧接着的第二次认领该被挡住");
    }
}
