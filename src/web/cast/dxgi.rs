//! DXGI 桌面复制（Desktop Duplication）采集。
//!
//! 为什么不用 xcap：它每次 `capture_image()` 都要新建一个 WGC 会话再等一帧回来，
//! 稳定 30~40ms/帧——这就是投屏帧率卡在 25fps 左右的根本原因，任何节拍都救不回来。
//! 桌面复制是常驻会话：画面一变，合成器直接把那块纹理交给我们，读出来只要 2~3ms
//! （1440p 全屏 memcpy），60Hz 的显示器就能拿到 60 帧。
//!
//! 只做「取一帧 BGRA」这一件事：缩放、RGB→YUV、编码都还在 `source` 里，
//! 而且 openh264 直接吃 BGRA（`from_bgra8_source`），连通道交换都省了。
//!
//! 拿不到（老系统、远程桌面、显卡驱动限制、显示器旋转）就返回 Err，
//! 由调用方退回 xcap 逐帧抓屏——宁可慢，也不能不出画面。

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice, IDXGIFactory1,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};

/// 一帧桌面画面。`bgra` 是紧排的 BGRA8（stride = width*4）。
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// 一次「取帧」的结果。
pub enum Grabbed {
    /// 有新画面。
    Frame(Frame),
    /// 画面没变（桌面静止），`AcquireNextFrame` 超时。
    Idle,
    /// 复制会话失效（切换分辨率、锁屏、UAC 安全桌面、显卡驱动重置），必须重建。
    Lost,
}

pub struct Duplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    /// CPU 可读的暂存纹理：只在画面尺寸变化时重建。
    staging: Option<ID3D11Texture2D>,
    size: (u32, u32),
}

impl Duplicator {
    /// 打开第 `index` 个输出（跨适配器按枚举顺序编号，和 `xcap::Monitor::all()` 的 0 号对应关系一致）。
    pub fn new(index: usize) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|error| format!("创建 DXGI 工厂失败：{error}"))?;

            // 先找到目标输出：`DuplicateOutput` 是挂在具体输出上的。
            let mut target = None;
            let mut seen = 0usize;
            let mut adapter_index = 0u32;
            'adapters: loop {
                let Ok(adapter) = factory.EnumAdapters1(adapter_index) else { break };
                adapter_index += 1;
                let mut output_index = 0u32;
                loop {
                    let Ok(output) = adapter.EnumOutputs(output_index) else { break };
                    output_index += 1;
                    if seen == index {
                        target = Some((adapter.clone(), output));
                        break 'adapters;
                    }
                    seen += 1;
                }
            }
            let Some((adapter, output)) = target else { return Err("DXGI 没有这个输出".to_owned()) };

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|error| format!("创建 D3D11 设备失败：{error}"))?;
            let device = device.ok_or_else(|| "D3D11 设备为空".to_owned())?;
            let context = context.ok_or_else(|| "D3D11 上下文为空".to_owned())?;

            let output1: IDXGIOutput1 = output.cast().map_err(|error| format!("输出不支持桌面复制：{error}"))?;
            // 顺时针旋转的输出，复制出来的纹理会是横躺的，本模块不做旋转，交给 xcap 兜底。
            let desc = output.GetDesc().map_err(|error| format!("读取输出描述失败：{error}"))?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                return Err(format!("显示器旋转 {:?}，暂用 xcap", desc.Rotation));
            }
            let dupl = output1
                .DuplicateOutput(&device)
                .map_err(|error| format!("启动桌面复制失败：{error}"))?;

            let size = (desc.DesktopCoordinates.right as u32, desc.DesktopCoordinates.bottom as u32);
            let _ = device.cast::<IDXGIDevice>();
            Ok(Self { device, context, dupl, staging: None, size })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// 等下一帧（最多 `timeout_ms` 毫秒）。
    ///
    /// 画面没动静时返回 `Grabbed::Idle`，调用方照常把上一帧重发出去就行——
    /// 千万别在这里空转，桌面静止时 CPU 就该是闲的。
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grabbed, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let result = unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) };
        let resource = match result {
            Ok(()) => resource.ok_or_else(|| "桌面复制没有给出纹理".to_owned())?,
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grabbed::Idle),
            Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => return Ok(Grabbed::Lost),
            Err(error) => return Err(format!("取桌面帧失败：{error}")),
        };

        let frame = unsafe {
            let texture: ID3D11Texture2D = resource.cast().map_err(|error| format!("纹理类型不符：{error}"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let size = (desc.Width, desc.Height);
            self.ensure_staging(size)?;
            let staging = self.staging.as_ref().ok_or_else(|| "暂存纹理未就绪".to_owned())?;
            let staging_resource: ID3D11Resource = staging.cast().map_err(|error| error.to_string())?;
            let texture_resource: ID3D11Resource = texture.cast().map_err(|error| error.to_string())?;
            self.context.CopyResource(&staging_resource, &texture_resource);

            // 纹理已经拷到暂存区，桌面复制这一帧可以立刻还回去，减少对合成器的影响。
            let _ = self.dupl.ReleaseFrame();
            self.read_staging(size)?
        };
        Ok(Grabbed::Frame(frame))
    }

    /// 按尺寸建/重建 CPU 可读的暂存纹理。
    unsafe fn ensure_staging(&mut self, size: (u32, u32)) -> Result<(), String> {
        if self.staging.is_some() && self.size == size {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(|error| format!("创建暂存纹理失败：{error}"))?;
        }
        self.staging = staging;
        self.size = size;
        Ok(())
    }

    /// 把暂存纹理按行拷成一个紧排的 Vec（源 stride 是 GPU 对齐过的 RowPitch）。
    unsafe fn read_staging(&mut self, size: (u32, u32)) -> Result<Frame, String> {
        let staging = self.staging.as_ref().ok_or_else(|| "暂存纹理未就绪".to_owned())?;
        let resource: ID3D11Resource = staging.cast().map_err(|error| error.to_string())?;
        let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|error| format!("映射暂存纹理失败：{error}"))?;
        }
        let row_bytes = size.0 as usize * 4;
        let mut out = vec![0u8; row_bytes * size.1 as usize];
        let pitch = mapped.RowPitch as usize;
        unsafe {
            let src = mapped.pData as *const u8;
            for y in 0..size.1 as usize {
                std::ptr::copy_nonoverlapping(src.add(y * pitch), out.as_mut_ptr().add(y * row_bytes), row_bytes);
            }
            self.context.Unmap(&resource, 0);
        }
        Ok(Frame { width: size.0, height: size.1, bgra: out })
    }
}
