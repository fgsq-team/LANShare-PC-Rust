//! 主机端的「有人正在用你的电脑」事件。
//!
//! 网页端连上 `/screen` `/camera` 只是握手，真正的访问发生在开始推流那一刻。
//! 安卓那边会给一条常驻通知栏，PC 上没有对应物，就落成一次系统横幅 + 托盘提示：
//! 用户得能立刻知道自己的屏幕/摄像头被谁打开了，而不是事后才发现。
//!
//! 这一层不认识 UI（web 模块不依赖 desktop），只维护一条线程安全的队列和当前状态；
//! 桌面端在心跳里 `take()` 排空、翻译成通知文案。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::lanshare::device::{
    MODE_ANDROID, MODE_HARMONY, MODE_IOS, MODE_LINUX, MODE_MAC, MODE_UNKNOWN, MODE_WIN,
};

use super::manager::Kind;

/// 开始 / 停止。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Started,
    Stopped,
}

/// 一次状态跨过「正在推流」这个边界的记录。
#[derive(Debug, Clone)]
pub struct Access {
    pub kind: Kind,
    pub phase: Phase,
    /// 对端 IP（不带端口）。拿不到时为空串。
    pub peer: String,
    /// 通道本来就在推流，又接入了一台设备（刷新页面、第二个人打开）。
    /// 和「刚开始共享」分开写文案，否则同一条横幅会显得莫名其妙。
    pub rejoin: bool,
    /// 这一条说的是「控制权」而不是「有没有人在看」：光在看屏幕和能手点本机是两回事，
    /// 用户得分开感知。
    pub control: bool,
    /// 走的是 V5 直连投屏（对方的 LANShare 应用）而不是网页。两个方向的结束入口不同：
    /// 网页在对方页面上点，直连在本机窗口顶部点，文案不能混着说。
    pub direct: bool,
}

impl Access {
    pub fn title(&self) -> String {
        if self.direct {
            return match self.phase {
                Phase::Started => "LANShare · 对方正在查看这台电脑".to_owned(),
                Phase::Stopped => "LANShare · 直连投屏已结束".to_owned(),
            };
        }
        if self.control {
            return match self.phase {
                Phase::Started => "LANShare · 网页正在控制这台电脑".to_owned(),
                Phase::Stopped => "LANShare · 控制权已收回".to_owned(),
            };
        }
        match (self.kind, self.phase, self.rejoin) {
            (_, Phase::Stopped, _) => format!("LANShare · {}已停止", subject(self.kind)),
            (Kind::Screen, Phase::Started, false) => "LANShare · 正在共享屏幕".to_owned(),
            (Kind::Camera, Phase::Started, false) => "LANShare · 摄像头正在被使用".to_owned(),
            (_, Phase::Started, true) => "LANShare · 有新设备接入".to_owned(),
        }
    }

    pub fn body(&self) -> String {
        let who = if self.peer.is_empty() { "一台设备".to_owned() } else { self.peer.clone() };
        if self.direct {
            return match self.phase {
                Phase::Started => format!("{who} 正在通过 LANShare 查看并操作这台电脑，可点窗口顶部「停止共享」结束"),
                Phase::Stopped => "对方已结束，你的屏幕不再被直连投屏查看".to_owned(),
            };
        }
        if self.control {
            return match self.phase {
                Phase::Started => format!(
                    "{who} 拿到了这台电脑的鼠标和键盘，可以在网页上点「控制：关」收回"
                ),
                Phase::Stopped => "网页已交还鼠标和键盘，只剩画面还在共享".to_owned(),
            };
        }
        match (self.kind, self.phase, self.rejoin) {
            (_, Phase::Stopped, _) => "网页端已结束，你的屏幕和摄像头不再被访问".to_owned(),
            (Kind::Screen, Phase::Started, false) => {
                format!("{who} 正在查看你的屏幕，可以在网页上点「停止投屏」结束")
            }
            (Kind::Camera, Phase::Started, false) => {
                format!("{who} 正在使用你的摄像头，可以在网页上点「停止」结束")
            }
            (_, Phase::Started, true) => format!("{who} 也开始看了"),
        }
    }
}

/// 屏幕 / 相机各自的中文主语，给「已停止」这类句子用。
fn subject(kind: Kind) -> &'static str {
    match kind {
        Kind::Screen => "屏幕共享",
        Kind::Camera => "摄像头共享",
    }
}

/// 应用内横幅的内容。`None`（见 [`Active::banner`]）= 没人在看，整条横幅不显示。
///
/// 与系统通知的区别：系统通知是「事件」，响一下就过去；应用内横幅是「状态」，只要还在被
/// 看就一直挂在那里——这样窗口开着时也能一眼看到「现在屏幕正被谁看着」。
#[derive(Clone, Debug, PartialEq)]
pub struct Banner {
    /// Material Design 图标名（`assets::md_icon` 认识的那套）。
    pub icon: &'static str,
    pub title: String,
    pub detail: String,
}

/// 一条通道上正在发生的访问：谁、走的哪条路、从什么时候开始。
///
/// 横幅只说「有一个人在看」，用户点完想知道的是**哪几条通道、分别是谁**——`peer`
/// 只留最后一个不够用，所以每条通道各记一份，结束即删。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watcher {
    /// 通道：摄像头，或屏幕（直连与网页都用屏幕，靠 `direct` 区分）
    pub kind: Kind,
    /// 走的是 V5 直连（对方的 LANShare 应用）而不是网页
    pub direct: bool,
    /// 这一路正在动本机的鼠标键盘
    pub control: bool,
    /// 对端标识（网页是 `IP:端口`，直连是设备名）；拿不到时为空串
    pub peer: String,
    /// 对端 IP。直连握手里的 `devIp` 可能为空，那时调用方给连接上的真实地址
    pub ip: String,
    /// 对端是什么设备（`device::MODE_*`）。网页那条拿不到，留 `MODE_UNKNOWN`
    pub mode: i32,
    /// 这一路开始的时间，只用来算「已持续多久」
    pub since: Instant,
}

/// 对端是哪一类设备。用户要的是「手机 / 电脑」，不是我们内部的 `devMode` 数字。
/// 网页那条没有设备类型可言，由调用方按通道写成「网页端」。
fn platform(mode: i32) -> &'static str {
    match mode {
        MODE_ANDROID | MODE_IOS | MODE_HARMONY => "移动设备",
        MODE_WIN | MODE_LINUX | MODE_MAC => "电脑",
        _ => "其他设备",
    }
}

impl Watcher {
    /// 明细里的一行：谁 + 是什么设备 + 在干什么 + 持续多久。拿不到对端时退化成「一台设备」，
    /// 不能空着。
    fn line(&self) -> String {
        let who = if self.peer.is_empty() { "一台设备".to_owned() } else { self.peer.clone() };
        let via = if !self.direct {
            "网页端".to_owned()
        } else if self.ip.is_empty() {
            platform(self.mode).to_owned()
        } else if self.mode == MODE_UNKNOWN {
            // 握手没带设备类型，但 IP 是实打实的：至少让人认得出是哪台机器
            self.ip.clone()
        } else {
            format!("{} · {}", self.ip, platform(self.mode))
        };
        let what = match (self.kind, self.control) {
            (Kind::Camera, _) => "正在使用你的摄像头",
            (Kind::Screen, true) => "正在查看屏幕并操作鼠标键盘",
            // 直连的同意本身就含操作，只是控制权位是网页那套的，这里按通道补上说法
            (Kind::Screen, false) if self.direct => "正在查看并操作这台电脑",
            (Kind::Screen, false) => "正在查看你的屏幕",
        };
        format!("{who}（{via}）{what} · 已持续 {}", human(self.since.elapsed()))
    }
}

/// 把时长折成人一眼能读的中文：不到一分钟只说秒，往上才加分和小时。
fn human(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        return format!("{secs} 秒");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins} 分 {} 秒", secs % 60);
    }
    format!("{} 小时 {} 分", mins / 60, mins % 60)
}

/// 当前是否有通道正在被别人看，以及最近一次来看的是谁。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Active {
    pub screen: bool,
    pub camera: bool,
    /// 网页此刻能不能动本机的鼠标键盘。只在 `screen` 为真时才可能为真。
    pub control: bool,
    /// 有一条 V5 直连投屏正在看本机（对方的 LANShare 应用，不是网页）。
    /// 直连的同意即含控制，所以不用再单列控制位。
    pub direct: bool,
    pub peer: String,
    /// 每条还在生效的通道各自是谁，供横幅点开后的明细用。
    pub watchers: Vec<Watcher>,
    /// 每报一次事件 +1；UI 侧据此判断「要不要重设托盘提示」，避免每拍都刷。
    pub version: u32,
}

impl Active {
    /// 托盘悬停提示；没有在看时返回 `None`，调用方恢复默认文案。
    pub fn tooltip(&self) -> Option<String> {
        let who = if self.peer.is_empty() { String::new() } else { format!("（{}）", self.peer) };
        if self.direct {
            return Some(format!("LANShare · 对方正在查看这台电脑{who}"));
        }
        match (self.screen, self.camera, self.control) {
            (false, false, _) => None,
            (_, _, true) => Some(format!("LANShare · 网页正在控制这台电脑{who}")),
            (true, false, false) => Some(format!("LANShare · 正在共享屏幕{who}")),
            (false, true, false) => Some(format!("LANShare · 摄像头正在被使用{who}")),
            (true, true, false) => Some(format!("LANShare · 屏幕与摄像头正在被访问{who}")),
        }
    }

    /// 横幅点开后的明细：还在生效的每条通道一行（谁、哪条路、多久）。
    /// 没人在看就是空表，调用方据此显示「现在没有设备在访问这台电脑」。
    pub fn detail(&self) -> Vec<String> {
        self.watchers.iter().map(Watcher::line).collect()
    }

    /// 应用内横幅：有人在看就给出标题、说明与图标，否则 `None`。
    ///
    /// 文案里写明「点右侧停止」：这条横幅只提供「结束共享」一个出口，没有关闭按钮——
    /// 点掉横幅不等于没人看了，那是两回事。
    pub fn banner(&self) -> Option<Banner> {
        let who = if self.peer.is_empty() { "一台设备".to_owned() } else { self.peer.clone() };
        if self.direct {
            return Some(Banner {
                icon: "mouse",
                title: "对方正在查看这台电脑".to_owned(),
                detail: format!("{who} 正在通过 LANShare 查看并操作你的屏幕，可点右侧「停止共享」立即中断"),
            });
        }
        match (self.screen, self.camera, self.control) {
            (false, false, _) => None,
            // 控制权只在投屏通道上有意义，但万一状态位不同步也优先报更高危的那一条
            (_, _, true) => Some(Banner {
                icon: "mouse",
                title: "网页正在控制这台电脑".to_owned(),
                detail: format!("{who} 正在用你的鼠标和键盘，可在网页上关「控制」或点右侧「停止共享」"),
            }),
            (true, false, false) => Some(Banner {
                icon: "screen_share",
                title: "正在共享屏幕".to_owned(),
                detail: format!("{who} 正在查看你的屏幕，可点右侧「停止共享」立即中断"),
            }),
            (false, true, false) => Some(Banner {
                icon: "videocam",
                title: "摄像头正在被使用".to_owned(),
                detail: format!("{who} 正在使用你的摄像头，可点右侧「停止共享」立即中断"),
            }),
            (true, true, false) => Some(Banner {
                icon: "screen_share",
                title: "屏幕和摄像头正在被访问".to_owned(),
                detail: format!("{who} 正在同时查看你的屏幕和摄像头，可点右侧「停止共享」立即中断"),
            }),
        }
    }
}

#[derive(Default)]
struct State {
    queue: Vec<Access>,
    active: Active,
}

static STATE: Mutex<State> = Mutex::new(State {
    queue: Vec::new(),
    active: Active {
        screen: false,
        camera: false,
        control: false,
        direct: false,
        peer: String::new(),
        watchers: Vec::new(),
        version: 0,
    },
});

/// 记下或刷新一条通道上的来源：换了对端就把时长重新起算，同一个人继续看就别动 `since`。
///
/// `peer` 为空表示这次调用只是翻状态位（比如交还控制权），不能顺手把已经记下的名字冲掉。
/// `ip` / `mode` 只有直连那条通道拿得到（网页只知道对端地址），传空串与 `MODE_UNKNOWN` 即
/// 表示"这次没有新信息"。
fn note_watcher(
    active: &mut Active,
    kind: Kind,
    direct: bool,
    peer: &str,
    ip: &str,
    mode: i32,
    control: bool,
) {
    let now = Instant::now();
    if let Some(watcher) =
        active.watchers.iter_mut().find(|entry| entry.kind == kind && entry.direct == direct)
    {
        if !peer.is_empty() && peer != watcher.peer {
            watcher.peer = peer.to_owned();
            watcher.since = now;
        } else if watcher.peer.is_empty() {
            watcher.peer = peer.to_owned();
        }
        if direct {
            if mode != MODE_UNKNOWN && mode != watcher.mode {
                watcher.mode = mode;
            }
            // 同一台设备换了网卡/重连上线，地址得跟着走，否则明细停在旧 IP 上指错机器
            if !ip.is_empty() && ip != watcher.ip {
                watcher.ip = ip.to_owned();
                watcher.since = now;
            }
        }
        watcher.control = control;
        return;
    }
    active.watchers.push(Watcher {
        kind,
        direct,
        control,
        peer: peer.to_owned(),
        ip: ip.to_owned(),
        mode,
        since: now,
    });
}

fn drop_watcher(active: &mut Active, kind: Kind, direct: bool) {
    active.watchers.retain(|entry| !(entry.kind == kind && entry.direct == direct));
}

/// 通道状态跨过「正在推流」边界时调一次。
pub fn report(kind: Kind, phase: Phase, peer: &str, rejoin: bool) {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    match phase {
        Phase::Started => {
            match kind {
                Kind::Screen => state.active.screen = true,
                Kind::Camera => state.active.camera = true,
            }
            if !peer.is_empty() {
                state.active.peer = peer.to_owned();
            }
            // 通道上原来挂着的控制权要跟着这条记录走，否则明细里会写「只在看」
            let control = kind == Kind::Screen && state.active.control;
            note_watcher(&mut state.active, kind, false, peer, "", MODE_UNKNOWN, control);
        }
        Phase::Stopped => match kind {
            // 屏幕共享结束，控制权自然一并没了：控制是挂在投屏通道上的。
            Kind::Screen => {
                state.active.screen = false;
                state.active.control = false;
                drop_watcher(&mut state.active, Kind::Screen, false);
            }
            Kind::Camera => {
                state.active.camera = false;
                drop_watcher(&mut state.active, Kind::Camera, false);
            }
        },
    }
    state.active.version = state.active.version.wrapping_add(1);
    state.queue.push(Access { kind, phase, peer: peer.to_owned(), rejoin, control: false, direct: false });
}

/// 网页拿到 / 交还本机鼠标键盘时调一次。
///
/// 只在**真的跨边界**时排事件：`control` 状态位不变就直接返回，否则网页每次点「控制」
/// 都会再弹一条横幅。开控制时报一条系统通知（这是「有人能动手」的一刻，值得打断一下），
/// 交还时只更新横幅与托盘文案，不再弹通知——那是用户自己关的，再响一次很吵。
pub fn report_control(on: bool, peer: &str) {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    if state.active.control == on {
        return;
    }
    state.active.control = on;
    if on && !peer.is_empty() {
        state.active.peer = peer.to_owned();
    }
    // 控制位挂在网页投屏那条通道上；交还时只翻位，名字留着别冲掉
    note_watcher(
        &mut state.active,
        Kind::Screen,
        false,
        if on { peer } else { "" },
        "",
        MODE_UNKNOWN,
        on,
    );
    state.active.version = state.active.version.wrapping_add(1);
    if !on {
        return;
    }
    state.queue.push(Access {
        kind: Kind::Screen,
        phase: Phase::Started,
        peer: peer.to_owned(),
        rejoin: false,
        control: true,
        direct: false,
    });
}

/// V5 直连投屏开始 / 结束时调一次：本机被对方的 LANShare 应用看着。
///
/// 与网页通道共用同一套横幅与托盘状态，这样「停止共享」那颗按钮是唯一的结束入口，
/// 不必为直连再做一个并列的横幅。只在真的跨边界时排事件，理由同 [`report_control`]。
///
/// `peer` / `ip` / `mode` 来自握手时的对端设备，明细要能说清「是对面那台手机还是电脑」。
pub fn report_direct(on: bool, peer: &str, ip: &str, mode: i32) {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    if state.active.direct == on {
        return;
    }
    state.active.direct = on;
    if on && !peer.is_empty() {
        state.active.peer = peer.to_owned();
    }
    // 直连的同意即含操作，所以这条通道一开始就记成「能动手」
    if on {
        note_watcher(&mut state.active, Kind::Screen, true, peer, ip, mode, true);
    } else {
        drop_watcher(&mut state.active, Kind::Screen, true);
    }
    state.active.version = state.active.version.wrapping_add(1);
    state.queue.push(Access {
        kind: Kind::Screen,
        phase: if on { Phase::Started } else { Phase::Stopped },
        peer: if on { peer.to_owned() } else { String::new() },
        rejoin: false,
        control: false,
        direct: true,
    });
}

/// 取走尚未上报给用户的事件（取走即清空）。
pub fn take() -> Vec<Access> {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    std::mem::take(&mut state.queue)
}

pub fn active() -> Active {
    STATE.lock().unwrap_or_else(|error| error.into_inner()).active.clone()
}

/// 事件队列是进程级单例，测试之间要串行，否则互相清队列。
///
/// 不只本模块用：任何会走到 `report` / `report_control` 的测试（比如 `manager` 的
/// 控制开关）都得先拿它，不然一边在数队列条数、另一边刚排进去一条。
#[cfg(test)]
pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::SERIAL;
    use super::*;

    #[test]
    fn started_and_stopped_each_queue_an_event() {
        let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let _ = take();

        report(Kind::Camera, Phase::Started, "10.0.0.2", false);
        report(Kind::Camera, Phase::Stopped, "", false);
        let events = take();

        let started = events
            .iter()
            .find(|event| event.kind == Kind::Camera && event.phase == Phase::Started)
            .expect("没有排上「开始」事件");
        assert_eq!(started.title(), "LANShare · 摄像头正在被使用");
        assert!(started.body().contains("10.0.0.2"), "正文里要说是谁在看：{}", started.body());

        let stopped = events
            .iter()
            .find(|event| event.kind == Kind::Camera && event.phase == Phase::Stopped)
            .expect("没有排上「停止」事件");
        assert!(stopped.title().contains("已停止"));
        assert!(take().is_empty(), "取走之后队列必须是空的");
    }

    /// 半路接入的文案要和「刚开始共享」分开，否则同一条横幅看着像重复推送。
    #[test]
    fn a_rejoin_reads_differently_from_the_first_start() {
        let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let first = Access { kind: Kind::Screen, phase: Phase::Started, peer: "10.0.0.3".into(), rejoin: false, control: false, direct: false };
        let rejoin = Access { kind: Kind::Screen, phase: Phase::Started, peer: "10.0.0.9".into(), rejoin: true, control: false, direct: false };
        assert_ne!(first.title(), rejoin.title());
        assert!(rejoin.body().contains("10.0.0.9"));
    }

    #[test]
    fn tooltip_covers_every_combination() {
        let idle = Active::default();
        assert_eq!(idle.tooltip(), None, "没人在看时不该盖掉默认提示");

        let screen = Active { screen: true, peer: "10.0.0.2".into(), ..Active::default() };
        assert_eq!(screen.tooltip().unwrap(), "LANShare · 正在共享屏幕（10.0.0.2）");

        let camera = Active { camera: true, peer: String::new(), ..Active::default() };
        assert_eq!(camera.tooltip().unwrap(), "LANShare · 摄像头正在被使用");

        let both = Active { screen: true, camera: true, peer: "10.0.0.2".into(), ..Active::default() };
        assert!(both.tooltip().unwrap().contains("屏幕与摄像头"));
    }

    /// 应用内横幅：没人在看时整条不显示；在看时标题要说清是屏幕还是相机、正文要带 IP。
    #[test]
    fn the_in_app_banner_only_exists_while_someone_is_watching() {
        assert_eq!(Active::default().banner(), None, "没人在看就不该占着窗口顶部");

        let screen = Active { screen: true, peer: "10.0.0.2".into(), ..Active::default() }.banner().expect("在看屏幕要挂横幅");
        assert_eq!(screen.icon, "screen_share");
        assert!(screen.title.contains("屏幕"));
        assert!(screen.detail.contains("10.0.0.2"), "横幅里要写清是谁在看：{}", screen.detail);
        // 停止入口只在右侧按钮上，所以正文必须把这句话说出来。
        assert!(screen.detail.contains("停止共享"));

        let camera = Active { camera: true, peer: String::new(), ..Active::default() }.banner().expect("在看相机要挂横幅");
        assert_eq!(camera.icon, "videocam");
        assert!(camera.detail.contains("一台设备"), "拿不到 IP 时退化成「一台设备」：{}", camera.detail);

        let both = Active { screen: true, camera: true, peer: "10.0.0.3".into(), ..Active::default() };
        let banner = both.banner().expect("两个都在看要挂横幅");
        assert!(banner.title.contains("屏幕和摄像头"));
        assert!(banner.detail.contains("10.0.0.3"));
    }

    /// 控制权的告警要和「只是在看」分开：能动鼠标键盘是更高一档的风险，
    /// 文案必须说清是「控制」，并给出两个收回入口。
    #[test]
    fn controlling_reads_differently_from_just_watching() {
        let watched = Active { screen: true, peer: "10.0.0.7".into(), ..Active::default() };
        let driven = Active { screen: true, control: true, peer: "10.0.0.7".into(), ..Active::default() };
        assert_ne!(watched.banner().unwrap().title, driven.banner().unwrap().title);
        let banner = driven.banner().expect("控制中要挂横幅");
        assert_eq!(banner.icon, "mouse");
        assert!(banner.title.contains("控制"), "标题要说是控制：{}", banner.title);
        assert!(banner.detail.contains("10.0.0.7"));
        assert!(banner.detail.contains("控制") && banner.detail.contains("停止共享"), "两个收回入口都要提到：{}", banner.detail);
        assert!(driven.tooltip().unwrap().contains("控制"));

        let event = Access {
            kind: Kind::Screen,
            phase: Phase::Started,
            peer: "10.0.0.7".into(),
            rejoin: false,
            control: true,
            direct: false,
        };
        assert!(event.title().contains("控制这台电脑"));
        assert!(event.body().contains("鼠标和键盘"));
    }

    /// 没跨边界就不该再排一条事件，否则网页反复点开关会把通知刷成一串。
    #[test]
    fn report_control_only_fires_on_the_edge() {
        let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let _ = take();
        report_control(true, "10.0.0.8");
        report_control(true, "10.0.0.8");
        assert_eq!(take().len(), 1, "重复开控制只该报一次");
        report_control(false, "");
        assert!(take().is_empty(), "交还控制权不弹通知，只更新横幅");
        assert!(!active().control);
    }

    /// 直连投屏的文案要说清「是对方设备在看、结束入口在本机窗口顶部」——
    /// 网页那套「在网页上点停止」放在这里就是误导。
    #[test]
    fn a_direct_session_reads_as_another_device() {
        let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let _ = take();
        report_direct(true, "Pixel", "10.0.0.9", MODE_ANDROID);
        report_direct(true, "Pixel", "10.0.0.9", MODE_ANDROID);
        let events = take();
        assert_eq!(events.len(), 1, "重复开始只该报一次");
        assert!(events[0].title().contains("这台电脑"));
        assert!(events[0].body().contains("Pixel"));
        assert!(events[0].body().contains("停止共享"));

        let banner = active().banner().expect("被直连看着要挂横幅");
        assert!(banner.detail.contains("Pixel"), "横幅要说是谁：{}", banner.detail);
        assert!(active().tooltip().unwrap().contains("Pixel"));

        report_direct(false, "", "", MODE_UNKNOWN);
        let stopped = take();
        assert_eq!(stopped.len(), 1, "结束也是一次边界");
        assert!(stopped[0].title().contains("已结束"));
        assert!(!active().direct, "结束位要落回 false");
        assert!(!stopped[0].body().contains("Pixel"), "结束通知不必再说是谁：{}", stopped[0].body());
    }

    /// 点开横幅要看到的是「哪几条通道、分别是谁、多久了」。`peer` 只留最后接入的那台，
    /// 所以明细必须自己按通道记，而不是拿那个字段凑。
    #[test]
    fn detail_lists_every_live_channel_with_its_peer() {
        let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let _ = take();
        report(Kind::Screen, Phase::Started, "10.0.0.4:5200", false);
        report(Kind::Camera, Phase::Started, "10.0.0.6:5300", false);
        report_direct(true, "Pixel", "10.0.0.9", MODE_ANDROID);

        let detail = active().detail();
        assert_eq!(detail.len(), 3, "三条通道各一行：{detail:?}");
        assert!(detail.iter().any(|line| line.contains("10.0.0.4:5200") && line.contains("网页端")));
        assert!(detail.iter().any(|line| line.contains("10.0.0.6:5300") && line.contains("摄像头")));
        assert!(
            detail.iter().any(|line| line.contains("Pixel")
                && line.contains("10.0.0.9")
                && line.contains("移动设备")),
            "直连那行要点名设备、IP 和它是哪一类：{detail:?}"
        );
        assert!(detail.iter().all(|line| line.contains("已持续")));

        report_control(true, "10.0.0.4:5200");
        let driven = active().detail();
        assert!(
            driven.iter().any(|line| line.contains("10.0.0.4:5200") && line.contains("操作鼠标键盘")),
            "开控制后那一行要升级说法：{driven:?}"
        );
        assert_eq!(driven.len(), 3, "开控制不新增通道");

        report(Kind::Camera, Phase::Stopped, "", false);
        assert_eq!(active().detail().len(), 2, "结束的通道要掉出去");
        report_direct(false, "", "", MODE_UNKNOWN);
        report_control(false, "");
        report(Kind::Screen, Phase::Stopped, "", false);
        assert!(active().detail().is_empty(), "全停了就不该留下明细");
    }

    /// 明细里说「手机」还是「电脑」，看的是握手带来的设备类型，不是它从哪条代码路径连进来的。
    #[test]
    fn a_direct_peer_is_named_by_its_platform() {
        let row = |peer: &str, ip: &str, mode: i32| {
            Watcher {
                kind: Kind::Screen,
                direct: true,
                control: true,
                peer: peer.to_owned(),
                ip: ip.to_owned(),
                mode,
                since: Instant::now(),
            }
            .line()
        };
        let phone = row("Pixel", "10.0.0.9", MODE_ANDROID);
        assert!(phone.contains("10.0.0.9") && phone.contains("移动设备"), "{phone}");
        let pc = row("Desk", "10.0.0.3", MODE_WIN);
        assert!(pc.contains("10.0.0.3") && pc.contains("电脑"), "{pc}");
        // 握手没带类型时也不能空着：有 IP 就报 IP，两者都没有退化成「其他设备」
        assert!(row("Ghost", "", MODE_UNKNOWN).contains("其他设备"));
        assert!(row("Ghost", "10.0.0.77", MODE_UNKNOWN).contains("10.0.0.77"));
    }
}
