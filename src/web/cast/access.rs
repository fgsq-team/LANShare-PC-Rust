//! 主机端的「有人正在用你的电脑」事件。
//!
//! 网页端连上 `/screen` `/camera` 只是握手，真正的访问发生在开始推流那一刻。
//! 安卓那边会给一条常驻通知栏，PC 上没有对应物，就落成一次系统横幅 + 托盘提示：
//! 用户得能立刻知道自己的屏幕/摄像头被谁打开了，而不是事后才发现。
//!
//! 这一层不认识 UI（web 模块不依赖 desktop），只维护一条线程安全的队列和当前状态；
//! 桌面端在心跳里 `take()` 排空、翻译成通知文案。

use std::sync::Mutex;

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
}

impl Access {
    pub fn title(&self) -> String {
        match (self.kind, self.phase, self.rejoin) {
            (_, Phase::Stopped, _) => format!("LANShare · {}已停止", subject(self.kind)),
            (Kind::Screen, Phase::Started, false) => "LANShare · 正在共享屏幕".to_owned(),
            (Kind::Camera, Phase::Started, false) => "LANShare · 摄像头正在被使用".to_owned(),
            (_, Phase::Started, true) => "LANShare · 有新设备接入".to_owned(),
        }
    }

    pub fn body(&self) -> String {
        let who = if self.peer.is_empty() { "一台设备".to_owned() } else { self.peer.clone() };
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

/// 当前是否有通道正在被别人看，以及最近一次来看的是谁。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Active {
    pub screen: bool,
    pub camera: bool,
    pub peer: String,
    /// 每报一次事件 +1；UI 侧据此判断「要不要重设托盘提示」，避免每拍都刷。
    pub version: u32,
}

impl Active {
    /// 托盘悬停提示；没有在看时返回 `None`，调用方恢复默认文案。
    pub fn tooltip(&self) -> Option<String> {
        let who = if self.peer.is_empty() { String::new() } else { format!("（{}）", self.peer) };
        match (self.screen, self.camera) {
            (false, false) => None,
            (true, false) => Some(format!("LANShare · 正在共享屏幕{who}")),
            (false, true) => Some(format!("LANShare · 摄像头正在被使用{who}")),
            (true, true) => Some(format!("LANShare · 屏幕与摄像头正在被访问{who}")),
        }
    }

    /// 应用内横幅：有人在看就给出标题、说明与图标，否则 `None`。
    ///
    /// 文案里写明「点右侧停止」：这条横幅只提供「结束共享」一个出口，没有关闭按钮——
    /// 点掉横幅不等于没人看了，那是两回事。
    pub fn banner(&self) -> Option<Banner> {
        let who = if self.peer.is_empty() { "一台设备".to_owned() } else { self.peer.clone() };
        match (self.screen, self.camera) {
            (false, false) => None,
            (true, false) => Some(Banner {
                icon: "screen_share",
                title: "正在共享屏幕".to_owned(),
                detail: format!("{who} 正在查看你的屏幕，可点右侧「停止共享」立即中断"),
            }),
            (false, true) => Some(Banner {
                icon: "videocam",
                title: "摄像头正在被使用".to_owned(),
                detail: format!("{who} 正在使用你的摄像头，可点右侧「停止共享」立即中断"),
            }),
            (true, true) => Some(Banner {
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

static STATE: Mutex<State> = Mutex::new(State { queue: Vec::new(), active: Active { screen: false, camera: false, peer: String::new(), version: 0 } });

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
        }
        Phase::Stopped => match kind {
            Kind::Screen => state.active.screen = false,
            Kind::Camera => state.active.camera = false,
        },
    }
    state.active.version = state.active.version.wrapping_add(1);
    state.queue.push(Access { kind, phase, peer: peer.to_owned(), rejoin });
}

/// 取走尚未上报给用户的事件（取走即清空）。
pub fn take() -> Vec<Access> {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    std::mem::take(&mut state.queue)
}

pub fn active() -> Active {
    STATE.lock().unwrap_or_else(|error| error.into_inner()).active.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全局单例，测试之间要串行，否则互相清队列。
    static SERIAL: Mutex<()> = Mutex::new(());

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
        let first = Access { kind: Kind::Screen, phase: Phase::Started, peer: "10.0.0.3".into(), rejoin: false };
        let rejoin = Access { kind: Kind::Screen, phase: Phase::Started, peer: "10.0.0.9".into(), rejoin: true };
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
}
