//! 相机：AVFoundation 枚举 + nokhwa 协商，帧交给 `pipeline::camera_loop`。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::PERMISSION_HINT;
use crate::web::cast::manager::Channel;
use crate::web::cast::pipeline;

pub(super) fn run(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    use nokhwa::query;
    use nokhwa::utils::ApiBackend;

    let devices = query(ApiBackend::AVFoundation).map_err(|error| format!("枚举摄像头失败：{error}"))?;
    if devices.is_empty() {
        return Err("没有可用摄像头".to_owned());
    }
    // PC 没有「前置/后置」概念：`front=false`（网页初始值，手机上表示后置）取第一台，
    // `front=true` 取第二台；只有一台时切换就是重建同一个会话。
    let preferred = usize::from(front) % devices.len();
    let mut camera = None;
    let mut failure = String::new();
    for offset in 0..devices.len() {
        let index = (preferred + offset) % devices.len();
        match open_camera(index) {
            Ok(opened) => {
                crate::utils::trace_log::trace(&format!(
                    "camera opened index={index} name={}",
                    devices[index].human_name()
                ));
                camera = Some(opened);
                break;
            }
            Err(error) => failure = format!("{}：{error}", devices[index].human_name()),
        }
    }
    let Some(mut camera) = camera else {
        return Err(if failure.is_empty() {
            "没有可用摄像头".to_owned()
        } else {
            format!("打开摄像头 {failure}{PERMISSION_HINT}")
        });
    };
    pipeline::camera_loop(&mut camera, channel, generation, stop)
}

fn open_camera(index: usize) -> Result<nokhwa::Camera, String> {
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};

    // AVFoundation 自己会协商格式，不需要 Windows 那套「先问 Media Foundation」：
    // 先要最高帧率（投屏看的是流畅度），拿不到再退到最高分辨率。
    let mut failure = String::new();
    for kind in [
        RequestedFormatType::AbsoluteHighestFrameRate,
        RequestedFormatType::AbsoluteHighestResolution,
    ] {
        let request = RequestedFormat::new::<RgbFormat>(kind);
        let mut opened = match nokhwa::Camera::new(CameraIndex::Index(index as u32), request) {
            Ok(opened) => opened,
            Err(error) => {
                failure = format!("打开失败：{error}");
                continue;
            }
        };
        match opened.open_stream() {
            Ok(()) => return Ok(opened),
            Err(error) => failure = format!("启动失败：{error}"),
        }
    }
    Err(failure)
}
