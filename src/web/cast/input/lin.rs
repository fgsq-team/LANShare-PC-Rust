//! Linux 输入注入：X11 XTest 扩展，对应 `win.rs` 的 `SendInput`。
//!
//! 几个和 Windows 对齐的约定：
//! - **坐标必须落在被采集的那块屏上**。采集端走 `xcap::Monitor::all()` 的第 0 块
//!   （见 `source::lin::screen::xcap_loop`），这里用同一套枚举、同一个下标，
//!   拿到的矩形才和投屏画面里的像素一一对应。
//! - **按键要查当前键盘布局的 keycode**。网页发的是 `KeyboardEvent.code`（物理键位），
//!   XTest 收的是 keycode；启动时拉一次 `get_keyboard_mapping` 建反查表，
//!   不在表里的 code 就退化成按字符的 Unicode keysym（中文等走临时重映射）。
//! - **滚轮是离散的「格」**。网页给的是像素位移，按 ~100px/格折算并保留余数，
//!   否则触控板那种几像素的位移会被抹成 0。
//!
//! 限制：XTest 只作用于 X11 客户端，Wayland 原生应用收不到鼠标注入（Xwayland 里的
//! 窗口可以），这是 X11 后端本身的边界，见 `mod.rs` 里对 `model()` 的说明。
//! 真触摸（手机选「触摸映射」）走另一条路：mutter 私有 RemoteDesktop 接口的虚拟
//! 触摸屏，见 `touch.rs`；XTest 没有触摸能力，所以两者互不替代。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ConnectionExt as _, Keysym};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

mod touch;

/// 真触摸注入（手机端「触摸映射」帧）。返回 `false` = 这一帧没能在触摸通路完成，
/// 调用方应按 XTest 鼠标事件补一次。见 `touch.rs`。
pub fn touch(phase: &str, id: u32, nx: f64, ny: f64) -> bool {
    touch::touch(phase, id, nx, ny)
}

/// 抬起所有还贴着屏的虚拟手指并关掉触摸会话（关闭控制、断开连接、停止投屏时）。
pub fn touch_release_all() {
    touch::release_all();
}

// X11 keysym：x11rb 不带常量表，这里只列用到的。完整定义在
// /usr/include/X11/keysymdef.h，数值是 X11 协议的一部分，稳定不变。
const XK_SHIFT_L: Keysym = 0xffe1;
const XK_SHIFT_R: Keysym = 0xffe2;
const XK_CONTROL_L: Keysym = 0xffe3;
const XK_CONTROL_R: Keysym = 0xffe4;
const XK_ALT_L: Keysym = 0xffe9;
const XK_ALT_R: Keysym = 0xffea;
const XK_SUPER_L: Keysym = 0xffeb;
const XK_SUPER_R: Keysym = 0xffec;
/// Unicode 段的 keysym 基址：`0x01000000 | codepoint`。
const XK_UNICODE_OFFSET: Keysym = 0x0100_0000;

/// 被采集显示器的虚拟桌面矩形。和采集端同一套枚举，注入坐标才不会点偏。
#[derive(Clone, Copy, Debug)]
struct Bounds {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

struct State {
    conn: RustConnection,
    screen: u8,
    root: u32,
    /// keysym → (keycode, 是否需要 Shift)。level 0 优先，level 1 记为要 Shift。
    keysyms: HashMap<Keysym, (u8, bool)>,
    /// 没有映射时用于临时塞 Unicode keysym 的空闲 keycode（该键原本所有 level 都是 NoSymbol）。
    spare: Option<u8>,
}

/// 外层 `None` = 还没试过连接，`Some(None)` = 试过但没有 X11/XTest（无头/Wayland-only），
/// `Some(Some(_))` = 可用。失败后不再反复重连，免得 60Hz 的 move 每帧都去连一次 socket。
static STATE: OnceLock<Mutex<Option<Option<State>>>> = OnceLock::new();
static BOUNDS: OnceLock<Mutex<Option<(Instant, Bounds)>>> = OnceLock::new();
static PRESSED: AtomicUsize = AtomicUsize::new(0);
/// 滚轮像素余数：普通鼠标一格约 100px，触控板的小位移攒够一格再发。
static WHEEL: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));

const BTN_LEFT: usize = 1;
const BTN_MIDDLE: usize = 2;
const BTN_RIGHT: usize = 4;
const BTN_BACK: usize = 8;
const BTN_FORWARD: usize = 16;

/// X11 按钮号：1 左 2 中 3 右 8 后退(Xbutton1) 9 前进(Xbutton2)。
const XBUTTON_LEFT: u8 = 1;
const XBUTTON_MIDDLE: u8 = 2;
const XBUTTON_RIGHT: u8 = 3;
const XBUTTON_BACK: u8 = 8;
const XBUTTON_FORWARD: u8 = 9;

/// 一格滚轮约 100 像素，和 Windows 侧 `WHEEL_PIXEL_UNITS` 的口径一致。
const WHEEL_PIXELS: f64 = 100.0;

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let slot = STATE.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_none() {
        *guard = Some(connect());
    }
    guard.as_mut()?.as_mut().map(f)
}

fn connect() -> Option<State> {
    let (conn, screen_index) = x11rb::connect(None).ok()?;
    // 没有 XTest 就别建立状态：调用方会按「本机不支持」把控制开关关掉。
    let extension = conn.query_extension(b"XTEST").ok()?.reply().ok()?;
    if !extension.present {
        return None;
    }
    let setup = conn.setup();
    // 先拷出屏幕信息：setup 借用 conn，而 conn 随后要移进 State。
    let root = setup.roots.get(screen_index)?.root;
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let mapping = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = mapping.keysyms_per_keycode.max(1) as usize;

    let mut keysyms: HashMap<Keysym, (u8, bool)> = HashMap::new();
    let mut spare = None;
    for (index, keycode) in (min..=min.saturating_add(count - 1)).enumerate() {
        let levels = &mapping.keysyms[index.saturating_mul(per)..];
        let mut empty = true;
        for (level, &keysym) in levels.iter().take(per).enumerate() {
            if keysym != 0 {
                empty = false;
                // level 1/3 是要按 Shift 的那一层；0 优先，别被大写覆盖掉。
                keysyms.entry(keysym).or_insert((keycode, level % 2 == 1));
            }
        }
        if empty && spare.is_none() {
            spare = Some(keycode);
        }
    }
    let _ = conn.flush();
    Some(State {
        conn,
        screen: screen_index as u8,
        root,
        keysyms,
        spare,
    })
}

/// 发一次 XTest 假事件。motion 的 detail 是屏幕号，key/button 的 detail 是 keycode/按钮号。
/// 本机能不能注入：建过状态且 XTest 可用。`model()` 用它决定网页端要不要显示「控制」，
/// 纯 Wayland 会话（没有 X server / 没有 XTest）返回 false，别让网页空欢喜。
pub fn available() -> bool {
    with_state(|_| ()).is_some()
}

fn fake(conn: &RustConnection, event: u8, detail: u8, root: u32, x: i16, y: i16) {
    // time = CurrentTime(0)：让 X server 自己取当前时间，多帧连发不必等时间戳。
    let _ = conn.xtest_fake_input(event, detail, 0, root, x, y, 0);
    // X11 请求先进缓冲区，不 flush 的话 60Hz 的 move 会攒着一起发，看着就像卡顿。
    let _ = conn.flush();
}

fn bounds() -> Bounds {
    let slot = BOUNDS.get_or_init(|| Mutex::new(None));
    let mut cache = slot.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((at, current)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return *current;
    }
    let found = monitor_bounds().or_else(screen_bounds).unwrap_or(Bounds { left: 0, top: 0, width: 1920, height: 1080 });
    *cache = Some((Instant::now(), found));
    found
}

/// 与采集端同一次序的第 0 个显示器。
fn monitor_bounds() -> Option<Bounds> {
    let monitor = xcap::Monitor::all().ok()?.into_iter().next()?;
    let width = monitor.width().ok()? as i32;
    let height = monitor.height().ok()? as i32;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds { left: monitor.x().ok()?, top: monitor.y().ok()?, width, height })
}

/// xcap 枚举失败（无头 / Xwayland 未起）时退回 X server 报的屏幕尺寸。
fn screen_bounds() -> Option<Bounds> {
    let slot = STATE.get()?;
    let guard = slot.lock().ok()?;
    let state = guard.as_ref()?.as_ref()?;
    let screen = state.conn.setup().roots.get(state.screen as usize)?;
    Some(Bounds { left: 0, top: 0, width: screen.width_in_pixels as i32, height: screen.height_in_pixels as i32 })
}

/// 归一化坐标 → X11 根窗口绝对坐标。最大下标取 width-1，右边缘那一像素也要点得到。
fn point(nx: f64, ny: f64) -> (i16, i16) {
    let area = bounds();
    let x = (nx * (area.width.saturating_sub(1)) as f64).round().clamp(0.0, (area.width - 1) as f64) as i16;
    let y = (ny * (area.height.saturating_sub(1)) as f64).round().clamp(0.0, (area.height - 1) as f64) as i16;
    (area.left.saturating_add(x as i32) as i16, area.top.saturating_add(y as i32) as i16)
}

pub fn move_to(nx: f64, ny: f64) {
    with_state(|state| {
        let (x, y) = point(nx, ny);
        // XTestFakeMotionEvent：detail = 屏幕号，root = 该屏根窗口，root_x/root_y = 绝对坐标。
        fake(&state.conn, xproto::MOTION_NOTIFY_EVENT, state.screen, state.root, x, y);
    });
}

/// 键位号 → (X11 按钮号, `PRESSED` 位)。0 左 1 中 2 右 3 后退 4 前进；越界按左键。
fn button_event(button: u8) -> (u8, usize) {
    match button {
        1 => (XBUTTON_MIDDLE, BTN_MIDDLE),
        2 => (XBUTTON_RIGHT, BTN_RIGHT),
        3 => (XBUTTON_BACK, BTN_BACK),
        4 => (XBUTTON_FORWARD, BTN_FORWARD),
        _ => (XBUTTON_LEFT, BTN_LEFT),
    }
}

fn button_down(phys: u8) {
    with_state(|state| fake(&state.conn, xproto::BUTTON_PRESS_EVENT, phys, 0, 0, 0));
}

fn button_up(phys: u8) {
    with_state(|state| fake(&state.conn, xproto::BUTTON_RELEASE_EVENT, phys, 0, 0, 0));
}

pub fn press(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (phys, bit) = button_event(button);
    PRESSED.fetch_or(bit, Ordering::AcqRel);
    button_down(phys);
}

pub fn release(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (phys, bit) = button_event(button);
    PRESSED.fetch_and(!bit, Ordering::AcqRel);
    button_up(phys);
}

/// 关闭控制 / 断开连接时抬起还压着的鼠标键，不给本机留一个卡住的拖拽。
pub fn release_pressed() {
    let held = PRESSED.swap(0, Ordering::AcqRel);
    if held & BTN_LEFT != 0 {
        button_up(XBUTTON_LEFT);
    }
    if held & BTN_MIDDLE != 0 {
        button_up(XBUTTON_MIDDLE);
    }
    if held & BTN_RIGHT != 0 {
        button_up(XBUTTON_RIGHT);
    }
    if held & BTN_BACK != 0 {
        button_up(XBUTTON_BACK);
    }
    if held & BTN_FORWARD != 0 {
        button_up(XBUTTON_FORWARD);
    }
}

/// 网页报的是「滚了零点几屏」，先按被采集屏的像素还原，再走原生那条路折算。
pub fn wheel(dx: f64, dy: f64) {
    let area = bounds();
    wheel_pixels(dx * area.width as f64, dy * area.height as f64);
}

/// 像素位移 → X11 滚轮按钮。正号 = 向上/向右（网页侧已把浏览器 deltaY 取反）。
/// 4/5 是垂直滚轮，6/7 是水平滚轮。
pub fn wheel_pixels(dx: f64, dy: f64) {
    let mut acc = WHEEL.lock().unwrap_or_else(|error| error.into_inner());
    acc.0 += dx;
    acc.1 += dy;
    let (mut vx, mut vy) = *acc;

    while vy.abs() >= WHEEL_PIXELS {
        let button = if vy > 0.0 { 4 } else { 5 };
        button_down(button);
        button_up(button);
        vy -= vy.signum() * WHEEL_PIXELS;
    }
    while vx.abs() >= WHEEL_PIXELS {
        let button = if vx > 0.0 { 7 } else { 6 };
        button_down(button);
        button_up(button);
        vx -= vx.signum() * WHEEL_PIXELS;
    }
    *acc = (vx, vy);
}

fn keycode(state: &State, keysym: Keysym) -> Option<(u8, bool)> {
    state.keysyms.get(&keysym).copied().or_else(|| {
        // 同一族左右键互为兜底：只装了右手 Shift 的布局也要能按。
        let alternate = match keysym {
            XK_SHIFT_L => XK_SHIFT_R,
            XK_SHIFT_R => XK_SHIFT_L,
            XK_CONTROL_L => XK_CONTROL_R,
            XK_CONTROL_R => XK_CONTROL_L,
            XK_ALT_L => XK_ALT_R,
            XK_ALT_R => XK_ALT_L,
            XK_SUPER_L => XK_SUPER_R,
            XK_SUPER_R => XK_SUPER_L,
            _ => return None,
        };
        state.keysyms.get(&alternate).copied()
    })
}

fn fake_key(state: &State, code: u8, down: bool) {
    let event = if down { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT };
    fake(&state.conn, event, code, 0, 0, 0);
}

/// `KeyboardEvent.code` → X11 keysym。code 表示物理键位、不随布局变化，
/// 所以字母数字功能键按连号算；这里的取值是「未加 Shift 的那一层」，
/// 大写由 mods 里的 Shift 位负责（和 Windows 侧一致）。
fn keysym_for_code(code: &str) -> Option<Keysym> {
    let bytes = code.as_bytes();
    if bytes.len() == 4 && &bytes[..3] == b"Key" {
        let letter = bytes[3].to_ascii_lowercase();
        if letter.is_ascii_lowercase() {
            return Some(letter as Keysym);
        }
    }
    if bytes.len() == 6 && &bytes[..5] == b"Digit"
        && let Ok(digit) = code[5..].parse::<Keysym>()
        && digit < 10
    {
        return Some(0x30 + digit);
    }
    if bytes.len() >= 7 && &bytes[..6] == b"Numpad" {
        let rest = &code[6..];
        if let Ok(digit) = rest.parse::<Keysym>() && digit < 10 {
            return Some(0xffb0 + digit); // XK_KP_0 = 0xffb0
        }
        return Some(match rest {
            "Add" => 0xffab,
            "Subtract" => 0xffad,
            "Multiply" => 0xffaa,
            "Divide" => 0xffaf,
            "Decimal" => 0xffae,
            "Enter" => 0xff8d,
            _ => return None,
        });
    }
    if bytes.first() == Some(&b'F')
        && let Ok(index) = code[1..].parse::<Keysym>()
        && (1..=24).contains(&index)
    {
        return Some(0xffbd + index); // XK_F1 = 0xffbe
    }
    Some(match code {
        "Escape" => 0xff1b,
        "Tab" => 0xff09,
        "Space" => 0x20,
        "Enter" => 0xff0d,
        "Backspace" => 0xff08,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowUp" => 0xff52,
        "ArrowDown" => 0xff54,
        "ArrowLeft" => 0xff51,
        "ArrowRight" => 0xff53,
        "CapsLock" => 0xffe5,
        "NumLock" => 0xff7f,
        "ScrollLock" => 0xff14,
        "PrintScreen" => 0xff61,
        "Pause" => 0xff13,
        "ContextMenu" => 0xff67,
        "ControlLeft" | "ControlRight" => XK_CONTROL_L,
        "AltLeft" | "AltRight" => XK_ALT_L,
        "ShiftLeft" | "ShiftRight" => XK_SHIFT_L,
        "MetaLeft" | "MetaRight" | "OSLeft" | "OSRight" => XK_SUPER_L,
        "Semicolon" => 0x3b,
        "Equal" => 0x3d,
        "Comma" => 0x2c,
        "Minus" => 0x2d,
        "Period" => 0x2e,
        "Slash" => 0x2f,
        "Backquote" => 0x60,
        "BracketLeft" => 0x5b,
        "Backslash" => 0x5c,
        "BracketRight" => 0x5d,
        "Quote" => 0x27,
        _ => return None,
    })
}

/// 组合键一次性合成：修饰键按下 → 目标键按下 → 抬起 → 修饰键抬起。
/// 请求在同一条连接上按序发出，中途插不进别的输入，不会出现「Ctrl 松晚了」。
pub fn key(code: &str, key: &str, mods: u32) {
    with_state(|state| {
        let target = keysym_for_code(code)
            .or_else(|| key.chars().next().map(|ch| ch as Keysym))
            .and_then(|keysym| keycode(state, keysym));
        let Some((target_code, target_shift)) = target else { return };

        let mut held: Vec<u8> = Vec::with_capacity(5);
        if mods & 1 != 0 {
            held.extend(keycode(state, XK_CONTROL_L).map(|(code, _)| code));
        }
        if mods & 2 != 0 {
            held.extend(keycode(state, XK_ALT_L).map(|(code, _)| code));
        }
        if mods & 4 != 0 {
            held.extend(keycode(state, XK_SHIFT_L).map(|(code, _)| code));
        }
        if mods & 8 != 0 {
            held.extend(keycode(state, XK_SUPER_L).map(|(code, _)| code));
        }
        // 目标键自己就在 Shift 层（例如单独的 Shift 键被浏览器带上 shift 位）时别叠两层。
        if target_shift && !held.iter().any(|&code| Some(code) == keycode(state, XK_SHIFT_L).map(|(c, _)| c)) {
            held.extend(keycode(state, XK_SHIFT_L).map(|(code, _)| code));
        }

        for &code in &held {
            fake_key(state, code, true);
        }
        fake_key(state, target_code, true);
        fake_key(state, target_code, false);
        for &code in held.iter().rev() {
            fake_key(state, code, false);
        }
    });
}

/// 整段文本：ASCII 直接查布局，非 ASCII（中文、emoji）临时把一个空闲 keycode
/// 映射到 Unicode keysym，XTest 敲完再恢复。这是 X11 上没有原生 Unicode 输入的常规做法。
pub fn text(text: &str) {
    with_state(|state| {
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            let codepoint = ch as Keysym;
            let keysym = if codepoint < 0x80 { codepoint } else { XK_UNICODE_OFFSET | codepoint };
            if let Some((code, shift)) = keycode(state, keysym) {
                let shift_code = if shift { keycode(state, XK_SHIFT_L).map(|(c, _)| c) } else { None };
                if let Some(code) = shift_code {
                    fake_key(state, code, true);
                }
                fake_key(state, code, true);
                fake_key(state, code, false);
                if let Some(code) = shift_code {
                    fake_key(state, code, false);
                }
                continue;
            }
            let Some(spare) = state.spare else { continue };
            // 临时改这个 keycode 的映射；X11 请求按序执行，紧跟的假按键一定看到新映射。
            let _ = state.conn.change_keyboard_mapping(1, spare, 1, &[keysym]);
            fake_key(state, spare, true);
            fake_key(state, spare, false);
            let _ = state.conn.change_keyboard_mapping(1, spare, 1, &[0]);
            let _ = state.conn.flush();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_map_to_the_documented_keysyms() {
        assert_eq!(keysym_for_code("KeyA"), Some(0x61));
        assert_eq!(keysym_for_code("KeyZ"), Some(0x7a));
        assert_eq!(keysym_for_code("Digit0"), Some(0x30));
        assert_eq!(keysym_for_code("Digit9"), Some(0x39));
        assert_eq!(keysym_for_code("F1"), Some(0xffbe));
        assert_eq!(keysym_for_code("F24"), Some(0xffd5));
        assert_eq!(keysym_for_code("Numpad5"), Some(0xffb5));
        assert_eq!(keysym_for_code("NumpadEnter"), Some(0xff8d));
        assert_eq!(keysym_for_code("Enter"), Some(0xff0d));
        assert_eq!(keysym_for_code("ArrowUp"), Some(0xff52));
        assert_eq!(keysym_for_code("ShiftLeft"), Some(XK_SHIFT_L));
        assert_eq!(keysym_for_code("MetaRight"), Some(XK_SUPER_L));
        assert_eq!(keysym_for_code("Backslash"), Some(0x5c));
        assert_eq!(keysym_for_code("Escape"), Some(0xff1b));
        assert_eq!(keysym_for_code("F25"), None);
        assert_eq!(keysym_for_code("Digit10"), None);
        assert_eq!(keysym_for_code("NumpadSplat"), None);
        assert_eq!(keysym_for_code(""), None);
    }

    /// 网页的五个键位要落在互不相同的 X11 按钮上；越界一律退回左键。
    #[test]
    fn pointer_buttons_are_distinct_and_bounded() {
        let buttons: Vec<u8> = (0..5).map(button_event).map(|(phys, _)| phys).collect();
        assert_eq!(buttons, vec![1, 2, 3, 8, 9]);
        assert_eq!(button_event(9), (XBUTTON_LEFT, BTN_LEFT));
        let mut bits: Vec<usize> = (0..5).map(button_event).map(|(_, bit)| bit).collect();
        bits.sort_unstable();
        bits.dedup();
        assert_eq!(bits.len(), 5);
    }

    /// 归一化坐标要铺满整块屏，越界贴边而不是绕到负数（X11 会当成另一种事件）。
    #[test]
    fn points_cover_the_whole_monitor() {
        let area = Bounds { left: 100, top: 50, width: 1000, height: 500 };
        let map = |nx: f64, ny: f64| {
            let x = (nx * (area.width - 1) as f64).round().clamp(0.0, (area.width - 1) as f64) as i16;
            let y = (ny * (area.height - 1) as f64).round().clamp(0.0, (area.height - 1) as f64) as i16;
            (area.left + x as i32, area.top + y as i32)
        };
        assert_eq!(map(0.0, 0.0), (100, 50));
        assert_eq!(map(1.0, 1.0), (1099, 549));
        assert_eq!(map(-0.5, 2.0), (100, 549));
        assert_eq!(map(0.5, 0.5), (600, 300));
    }

    /// 真机探针：连接 X server、确认 XTest 可用、把指针挪到 (640,480) 再读回来核对。
    /// 会动本机鼠标，所以默认 ignore；手跑 `cargo test --lib probe_xtest -- --ignored`。
    #[test]
    #[ignore = "会真实移动本机鼠标指针，只在有 X server 的桌面上手动跑"]
    fn probe_xtest_moves_the_pointer() {
        assert!(available(), "X server / XTest 不可用");
        move_to(0.5, 0.5);
        let (want_x, want_y) = point(0.5, 0.5);
        with_state(|state| {
            let reply = state
                .conn
                .query_pointer(state.root)
                .expect("query_pointer 请求失败")
                .reply()
                .expect("query_pointer 回包失败");
            println!("目标 ({want_x},{want_y}) 实际 ({},{})", reply.root_x, reply.root_y);
            assert_eq!((reply.root_x, reply.root_y), (want_x, want_y));
        });
    }

    /// 中文/emoji 落在 Unicode keysym 段，不能和 ASCII 撞车。
    #[test]
    fn unicode_keysyms_do_not_collide_with_ascii() {
        let keysym = |ch: char| {
            let cp = ch as Keysym;
            if cp < 0x80 { cp } else { XK_UNICODE_OFFSET | cp }
        };
        assert_eq!(keysym('a'), 0x61);
        assert_eq!(keysym('中'), 0x0100_4e2d);
        assert_eq!(keysym('😀'), 0x0101_f600);
        assert_ne!(keysym('中'), keysym('a'));
    }
}
