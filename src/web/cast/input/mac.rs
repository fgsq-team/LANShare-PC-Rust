//! macOS 输入注入：CoreGraphics CGEvent，对应 `win.rs` 的 `SendInput` / `lin.rs` 的 XTest。
//!
//! 几个和另两端对齐的约定：
//! - **坐标落在被采集的那块屏上**。采集端走 `xcap::Monitor::all()` 的第 0 块
//!   （见 `source/mac/screen.rs` 与 `lanshare::cast::target`），这里用同一套枚举拿它的
//!   `x/y/width/height`（都是 Quartz 显示坐标的点单位，原点在主屏左上角、y 向下），
//!   于是归一化坐标与投屏画面对应。
//! - **按键用 `KeyboardEvent.code` 查 macOS 虚拟键码**。虚拟键码是物理键位（ANSI 命名
//!   只是美国 QWERTY 的叫法），与键盘布局无关；网页已经把布局解释成 `key` / `mods`，
//!   这里直接认 `code`，和 Windows / Linux 的做法一致。`text` 走
//!   `CGEventKeyboardSetUnicodeString`，中文与 emoji 不带键盘布局也能敲进去。
//! - **滚轮保持网页符号**：正 = 向上/向右，与 `CGEventCreateScrollWheelEvent2` 的
//!   `wheel1` / `wheel2` 同号（`Pixel` 单位）。
//! - **组合键整串连续投递**：修饰键按下 → 目标键按下/抬起 → 修饰键抬起，并在每个事件上
//!   写入 `CGEventFlags`，中间不夹别的输入，不会出现「Ctrl 松晚了」。
//!
//! 边界：CGEvent 注入要求「辅助功能」授权（`AXIsProcessTrusted`）；没授权时 `available()`
//! 返回 false，`model()` 报 `None`，网页不显示「控制」，V5 状态帧报 `none`。用户点控制时
//! 由 `prompt_permission()` 弹系统授权框。macOS 没有真触摸事件注入接口，手机端选
//! 「触摸映射」时退回鼠标事件（见 `mod.rs` 的 `TOUCH_MAPPED`）。

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    kCFBooleanTrue, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CGPoint,
    CFRetained, CFDictionary, CFString,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGKeyCode, CGMouseButton, CGScrollEventUnit,
};

// 辅助功能（Accessibility）授权查询与拉起系统授权框。
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C-unwind" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

/// 本机是否允许CGEvent注入；`model()` 与 V5 控制状态都看它。
pub fn available() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// 用户主动打开「控制」时拉起 macOS 的辅助功能授权弹窗（不会反复弹出，系统自己记状态）。
pub fn prompt_permission() {
    if available() {
        return;
    }
    // 构造 @{ "AXTrustedCheckOptionPrompt": @YES }，toll-free bridged 到 CFDictionary。
    let Some(key) = (unsafe {
        CFString::with_bytes(
            None,
            b"AXTrustedCheckOptionPrompt".as_ptr(),
            b"AXTrustedCheckOptionPrompt".len() as _,
            0x0800_0100, // kCFStringEncodingUTF8
            false,
        )
    }) else {
        return;
    };
    let Some(truth) = (unsafe { kCFBooleanTrue }) else { return };
    let key_ptr: *const c_void = (&*key as *const CFString).cast();
    let mut keys = [key_ptr];
    let mut values = [truth as *const _ as *const c_void];
    let options = unsafe {
        CFDictionary::new(
            None,
            keys.as_mut_ptr(),
            values.as_mut_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    unsafe { AXIsProcessTrustedWithOptions(options.as_deref().map_or(std::ptr::null(), |d| d as *const _ as *const c_void)) };
}

/// 被采集显示器的坐标。和采集端同一次序的第 0 个显示器。
#[derive(Clone, Copy, Debug)]
struct Bounds {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

static BOUNDS: Mutex<Option<(Instant, Bounds)>> = Mutex::new(None);
static PRESSED: AtomicUsize = AtomicUsize::new(0);

const BTN_LEFT: usize = 1;
const BTN_MIDDLE: usize = 2;
const BTN_RIGHT: usize = 4;
const BTN_BACK: usize = 8;
const BTN_FORWARD: usize = 16;

fn bounds() -> Bounds {
    let mut cache = BOUNDS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((at, current)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return *current;
    }
    let found = monitor_bounds().unwrap_or(Bounds { left: 0, top: 0, width: 1920, height: 1080 });
    *cache = Some((Instant::now(), found));
    found
}

/// 与采集端同一次序的第 0 个显示器（x/y 是 Quartz 全局坐标，points）。
fn monitor_bounds() -> Option<Bounds> {
    let monitor = xcap::Monitor::all().ok()?.into_iter().next()?;
    let width = monitor.width().ok()? as i32;
    let height = monitor.height().ok()? as i32;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds { left: monitor.x().ok()?, top: monitor.y().ok()?, width, height })
}

/// 归一化坐标 → Quartz 全局点坐标。最大下标取 width-1，右边缘那一像素也要点得到。
fn map_point(nx: f64, ny: f64, area: Bounds) -> (f64, f64) {
    let x = (nx * (area.width - 1) as f64).round().clamp(0.0, (area.width - 1) as f64);
    let y = (ny * (area.height - 1) as f64).round().clamp(0.0, (area.height - 1) as f64);
    (area.left as f64 + x, area.top as f64 + y)
}

fn point(nx: f64, ny: f64) -> (f64, f64) {
    map_point(nx, ny, bounds())
}

/// HID 系统状态源：让 CGEvent 自己维护修饰键/按键状态，不受 App 沙盒会话影响。
fn source() -> Option<CFRetained<CGEventSource>> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
}

fn post(event: Option<CFRetained<CGEvent>>) {
    if let Some(event) = event {
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
}

fn current_point() -> CGPoint {
    CGEvent::location(CGEvent::new(None).as_deref())
}

/// 网页五个键位 → (CGMouseButton, 物理按钮号, `PRESSED` 位)。
/// 0 左 1 中 2 右 3 后退 4 前进；越界按左键。中/侧键都走 OtherMouse 并写按钮号。
fn button_event(button: u8) -> (CGMouseButton, i64, usize) {
    match button {
        1 => (CGMouseButton::Center, 2, BTN_MIDDLE),
        2 => (CGMouseButton::Right, 1, BTN_RIGHT),
        3 => (CGMouseButton(3), 3, BTN_BACK),
        4 => (CGMouseButton(4), 4, BTN_FORWARD),
        _ => (CGMouseButton::Left, 0, BTN_LEFT),
    }
}

fn mouse_event(kind: CGEventType, pos: CGPoint, phys: CGMouseButton, number: i64) {
    let src = source();
    let event = CGEvent::new_mouse_event(src.as_deref(), kind, pos, phys);
    if let Some(event) = event {
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventButtonNumber, number);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
}

/// 有键按着时发对应拖拽事件，否则发 MouseMoved——macOS 应用靠事件类型区分拖拽与悬停。
pub fn move_to(nx: f64, ny: f64) {
    let (x, y) = point(nx, ny);
    let pos = CGPoint { x, y };
    let held = PRESSED.load(Ordering::Acquire);
    let kind = if held & BTN_LEFT != 0 {
        CGEventType::LeftMouseDragged
    } else if held & BTN_RIGHT != 0 {
        CGEventType::RightMouseDragged
    } else if held != 0 {
        CGEventType::OtherMouseDragged
    } else {
        CGEventType::MouseMoved
    };
    let number = if held == 0 {
        0
    } else {
        // 取当前按住的最后一个非左/右键的按钮号，拖拽事件也得带对按钮号
        [(BTN_MIDDLE, 2), (BTN_BACK, 3), (BTN_FORWARD, 4)]
            .into_iter()
            .rev()
            .find(|(bit, _)| held & bit != 0)
            .map(|(_, n)| n)
            .unwrap_or(0)
    };
    mouse_event(kind, pos, CGMouseButton::Left, number);
}

fn button_pair(button: u8) -> (CGEventType, CGEventType, CGMouseButton, i64, usize) {
    let (phys, number, bit) = button_event(button);
    let (down, up) = match number {
        0 => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp),
        1 => (CGEventType::RightMouseDown, CGEventType::RightMouseUp),
        _ => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp),
    };
    (down, up, phys, number, bit)
}

pub fn press(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (x, y) = point(nx, ny);
    let (down, _, phys, number, bit) = button_pair(button);
    PRESSED.fetch_or(bit, Ordering::AcqRel);
    // CGEvent 的按下/抬起必须带真实坐标，传 (0,0) 会把指针甩到主屏左上角
    mouse_event(down, CGPoint { x, y }, phys, number);
}

pub fn release(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (x, y) = point(nx, ny);
    let (_, up, phys, number, bit) = button_pair(button);
    PRESSED.fetch_and(!bit, Ordering::AcqRel);
    mouse_event(up, CGPoint { x, y }, phys, number);
}

/// 关闭控制 / 断开连接时抬起还压着的鼠标键，不给本机留一个卡住的拖拽。
pub fn release_pressed() {
    let held = PRESSED.swap(0, Ordering::AcqRel);
    if held == 0 {
        return;
    }
    let pos = current_point();
    for button in 0..=4 {
        if held & button_event(button).2 != 0 {
            let (_, up, phys, number, _) = button_pair(button);
            mouse_event(up, pos, phys, number);
        }
    }
}

/// 触屏语义：网页报「滚了零点几屏」，先按被采集屏的像素还原，再走像素滚轮。
pub fn wheel(dx: f64, dy: f64) {
    let area = bounds();
    wheel_pixels(dx * area.width as f64, dy * area.height as f64);
}

/// 像素位移 → CGEvent 滚轮。正号 = 向上/向右（网页已把浏览器 deltaY 取反）。
/// 位移不足一像素也保底发 1 像素，触控板的小滚动不会被抹成 0。
pub fn wheel_pixels(dx: f64, dy: f64) {
    let vy = wheel_step(dy);
    let vx = wheel_step(dx);
    if vx == 0 && vy == 0 {
        return;
    }
    let src = source();
    post(CGEvent::new_scroll_wheel_event2(src.as_deref(), CGScrollEventUnit::Pixel, 2, vy, vx, 0));
}

fn wheel_step(pixels: f64) -> i32 {
    if !pixels.is_finite() || pixels == 0.0 {
        return 0;
    }
    let rounded = pixels.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    if rounded == 0 {
        if pixels > 0.0 { 1 } else { -1 }
    } else {
        rounded
    }
}

// —————————————————————— 键盘 ——————————————————————

/// macOS 虚拟键码（HIToolbox/Events.h 的 kVK_*，与键盘布局无关）。
const KVK_RETURN: CGKeyCode = 0x24;
const KVK_TAB: CGKeyCode = 0x30;
const KVK_SPACE: CGKeyCode = 0x31;
const KVK_DELETE: CGKeyCode = 0x33; // Backspace
const KVK_ESCAPE: CGKeyCode = 0x35;
const KVK_RIGHT_COMMAND: CGKeyCode = 0x36;
const KVK_COMMAND: CGKeyCode = 0x37;
const KVK_SHIFT: CGKeyCode = 0x38;
const KVK_CAPS_LOCK: CGKeyCode = 0x39;
const KVK_OPTION: CGKeyCode = 0x3A;
const KVK_CONTROL: CGKeyCode = 0x3B;
const KVK_RIGHT_SHIFT: CGKeyCode = 0x3C;
const KVK_RIGHT_OPTION: CGKeyCode = 0x3D;
const KVK_RIGHT_CONTROL: CGKeyCode = 0x3E;
const KVK_FUNCTION: CGKeyCode = 0x3F;
const KVK_HOME: CGKeyCode = 0x73;
const KVK_PAGE_UP: CGKeyCode = 0x74;
const KVK_FORWARD_DELETE: CGKeyCode = 0x75; // Delete
const KVK_END: CGKeyCode = 0x77;
const KVK_PAGE_DOWN: CGKeyCode = 0x79;
const KVK_LEFT_ARROW: CGKeyCode = 0x7B;
const KVK_RIGHT_ARROW: CGKeyCode = 0x7C;
const KVK_DOWN_ARROW: CGKeyCode = 0x7D;
const KVK_UP_ARROW: CGKeyCode = 0x7E;

const KVK_KEYPAD_DECIMAL: CGKeyCode = 0x41;
const KVK_KEYPAD_MULTIPLY: CGKeyCode = 0x43;
const KVK_KEYPAD_PLUS: CGKeyCode = 0x45;
const KVK_KEYPAD_CLEAR: CGKeyCode = 0x47;
const KVK_KEYPAD_DIVIDE: CGKeyCode = 0x4B;
const KVK_KEYPAD_ENTER: CGKeyCode = 0x4C;
const KVK_KEYPAD_MINUS: CGKeyCode = 0x4E;
const KVK_KEYPAD_EQUALS: CGKeyCode = 0x51;
const KVK_KEYPAD_0: CGKeyCode = 0x52;

/// `KeyboardEvent.code` → macOS 虚拟键码。ANSI 字母按美国 QWERTY 物理位置排，
/// 与网页发来的物理键位一一对应；只有布局无关的键用专门常量。
fn virtual_key(code: &str) -> Option<CGKeyCode> {
    let bytes = code.as_bytes();
    if bytes.len() == 4 && &bytes[..3] == b"Key" {
        let letter = bytes[3].to_ascii_lowercase();
        if letter.is_ascii_lowercase() {
            return Some(match letter {
                b'a' => 0x00, b's' => 0x01, b'd' => 0x02, b'f' => 0x03,
                b'h' => 0x04, b'g' => 0x05, b'z' => 0x06, b'x' => 0x07,
                b'c' => 0x08, b'v' => 0x09, b'b' => 0x0B, b'q' => 0x0C,
                b'w' => 0x0D, b'e' => 0x0E, b'r' => 0x0F, b'y' => 0x10,
                b't' => 0x11, b'l' => 0x25, b'j' => 0x26, b'k' => 0x28,
                b'i' => 0x22, b'o' => 0x1F, b'p' => 0x23, b'u' => 0x20,
                b'n' => 0x2D, b'm' => 0x2E,
                _ => return None,
            });
        }
    }
    if bytes.len() == 6 && &bytes[..5] == b"Digit"
        && let Ok(digit) = code[5..].parse::<u8>()
        && digit < 10
    {
        return Some(match digit {
            0 => 0x1D, 1 => 0x12, 2 => 0x13, 3 => 0x14, 4 => 0x15,
            5 => 0x17, 6 => 0x16, 7 => 0x1A, 8 => 0x1C, 9 => 0x19,
            _ => return None,
        });
    }
    if bytes.len() >= 7 && &bytes[..6] == b"Numpad" {
        let rest = &code[6..];
        if let Ok(digit) = rest.parse::<u8>() && digit < 10 {
            // 0x5A 是 F20，8/9 跳过它落到 0x5B/0x5C
            return Some(match digit {
                8 => 0x5B,
                9 => 0x5C,
                n => KVK_KEYPAD_0 + n as CGKeyCode,
            });
        }
        return Some(match rest {
            "Decimal" => KVK_KEYPAD_DECIMAL,
            "Multiply" => KVK_KEYPAD_MULTIPLY,
            "Add" => KVK_KEYPAD_PLUS,
            "NumLock" | "Clear" => KVK_KEYPAD_CLEAR,
            "Divide" => KVK_KEYPAD_DIVIDE,
            "Enter" => KVK_KEYPAD_ENTER,
            "Subtract" => KVK_KEYPAD_MINUS,
            "Equal" => KVK_KEYPAD_EQUALS,
            _ => return None,
        });
    }
    if bytes.first() == Some(&b'F')
        && let Ok(index) = code[1..].parse::<u8>()
        && (1..=20).contains(&index)
    {
        return Some(match index {
            1 => 0x7A, 2 => 0x78, 3 => 0x63, 4 => 0x76, 5 => 0x60,
            6 => 0x61, 7 => 0x62, 8 => 0x64, 9 => 0x65, 10 => 0x6D,
            11 => 0x67, 12 => 0x6F, 13 => 0x69, 14 => 0x6B, 15 => 0x71,
            16 => 0x6A, 17 => 0x40, 18 => 0x4F, 19 => 0x50, 20 => 0x5A,
            _ => return None,
        });
    }
    Some(match code {
        "Escape" => KVK_ESCAPE,
        "Tab" => KVK_TAB,
        "Space" => KVK_SPACE,
        "Enter" => KVK_RETURN,
        "Backspace" => KVK_DELETE,
        "Delete" => KVK_FORWARD_DELETE,
        "Insert" => KVK_FORWARD_DELETE,
        "Home" => KVK_HOME,
        "End" => KVK_END,
        "PageUp" => KVK_PAGE_UP,
        "PageDown" => KVK_PAGE_DOWN,
        "ArrowUp" => KVK_UP_ARROW,
        "ArrowDown" => KVK_DOWN_ARROW,
        "ArrowLeft" => KVK_LEFT_ARROW,
        "ArrowRight" => KVK_RIGHT_ARROW,
        "CapsLock" => KVK_CAPS_LOCK,
        "NumLock" => KVK_KEYPAD_CLEAR,
        "PrintScreen" => KVK_FUNCTION,
        "Pause" => KVK_FUNCTION,
        "ContextMenu" => 0x6E,
        "ControlLeft" => KVK_CONTROL,
        "ControlRight" => KVK_RIGHT_CONTROL,
        "AltLeft" => KVK_OPTION,
        "AltRight" => KVK_RIGHT_OPTION,
        "ShiftLeft" => KVK_SHIFT,
        "ShiftRight" => KVK_RIGHT_SHIFT,
        "MetaLeft" | "OSLeft" => KVK_COMMAND,
        "MetaRight" | "OSRight" => KVK_RIGHT_COMMAND,
        "Semicolon" => 0x29,
        "Equal" => 0x18,
        "Comma" => 0x2B,
        "Minus" => 0x1B,
        "Period" => 0x2F,
        "Slash" => 0x2C,
        "Backquote" => 0x32,
        "BracketLeft" => 0x21,
        "Backslash" => 0x2A,
        "BracketRight" => 0x1E,
        "Quote" => 0x27,
        _ => return None,
    })
}

/// 同族修饰键（只认左键代表，与 `mods` 里按下的那一侧不叠两份）。
fn same_modifier_family(code: CGKeyCode) -> Option<CGKeyCode> {
    match code {
        KVK_CONTROL | KVK_RIGHT_CONTROL => Some(KVK_CONTROL),
        KVK_OPTION | KVK_RIGHT_OPTION => Some(KVK_OPTION),
        KVK_SHIFT | KVK_RIGHT_SHIFT => Some(KVK_SHIFT),
        KVK_COMMAND | KVK_RIGHT_COMMAND => Some(KVK_COMMAND),
        _ => None,
    }
}

fn key_event(code: CGKeyCode, down: bool, flags: CGEventFlags) {
    let src = source();
    let event = CGEvent::new_keyboard_event(src.as_deref(), code, down);
    if let Some(event) = event {
        CGEvent::set_flags(Some(&event), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
}

/// 一次按键：修饰键按下 → 目标键按下/抬起 → 修饰键抬起，整串按序投递。
pub fn key(code: &str, key: &str, mods: u32) {
    let Some(target) = virtual_key(code) else { return };
    let _ = key;
    // mods: 1 Ctrl, 2 Alt, 4 Shift, 8 Meta(Cmd)，与 win.rs / lin.rs 同口径。
    let mut held: Vec<(CGKeyCode, CGEventFlags)> = Vec::with_capacity(4);
    if mods & 1 != 0 {
        held.push((KVK_CONTROL, CGEventFlags::MaskControl));
    }
    if mods & 2 != 0 {
        held.push((KVK_OPTION, CGEventFlags::MaskAlternate));
    }
    if mods & 4 != 0 {
        held.push((KVK_SHIFT, CGEventFlags::MaskShift));
    }
    if mods & 8 != 0 {
        held.push((KVK_COMMAND, CGEventFlags::MaskCommand));
    }
    // 目标键自己就是修饰键（例如单独敲 Shift，浏览器同时带 shift 位）时别叠同族两份。
    if let Some(family) = same_modifier_family(target) {
        held.retain(|(code, _)| same_modifier_family(*code) != Some(family));
    }

    // 记录每按下一个修饰键后的累计 flags，抬键时按逆序退回上一档，
    // 避免 macOS 应用从 CGEventFlags 读到「键已抬起但 Cmd 还亮着」。
    let mut flags_at = Vec::with_capacity(held.len());
    let mut flags = CGEventFlags::empty();
    for &(_, bit) in &held {
        flags |= bit;
        flags_at.push(flags);
    }
    for (i, &(vk, _)) in held.iter().enumerate() {
        key_event(vk, true, flags_at[i]);
    }
    key_event(target, true, flags);
    key_event(target, false, flags);
    for (i, &(vk, _)) in held.iter().enumerate().rev() {
        let rest = if i == 0 { CGEventFlags::empty() } else { flags_at[i - 1] };
        key_event(vk, false, rest);
    }
}

/// 整段文本走 `CGEventKeyboardSetUnicodeString`：直接投 Unicode，不管当前是中英文还是
/// 什么键盘布局，中文和 emoji 都能打出来。按 64 个 UTF-16 单元分段，防止单次事件过大。
pub fn text(text: &str) {
    // 换行走物理 Return：CGEventKeyboardSetUnicodeString 里的 \n 多数应用不认
    let lines: Vec<String> = text.replace("\r\n", "\n").split('\n').map(str::to_owned).collect();
    for (index, line) in lines.iter().enumerate() {
        let units: Vec<u16> = line.encode_utf16().filter(|&u| u >= 0x20 && u != 0x7F).collect();
        for chunk in units.chunks(64) {
            let src = source();
            let down = CGEvent::new_keyboard_event(src.as_deref(), 0, true);
            let up = CGEvent::new_keyboard_event(src.as_deref(), 0, false);
            for event in [down.as_deref(), up.as_deref()].into_iter().flatten() {
                unsafe { CGEvent::keyboard_set_unicode_string(Some(event), chunk.len() as _, chunk.as_ptr()) };
            }
            post(down);
            post(up);
        }
        if index + 1 < lines.len() {
            key_event(KVK_RETURN, true, CGEventFlags::empty());
            key_event(KVK_RETURN, false, CGEventFlags::empty());
        }
    }
}

/// macOS 没有 CGEvent 真触摸接口；`mod.rs` 在 `via:"touch"` 时直接走上面的鼠标通路。
pub fn touch_release_all() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_map_to_documented_virtual_keycodes() {
        assert_eq!(virtual_key("KeyA"), Some(0x00));
        assert_eq!(virtual_key("KeyZ"), Some(0x06));
        assert_eq!(virtual_key("Digit0"), Some(0x1D));
        assert_eq!(virtual_key("Digit5"), Some(0x17));
        assert_eq!(virtual_key("Numpad0"), Some(0x52));
        assert_eq!(virtual_key("Numpad9"), Some(0x5C));
        assert_eq!(virtual_key("NumpadEnter"), Some(0x4C));
        assert_eq!(virtual_key("F1"), Some(0x7A));
        assert_eq!(virtual_key("F20"), Some(0x5A));
        assert_eq!(virtual_key("Enter"), Some(0x24));
        assert_eq!(virtual_key("Backspace"), Some(0x33));
        assert_eq!(virtual_key("Delete"), Some(0x75));
        assert_eq!(virtual_key("ArrowUp"), Some(0x7E));
        assert_eq!(virtual_key("ShiftLeft"), Some(0x38));
        assert_eq!(virtual_key("ShiftRight"), Some(0x3C));
        assert_eq!(virtual_key("MetaLeft"), Some(0x37));
        assert_eq!(virtual_key("MetaRight"), Some(0x36));
        assert_eq!(virtual_key("Backslash"), Some(0x2A));
        assert_eq!(virtual_key("Escape"), Some(0x35));
        assert_eq!(virtual_key("F21"), None);
        assert_eq!(virtual_key("Digit10"), None);
        assert_eq!(virtual_key("NumpadSplat"), None);
        assert_eq!(virtual_key(""), None);
    }

    /// 网页五个键位要落在互不相同的物理按钮上；越界一律退回左键。
    #[test]
    fn pointer_buttons_are_distinct_and_bounded() {
        let buttons: Vec<i64> = (0..5).map(button_event).map(|(_, number, _)| number).collect();
        assert_eq!(buttons, vec![0, 2, 1, 3, 4]);
        assert_eq!(button_event(9), (CGMouseButton::Left, 0, BTN_LEFT));
        let mut bits: Vec<usize> = (0..5).map(button_event).map(|(_, _, bit)| bit).collect();
        bits.sort_unstable();
        bits.dedup();
        assert_eq!(bits.len(), 5);
    }

    /// 归一化坐标要铺满整块屏，越界贴边而不是绕到负数。非主屏的 origin 偏移也要加上。
    #[test]
    fn points_cover_the_whole_monitor() {
        let area = Bounds { left: 100, top: -50, width: 1000, height: 500 };
        let map = |nx: f64, ny: f64| map_point(nx, ny, area);
        assert_eq!(map(0.0, 0.0), (100.0, -50.0));
        assert_eq!(map(1.0, 1.0), (1099.0, 449.0));
        assert_eq!(map(-0.5, 2.0), (100.0, 449.0));
        assert_eq!(map(0.5, 0.5), (600.0, 200.0));
    }

    /// 小位移不能四舍五入成 0，否则触控板滚动「明明滚了却没反应」。
    #[test]
    fn wheel_step_keeps_sign_for_subpixel_deltas() {
        assert_eq!(wheel_step(0.0), 0);
        assert_eq!(wheel_step(f64::NAN), 0);
        assert_eq!(wheel_step(0.2), 1);
        assert_eq!(wheel_step(-0.2), -1);
        assert_eq!(wheel_step(12.6), 13);
        assert_eq!(wheel_step(-12.6), -13);
    }

    #[test]
    fn modifier_flags_match_the_web_bitmask() {
        assert_eq!(CGEventFlags::MaskControl.bits(), 1 << 18);
        assert_eq!(CGEventFlags::MaskShift.bits(), 1 << 17);
        assert_eq!(CGEventFlags::MaskAlternate.bits(), 1 << 19);
        assert_eq!(CGEventFlags::MaskCommand.bits(), 1 << 20);
    }

    /// 真机探针：确认已授予「辅助功能」权限、CGEvent 能把指针挪到目标位置。
    /// 会动本机鼠标，所以默认 ignore；手跑 `cargo test --lib probe_cgevent -- --ignored`。
    #[test]
    #[ignore = "会真实移动本机鼠标指针，只在已授予辅助功能权限的桌面上手动跑"]
    fn probe_cgevent_moves_the_pointer() {
        assert!(available(), "未授予辅助功能权限");
        move_to(0.5, 0.5);
        let (want_x, want_y) = point(0.5, 0.5);
        let actual = CGEvent::location(CGEvent::new(None).as_deref());
        println!("目标 ({want_x},{want_y}) 实际 ({},{})", actual.x, actual.y);
        assert_eq!((actual.x, actual.y), (want_x, want_y));
    }
}
