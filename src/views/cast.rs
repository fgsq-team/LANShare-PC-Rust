//! V5 直连投屏窗：本机看对方（对方是安卓时还能反手控制它）。
//!
//! 数据全在 [`crate::lanshare::cast::viewer`] 那条读线程里备着：这个窗只做五件事——
//! 每 33ms 取一次最新帧贴上屏、把指针与滚轮翻成 `TYPE_TOUCH` 发回去、按导航键发 `TYPE_KEY`
//! （底部三个按钮、`H`/`B`/`R`，以及鼠标右键=返回、中键=主页、侧键「上一页」=最近任务）、
//! 用声音按钮（或 `M`）发 `TYPE_AUDIO_MUTE` 开关对方的声音、对方转屏时换一扇形状相合的窗
//! （windui 没有「改已开窗口尺寸」的接口，横竖屏互换只能关掉再开，见 `swap_window`）。
//! 会话断了由 `viewer` 自己摘牌，这里只负责收窗。
//!
//! 与图片预览窗不同，画面是**持续刷新**的，所以没有缩放与平移：投屏要的是 1:1 映射，
//! 指针位置必须直接落在画面上，缩放反而让「点哪儿」变得难说。等比适应（`Fit::Contain`）
//! 之后那块内容矩形存进 [`Session::drawn`]，指针换算只认它。

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windui::core::{EventCtx, Widget};
use windui::event::{Event, Key, KeyEvent, MouseButton, PointerEvent, PointerKind};
use windui::prelude::*;
use windui::render::{Canvas, Paint};
use windui::signal::SignalScope;
use windui::text::TextEngine;

use crate::assets;
use crate::lanshare::cast::viewer::View;
use crate::lanshare::device::Device;
use crate::theme;

/// 取帧间隔：解码线程只留最新一帧，这里快一点慢一点都不会积延迟。
/// 33ms ≈ 30fps：对方普遍按 30/60 推流，再慢就成了「每两帧取一帧」，白扔流畅度；
/// 而取一帧现在只是从槽里挪一份缩小好的位图（构 `Image` 的单价见 `viewer` 模块注释）。
const POLL: Duration = Duration::from_millis(33);
/// 开窗时的客户区短边与长边。对方第一帧、甚至第一个参数集都还没到，先按常见竖屏手机
/// 竖着开（480x900）；一旦知道对方是横屏就把窗口换成长宽互换的形状（900x480），
/// 见 `shape_for` 与 `drain` 里的换窗。windui 没有「改已开窗口尺寸」的接口，所以只能换窗。
const OPEN_SHORT: i32 = 480;
const OPEN_LONG: i32 = 900;
/// 能缩到的下限，同样按长短边表达（横屏窗不能沿用竖屏那对数，否则 480 会变成宽度下限）。
const MIN_SHORT: i32 = 320;
const MIN_LONG: i32 = 480;
/// 底部操作栏的高度（含内边距）：按钮 30，上下各留 8。
const BAR_HEIGHT: i32 = 46;
/// 一次滚轮折算成多长的手指滑动，按屏高比例计。
/// 网页那边一格滚轮是 100 像素，安卓列表一格大约半屏不到，取 0.32 观感最接近。
const FLICK_RATIO: f64 = 0.32;
/// 模拟滑动的时长（毫秒）：太短会被对方当成甩动加速，太长拖手。
const FLICK_MS: i64 = 140;

/// 一个投屏窗的全部可变状态，UI 线程独占。
type Shared = Rc<RefCell<Session>>;

/// 顶部标题与底部状态条要跟着变的文本。建法与预览窗一致：收进 [`SignalScope`]，关窗即回收。
#[derive(Clone, Copy)]
struct Chrome {
    title: Signal<String>,
    /// 「对方已开放控制 / 对方未开放控制」——触屏能不能点全看它。
    badge: Signal<String>,
    badge_on: Signal<bool>,
    /// 声音开关（本机在放 / 已静音），驱动按钮换图与变色。
    audio_on: Signal<bool>,
    /// 焦点计数：点过导航按钮后把焦点抢回画布，否则快捷键全哑。
    focus: Signal<u64>,
}

struct Session {
    view: Arc<View>,
    /// 本窗开出来时的客户区尺寸，用来判断「对方比例变了，这个形状已经不对」。
    shape: (i32, i32),
    /// 置真表示「这次关闭是我们自己为了换窗发起的」：`on_close_request` 因此**不**停会话，
    /// 新窗接着用同一条流。用户按标题栏关闭时它是假，会话照常收尾。
    keeping: Rc<Cell<bool>>,
    /// 上屏的那一帧。`None` = 还没解出画面。
    picture: Option<Rc<Image>>,
    /// 已上屏的帧序号，用来判断「这一帧是不是新的」（新帧才 mark_dirty）。
    seq: u64,
    /// 画布内容矩形，`paint` 每帧回写。
    view_rect: Rect,
    /// 画面按比例落位后的矩形：指针坐标只按它换算，超出就不算点在画面上。
    drawn: Rect,
    /// 本次按下的起点与时刻：`dt` 要相对按下算，对方按它排注入时长。
    press: Option<(Point, Instant)>,
    /// 上一次发出的采样位置，`move` 与它重合时不重复发。
    last: Option<Point>,
    /// 侧键「上一页」的上一次键态，用来取按下沿（见 `side_edge`）。
    side_down: bool,
    chrome: Chrome,
    _scope: SignalScope,
}

/// 对方画面比例 → 客户区尺寸。`(0, 0)`（还没收到参数集）按竖屏猜，收到后由 `drain` 换窗纠正。
fn shape_for(source: (u32, u32)) -> (i32, i32) {
    if source.0 > source.1 {
        (OPEN_LONG, OPEN_SHORT)
    } else {
        (OPEN_SHORT, OPEN_LONG)
    }
}

/// 客户区尺寸对应的下限：横屏窗换成 (480, 320)，不能让竖屏的 480 去当横屏窗的宽度下限。
fn min_for(shape: (i32, i32)) -> (i32, i32) {
    if shape.0 > shape.1 {
        (MIN_LONG, MIN_SHORT)
    } else {
        (MIN_SHORT, MIN_LONG)
    }
}

/// 为某台设备开一个投屏窗。会话句柄从 `cast` 的登记表现取：发起线程刚把它塞进 `outgoing`
/// 才会发 `CastOpened`，所以这里按 `ip:port` 找一定找得到（找不到就是已经断了）。
/// 同时看几台就开几个窗，各自取各自的帧、各自注入，互不相干。
pub fn open(ctx: &mut EventCtx, device: &Device) {
    let Some(view) = crate::lanshare::cast::outgoing_for(&device.key()) else {
        crate::utils::trace_log::trace(&format!("cast 窗要开 {} 的会话，但登记表里没有", device.name));
        return;
    };
    // 第一个窗居中在主窗上（单台投屏时的直觉位置）。之后的窗不能也居中——那会把上一个
    // 一模一样地压在下面，用户只看得到最上面那台，以为多开没生效。这里交给系统默认摆放
    // （`centered(false)` 且没设 `position` 时，win32 走 `CW_USEDEFAULT`，自动错位），
    // 不比拿主窗坐标自己算阶梯偏移更稳（主窗可能在副屏、也可能被拖到工作区边缘）。
    let cascaded = crate::lanshare::cast::outgoing_count() > 1;
    ctx.open_window(build_window(view, !cascaded));
}

/// 造一个投屏窗（连它自己的 [`Session`]）。首次开窗和转屏后主窗重开共用这一段。
fn build_window(view: Arc<View>, centered: bool) -> WindowRequest {
    let name = view.device().name;
    let shape = shape_for(view.source_size());
    crate::utils::trace_log::trace(&format!("cast 开窗 {name} {}x{}", shape.0, shape.1));
    let shared = Session::spawn(view, name, shape);
    let (title, keeping) = {
        let session = shared.borrow();
        (session.chrome.title, Rc::clone(&session.keeping))
    };
    let icon = assets::window_icon();
    let interval_shared = Rc::clone(&shared);
    let content_shared = Rc::clone(&shared);
    let close_shared = Rc::clone(&shared);
    let (min_w, min_h) = min_for(shape);
    let close_tag = title;
    let mut builder = Window::new("投屏", shape.0, shape.1)
        .title(title)
        // 不能挂在主窗名下：owned 的窗口会随 owner 最小化 / 隐藏一起消失，而投屏窗恰恰是
        // 用户收好主窗之后还要盯着看的那一个（实测主窗一进最小化，投屏窗 vis=false，
        // 看上去就是「投屏窗莫名不见了」）。独立顶层窗换来自己的任务栏按钮，多开几台也找得到。
        .owned(false)
        .centered(centered)
        .min_size(min_w, min_h)
        .bg(theme::PREVIEW_BG)
        .on_interval(POLL, move |ctx| drain(&interval_shared, ctx))
        // 关窗就是结束会话：不给本机留一条还在推流的对面连接，也不让对方以为你还在看。
        // 唯一的例外是自己发起的转屏换窗——那条流新窗还要继续用。
        .on_close_request(move |_| {
            crate::utils::trace_log::trace(&format!("cast 窗 {} 请求关闭 keeping={}", close_tag.get(), keeping.get()));
            if !keeping.get() {
                stop(&close_shared);
            }
            true
        });
    if let Some(icon) = icon {
        builder = builder.icon(icon);
    }
    builder.content(move || window(content_shared))
}

impl Session {
    fn spawn(view: Arc<View>, name: String, shape: (i32, i32)) -> Shared {
        let mut scope = SignalScope::new();
        // 会话默认在出声（`viewer` 那边 `audio_on` 初值是真），按钮得跟着画成「开」
        let audio = view.audio_enabled();
        let chrome = scope.collect(|| Chrome {
            title: signal(format!("投屏 · {name}")),
            badge: signal(String::new()),
            badge_on: signal(false),
            audio_on: signal(audio),
            focus: signal(0u64),
        });
        Rc::new(RefCell::new(Self {
            view,
            shape,
            keeping: Rc::new(Cell::new(false)),
            picture: None,
            seq: 0,
            view_rect: Rect::new(0, 0, 0, 0),
            drawn: Rect::new(0, 0, 0, 0),
            press: None,
            last: None,
            side_down: false,
            chrome,
            _scope: scope,
        }))
    }

    /// 画面落在内容区里的等比矩形。没有画面时给一个空矩形，命中测试自然全都落空。
    ///
    /// 尺寸必须取**已上屏那张位图**，不能问 `view.size()`：`take_frame` 是「取走」语义，
    /// 取完槽位就空了，而绘制排在下一拍——那时读回来是 (0,0)，矩形塌成零，画面永远
    /// 画不出来。观感就是「一直黑，只有对方正好出新帧的那一瞬间闪一下」，静止时
    /// 编码器几秒才一帧，于是连闪都没有。
    fn content_rect(&self) -> Rect {
        let area = self.view_rect;
        if area.w <= 0 || area.h <= 0 {
            return Rect::new(0, 0, 0, 0);
        }
        let Some(picture) = self.picture.as_ref() else {
            return Rect::new(0, 0, 0, 0);
        };
        let (width, height) = (i64::from(picture.width()), i64::from(picture.height()));
        if width == 0 || height == 0 {
            return Rect::new(0, 0, 0, 0);
        }
        let scale = (area.w as f64 / width as f64).min(area.h as f64 / height as f64);
        let w = ((width as f64 * scale).round() as i32).max(1);
        let h = ((height as f64 * scale).round() as i32).max(1);
        Rect::new(area.x + (area.w - w) / 2, area.y + (area.h - h) / 2, w, h)
    }

    /// 屏幕坐标 → 对方屏幕的归一化坐标。落在画面外就按边界裁一次：
    /// 拖出窗外还继续发，能让对方的滚动/拖拽接得上，比突然断采样好。
    fn point_at(&self, at: Point) -> Option<(f64, f64)> {
        let drawn = self.drawn;
        if drawn.w <= 0 || drawn.h <= 0 {
            return None;
        }
        let x = (at.x - drawn.x) as f64 / drawn.w as f64;
        let y = (at.y - drawn.y) as f64 / drawn.h as f64;
        Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
    }

    /// 对方开放控制才发采样，否则一个字节都不该写出去（对方的 `TYPE_CONTROL_STATUS` 是唯一判据）。
    fn send(&self, phase: &str, x: f64, y: f64, dt: i64) {
        if let Err(error) = self.view.touch(phase, TOUCH_ID, x, y, dt) {
            crate::utils::trace_log::trace(&format!("cast 发送 {phase} 失败: {error}"));
        }
    }

    /// 把一次滚轮翻成一段「按住 → 滑动 → 抬起」的手指轨迹。
    /// V5 没有滚轮帧型，被控端只认手指，所以只能这样等价表达（与网页端把滚轮编成滑动的做法同源）。
    ///
    /// `vertical` 为真时吃 `Wheel`：正数 = 向上滚 = 内容往下走 = 手指往下划，即坐标减小方向取反。
    /// 抬手后内容会带一点惯性，这跟真手指划完的效果一致，不需要额外补帧。
    fn flick(&mut self, at: Point, steps: i32, vertical: bool) {
        if !self.view.control_enabled() {
            return;
        }
        let Some((mut x, mut y)) = self.point_at(at) else { return };
        // 手指位移与滚动方向相反：向上滚（steps 正）要手指往下划，即坐标增大
        let delta = wheel_notches(steps).clamp(-3.0, 3.0) * FLICK_RATIO;
        // 起点往反方向让半段，保证整段轨迹落在屏幕内（否则贴顶/贴底的滚轮一句就废了）
        let (start, end) = if vertical {
            let start = (y + delta / 2.0).clamp(0.05, 0.95);
            y = start;
            (start, (start + delta).clamp(0.02, 0.98))
        } else {
            let start = (x + delta / 2.0).clamp(0.05, 0.95);
            x = start;
            (start, (start + delta).clamp(0.02, 0.98))
        };
        let sample = |phase: &str, ratio: f64, dt: i64| {
            let at = start + (end - start) * ratio;
            if vertical {
                self.send(phase, x, at, dt);
            } else {
                self.send(phase, at, y, dt);
            }
        };
        sample("begin", 0.0, 0);
        sample("move", 0.4, FLICK_MS / 3);
        sample("move", 0.8, FLICK_MS * 2 / 3);
        sample("end", 1.0, FLICK_MS);
    }

    /// 刷新徽标：对方开没开控制、连接还在不在。
    fn sync_badge(&self) {
        let text = if !self.view.alive() {
            "连接已断开"
        } else if self.view.control_enabled() {
            "可以操作对方"
        } else {
            "对方未开放控制"
        };
        if self.chrome.badge.get() != text {
            self.chrome.badge.set(text.to_owned());
        }
        let on = self.view.alive() && self.view.control_enabled();
        if self.chrome.badge_on.get() != on {
            self.chrome.badge_on.set(on);
        }
    }
}

/// 单指注入：鼠标只有一个指针号，固定 0 就够（对方按 id 分轨，不按 id 猜设备）。
const TOUCH_ID: i64 = 0;

/// 关窗前收尾：把会话摘牌并停掉。摘牌是幂等的（句柄不对就什么都不做）。
fn stop(shared: &Shared) {
    let view = shared.borrow().view.clone();
    crate::lanshare::cast::stop_outgoing(&view);
    // 用户自己关的窗就别再让托盘喊一句「投屏已结束」——那声是给「对方掐断」准备的。
    // 播报在这里排空，只留一行日志。
    let drained = crate::lanshare::cast::take_notices();
    crate::utils::trace_log::trace(&format!("cast 窗关闭，收掉播报 {} 条", drained.len()));
}

/// 每拍：取最新帧、同步徽标，对面断了就收窗，对方转屏了就换窗。
fn drain(shared: &Shared, ctx: &mut EventCtx) {
    let mut repaint = false;
    let dead;
    let reshape;
    let side;
    {
        let mut session = shared.borrow_mut();
        while let Some(frame) = session.view.take_frame() {
            // 单槽发布，一次拍里最多也就一帧新画面；构 `Image` 必须在 UI 线程
            match Image::from_rgba(frame.width, frame.height, &frame.rgba) {
                Ok(image) => {
                    session.picture = Some(Rc::new(image));
                    session.seq = frame.seq;
                }
                Err(_) => crate::utils::trace_log::trace("cast 帧转位图失败，等下一帧"),
            }
            repaint = true;
        }
        session.sync_badge();
        // 侧键「上一页」→ 最近任务。windui 的指针事件只到左/右/中三键，XBUTTON 压根不往
        // 控件树送（`MouseButton` 也没有对应变体），只能像 `app::paste` 补 Ctrl+V 那样自己
        // 读全局键态取沿。放在每拍 33ms 的取帧里，比再起一条观察线程省一个线程。
        side = side_edge(&session.chrome.title.get(), &mut session.side_down);
        dead = !session.view.alive();
        // 对方转屏且本窗形状已经反了：横画面塞在竖窗里只剩中间一条，看着就像「没转过来」，
        // 而窗口尺寸 windui 改不了，只能换一扇。按住期间不换——手指还在这块画面上，
        // 换窗会把这次注入截断成一次幽灵点击。
        let source = session.view.source_size();
        reshape = !dead
            && session.press.is_none()
            // 还没收到参数集就无从判断朝向（开窗那会儿按竖屏猜的，猜错等第一份配置来了再换）
            && source.0 > 0
            && (source.0 > source.1) != (session.shape.0 > session.shape.1);
    }
    if repaint {
        ctx.mark_dirty();
    }
    if side {
        press_key(shared, "recents", "侧键最近任务");
    }
    if reshape {
        swap_window(shared, ctx);
        return;
    }
    // 对面断了：`finish_outgoing` 已经摘牌，这里只负责把窗关掉——
    // 留着一个永远不动的画面只会让人以为还连着。关窗走 `on_close_request`，会话顺手停干净。
    if dead {
        crate::utils::trace_log::trace("cast 窗发现会话已断，收窗");
        ctx.request_close();
    }
}

/// 换窗（对方转屏）：把这一扇关掉，形状相反的新窗由**主窗**开出（见 `cast::request_reshape`）。
///
/// 关键是不能在本窗回调里 `ctx.open_window`：开窗请求挂在本窗的宿主上，而平台先落地关闭
/// 再建新窗，宿主随窗销毁，请求跟着没了——净结果是两扇都不在，表现为「投屏窗一闪就消失，
/// 再点说已经在这台设备上」。所以这里只留一条事件加一次自关，重开交回主窗的事件批。
fn swap_window(shared: &Shared, ctx: &mut EventCtx) {
    let view = {
        let session = shared.borrow();
        // 先立标记再关：本窗的 `on_close_request` 见它就不停会话，那条流新窗还要用
        session.keeping.set(true);
        session.view.clone()
    };
    let (width, height) = view.source_size();
    crate::utils::trace_log::trace(&format!("cast 对方转屏 {width}x{height}，关掉本窗等新形状的窗"));
    crate::lanshare::cast::request_reshape(&view);
    ctx.request_close();
}

/// 侧键「上一页」（XBUTTON1）在本窗前台时是否刚被按下（取沿，按住不动只算一次）。
///
/// 判「本窗在前台」而不是「本进程在前台」：按进程判会把主窗和对话框也算进来，那样在聊天
/// 窗里按侧键会莫名把对方手机切到最近任务。windui 不对外给 HWND，只能拿前台窗的标题比对
/// ——每扇投屏窗的标题都带设备名，同屏几扇互不撞。
#[cfg(windows)]
fn side_edge(title: &str, was: &mut bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_XBUTTON1};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

    // SAFETY: 纯查询全局键态，不碰所有权。
    let down = (unsafe { GetAsyncKeyState(VK_XBUTTON1.0 as i32) } as u16) & 0x8000 != 0;
    let edge = down && !*was;
    *was = down;
    if !edge {
        return false;
    }
    // SAFETY: 缓冲区在本栈上，长度按元素个数交给系统；返回值是写进来的字符数（不含结尾 0）。
    let mut buf = [0u16; 128];
    let len = unsafe { GetWindowTextW(GetForegroundWindow(), &mut buf) };
    len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == title
}

/// 非 Windows 没有「鼠标侧键 → 系统导航键」这条：键态读不到就当从没按过，边沿状态跟着清掉。
#[cfg(not(windows))]
fn side_edge(_title: &str, was: &mut bool) -> bool {
    *was = false;
    false
}

/// 导航键：只有被控端是安卓时有意义，发错了对方也只是记一句不认识。
fn press_key(shared: &Shared, name: &str, label: &str) {
    let view = shared.borrow().view.clone();
    if let Err(error) = view.key(name) {
        crate::utils::trace_log::trace(&format!("cast 发送 {label} 失败: {error}"));
    }
}

// ————————————————————————— 元素树 —————————————————————————

/// 投屏窗根：上面画布、下面一条操作栏。
///
/// 操作栏**不浮在画面上**：整个画面都是触控区，栏压在哪一块，那块就点不到对方——
/// 而安卓导航键恰好落在画面底部的系统栏上，遮挡最严重。上下分栏后画布按剩余高度
/// 等比适应，一像素都不被盖。
fn window(shared: Shared) -> Element {
    let chrome = shared.borrow().chrome;
    let canvas = Element::leaf()
        .fill()
        .bg(theme::PREVIEW_BG)
        .widget(CastCanvas { shared: Rc::clone(&shared) })
        .autofocus()
        .focus_when(chrome.focus);
    Element::col()
        .fill()
        .bg(theme::PREVIEW_BG)
        .child(canvas.weight(1.0))
        .child(nav_bar(&shared, &chrome))
}

/// 底部操作栏：安卓三键靠左，状态与「补一帧」靠右。
fn nav_bar(shared: &Shared, chrome: &Chrome) -> Element {
    // 「能不能操作对方」用图标说，不再摆一句中文：这扇窗本来就窄，一行字挤掉的是画面。
    // 两态两枚图（可操作=鼠标，只能看=共享屏），灰不灰再叠一层，悬停提示给全三种状态的原话
    // （含「连接已断开」那一瞬）。`host_signal` 是单元素重建的现成路子，与声音按钮同一写法；
    // 容器宽高都得钉死，否则内部的 `col().fill()` 会把这条栏撑满整个窗口。
    let badge = chrome.badge;
    let mark = Element::host_signal(chrome.badge_on.map(|on| vec![*on]), move |on: bool| {
        assets::md_icon(
            if on { "mouse" } else { "screen_share" },
            if on { theme::PREVIEW_FG } else { theme::PREVIEW_DISABLED_FG },
            18,
        )
        .tooltip(badge)
    })
    .width(22)
    .height(20);
    Element::row()
        .width_match()
        .height(BAR_HEIGHT)
        .cross(Align::Center)
        .spacing(6)
        .padding_edges(Insets::new(10, 0, 10, 0))
        .bg(theme::PREVIEW_BAR_BG)
        .child(nav_button("crop_square", "最近任务 (R)", "recents", shared, chrome))
        .child(nav_button("home", "桌面 (H)", "home", shared, chrome))
        .child(nav_button("arrow_back", "返回 (B)", "back", shared, chrome))
        // 左右两组之间顶开：windui 的横排没有主轴对齐可调，只能塞一枚带权重的空元素当弹簧
        .child(Element::leaf().weight(1.0))
        .child(mark)
        .child(audio_button(shared, chrome))
        .child(nav_button("refresh", "要一个关键帧（画面花了就点）", "key", shared, chrome))
}

/// 声音按钮：图标与提示随 `chrome.audio_on` 换态，点一下同时改本机静音状态和通知对方。
///
/// 用 `host_signal` 而不是自己画，是因为换图 = 换 `ImageContent`，普通按钮的内容建好就定了；
/// 这跟徽标那枚 tint 是同一套路，容器同样得钉死宽高（`col().fill()` 的坑）。
fn audio_button(shared: &Shared, chrome: &Chrome) -> Element {
    let session = Rc::clone(shared);
    let focus = chrome.focus;
    let state = chrome.audio_on;
    // 与徽标那枚同一写法：值包成单元素 Vec 交给 host_signal，闭包里再按 bool 分岔
    Element::host_signal(chrome.audio_on.map(|on| vec![*on]), move |on: bool| {
        let (icon, tip) = if on {
            ("volume_up", "正在放对方的声音，点击静音 (M)")
        } else {
            ("volume_off", "已静音，点击播放对方的声音 (M)")
        };
        // `host_signal` 的重建闭包是 `Fn`，每次重建都得自己拿一份句柄，不能把外层的移进去
        let session = Rc::clone(&session);
        Element::icon_button_content(assets::md_icon_content(icon, if on { theme::PREVIEW_FG } else { theme::PREVIEW_DISABLED_FG }))
            .height(30)
            .bg(theme::PREVIEW_BUTTON)
            .corner(theme::PREVIEW_BUTTON_CORNER)
            .tooltip(tip.to_owned())
            .on_click(move |ctx| {
                toggle_audio(&session, state);
                ctx.mark_dirty();
                focus.update(|count| *count += 1);
            })
    })
    .width(34)
    .height(30)
}

/// 切声音：本机先改状态（按钮立刻换图），再把意愿写成 `TYPE_AUDIO_MUTE` 告诉对方。
/// 写出失败不影响本机静音，只是对方还在推流，记一行日志就够。
///
/// 开声音时顺手把其它投屏窗静音：同时看几台就有多路 AAC 往同一块声卡灌，叠在一起既听不清
/// 又在抢 CPU（音频队列一挤就会丢帧），所以规定「只有一路出声」。
fn toggle_audio(shared: &Shared, state: Signal<bool>) {
    let view = shared.borrow().view.clone();
    let next = !state.get();
    if next {
        crate::lanshare::cast::mute_others(&view);
    }
    if let Err(error) = view.set_audio(next) {
        crate::utils::trace_log::trace(&format!("cast 通知对方停/开声音失败: {error}"));
    }
    state.set(next);
}

/// 导航键按钮。`kind` 为 `key` 时是「请求关键帧」而不是安卓按键。
fn nav_button(icon: &str, tip: &str, kind: &str, shared: &Shared, chrome: &Chrome) -> Element {
    let session = Rc::clone(shared);
    let focus = chrome.focus;
    let name = kind.to_owned();
    Element::icon_button_content(assets::md_icon_content(icon, theme::PREVIEW_FG))
        .height(30)
        .bg(theme::PREVIEW_BUTTON)
        .corner(theme::PREVIEW_BUTTON_CORNER)
        .tooltip(tip.to_owned())
        .on_click(move |ctx| {
            if name == "key" {
                session.borrow().view.request_key_frame();
            } else {
                press_key(&session, &name, &name);
            }
            ctx.mark_dirty();
            focus.update(|count| *count += 1);
        })
}

// ————————————————————————— 画布 —————————————————————————

/// 投屏画布：画最新一帧，并把指针事件翻成对对方的触控注入。
struct CastCanvas {
    shared: Shared,
}

impl Widget for CastCanvas {
    fn measure(&self, avail: Size, _style: &Style, _text: &mut dyn TextEngine) -> Size {
        avail
    }

    fn paint(
        &self,
        bounds: Rect,
        content: Rect,
        _focused: bool,
        _enabled: bool,
        canvas: &mut dyn Canvas,
        _style: &Style,
    ) {
        let mut session = self.shared.borrow_mut();
        session.view_rect = content;
        // 把画布的实际物理尺寸报给解码线程：它据此把画面缩到上屏正好 1:1。
        // 这一步放在 paint 而不是 drain，是因为只有 paint 知道这一帧真正分到多大地方；
        // 尺寸没变时 `set_display_size` 自己会跳过，不重建缩放表。
        session.view.set_display_size(content.w.max(0) as u32, content.h.max(0) as u32);
        canvas.fill_rect(bounds.x as f32, bounds.y as f32, bounds.w as f32, bounds.h as f32, &Paint::fill(theme::PREVIEW_BG));
        match &session.picture {
            Some(picture) => {
                let drawn = session.content_rect();
                let picture = Rc::clone(picture);
                session.drawn = drawn;
                canvas.draw_image(&picture, drawn, Fit::Contain, 0.0, 1.0);
            }
            None => {
                session.drawn = Rect::new(0, 0, 0, 0);
                let text = if session.view.alive() { "等待对方画面…" } else { "连接已断开" };
                canvas.draw_text(text, content, Color::WHITE, Align::Center, &windui::text::TextStyle::new(14.0));
            }
        }
    }

    fn on_event(&mut self, ctx: &mut EventCtx, event: &Event) -> bool {
        match event {
            Event::Pointer(pointer) => self.pointer(ctx, pointer),
            Event::Key(key) => self.key(ctx, key),
        }
    }

    fn focusable(&self) -> bool {
        true
    }

    /// 吞下命中：指针事件是本窗的正事，不该穿到画布下面去。
    fn hit_opaque(&self) -> bool {
        true
    }

    /// 要收非左键的按下/抬起。windui 默认把「右/中键的 Down/Up」挡在控件树外（只投给声明
    /// 了本方法的节点，见 `Tree::dispatch_pointer` 里那段 `secondary` 过滤），不点这个开关，
    /// 右键和滚轮按下连 `on_event` 都到不了——表现就是「按了没反应」。
    fn wants_right_click(&self) -> bool {
        true
    }

    fn cursor(&self) -> CursorShape {
        // windui 没有十字准星，而这里也不该暗示「移动本机光标」：按下就是点对方的屏幕
        CursorShape::Arrow
    }
}

impl CastCanvas {
    fn pointer(&mut self, ctx: &mut EventCtx, event: &PointerEvent) -> bool {
        match event.kind {
            PointerKind::Wheel(steps) => {
                self.shared.borrow_mut().flick(event.pos, steps, true);
                true
            }
            PointerKind::HWheel(steps) => {
                // 横向滚轮同样按横向滑动表达：横屏列表与桌面翻页吃这个
                self.shared.borrow_mut().flick(event.pos, steps, false);
                true
            }
            PointerKind::Down => {
                // 右键 = 返回，中键（把滚轮按下去）= 主页。这两键在投屏窗里没有别的用途，
                // 拿来当导航键，手就不用离开鼠标去够底部那条栏。
                let nav = match event.button {
                    MouseButton::Left => None,
                    MouseButton::Right => Some("back"),
                    MouseButton::Middle => Some("home"),
                };
                if let Some(name) = nav {
                    press_key(&self.shared, name, "鼠标导航");
                    return true;
                }
                let mut session = self.shared.borrow_mut();
                let Some((x, y)) = session.point_at(event.pos) else { return false };
                if !session.view.control_enabled() {
                    // 对方没开控制：点了也不动，但要说一声，别让人以为窗坏了
                    session.sync_badge();
                    ctx.mark_dirty();
                    return true;
                }
                session.send("begin", x, y, 0);
                session.press = Some((event.pos, Instant::now()));
                session.last = Some(event.pos);
                ctx.capture();
                true
            }
            PointerKind::Up => {
                // 与 Down 配对：右键/中键的抬起也咽掉，别让 windui 拿它去干别的（弹菜单、
                // 中键自动滚动那类）。左键才是「点对方屏幕」这根手指。
                if event.button != MouseButton::Left {
                    return true;
                }
                let mut session = self.shared.borrow_mut();
                let Some((_, started)) = session.press.take() else {
                    ctx.release_capture();
                    return false;
                };
                if let Some((x, y)) = session.point_at(event.pos) {
                    session.send("end", x, y, elapsed_ms(started));
                }
                session.last = None;
                ctx.release_capture();
                true
            }
            PointerKind::Move => {
                let mut session = self.shared.borrow_mut();
                let Some((_, started)) = session.press else { return false };
                if session.last == Some(event.pos) {
                    return true;
                }
                let Some((x, y)) = session.point_at(event.pos) else { return true };
                session.send("move", x, y, elapsed_ms(started));
                session.last = Some(event.pos);
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, ctx: &mut EventCtx, event: &KeyEvent) -> bool {
        if !event.pressed || event.ctrl || event.alt || event.meta || event.shift {
            return false;
        }
        let name = match event.key {
            Key::Escape => return false,
            Key::Char(letter) => match letter.to_ascii_lowercase() {
                'h' => "home",
                'b' => "back",
                'r' => "recents",
                // 声音是本机的事，不发安卓按键，单独走一条开关
                'm' => {
                    let state = self.shared.borrow().chrome.audio_on;
                    toggle_audio(&self.shared, state);
                    ctx.mark_dirty();
                    return true;
                }
                _ => return false,
            },
            _ => return false,
        };
        let view = self.shared.borrow().view.clone();
        let _ = view.key(name);
        ctx.mark_dirty();
        true
    }
}

/// 按下之后的毫秒偏移：与安卓 `eventTime - downTime` 同义，用本机单调钟算，不受两机时钟差影响。
fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis() as i64
}

/// 滚轮一格折成多少「格」。Windows 一格 ±120，触控板送的是像素级小增量，
/// 半格以下一律按一格算，否则一次轻扫只滑几个像素，看着像没反应。
fn wheel_notches(steps: i32) -> f64 {
    if steps.abs() < 60 {
        steps.signum() as f64
    } else {
        steps as f64 / 120.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 滚轮档位换算：一格、半格、反方向一格，都必须是 ±1，触控板的小增量不能变成 0.08。
    #[test]
    fn wheel_notches_are_at_least_one_step() {
        assert_eq!(wheel_notches(120), 1.0);
        assert_eq!(wheel_notches(-120), -1.0);
        assert_eq!(wheel_notches(30), 1.0);
        assert_eq!(wheel_notches(-30), -1.0);
        assert_eq!(wheel_notches(0), 0.0);
        assert_eq!(wheel_notches(360), 3.0);
    }

    /// 窗口形状跟着对方比例走：平板横屏（2160x1344）横着开，手机竖屏（1080x2400）竖着开，
    /// 还没收到参数集（0x0）先按竖屏猜。横竖两档的**下限**也要跟着互换，否则竖屏那对
    /// 480 会变成横屏窗的宽度下限，用户连压都压不下去。
    #[test]
    fn window_shape_follows_peer_aspect() {
        assert_eq!(shape_for((0, 0)), (OPEN_SHORT, OPEN_LONG));
        assert_eq!(shape_for((1080, 2400)), (OPEN_SHORT, OPEN_LONG));
        assert_eq!(shape_for((2160, 1344)), (OPEN_LONG, OPEN_SHORT));
        assert_eq!(shape_for((1600, 1600)), (OPEN_SHORT, OPEN_LONG), "方的按竖屏，别来回换窗");
        assert_eq!(min_for(shape_for((2160, 1344))), (MIN_LONG, MIN_SHORT));
        assert_eq!(min_for(shape_for((1080, 2400))), (MIN_SHORT, MIN_LONG));
    }

    /// 单调钟差值非负，且毫秒量级对得上。
    #[test]
    fn elapsed_never_goes_backwards() {
        let started = Instant::now();
        assert!(elapsed_ms(started) >= 0);
        assert!(elapsed_ms(started) < 1000);
    }
}
