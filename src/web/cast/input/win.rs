//! Windows 输入注入：`SetCursorPos` 定位 + `SendInput` 发键鼠事件，外加 `InjectTouchInput` 发真触摸点。
//!
//! 三个坑值得写明：
//! - **必须落在被采集的那块屏上**。投屏固定取 `xcap::Monitor::all()` 的第 0 个显示器
//!   （见 `source::win::screen`），多屏时按主屏算坐标就会点偏，所以这里用同一套枚举、
//!   同一个下标拿显示器矩形，映射关系和画面内容严格对应。
//! - **按键要带扫描码**。只给虚拟键码的话，读 DirectInput 立即设备的程序（游戏、部分
//!   截图与远控工具）收不到按键，所以每个键都补一次 `MapVirtualKeyW`。
//! - **手机端选「触摸映射」时不该出现鼠标箭头**。鼠标事件会把系统光标拽到点击点，投屏画面里
//!   看着就像在用鼠标；触摸注入走的是 `PT_TOUCH`，不支持触摸的老程序由系统自己折算成鼠标，
//!   而光标不参与，所以这条路压根不产生箭头。

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::HRESULT;
use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
    MapVirtualKeyW, SendInput, VkKeyScanW, INPUT,
    INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, MOUSEINPUT, VIRTUAL_KEY, VK_ADD, VK_APPS, VK_BACK,
    VK_CAPITAL, VK_CONTROL, VK_DECIMAL, VK_DELETE, VK_DOWN, VK_DIVIDE, VK_END,
    VK_ESCAPE, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MENU, VK_MULTIPLY, VK_NEXT, VK_NUMLOCK, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4,
    VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS,
    VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SCROLL, VK_SHIFT, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows::Win32::UI::Input::Pointer::{
    InjectTouchInput, InitializeTouchInjection, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_UPDATE, POINTER_FLAG_UP, POINTER_FLAGS, POINTER_INFO, POINTER_TOUCH_INFO,
    TOUCH_FEEDBACK_NONE,
};
// TOUCH_MASK_* 和 PT_TOUCH 一样在 WindowsAndMessaging 里（微软头文件把它们归给 winuser，
// Pointer 模块只有注入函数和结构体）
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PT_TOUCH, SetCursorPos, SM_CXSCREEN, SM_CYSCREEN, TOUCH_MASK_CONTACTAREA,
    TOUCH_MASK_ORIENTATION, TOUCH_MASK_PRESSURE,
};

use crate::utils::trace_log;

/// 被采集显示器的虚拟桌面矩形，和投屏画面的像素一一对应。
#[derive(Clone, Copy, Debug)]
struct Bounds {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// 显示器布局缓存：改分辨率、拔插显示器之后不用重启就能跟上，又不能每条移动事件都
/// 重新枚举一次显示器，所以取 2 秒的有效窗。
static BOUNDS: OnceLock<Mutex<Option<(Instant, Bounds)>>> = OnceLock::new();

/// 当前按下的鼠标键位图：左、中、右、后退、前进各占一位。网页在半途断开时靠它收尾。
static PRESSED: AtomicUsize = AtomicUsize::new(0);

const BTN_LEFT: usize = 1;
const BTN_MIDDLE: usize = 2;
const BTN_RIGHT: usize = 4;
const BTN_BACK: usize = 8;
const BTN_FORWARD: usize = 16;

/// 侧键的 `mouseData`：`XBUTTON1`=1（网页的 button 3，浏览器语义是「后退」）、
/// `XBUTTON2`=2（button 4，前进）。
const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

/// 滚轮一格 = 120 单位，默认一格约滚 100 像素，所以 1 像素位移 ≈ 1.2 单位。
const WHEEL_PIXEL_UNITS: f64 = 1.2;

fn bounds() -> Bounds {
    let slot = BOUNDS.get_or_init(|| Mutex::new(None));
    let mut cache = slot.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((at, current)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(2)
    {
        return *current;
    }
    let found = monitor_bounds().unwrap_or_else(primary_fallback);
    *cache = Some((Instant::now(), found));
    found
}

/// 与采集端同一次序的第 0 个显示器。枚举失败（无头、驱动异常）时返回 `None`。
fn monitor_bounds() -> Option<Bounds> {
    let monitor = xcap::Monitor::all().ok()?.into_iter().next()?;
    let width = monitor.width().ok()? as i32;
    let height = monitor.height().ok()? as i32;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds { left: monitor.x().ok()?, top: monitor.y().ok()?, width, height })
}

/// 退化成主屏尺寸：宁可坐标按主屏算，也不要因为一次枚举失败就彻底点不动。
fn primary_fallback() -> Bounds {
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    Bounds { left: 0, top: 0, width, height }
}

fn point(nx: f64, ny: f64) -> (i32, i32) {
    let area = bounds();
    // 最大下标取 width-1：右边缘那一像素也要点得到
    let x = (nx * (area.width - 1) as f64).round().clamp(0.0, (area.width - 1) as f64) as i32;
    let y = (ny * (area.height - 1) as f64).round().clamp(0.0, (area.height - 1) as f64) as i32;
    (area.left + x, area.top + y)
}

pub fn move_to(nx: f64, ny: f64) {
    let (x, y) = point(nx, ny);
    let _ = unsafe { SetCursorPos(x, y) };
}

/// 键位号 → (`事件标志`, `PRESSED` 里的位, `mouseData`)。
/// 两颗侧键在 Windows 上共用 `XDOWN`/`XUP`，只能靠 `mouseData` 分清是哪一颗。
fn button_event(button: u8, pressed: bool) -> (MOUSE_EVENT_FLAGS, usize, u32) {
    match (button, pressed) {
        (1, true) => (MOUSEEVENTF_MIDDLEDOWN, BTN_MIDDLE, 0),
        (1, false) => (MOUSEEVENTF_MIDDLEUP, BTN_MIDDLE, 0),
        (2, true) => (MOUSEEVENTF_RIGHTDOWN, BTN_RIGHT, 0),
        (2, false) => (MOUSEEVENTF_RIGHTUP, BTN_RIGHT, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, BTN_BACK, XBUTTON1),
        (3, false) => (MOUSEEVENTF_XUP, BTN_BACK, XBUTTON1),
        (4, true) => (MOUSEEVENTF_XDOWN, BTN_FORWARD, XBUTTON2),
        (4, false) => (MOUSEEVENTF_XUP, BTN_FORWARD, XBUTTON2),
        (_, true) => (MOUSEEVENTF_LEFTDOWN, BTN_LEFT, 0),
        (_, false) => (MOUSEEVENTF_LEFTUP, BTN_LEFT, 0),
    }
}

/// 按下某个键位。键位号沿用网页 `PointerEvent.button`：0 左 1 中 2 右 3 后退 4 前进。
pub fn press(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (flag, bit, data) = button_event(button, true);
    PRESSED.fetch_or(bit, Ordering::AcqRel);
    mouse(flag, data);
}

pub fn release(nx: f64, ny: f64, button: u8) {
    move_to(nx, ny);
    let (flag, bit, data) = button_event(button, false);
    PRESSED.fetch_and(!bit, Ordering::AcqRel);
    mouse(flag, data);
}

/// 抬起所有还按着的键。逐个单发：`SendInput` 一次只能带一个鼠标动作，
/// 想靠 `BUTTONUPMASK` 合并反而会把掩码本身当成事件发出去。
pub fn release_pressed() {
    let held = PRESSED.swap(0, Ordering::AcqRel);
    if held & BTN_LEFT != 0 {
        mouse(MOUSEEVENTF_LEFTUP, 0);
    }
    if held & BTN_MIDDLE != 0 {
        mouse(MOUSEEVENTF_MIDDLEUP, 0);
    }
    if held & BTN_RIGHT != 0 {
        mouse(MOUSEEVENTF_RIGHTUP, 0);
    }
    // 侧键的抬起同样要带 mouseData，否则系统不知道该放哪一颗
    if held & BTN_BACK != 0 {
        mouse(MOUSEEVENTF_XUP, XBUTTON1);
    }
    if held & BTN_FORWARD != 0 {
        mouse(MOUSEEVENTF_XUP, XBUTTON2);
    }
}

/// 触摸注入的 contact 上限，和手机端最多转发的手指数一致。
const TOUCH_MAX: u32 = 10;

/// 触摸点的接触半径（像素）：系统用它算接触区域，取真实指尖量级即可。
const TOUCH_RADIUS: i32 = 8;

/// 一次 contact 状态变更。`InjectTouchInput` 的 `pointerFlags` 组合是固定的：
/// 落下 = INRANGE|INCONTACT|DOWN，移动 = INRANGE|INCONTACT|UPDATE，抬起 = UP。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stroke {
    Down,
    Move,
    Up,
    Cancel,
}

impl Stroke {
    fn from_phase(phase: &str) -> Option<Self> {
        match phase {
            "begin" => Some(Self::Down),
            "move" => Some(Self::Move),
            "end" => Some(Self::Up),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }

    fn flags(self) -> POINTER_FLAGS {
        match self {
            Self::Down => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
            Self::Move => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE,
            Self::Up => POINTER_FLAG_UP,
            Self::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
        }
    }
}

/// 触摸注入的进程内状态。序列要跨 begin/move/end 保持同一 contact id 和上一帧坐标，
/// 所以只能放在模块级，不能像鼠标那样发完就忘。
#[derive(Default)]
struct Touch {
    /// `InitializeTouchInjection` 每进程只能成功一次，再调返回 `ERROR_ALREADY_INITIALIZED`。
    ready: bool,
    /// 这台机器注入不了触摸（没有触摸栈、被策略挡掉）：置位后一律退回鼠标，不再反复试。
    broken: bool,
    frame: u32,
    /// 已经上报过的拒绝错误码：同一个原因只说一次，60Hz 的 move 不该刷屏。
    reported: Option<HRESULT>,
    /// contact id → 最近一次成功注入的像素位置。抬起那一帧必须复述上一帧的坐标，
    /// 否则系统报 `ERROR_INVALID_PARAMETER` 并把所有 contact 一起取消。
    live: HashMap<u32, (i32, i32)>,
}

/// 两帧注入挨得太近（<0.1ms）时系统回这个：重试同一帧即可，不代表本机不支持触摸。
const ERROR_NOT_READY: HRESULT = HRESULT::from_win32(15);

static TOUCH: OnceLock<Mutex<Touch>> = OnceLock::new();

/// 本机能不能注入触摸。第一次调用时初始化，不行就记住，之后不再反复试。
/// 单独问一句是为了让「这一帧发歪了」和「这台机器没触摸」分开处理：前者只丢帧，
/// 后者才该退回鼠标，不然一次 `ERROR_NOT_READY` 就会在桌面上留下一次真鼠标点击。
pub fn touch_supported() -> bool {
    let gate = TOUCH.get_or_init(|| Mutex::new(Touch::default()));
    let mut state = gate.lock().unwrap_or_else(|error| error.into_inner());
    init_touch(&mut state)
}

/// 用真触摸点注入一段手指轨迹。调用前先用 `touch_supported` 确认过。
///
/// 每次调用都重发**桌面上全部** contact：`InjectTouchInput` 要的是完整接触集合，只报动了
/// 的那一根，另一根会被系统当成抬起，双指缩放当场散架。
///
/// 返回 `false` = 这一帧没能注入，调用方该按鼠标通路补一次，别让手机的手指点到地上。
pub fn touch(phase: &str, id: u32, nx: f64, ny: f64) -> bool {
    let Some(mut stroke) = Stroke::from_phase(phase) else { return false };
    // 手机端的指针序号直接当 contact id 用；越界的并到最后一位，免得超出 maxCount 被系统整帧拒绝
    let id = id.min(TOUCH_MAX - 1);
    let gate = TOUCH.get_or_init(|| Mutex::new(Touch::default()));
    let mut state = gate.lock().unwrap_or_else(|error| error.into_inner());
    if !state.ready {
        return false;
    }
    let at = point(nx, ny);
    let known = state.live.contains_key(&id);
    // 手机端切后台、丢包都可能让 begin/end 漏掉：没登记的手指按移动补成落下，
    // 没落过的抬起直接丢掉——发一个凭空 UP 会让系统把整桌 contact 全取消。
    // 没落过的抬起算「这一帧不用补」：本来就没有接触，鼠标那边也没有按压要收尾。
    if !known {
        match stroke {
            Stroke::Move | Stroke::Down => stroke = Stroke::Down,
            Stroke::Up | Stroke::Cancel => return true,
        }
    } else if stroke == Stroke::Down {
        // 同一根手指重复 begin（网页重连后没收到 end）当成移动，别让系统见到两次 DOWN
        stroke = Stroke::Move;
    }
    if stroke == Stroke::Down || stroke == Stroke::Move {
        state.live.insert(id, at);
    }
    state.frame = state.frame.wrapping_add(1);
    // 其余手指没动，但这一帧也得带着它们一起发，位置用各自的登记值
    let idle = Stroke::Move.flags();
    let mut contacts: Vec<POINTER_TOUCH_INFO> = state
        .live
        .iter()
        .map(|(contact, pos)| {
            let flags = if *contact == id { stroke.flags() } else { idle };
            contact_info(*contact, *pos, flags, state.frame)
        })
        .collect();
    if stroke == Stroke::Up || stroke == Stroke::Cancel {
        state.live.remove(&id);
    }
    if contacts.is_empty() {
        return true;
    }
    match inject(&mut contacts) {
        Ok(()) => true,
        Err(error) => {
            // 同一错误码只报一次：move 是 60Hz，逐帧刷屏会把日志冲走、什么也看不出来
            if state.reported != Some(error.code()) {
                state.reported = Some(error.code());
                trace_log::trace(&format!(
                    "input 触摸注入被拒（{error} 0x{:08X}）phase={phase} id={id} 接触数={}",
                    error.code().0 as u32,
                    contacts.len()
                ));
            }
            // 落下那一帧（重试之后）仍被拒 = 这台机器不认触摸，别把手机后续的点击全丢在地上：
            // 记住不可用，让这一帧和后面的都走鼠标通路。ERROR_NOT_READY 是两帧挨太近的瞬时态，
            // 不算拒绝，否则一次抖动就在桌面上凭空按出一记左键。
            if stroke == Stroke::Down && error.code() != ERROR_NOT_READY {
                state.broken = true;
                state.ready = false;
                state.live.clear();
                trace_log::trace("input 触摸注入不可用，退回鼠标事件");
            }
            false
        }
    }
}

/// 断开、关闭控制、切回鼠标模式时把还贴在屏幕上的手指全部抬掉，
/// 不给本机留一根一直在拖的幽灵手指。
pub fn touch_release_all() {
    let gate = TOUCH.get_or_init(|| Mutex::new(Touch::default()));
    let mut state = gate.lock().unwrap_or_else(|error| error.into_inner());
    if !state.ready || state.live.is_empty() {
        return;
    }
    let held: Vec<(u32, (i32, i32))> = state.live.drain().collect();
    state.frame = state.frame.wrapping_add(1);
    let mut contacts: Vec<POINTER_TOUCH_INFO> =
        held.iter().map(|(id, pos)| contact_info(*id, *pos, Stroke::Cancel.flags(), state.frame)).collect();
    let count = contacts.len();
    if inject(&mut contacts).is_ok() {
        trace_log::trace(&format!("input 触摸收尾 抬起 {count} 指"));
    }
}

fn init_touch(state: &mut Touch) -> bool {
    if state.ready {
        return true;
    }
    if state.broken {
        return false;
    }
    // TOUCH_FEEDBACK_NONE：不在本机画触摸涟漪，手机屏幕上已经有自己的触点回显
    match unsafe { InitializeTouchInjection(TOUCH_MAX, TOUCH_FEEDBACK_NONE) } {
        Ok(()) => {
            state.ready = true;
            trace_log::trace("input 触摸注入就绪");
            true
        }
        Err(error) => {
            state.broken = true;
            trace_log::trace(&format!("input 触摸注入不可用（{error}），退回鼠标事件"));
            false
        }
    }
}

fn contact_info(id: u32, (x, y): (i32, i32), flags: POINTER_FLAGS, frame: u32) -> POINTER_TOUCH_INFO {
    let spot = POINT { x, y };
    POINTER_TOUCH_INFO {
        pointerInfo: POINTER_INFO {
            pointerType: PT_TOUCH,
            pointerId: id,
            frameId: frame,
            pointerFlags: flags,
            sourceDevice: HANDLE::default(),
            hwndTarget: HWND::default(),
            ptPixelLocation: spot,
            ptPixelLocationRaw: spot,
            historyCount: 1,
            ..Default::default()
        },
        touchFlags: 0,
        touchMask: TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE,
        rcContact: RECT { left: x - TOUCH_RADIUS, top: y - TOUCH_RADIUS, right: x + TOUCH_RADIUS, bottom: y + TOUCH_RADIUS },
        rcContactRaw: RECT::default(),
        orientation: 0,
        // 压力给中值 512：0 会让部分应用把这次接触当成悬停而不是触摸
        pressure: 512,
    }
}

/// 相邻两帧间隔不足 0.1ms 时系统回 `ERROR_NOT_READY`，按文档重发同一帧即可；
/// 只重试一次，宁可丢一帧也不要卡住读输入的线程。两次都不行时报回**第一次**的错误码，
/// 因为第二次往往是同一个原因，留着它才好对着文档查。
fn inject(contacts: &mut [POINTER_TOUCH_INFO]) -> windows::core::Result<()> {
    match unsafe { InjectTouchInput(contacts) } {
        Ok(()) => Ok(()),
        Err(first) => {
            std::thread::sleep(Duration::from_micros(1_200));
            unsafe { InjectTouchInput(contacts) }.map_err(|_| first)
        }
    }
}

/// 滚轮（触屏语义）：网页报的是「滚了零点几屏」，先按被采集屏的像素还原，再走原生那条路折算。
pub fn wheel(dx: f64, dy: f64) {
    let area = bounds();
    wheel_pixels(dx * area.width as f64, dy * area.height as f64);
}

/// 滚轮（原生语义）：`dx`/`dy` 是网页上的 CSS 像素位移，正号 = 向上/向右，
/// 和 Windows 的滚轮 delta 同号（浏览器 `deltaY` 向下为正，网页侧已经取反过了）。
///
/// **不碰光标**：滚轮和移动光标是两件独立的事，滚动的时候光标可能正停在别处、也可能正在被
/// 别的指针移动，这里 `SetCursorPos` 就等于把用户的滚轮变成了拖指针。Windows 的滚轮投给光标
/// 当前所在窗口——光标该去哪由「点击」和「光标跟随」决定，不由滚轮决定。
pub fn wheel_pixels(dx: f64, dy: f64) {
    if dy != 0.0 {
        mouse(MOUSEEVENTF_WHEEL, wheel_units(dy));
    }
    if dx != 0.0 {
        mouse(MOUSEEVENTF_HWHEEL, wheel_units(dx));
    }
}

/// 像素位移 → Windows 滚轮单位（一格 120）。触控板的小位移不能四舍五入成 0，
/// 否则「明明滚了却没反应」；按方向保留最小一格，手感也更接近系统自己的滚动。
fn wheel_units(pixels: f64) -> u32 {
    let units = (pixels * WHEEL_PIXEL_UNITS).round();
    let units = if units == 0.0 {
        if pixels > 0.0 { 1.0 } else { -1.0 }
    } else {
        units
    };
    units.clamp(i32::MIN as f64, i32::MAX as f64) as i32 as u32
}

/// 一次按键：修饰键按下 → 目标键按下 → 目标键抬起 → 修饰键抬起，整串一次性提交。
/// 系统按数组顺序投递，中途插不进别的输入，所以不会出现「Ctrl 松晚了，把后面几步
/// 全带成组合键」，也不需要服务端维护按键状态。
pub fn key(code: &str, key: &str, mods: u32) {
    let Some(target) = virtual_key(code).or_else(|| scanned_key(key)) else { return };
    let mut held: Vec<VIRTUAL_KEY> = Vec::with_capacity(4);
    if mods & 1 != 0 {
        held.push(VK_LCONTROL);
    }
    if mods & 2 != 0 {
        held.push(VK_LMENU);
    }
    if mods & 4 != 0 {
        held.push(VK_LSHIFT);
    }
    if mods & 8 != 0 {
        held.push(VK_LWIN);
    }
    // 目标键自己就是修饰键时（比如单独敲 Shift，浏览器同时会给 shift 修饰位），
    // 再叠一层就变成 Shift+Shift，把同族的修饰键剔掉
    held.retain(|vk| !same_family(*vk, target));

    let mut inputs: Vec<INPUT> = Vec::with_capacity(held.len() * 2 + 2);
    for vk in &held {
        inputs.push(keyboard(*vk, false));
    }
    inputs.push(keyboard(target, false));
    inputs.push(keyboard(target, true));
    for vk in held.iter().rev() {
        inputs.push(keyboard(*vk, true));
    }
    let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

/// 整段文本走 `VK_PACKET`（`wVk = 0` + `KEYEVENTF_UNICODE`）：系统直接投 `WM_CHAR`，
/// 不用管对面现在是中文还是英文键盘布局，中文和 emoji 才打得出来。
pub fn text(text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    // 一次 `SendInput` 塞太多条目会被系统丢掉，按 64 字符分段
    for chunk in units.chunks(64) {
        let mut inputs: Vec<INPUT> = Vec::with_capacity(chunk.len() * 2);
        for unit in chunk {
            inputs.push(unicode_input(*unit, false));
        }
        for unit in chunk {
            inputs.push(unicode_input(*unit, true));
        }
        let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: u32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    let _ = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

fn keyboard(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) } as u16;
    let mut flags: KEYBD_EVENT_FLAGS = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: if up { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP } else { KEYEVENTF_UNICODE },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 右侧 Ctrl/Alt、小键盘除号、方向键、Insert/Delete/Home/End/PageUp/PageDown/NumLock
/// 都要带扩展键标志，否则在部分程序里和左侧同名键分不清。
fn is_extended(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_RCONTROL
            | VK_RMENU
            | VK_DIVIDE
            | VK_NUMLOCK
            | VK_SNAPSHOT
            | VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_NEXT
            | VK_PRIOR
    )
}

/// 左右修饰键算同一个族。
fn same_family(a: VIRTUAL_KEY, b: VIRTUAL_KEY) -> bool {
    let family = |vk: VIRTUAL_KEY| match vk {
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => 1,
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => 2,
        VK_MENU | VK_LMENU | VK_RMENU => 3,
        _ => 0,
    };
    let (x, y) = (family(a), family(b));
    x != 0 && x == y
}

/// `KeyboardEvent.code` → 虚拟键码。`code` 表示物理键位、不随键盘布局变化，
/// 所以字母数字功能键都能按连号算，剩下的逐个列。
fn virtual_key(code: &str) -> Option<VIRTUAL_KEY> {
    let bytes = code.as_bytes();
    if bytes.len() >= 4 && &bytes[..3] == b"Key" {
        let letter = bytes[3].to_ascii_uppercase();
        if letter.is_ascii_uppercase() {
            return Some(VIRTUAL_KEY(u16::from(letter)));
        }
    }
    if bytes.len() >= 6 && &bytes[..5] == b"Digit"
        && let Ok(digit) = code[5..].parse::<u16>()
        && digit < 10
    {
        return Some(VIRTUAL_KEY(0x30 + digit));
    }
    if bytes.len() >= 7 && &bytes[..6] == b"Numpad" {
        let rest = &code[6..];
        if let Ok(digit) = rest.parse::<u16>() && digit < 10 {
            return Some(VIRTUAL_KEY(0x60 + digit));
        }
        return Some(match rest {
            "Add" => VK_ADD,
            "Subtract" => VK_SUBTRACT,
            "Multiply" => VK_MULTIPLY,
            "Divide" => VK_DIVIDE,
            "Decimal" => VK_DECIMAL,
            "Enter" => VK_RETURN,
            _ => return None,
        });
    }
    if bytes.first() == Some(&b'F')
        && let Ok(index) = code[1..].parse::<u16>()
        && (1..=24).contains(&index)
    {
        // F1..F24 连续排在 0x70..0x87
        return Some(VIRTUAL_KEY(0x6F + index));
    }
    let named = match code {
        "Escape" => VK_ESCAPE,
        "Tab" => VK_TAB,
        "Space" => VK_SPACE,
        "Enter" => VK_RETURN,
        "Backspace" => VK_BACK,
        "Delete" => VK_DELETE,
        "Insert" => VK_INSERT,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        "ArrowUp" => VK_UP,
        "ArrowDown" => VK_DOWN,
        "ArrowLeft" => VK_LEFT,
        "ArrowRight" => VK_RIGHT,
        "CapsLock" => VK_CAPITAL,
        "NumLock" => VK_NUMLOCK,
        "ScrollLock" => VK_SCROLL,
        "PrintScreen" => VK_SNAPSHOT,
        "Pause" => VK_PAUSE,
        "ContextMenu" => VK_APPS,
        "ControlLeft" => VK_LCONTROL,
        "ControlRight" => VK_RCONTROL,
        "AltLeft" => VK_LMENU,
        "AltRight" => VK_RMENU,
        "ShiftLeft" => VK_LSHIFT,
        "ShiftRight" => VK_RSHIFT,
        "MetaLeft" | "OSLeft" => VK_LWIN,
        "MetaRight" | "OSRight" => VK_RWIN,
        "Semicolon" => VK_OEM_1,
        "Equal" => VK_OEM_PLUS,
        "Comma" => VK_OEM_COMMA,
        "Minus" => VK_OEM_MINUS,
        "Period" => VK_OEM_PERIOD,
        "Slash" => VK_OEM_2,
        "Backquote" => VK_OEM_3,
        "BracketLeft" => VK_OEM_4,
        "Backslash" => VK_OEM_5,
        "BracketRight" => VK_OEM_6,
        "Quote" => VK_OEM_7,
        _ => return None,
    };
    Some(named)
}

/// `code` 认不出来时（非美标键盘、部分浏览器只给 `key`）退化成按字符查键盘布局。
/// `VkKeyScanW` 返回的高 8 位是该字符需要的修饰键状态，这里只取键码：
/// 修饰位以浏览器给的为准，不由布局反推。
fn scanned_key(key: &str) -> Option<VIRTUAL_KEY> {
    let unit = key.encode_utf16().next()?;
    let scanned = unsafe { VkKeyScanW(unit) };
    if scanned < 0 {
        return None;
    }
    Some(VIRTUAL_KEY((scanned & 0xFF) as u16))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 网页发的是 `KeyboardEvent.code`，键码对不上就是按键全废，所以逐个核对。
    #[test]
    fn codes_map_to_the_documented_virtual_keys() {
        assert_eq!(virtual_key("KeyA"), Some(VIRTUAL_KEY(0x41)));
        assert_eq!(virtual_key("KeyZ"), Some(VIRTUAL_KEY(0x5A)));
        assert_eq!(virtual_key("Digit0"), Some(VIRTUAL_KEY(0x30)));
        assert_eq!(virtual_key("Digit9"), Some(VIRTUAL_KEY(0x39)));
        assert_eq!(virtual_key("F1"), Some(VIRTUAL_KEY(0x70)));
        assert_eq!(virtual_key("F24"), Some(VIRTUAL_KEY(0x87)));
        assert_eq!(virtual_key("Numpad5"), Some(VIRTUAL_KEY(0x65)));
        assert_eq!(virtual_key("NumpadEnter"), Some(VK_RETURN));
        assert_eq!(virtual_key("Enter"), Some(VK_RETURN));
        assert_eq!(virtual_key("ArrowUp"), Some(VK_UP));
        assert_eq!(virtual_key("ShiftLeft"), Some(VK_LSHIFT));
        assert_eq!(virtual_key("MetaRight"), Some(VIRTUAL_KEY(0x5C)));
        assert_eq!(virtual_key("Backslash"), Some(VIRTUAL_KEY(0xDC)));
        assert_eq!(virtual_key("Escape"), Some(VK_ESCAPE));
        assert_eq!(virtual_key("F25"), None);
        assert_eq!(virtual_key("Digit10"), None);
        assert_eq!(virtual_key("NumpadSplat"), None);
        assert_eq!(virtual_key(""), None);
    }

    #[test]
    fn modifier_families_dedupe_the_chord() {
        assert!(same_family(VK_LSHIFT, VK_SHIFT));
        assert!(same_family(VK_RCONTROL, VK_LCONTROL));
        assert!(same_family(VK_LMENU, VK_MENU));
        assert!(!same_family(VK_LSHIFT, VK_LCONTROL));
        assert!(!same_family(VK_TAB, VK_SHIFT), "非修饰键不该和任何人同族");
    }

    /// 归一化坐标要铺满整块屏，两端都点得到，越界贴边而不是跳到别的显示器。
    #[test]
    fn points_cover_the_whole_monitor() {
        let area = Bounds { left: 100, top: 50, width: 1000, height: 500 };
        let map = |nx: f64, ny: f64| {
            let x = (nx * (area.width - 1) as f64).round().clamp(0.0, (area.width - 1) as f64) as i32;
            let y = (ny * (area.height - 1) as f64).round().clamp(0.0, (area.height - 1) as f64) as i32;
            (area.left + x, area.top + y)
        };
        assert_eq!(map(0.0, 0.0), (100, 50));
        assert_eq!(map(1.0, 1.0), (1099, 549));
        assert_eq!(map(-0.5, 2.0), (100, 549));
        assert_eq!(map(0.5, 0.5), (600, 300));
    }

    /// 五个键位的按下与抬起必须成对，侧键还要带对数据位：抬错一颗，Windows 会把
    /// 另一颗当成「新按下」，网页半途断开时本机就多了个卡住的侧键。
    #[test]
    fn pointer_buttons_pair_up_with_their_data() {
        for button in 0..5u8 {
            let (down, down_bit, down_data) = button_event(button, true);
            let (up, up_bit, up_data) = button_event(button, false);
            assert_eq!(down_bit, up_bit, "键位 {button} 的按下和抬起要落在同一位");
            assert_eq!(down_data, up_data, "键位 {button} 的侧键数据位要一致");
            assert_ne!(down, up, "按下和抬起不能是同一个事件");
        }
        assert_eq!(button_event(3, true), (MOUSEEVENTF_XDOWN, BTN_BACK, XBUTTON1));
        assert_eq!(button_event(4, false), (MOUSEEVENTF_XUP, BTN_FORWARD, XBUTTON2));
        assert_eq!(button_event(9, true), (MOUSEEVENTF_LEFTDOWN, BTN_LEFT, 0), "越界键位退回左键");
    }

    /// 一格滚轮 120 单位约等于 100 像素；触控板那种不到半格的小位移不能被四舍五入抹掉，
    /// 否则「明明滚了却一点不动」。
    #[test]
    fn wheel_pixels_round_to_a_scrollable_amount() {
        assert_eq!(wheel_units(100.0), 120);
        assert_eq!(wheel_units(-100.0) as i32, -120);
        assert_eq!(wheel_units(33.0), 40);
        assert_eq!(wheel_units(0.2), 1);
        assert_eq!(wheel_units(-0.2) as i32, -1);
    }

    /// 手机端四个 phase 都要有落点，认不出来的一律不注入（免得把乱码当成落下）。
    #[test]
    fn phases_map_to_the_four_strokes() {
        assert_eq!(Stroke::from_phase("begin"), Some(Stroke::Down));
        assert_eq!(Stroke::from_phase("move"), Some(Stroke::Move));
        assert_eq!(Stroke::from_phase("end"), Some(Stroke::Up));
        assert_eq!(Stroke::from_phase("cancel"), Some(Stroke::Cancel));
        assert_eq!(Stroke::from_phase(""), None);
        assert_eq!(Stroke::from_phase("hover"), None);
    }

    /// 落下/移动必须带 INRANGE|INCONTACT，抬起只留 UP：少一位系统就把这次接触当成悬停，
    /// 多一位（抬起还带 INCONTACT）则整桌 contact 会被取消，手指就永远拖在屏幕上。
    #[test]
    fn strokes_carry_the_documented_flag_combinations() {
        let bits = |s: Stroke| s.flags().0;
        assert_eq!(bits(Stroke::Down), 2 | 4 | 65536);
        assert_eq!(bits(Stroke::Move), 2 | 4 | 131072);
        assert_eq!(bits(Stroke::Up), 262144);
        assert_eq!(bits(Stroke::Cancel), 262144 | 32768);
        assert_eq!(bits(Stroke::Up) & 4, 0, "抬起不该再声称仍在接触");
    }

    // 文档确认 `InitializeTouchInjection` 返回 BOOL（非 0 = 成功），crate 的 `.ok()` 语义是对的。
    // 这里仍然直连 user32，是为了把「初始化到底成没成」和「注入到底成没成、各自的 last error
    // 到底是什么」分开量——绑定层会把两步的错误码混成同一个数字。
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "InitializeTouchInjection"]
        fn raw_init(maxcount: u32, dwmode: u32) -> i32;
        #[link_name = "InjectTouchInput"]
        fn raw_inject(count: u32, contacts: *const POINTER_TOUCH_INFO) -> i32;
    }

    /// 本机到底让不让注入触摸。**2026-12-15 在一台 2560x1440 无触摸屏的台式机上实测**：
    /// `InitializeTouchInjection` 对 maxCount = 1/2/5/10/256 全部返回 FALSE，last error
    /// 87（`ERROR_INVALID_PARAMETER`），于是 `InjectTouchInput` 一律返回 FALSE + 5
    /// （`ERROR_ACCESS_DENIED`，即「本进程没初始化成功」）。同一进程里 `SetCursorPos` 生效，
    /// 所以不是桌面被锁、也不是 UIPI 完整性级别拦着——是这台机器的触摸栈本身不存在
    /// （`SM_DIGITIZER=0xC1` 只有 MD_DIGITIZER|MD_AUTOROTATE|MD_MULTIINPUT，缺 MD_TOUCH(0x20)，
    /// `SM_MAXIMUM_TOUCH_CONTACTS_COUNT=1`，设备树里只有 HID 鼠标）。
    /// 换到真有触摸屏的机器上跑这个探针，应当看到 init = BOOL 1。
    /// 直连 user32 而不走绑定，是为了把「初始化的 last error」和「注入的 last error」分开读——
    /// 走绑定的话前一次的错误码会被后一次当成自己的。
    #[test]
    #[ignore = "直连 user32 做触摸注入实验，会往桌面左上角点几下"]
    fn probe_touch_injection_support() {
        // 对照：同一个进程里鼠标注入现在生不生效。鼠标通、触摸不通 = 触摸栈自己的问题；
        // 两个都不通 = 整个桌面输入被拦（会话/桌面状态），跟触摸无关。
        let before = cursor_pos();
        let _ = unsafe { SetCursorPos(300, 300) };
        let moved = unsafe { SetCursorPos(900, 700) }.is_ok();
        println!("SetCursorPos 300,300→900,700 → API {moved}，实际光标 {before:?} → {:?}", cursor_pos());
        for max in [10u32, 1, 2, 5, 256] {
            let hr = unsafe { raw_init(max, 0) };
            let init_err = windows::core::Error::from_thread();
            // 文档：InitializeTouchInjection 返回 BOOL，非 0 才是成功；raw 返回 0 时
            // 上面这个错误码才是真原因
            println!("原始 InitializeTouchInjection({max}) = BOOL {hr}（非 0 = 成功）{init_err}");
            let mut frame = 500_000u32;
            frame += 1;
            let one = [contact_info(9, (24, 24), Stroke::Down.flags(), frame)];
            let ok = unsafe { raw_inject(1, one.as_ptr()) };
            let err = windows::core::Error::from_thread();
            println!("  紧接一帧 DOWN → BOOL={ok} 错误={err} (0x{:08X})", err.code().0 as u32);
            frame += 1;
            let bye = [contact_info(9, (24, 24), Stroke::Cancel.flags(), frame)];
            let _ = unsafe { raw_inject(1, bye.as_ptr()) };
        }
    }

    fn cursor_pos() -> (i32, i32) {
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        let _ = unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }
}