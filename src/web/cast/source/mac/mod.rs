//! macOS 采集后端：屏幕走 ScreenCaptureKit（xcap 的常驻会话），相机走 AVFoundation。

mod camera;
mod screen;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::lanshare::Engine;
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline;

/// 两个后端都靠 TCC 授权，没授权时底层只回一句英文错误，网页端看不懂。
pub(crate) const PERMISSION_HINT: &str =
    "（系统设置 → 隐私与安全性 → 屏幕录制 / 摄像头，给运行本程序的终端或应用授权后重试）";

/// 采集入口：这里只分发。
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
