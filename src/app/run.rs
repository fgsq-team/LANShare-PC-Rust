//! 启动装配：建窗口、装托盘、拉起网络泵与缩略图泵，最后挂上各事件回调。

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windui::core::EventCtx;
use windui::prelude::*;

use crate::assets;
use crate::theme;
use crate::views;
use crate::views::state::Ui;

use crate::app::pump::{Gate, Pump};
use crate::app::tray::{accumulate_notice, build_tray, PendingNotice};
use crate::app::{ChatApp, Msg, TICK};

/// 拉起主窗口。`main.rs` 只调这一个函数。
pub fn run() {
    // 诊断先行：设了 LANSHARE_TRACE 或在数据目录放了 lanshare_trace.on 标记文件，就把后续
    // 关键路径写进数据目录的 lanshare_trace.log，并挂 panic 钩子——release 无控制台时这是
    // 唯一能抓到「卡死现场」的入口。标记文件是为了双击启动（不带环境变量）的那次也留痕。
    crate::utils::trace_log::init();
    crate::utils::trace_log::install_panic_hook();
    crate::utils::trace_log::trace("run: start");
    // 单实例仲裁已提前到 `main.rs` 的 `windui::claim_instance`（早于 run()）：二次实例在那里
    // 就把 argv 转交给首实例并退出，这里不再做任何守卫。旧的 utils::single_instance 与新机制
    // 并存会双重仲裁，故已移除调用（文件保留未删，避免无谓扩大 diff）。
    let state = Rc::new(RefCell::new(ChatApp::bootstrap()));
    // 信号是线程局部的，必须在建窗之前、UI 线程之上造好
    let ui = Ui::new(&state.borrow());
    let mut app = App::new("LANShare", 1180, 760)
        .min_size(940, 620)
        .centered()
        .title(ui.title)
        .theme(build_initial(&state.borrow()));
    // 把 windui 默认的品牌图标换成 LANShare 自己的图标（标题栏 / 任务栏 / Alt-Tab）。
    // 解不出图就维持默认，不能因为一个坏图标就卡住启动。
    if let Some(icon) = assets::window_icon() {
        app = app.icon(icon);
    }
    let theme_handle = app.theme_handle();

    // 系统托盘：引擎跑在独立网络线程上，窗口隐到托盘后照收消息与文件（自动接收
    // 模式直接落盘/入库），重新显示时 channel 排空、UI 补齐。
    // `engine` 提前取出：托盘的「退出」关不上 `on_close_request`，要自己 `shutdown`；网络
    // 泵线程也要它，故各持一份克隆。
    let engine = Arc::clone(state.borrow().engine());
    let in_tray = Rc::new(Cell::new(false));
    // 「已收进托盘」那句去向提示弹过没有：整个运行期只弹第一次。
    let tray_hint_shown: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let notice: Arc<Mutex<PendingNotice>> = Arc::new(Mutex::new(PendingNotice::default()));
    // 「隐藏到托盘」/「显示主窗口」/「退出」都在托盘菜单里，而关窗要不要转成隐藏由 windui
    // 的构建期开关 `hide_on_close` 定：注册了它，`on_close_request` 返回 true 的那次关闭会被
    // 框架层（`resolve_close_inner`）转成窗口隐藏。两样都是**启动快照**——运行期既造不出图标
    // （`TrayOp` 没有增删的口子，`NIM_DELETE` 只随平台宿主 drop），也改不动那个开关（没有 setter），
    // 所以「关闭主窗口时收进托盘」这一项**改完要重启才生效**（曾试过「运行期现读 + 全透明
    // 图标伪装隐去」，不够干净，已退回）。
    // `hide_on_minimize` 不注册：原版 Qt 压根没有「最小化收进托盘」这回事。
    //
    // Linux 上多一道可用性判断：SNI 托盘要会话总线上有 `org.kde.StatusNotifierWatcher` 才现得
    // 出图标（KDE 原生；GNOME 得装 AppIndicator 扩展；无头环境没有），缺席时 windui 只记一次
    // 警告、静默降级。而 `hide_on_close` 照样会把关闭转成隐藏——那时隐掉就是唤不回的黑洞，
    // 所以探测不通过就两样都不注册，退回正常退出。Windows / macOS 这个探测恒为 true（非 Linux
    // 分支不碰任何系统调用）。
    let want_hide = state.borrow().settings().hide_on_close;
    let tray_ready = windui::platform::tray_supported();
    let hide_to_tray = want_hide && tray_ready;
    if want_hide && !hide_to_tray {
        crate::utils::trace_log::trace("run: 系统托盘不可用，关窗退回正常退出");
    }
    // 网页投屏/相机一开，主机端就得能弹「有人在看你的屏幕」。Windows 的系统横幅是挂在
    // 托盘图标上的（`Shell_NotifyIcon` 的 NIF_INFO），没装托盘就只能静默丢弃——所以只要
    // 网页服务开着就装托盘，哪怕用户没勾「关闭时收进托盘」（那时不注册 `hide_on_close`，
    // 关窗行为保持原样）。
    let web_tray = !hide_to_tray && tray_ready && engine.config().web_service;
    if hide_to_tray || web_tray {
        app = app.tray(build_tray(Arc::clone(&engine), Rc::clone(&in_tray)));
        if hide_to_tray {
            app = app.hide_on_close();
        }
    }
    let tray_handle = app.tray_handle();

    let pump = Pump {
        state: Rc::clone(&state),
        ui,
        tx: Rc::new(RefCell::new(None)),
        gate: Rc::new(RefCell::new(Gate::of(&ui, &state.borrow()))),
        theme: theme_handle,
        tray: tray_handle,
        in_tray: Rc::clone(&in_tray),
        notice: Arc::clone(&notice),
        // 从 MAX 起：第一拍就会把默认提示写一遍，保证托盘上的字和状态一致。
        access_version: Cell::new(u32::MAX),
    };

    let tx = app.channel({
        let pump = pump.clone();
        move |ctx, message| pump.dispatch(ctx, message)
    });
    *pump.tx.borrow_mut() = Some(tx.clone());

    // Ctrl+V 要在 `on_shortcut` 里发 `Msg::SendPaths`，而 `tx` 到下面 `let pump_tx = tx;`
    // 就被移进网络泵线程了，所以这里先留一份（与下面 `si_tx` 同一写法）。
    let paste_tx = tx.clone();
    // 再拉一条按键观察线程：焦点在草稿框时 windui 的输入框会把 Ctrl+V 一律吞掉，
    // 剪贴板里是文件（CF_HDROP）时界面上会毫无反应，只能从键态上补这一下。
    // 详见 `app::paste`；它只认「前台是本进程 + 剪贴板有文件」，不碰文本与位图。
    crate::app::paste::spawn_watch(tx.clone());

    // 系统右键菜单（utils::shell_menu）以 `"<exe>" "%1"` 启动本程序：首实例已在跑时，二次进程
    // 在 `main.rs` 的 `claim_instance` 处把 argv 转发进这个回调（UI 线程），等价原版 Qt 的
    // `QLocalServer` 转发 + `showDeviceSelecter`。app_id 必须与 main.rs 的 claim 完全一致。
    // argv[0] 是 exe 自身路径，真正的文件参数从下标 1 起；筛掉不存在的路径后非空才发——
    // 与拖放/文件选择框同走 `Msg::SendPaths`（Merged 模式弹设备选择器，同一条路）。回调
    // 返回后框架自动把主窗带到前台（窗口收在托盘里也适用），无需手写激活代码。
    let si_tx = tx.clone();
    app = app.single_instance("LANShare-RS", move |argv| {
        crate::utils::trace_log::trace(&format!(
            "single_instance: 收到二次实例转发，argv {} 条",
            argv.len()
        ));
        let paths: Vec<PathBuf> = argv
            .into_iter()
            .skip(1)
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if !paths.is_empty() {
            let _ = si_tx.send(Msg::SendPaths(paths));
        }
    });

    // 冷启动带参：本进程就是首实例时（LANShare 未运行就点了右键菜单），没有二次实例来
    // 转发，直接用本进程自己的 argv 触发同一条发送流程——对应原版 main.cpp:132-152 的
    // argc>1 直弹分支。run() 之前发的消息由框架排队，事件循环启动后统一派发（与更新
    // 检查回包同一条通道）。用 args_os 免去非 UTF-8 参数的 panic 风险。
    let cold_paths: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    if !cold_paths.is_empty() {
        crate::utils::trace_log::trace(&format!(
            "冷启动自带 {} 个文件参数，直接触发发送流程",
            cold_paths.len()
        ));
        let _ = tx.send(Msg::SendPaths(cold_paths));
    }

    // 启动就查一次更新，对应原版 `LANShareWindow` 构造末尾那句 `UpdateChecker::check(this, false)`。
    // 自动档不拦住人：没新版、新版是用户拒过的那一版、或者根本连不上服务器，都一声不吭；
    // 真有新版的提示面板要等回包之后才挂得起来，所以这一步不影响开窗速度。
    crate::utils::trace_log::trace("run: 启动检测更新");
    pump.spawn_update_check(false);

    // 缩略图即时投递：单独一条线程阻塞在结果通道上，一有回包立刻把当下就绪的攒成一条
    // `Msg::ThumbsReady` 推给 UI。取代原先搭引擎事件泵 `take_events(TICK)` 的那 200ms 轮询——
    // 一张图哪怕几毫秒就解完，也要干等最多 200ms 才显示，这正是「半天才加载出来」的主因。
    let _ = crate::assets::thumb_queue();
    let thumb_tx = tx.clone();
    std::thread::spawn(move || pump_ready_thumbs(thumb_tx));

    // 引擎事件泵：没事件时最多阻塞一个心跳，引擎停了就退出
    let pump_tx = tx;
    let notice_tx = Arc::clone(&notice);
    std::thread::spawn(move || loop {
        let mut events = engine.take_events(TICK);
        // 合批：首批取回后小睡一拍，把这一拍内陆续到达的后续事件一并攒进同一条
        // `Msg::Events`。传输期间的高频 `Progress` 因此合并成一次 dispatch/sync，
        // 而不是每个进度都触发一次整列表重算——这正是切换/传输时卡死的放大器。
        if !events.is_empty() {
            std::thread::sleep(Duration::from_millis(16));
            events.extend(engine.take_events(Duration::ZERO));
        }
        if !events.is_empty() {
            // 先把入向的消息/文件累加进共享计数（供隐藏时心跳弹托盘气泡），再把原事件
            // 照旧推给 UI。此处不靠 UI 帧：网络泵线程一直跑，窗口隐藏时 channel 不排空也
            // 不影响统计。
            accumulate_notice(&events, &notice_tx);
            if pump_tx.send(Msg::Events(events)).is_err() {
                return;
            }
        }
        if !engine.is_running() {
            return;
        }
    });

    // 气泡「划选 → Ctrl+C」的兜底标志：见 `on_tick` 与 `on_shortcut` 两处说明。
    let copy_retry = Rc::new(Cell::new(false));

    let on_tick = {
        let pump = pump.clone();
        // 首拍把控件树里的剪贴板后端换成我们的重试版：气泡内建的 Ctrl+C 直接走
        // `Tree.clipboard`，windui 那份只试一次 `OpenClipboard`、失败静默，用户看到的
        // 就是「选中了按 Ctrl+C 没反应」。App 不对外暴露树，唯一的入口是这里的 `ctx`，
        // 而首拍必定早于任何一次用户按键。
        let clip_installed = Rc::new(Cell::new(false));
        let copy_retry = Rc::clone(&copy_retry);
        move |ctx: &mut EventCtx| {
            if !clip_installed.replace(true) {
                crate::utils::clipboard::install(ctx.tree_mut());
            }
            // Ctrl+C 兜底：这一下冒到了应用层，说明富文本没吃到它（它吃到就会返回 true，
            // 压根到不了这里）。焦点是靠不住的——拖选并不总会把焦点落到富文本上，
            // 那就按「指针停在哪段文字上」把键直接派给那个富文本节点。
            if copy_retry.take() {
                if let Some(rich) = copy_target(ctx) {
                    let res = ctx.tree_mut().dispatch_key(
                        windui::event::KeyEvent {
                            key: Key::Other(0x43),
                            pressed: true,
                            shift: false,
                            ctrl: true,
                            alt: false,
                            meta: false,
                        },
                        Some(rich),
                    );
                    crate::utils::trace_log::trace(&format!(
                        "Ctrl+C 兜底：派给 {rich:?} consumed={}",
                        res.consumed
                    ));
                } else {
                    crate::utils::trace_log::trace("Ctrl+C 兜底：没找到富文本节点");
                }
            }
            pump.tick();
            // 隐藏判据：自维护的 in_tray 标志为主（框架的 visible 在 SW_HIDE 后不刷新），
            // 再拿 minimized 兜底——最小化已不再转隐藏，但窗口同样看不见，后台来的内容照样该弹。
            let hidden = pump.in_tray.get() || ctx.window_state().minimized;
            pump.flush_notice(hidden);
            // 投屏/相机访问的横幅不看窗口显不显示：开着窗口也该知道有人在看屏幕。
            pump.flush_access();
            // 直连投屏的会话边界（本机看对方）也在这儿排空：只有托盘能把话说给收进窗口的用户
            pump.flush_cast();
        }
    };
    let on_theme = {
        let pump = pump.clone();
        move |_ctx: &mut EventCtx, dark: bool| pump.system_theme(dark)
    };
    let on_search = {
        let ui = pump.ui;
        move || ui.focus_search.update(|count| *count += 1)
    };
    let on_close = {
        let tray = pump.tray.clone();
        let in_tray = Rc::clone(&pump.in_tray);
        let hint_shown = Rc::clone(&tray_hint_shown);
        // 不常驻时要真退出，得先关引擎；`engine` 已移入网络泵线程，这里从状态现取一份克隆。
        let close_engine = Arc::clone(state.borrow().engine());
        move |_ctx: &mut EventCtx| -> bool {
            if hide_to_tray && close_engine.is_running() {
                // 回调只负责「允许关闭」：注册了 `hide_on_close`，框架层会接着把这次关闭转成
                // 窗口隐藏，引擎照旧跑着。这里只补上自维护的托盘标志与一句去向提示。
                in_tray.set(true);
                // 去向提示只弹**第一次**收进托盘：反复关窗每次都弹就成了骚扰，该说的事第一遍
                // 已经说清，之后再弹只是占掉通知区。
                if !hint_shown.get() {
                    hint_shown.set(true);
                    tray.notify(
                        "LANShare 仍在后台运行",
                        "已收进托盘，双击托盘图标可重新打开",
                    );
                }
            } else {
                // 先让引擎广播下线，再放行关闭。
                close_engine.shutdown();
            }
            true
        }
    };
    let on_show = {
        let in_tray = Rc::clone(&pump.in_tray);
        move |_ctx: &mut EventCtx| {
            // 窗口重新显出来：复位托盘标志，后续心跳不再把新到内容当“后台”弹气泡。
            in_tray.set(false);
        }
    };

    app = app
        .on_interval(TICK, on_tick)
        .on_shortcut(move |shortcut, event| {
            // 字母键在框架里有两个形态：`WM_KEYDOWN` 走 `map_vk` 给出 `Key::Other(VK)`，
            // `WM_CHAR` 给出 `Key::Char(c)`。文档示例只写后者，真实按键却是前者，
            // 所以两种都认——否则快捷键在 Windows 上永远不触发。
            let letter = |key: Key, upper: char| match key {
                Key::Char(c) => c.eq_ignore_ascii_case(&upper),
                Key::Other(vk) => vk == upper.to_ascii_uppercase() as u32,
                _ => false,
            };
            // Ctrl+L 回搜索框。多行输入框自己吃掉了 Ctrl+Enter（那是「发送」），
            // 所以这里不重复接管，免得发两遍。
            if event.pressed && event.ctrl && !event.alt && !event.meta && letter(event.key, 'L') {
                on_search();
                return true;
            }
            // Ctrl+C：正常情况富文本气泡自己吃掉并复制，压根到不了这里。能到这儿说明
            // 那一次分发没落到控件上，记下焦点节点交给下一拍补投。
            if event.pressed && event.ctrl && !event.alt && !event.meta && letter(event.key, 'C') {
                crate::utils::trace_log::trace(&format!(
                    "Ctrl+C 冒到应用层：focus={:?}",
                    shortcut.focused_node()
                ));
                copy_retry.set(true);
                return true;
            }
            // Ctrl+V 发剪贴板里的文件/图片。框架先派给焦点控件、没被消费才落到这里：
            // 焦点在输入框时走控件自己的粘贴（文本粘贴 / `on_paste_image`），这条路不会
            // 抢它的键。真正管这件事的是 `app::paste`——它统一了三个触发点（控件回调、
            // 这里、按键观察线程），并做「同一次按键只发一遍」的去重。
            if event.pressed && event.ctrl && !event.alt && !event.meta && letter(event.key, 'V') {
                return crate::app::from_clipboard(&paste_tx);
            }
            false
        })
        .on_system_theme_changed(on_theme)
        .on_close_request(on_close)
        .on_show(on_show)
        .screenshot_from_args()
        // 根树挂在配色档案上：颜色变了才重建一次，平时（心跳、打字）完全不碰这棵树。
        // 不这样做的话，换主题只能重染角色色，气泡里那些烘进元素的定色会留在旧档。
        .content({
            let sender = pump.sender();
            Element::host_signal(ui.skin.map(|skin| vec![*skin]), move |skin| views::root(&ui, &sender, skin))
        });
    app.run();
}

/// 缩略图投递线程主体：阻塞等第一张就绪，把当下已就绪的一并攒成一条 `Msg::ThumbsReady` 推给 UI。
///
/// `recv()` 阻塞至多一张的间隔就醒（不再是固定 200ms 轮询），随后 `try_recv()` 把这一瞬时
/// 陆续到达的其余回包全 drain 进来，一次推一条——既把延迟压到接近一帧，又保住「小批
/// 合批、不逐张 `sync(true)`」。发送失败 = UI 已关，退出。结果通道与解码线程池同在
/// `assets::thumb_queue()` 里懒初始化（在 UI 线程先调一次保证通道就绪）。
fn pump_ready_thumbs(tx: Sender<Msg>) {
    let rx = crate::assets::thumb_queue();
    loop {
        let batch = {
            let Ok(guard) = rx.lock() else { return };
            let mut batch = match guard.recv() {
                Ok(batch) => batch,
                // 发送端已全部丢弃：不会再有回包，退出。
                Err(_) => return,
            };
            while let Ok(more) = guard.try_recv() {
                batch.extend(more);
            }
            batch
        };
        if tx.send(Msg::ThumbsReady(batch)).is_err() {
            return;
        }
    }
}

/// 开局主题：跟随系统时按系统当前深浅色落定。
fn build_initial(state: &ChatApp) -> Theme {
    let config = state.settings();
    theme::build_theme(state.skin(), &config.font_family, config.font_size)
}

/// Ctrl+C 该派给哪个富文本节点。
///
/// 优先当前焦点；焦点不在富文本上时（拖选并不总会把焦点落到控件上），退到「指针
/// 停在哪儿」——按下 Ctrl+C 的时刻，鼠标通常还停在刚选中的那段字上。
///
/// 命中点常常不是富文本本体而是它外面的气泡（内边距、圆角那一圈），所以先沿父链
/// 找，再在子树里找；子树里必须**恰好只有一个**富文本才采用，否则宁可不动——
/// 猜错消息比不复制更糟。
fn copy_target(ctx: &mut EventCtx) -> Option<windui::core::NodeId> {
    let mut start = ctx.focused_node();
    if let Some(id) = start {
        if is_rich(ctx.tree_mut(), id) {
            return Some(id);
        }
    } else if let Some(point) = cursor_in_client() {
        start = ctx.tree_mut().hit_test(point);
    }
    let start = start?;

    let mut node = Some(start);
    while let Some(id) = node {
        if is_rich(ctx.tree_mut(), id) {
            return Some(id);
        }
        node = ctx.tree_mut().get(id).and_then(|n| n.parent);
    }

    let mut found = Vec::new();
    collect_rich(ctx.tree_mut(), start, 6, &mut found);
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

/// 这个节点是不是富文本控件（唯一会在 Ctrl+C 上主动复制的控件）。
fn is_rich(tree: &mut windui::core::Tree, id: windui::core::NodeId) -> bool {
    tree.get_mut(id)
        .and_then(|node| node.widget.as_any_mut())
        .and_then(|any| any.downcast_mut::<windui::ui::RichText>())
        .is_some()
}

/// 收集子树里的富文本节点，`limit` 是层数上限（气泡嵌套很浅，6 层足够）。
fn collect_rich(
    tree: &mut windui::core::Tree,
    id: windui::core::NodeId,
    depth: usize,
    out: &mut Vec<windui::core::NodeId>,
) {
    if depth == 0 || out.len() > 1 {
        return;
    }
    if is_rich(tree, id) {
        out.push(id);
        return;
    }
    let children = match tree.get(id) {
        Some(node) => node.children.clone(),
        None => return,
    };
    for child in children {
        collect_rich(tree, child, depth - 1, out);
    }
}

/// 指针在本窗口客户区里的逻辑坐标。
///
/// 键盘事件只在窗口活动时到达，所以前台窗口就是本窗口，不必自己找句柄。
#[cfg(windows)]
fn cursor_in_client() -> Option<windui::geometry::Point> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};
    unsafe {
        let mut point = POINT::default();
        GetCursorPos(&mut point).ok()?;
        if !ScreenToClient(GetForegroundWindow(), &mut point).as_bool() {
            return None;
        }
        Some(windui::geometry::Point::new(point.x, point.y))
    }
}

#[cfg(not(windows))]
fn cursor_in_client() -> Option<windui::geometry::Point> {
    None
}
