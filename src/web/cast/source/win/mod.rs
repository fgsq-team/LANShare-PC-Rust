//! Windows 采集后端：屏幕走 DXGI 桌面复制（xcap 逐帧抓屏兜底），相机走 Media Foundation。
//!
//! 分工：`screen` 管屏幕、`camera` 管相机、`diag` 放基准与诊断（只在测试构建里编译）。

mod camera;
#[cfg(test)]
mod diag;
mod screen;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::lanshare::Engine;
use crate::web::cast::manager::{Channel, Kind};
use crate::web::cast::pipeline;

/// 采集入口：分辨率、采集方式的选择都在 `screen` / `camera` 里，这里只分发。
pub(super) fn capture(
    kind: Kind,
    front: bool,
    channel: &Arc<Channel>,
    generation: u64,
    stop: &Arc<AtomicBool>,
    engine: &Arc<Engine>,
) -> Result<(), String> {
    // 主机端提示：至少在日志里留一条「正在共享」的记录。
    // TODO: 接托盘气泡 / 一键停止（文档 7.4），目前网页端仍可用「停止投屏」按钮结束。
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
