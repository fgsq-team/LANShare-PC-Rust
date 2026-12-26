//! 采集与编码后端。协议层只认 `Channel` 的几个回调，采集怎么来与它无关。
//!
//! 按「平台 → 功能」分两层，一个平台一个目录：
//! - `win/`：`screen`（DXGI 桌面复制 → xcap 兜底）、`camera`（Media Foundation）、
//!   `diag`（基准与诊断，只在测试构建里存在）；
//! - `lin/`：`monitor`（分辨率/connector 探测）、`screencast`（mutter ScreenCast）、
//!   `gst`（PipeWire / V4L2 的裸帧取流）、`screen`、`camera`；
//! - `mac/`：`screen`（ScreenCaptureKit 常驻会话）、`camera`（AVFoundation）。
//!
//! 帧拿到之后的事情（缩放、编码、封装、分发）全在 `pipeline`，三个平台共用。
//! 其它没有采集实现的平台，`start()` 会回一个 error 状态，网页端把按钮显示成
//! 「失败：…」，不会假装能推流。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::lanshare::Engine;

use super::manager::{Channel, Kind};

#[cfg(windows)]
mod win;
// V5 手机直连被控端（lanshare::cast::target）在 Linux 也要复用这套 mutter/gst 采集，
// 所以提到 crate 可见——Wayland 下 xcap 只能拿到 Xwayland 空根窗口，抓不到画面。
#[cfg(target_os = "linux")]
pub(crate) mod lin;
// V5 直连被控端（lanshare::cast::target）在 macOS 也要复用这套 ScreenCaptureKit 采集
// 与权限提示常量，所以提到 crate 可见。
#[cfg(target_os = "macos")]
pub(crate) mod mac;

/// 采集线程入口。由 `Channel::spawn_capture` 在独立线程里调用。
///
/// 三个平台的 `capture` 签名完全一致，所以「结果怎么汇报」只留这一份：正常收工走
/// `on_capture_stopped`，出错把原因原样交给网页端（按钮显示成「失败：…」）。
pub fn start(
    kind: Kind,
    front: bool,
    channel: Arc<Channel>,
    generation: u64,
    stop: Arc<AtomicBool>,
    engine: Arc<Engine>,
) {
    #[cfg(windows)]
    let result = win::capture(kind, front, &channel, generation, &stop, &engine);

    #[cfg(target_os = "linux")]
    let result = lin::capture(kind, front, &channel, generation, &stop, &engine);

    #[cfg(target_os = "macos")]
    let result = mac::capture(kind, front, &channel, generation, &stop, &engine);

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let result: Result<(), String> = {
        let _ = (front, stop, engine);
        Err(format!("{} 采集暂未在此平台实现", kind.label()))
    };

    crate::utils::trace_log::trace(&format!("cast {} 采集返回 gen={generation}: {result:?}", kind.label()));
    match result {
        Ok(()) => channel.on_capture_stopped(generation),
        Err(message) => channel.on_capture_error(generation, message),
    }
}
