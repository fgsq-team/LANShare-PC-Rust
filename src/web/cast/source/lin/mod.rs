//! Linux 采集后端。
//!
//! 屏幕：Wayland 下唯一能拿到完整桌面的路是 mutter 私有 ScreenCast 接口——拿到
//! PipeWire node 后交给 `gst-launch-1.0` 出 BGRA 裸帧。真·X11 会话、或 mutter 不可用时
//! 退回 xcap 逐帧抓屏（Wayland 下它只能看到 Xwayland 的空根窗口）。
//!
//! 相机：直接 V4L2 + gst，见 `camera` 开头的说明。

mod camera;
pub(crate) mod gst;
pub(crate) mod monitor;
mod screen;
pub(crate) mod screencast;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::lanshare::Engine;
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline;

/// 采集入口：这里只分发，屏幕/相机的选择都在各自模块里。
pub(super) fn capture(
    kind: Kind,
    front: bool,
    channel: &Arc<Channel>,
    generation: u64,
    stop: &Arc<AtomicBool>,
    engine: &Arc<Engine>,
) -> Result<(), String> {
    let _ = engine;
    crate::utils::trace_log::trace(&format!("cast start kind={} front={front}", kind.label()));
    if std::env::var_os("LANSHARE_CAST_TEST").is_some() {
        return pipeline::test_pattern(channel, generation, stop);
    }
    match kind {
        Kind::Screen => screen::run(channel, generation, stop),
        Kind::Camera => camera::run(front, channel, generation, stop),
    }
}
