//! Windows 相机：Media Foundation 枚举设备 + nokhwa 协商格式，帧交给 `pipeline::camera_loop`。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::web::cast::manager::Channel;
use crate::web::cast::pipeline;

/// 打开第 `index` 台摄像头，并选一条设备真能给的格式。
///
/// 先问 Media Foundation 这台设备报什么 native media type：nokhwa 自己的协商对
/// 「29.97fps（帧率分母 1001）」和「I420」都会失手，DroidCam 这类虚拟摄像头两条都踩，
/// 只会得到一句「Failed to fulfill requested format」（详见 `crate::web::cast::mf`）。
/// 拿到一条能解码的格式后，用 `Exact(.., fps = 0)` 交回去——0 是 nokhwa 内部的通配帧率。
fn open_camera(index: usize) -> Result<nokhwa::Camera, String> {
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{CameraFormat, CameraIndex, RequestedFormat, RequestedFormatType, Resolution};
    use nokhwa::Camera;

    let offered = crate::web::cast::mf::offered(index).unwrap_or_default();
    let mut requests: Vec<RequestedFormat<'static>> = Vec::new();
    // 优先「设备真的给、nokhwa 又能解码」里最大的那条；同一分辨率取帧率高的。
    let best = offered
        .iter()
        .filter(|format| format.format.is_some())
        .max_by_key(|format| {
            let fps = format.fps_num.checked_div(format.fps_den.max(1)).unwrap_or(0);
            (u64::from(format.width) * u64::from(format.height), fps)
        });
    if let Some(best) = best {
        let chosen = CameraFormat::new(Resolution::new(best.width, best.height), best.format.unwrap(), 0);
        crate::utils::trace_log::trace(&format!(
            "camera index={index} 选用 {}（nokhwa 通配帧率 0）",
            best.describe()
        ));
        requests.push(RequestedFormat::new::<RgbFormat>(RequestedFormatType::Exact(chosen)));
    }
    // 兜底：普通摄像头（YUY2/MJPEG、帧率 x/1）走原来的策略就行。
    requests.push(RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate));

    let mut failure = String::new();
    for request in requests {
        let mut opened = match Camera::new(CameraIndex::Index(index as u32), request) {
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
    // 设备一条 nokhwa 能解码的格式都没有时，把真相带出去：光靠「Failed to fulfill
    // requested format」用户永远不知道设备给的是 I420 还是别的什么。
    if !offered.is_empty() && offered.iter().all(|format| format.format.is_none()) {
        let list = offered.iter().map(crate::web::cast::mf::Offered::describe).collect::<Vec<_>>().join("、");
        failure = format!("{failure}（设备只提供：{list}）");
    }
    Err(failure)
}

pub(super) fn run(front: bool, channel: &Arc<Channel>, generation: u64, stop: &Arc<AtomicBool>) -> Result<(), String> {
    use nokhwa::utils::ApiBackend;
    use nokhwa::query;

    let devices = query(ApiBackend::MediaFoundation).map_err(|error| format!("枚举摄像头失败：{error}"))?;
    if devices.is_empty() {
        return Err("没有可用摄像头".to_owned());
    }
    // PC 没有「前置/后置」概念：`front=false`（网页初始值，手机上表示后置）取第一台，
    // `front=true` 取第二台；只有一台时切换就是重建同一个会话。
    let preferred = usize::from(front) % devices.len();
    // 笔记本常有第二个「红外/Windows Hello」摄像头，它给不出彩色流。按「首选 → 其余」
    // 的顺序逐个试，别让一次打不开就整条通道报错。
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
        return Err(if failure.is_empty() { "没有可用摄像头".to_owned() } else { format!("打开摄像头 {failure}") });
    };
    pipeline::camera_loop(&mut camera, channel, generation, stop)
}
