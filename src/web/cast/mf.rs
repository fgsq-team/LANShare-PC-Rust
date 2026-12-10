//! 直接问 Media Foundation：这台摄像头到底报哪些 native media type。
//!
//! 为什么要绕开 nokhwa 自己的格式协商，两个硬编码缺陷：
//!
//! 1. `guid_to_frameformat` 只认 NV12 / RGB24 / YUY2 / MJPEG，别的（I420 之类）直接
//!    `continue`，等于该设备「一条格式都没有」。
//! 2. 帧率必须是 `x/1`：`30000/1001`（29.97fps，虚拟摄像头很常见）会被抹成 0 丢掉。
//!    DroidCam Source 3 报的就是 `RGB24 640x480 @30000/1001`，两条都踩，于是
//!    `compatible_format_list()` 返回空，`Camera::new` 只回一句
//!    「Failed to fulfill requested format」——用户根本看不出设备其实给的是 RGB24。
//!
//! 这里的做法：自己枚举 `IMFSourceReader::GetNativeMediaType`，挑一条 nokhwa 能解码的，
//! 交给它时把帧率写成 0。`set_format` 内部的候选帧率列表初始就是 `[0, 0, 0]`，
//! 填 0 必然命中，于是原生媒体类型被原样设上去，不参与帧率比较。

use nokhwa::utils::FrameFormat;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaSource, IMFSourceReader, MFCreateAttributes, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFStartup, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFSTARTUP_NOSOCKET,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB24, MFVideoFormat_YUY2, MFVideoFormat_I420, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};

/// 设备报的一条 native media type。
pub struct Offered {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    /// `RGB24` / `YUY2` / `0x00000014` 这种，只用于给人看。
    pub fourcc: String,
    /// nokhwa 能不能把它解码成 RGB。`None` 表示这条用不了（I420 / H264 …）。
    pub format: Option<FrameFormat>,
}

impl Offered {
    pub fn describe(&self) -> String {
        let fps = if self.fps_den == 0 {
            0.0
        } else {
            self.fps_num as f64 / self.fps_den as f64
        };
        format!("{} {}x{}@{fps:.2}fps", self.fourcc, self.width, self.height)
    }
}

/// 第 `device` 台设备（与 `nokhwa::query` 的顺序一致）报的全部 native media type。
pub fn offered(device: usize) -> Result<Vec<Offered>, String> {
    static INIT: std::sync::Once = std::sync::Once::new();
    let mut init_error = None;
    INIT.call_once(|| {
        // `CoInitializeEx` 可能因为别的线程已经初始化成另一种套间而返回 RPC_E_CHANGED_MODE，
        // 那种情况并不影响 Media Foundation 枚举，忽略即可。
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            init_error = Some(format!("Media Foundation 初始化失败：{error}"));
        }
    });
    if let Some(error) = init_error {
        return Err(error);
    }

    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).map_err(|error| format!("MFCreateAttributes 失败：{error}"))?;
        let attributes = attributes.ok_or_else(|| "Media Foundation 属性对象为空".to_owned())?;
        attributes
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|error| format!("SetGUID 失败：{error}"))?;

        let mut devices: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attributes, &mut devices, &mut count)
            .map_err(|error| format!("枚举视频设备失败：{error}"))?;
        let result = read_formats(devices, count, device);
        // 这个数组是 `MFEnumDeviceSources` 用 CoTaskMemAlloc 分配的，必须自己还回去。
        CoTaskMemFree(Some(devices as *const core::ffi::c_void));
        result
    }
}

fn read_formats(devices: *mut Option<IMFActivate>, count: u32, device: usize) -> Result<Vec<Offered>, String> {
    unsafe {
    let list = std::slice::from_raw_parts(devices, count as usize);
    let Some(Some(activate)) = list.get(device) else {
        return Err(format!("设备序号 {device} 越界（共 {count} 台）"));
    };
    let source: IMFMediaSource = activate.ActivateObject().map_err(|error| format!("激活设备失败：{error}"))?;
    let reader: IMFSourceReader =
        MFCreateSourceReaderFromMediaSource(&source, None).map_err(|error| format!("创建 SourceReader 失败：{error}"))?;

    let mut formats = Vec::new();
    let mut index = 0u32;
    while let Ok(media) = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, index) {
        index += 1;
        // 缺字段不算错误：某些驱动只报 subtype，尺寸拿不到就当未知，照样列出来。
        let size = media.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or_default();
        let rate = media.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default();
        let subtype = media.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        formats.push(Offered {
            width: (size >> 32) as u32,
            height: (size & 0xffff_ffff) as u32,
            fps_num: (rate >> 32) as u32,
            fps_den: (rate & 0xffff_ffff) as u32,
            fourcc: label(subtype),
            format: decode_to(subtype),
        });
    }
    Ok(formats)
    }
}

/// 给人看的类型名。`MFVideoFormat_RGB24` 这类数字型 GUID 的前 4 字节是 `14 00 00 00`，
/// 拼不出 fourcc，只能对着 SDK 认回来；真正自报 fourcc 的（`MJPG` 之类）就直接用。
fn label(guid: GUID) -> String {
    if guid == MFVideoFormat_RGB24 {
        return "RGB24".to_owned();
    }
    if guid == MFVideoFormat_YUY2 {
        return "YUY2".to_owned();
    }
    if guid == MFVideoFormat_NV12 {
        return "NV12".to_owned();
    }
    if guid == MFVideoFormat_MJPG {
        return "MJPG".to_owned();
    }
    if guid == MFVideoFormat_I420 {
        return "I420".to_owned();
    }
    let bytes = guid.data1.to_le_bytes();
    if bytes.iter().all(|byte| byte.is_ascii_graphic() || *byte == b' ') {
        String::from_utf8_lossy(&bytes).trim_end().to_owned()
    } else {
        format!("0x{:08X}", guid.data1)
    }
}

/// 只映射 nokhwa 真能解码的那些。RGB32（BGRA）故意不映射：nokhwa 的
/// `color_frame_formats()` 里没有 BGRA，交上去它也会按 3 通道读，直接读串行。
fn decode_to(guid: GUID) -> Option<FrameFormat> {
    if guid == MFVideoFormat_RGB24 {
        Some(FrameFormat::RAWBGR)
    } else if guid == MFVideoFormat_YUY2 {
        Some(FrameFormat::YUYV)
    } else if guid == MFVideoFormat_NV12 {
        Some(FrameFormat::NV12)
    } else if guid == MFVideoFormat_MJPG {
        Some(FrameFormat::MJPEG)
    } else {
        None
    }
}
