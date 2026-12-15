//! DXGI 桌面复制（Desktop Duplication）采集。
//!
//! 为什么不用 xcap：它每次 `capture_image()` 都要新建一个 WGC 会话再等一帧回来，
//! 稳定 30~40ms/帧——这就是投屏帧率卡在 25fps 左右的根本原因，任何节拍都救不回来。
//! 桌面复制是常驻会话：画面一变，合成器直接把那块纹理交给我们，读出来只要 2~3ms
//! （1440p 全屏 memcpy），60Hz 的显示器就能拿到 60 帧。
//!
//! 只做「取一帧带光标的 BGRA」这一件事：缩放、RGB→YUV、编码都还在 `source` 里，
//! 而且 openh264 直接吃 BGRA（`from_bgra8_source`），连通道交换都省了。
//!
//! 光标是自己画的：桌面复制给的是**合成前的桌面纹理**，硬件指针由显卡叠在扫描输出上，
//! 从来不进这张纹理。所以远控端看到画面里没有鼠标——形状要用
//! `GetFramePointerShape` 单独取，位置在帧信息的 `PointerPosition` 里。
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
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIDevice,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};

/// 一帧桌面画面。`bgra` 是紧排的 BGRA8（stride = width*4）。
/// `Clone` 是给光标合成用的：交出去的那一份要画光标，留下的那一份得当纯净底图备着。
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// 缓存的指针形状：`data` 按 `info.Pitch` 排布，`info` 给尺寸和类型。
struct Shape {
    data: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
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
    /// 不含光标的最近一帧桌面。光标形状只占几十 KB，但「指针动了、桌面没动」的帧
    /// 也得出一张完整画面，否则触摸板把光标拖过静止桌面时，投屏里的光标会一动不动。
    base: Option<Frame>,
    /// 指针形状：桌面复制只在形状变化的那一帧给数据（`PointerShapeBufferSize > 0`），
    /// 其余帧要沿用这一份。
    shape: Option<Shape>,
    /// 上一次报出来的光标位置，`None` = 光标不可见。用它判断「这一帧值不值得重发」。
    cursor: Option<(i32, i32)>,
    /// false = 这一路画面不把硬件光标合成进去。手机用「触摸映射」控制时，被控端虽然
    /// 走的是鼠标事件，画面上也不该冒出鼠标箭头——关掉它顺带省掉每帧 14.7MB 的底图拷贝。
    show_cursor: bool,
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
            Ok(Self {
                device,
                context,
                dupl,
                staging: None,
                size,
                base: None,
                shape: None,
                cursor: None,
                show_cursor: true,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// 要不要把硬件光标合成进画面。采集循环每帧按当前输入模型设一次即可。
    pub fn show_cursor(&mut self, on: bool) {
        self.show_cursor = on;
    }

    /// 等下一帧（最多 `timeout_ms` 毫秒），并把硬件光标合成进去。
    ///
    /// 桌面完全没动静时返回 `Grabbed::Idle`，调用方照常把上一帧重发出去就行——
    /// 千万别在这里空转，桌面静止时 CPU 就该是闲的。只有光标动的帧不算静止：
    /// 那种帧 `AcquireNextFrame` 给不出新纹理，得用上一帧的桌面底图重新画一次光标。
    pub fn grab(&mut self, timeout_ms: u32) -> Result<Grabbed, String> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grabbed::Idle),
            Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => return Ok(Grabbed::Lost),
            Err(error) => return Err(format!("取桌面帧失败：{error}")),
        }
        // `Visible` 之外的位置也可能是上一次留下的，只在可见时取坐标；不合成光标时直接
        // 当成不可见，下面那套「指针动了就重发一帧」的判断也就一并停掉
        let spotted = info.PointerPosition.Visible.as_bool().then_some((info.PointerPosition.Position.x, info.PointerPosition.Position.y));
        let cursor = if self.show_cursor { spotted } else { None };

        // 纹理和形状都必须在这一帧被交还之前读走
        let fresh = unsafe { self.copy_desktop(resource.as_ref()) };
        let shape_changed =
            unsafe { if info.PointerShapeBufferSize > 0 { self.read_shape(info.PointerShapeBufferSize) } else { false } };
        let _ = unsafe { self.dupl.ReleaseFrame() };
        let fresh = fresh?;

        let moved = cursor != self.cursor || shape_changed;
        self.cursor = cursor;
        if let Some(mut frame) = fresh {
            if cursor.is_some() && self.shape.is_some() {
                // 先留一份不含光标的底，再往交付的那份上画——两份内容不同，只能各存一份
                self.base = Some(frame.clone());
                self.draw_cursor(&mut frame);
            } else {
                // 没有光标要合成，就不需要底图，省掉这一帧的 14.7MB 拷贝
                self.base = None;
            }
            return Ok(Grabbed::Frame(frame));
        }
        if !moved {
            return Ok(Grabbed::Idle);
        }
        let Some(base) = self.base.as_ref() else { return Ok(Grabbed::Idle) };
        let mut frame = base.clone();
        self.draw_cursor(&mut frame);
        Ok(Grabbed::Frame(frame))
    }

    /// 把光标画到 `frame` 上。位置直接用帧信息里的 `PointerPosition`——微软明确说
    /// 画的时候不要再减热点偏移，系统给的就是形状左上角该落的地方。
    fn draw_cursor(&self, frame: &mut Frame) {
        let (Some((x, y)), Some(shape)) = (self.cursor, self.shape.as_ref()) else { return };
        blend(frame, shape, x, y);
    }

    /// 把这一帧的桌面纹理搬到 CPU。没给纹理 = 桌面像素没变（只有指针动了），返回 `None`。
    unsafe fn copy_desktop(&mut self, resource: Option<&IDXGIResource>) -> Result<Option<Frame>, String> {
        let Some(resource) = resource else { return Ok(None) };
        let texture: ID3D11Texture2D = resource.cast().map_err(|error| format!("纹理类型不符：{error}"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let size = (desc.Width, desc.Height);
        unsafe { self.ensure_staging(size) }?;
        let staging = self.staging.as_ref().ok_or_else(|| "暂存纹理未就绪".to_owned())?;
        let staging_resource: ID3D11Resource = staging.cast().map_err(|error| error.to_string())?;
        let texture_resource: ID3D11Resource = texture.cast().map_err(|error| error.to_string())?;
        unsafe { self.context.CopyResource(&staging_resource, &texture_resource) };
        unsafe { self.read_staging(size) }.map(Some)
    }

    /// 取新的指针形状。返回 `true` 表示形状换了（光标外观变化也算，得重发一帧）。
    unsafe fn read_shape(&mut self, needed: u32) -> bool {
        let mut buffer = vec![0u8; needed as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut written = 0u32;
        let result =
            unsafe { self.dupl.GetFramePointerShape(needed, buffer.as_mut_ptr() as *mut core::ffi::c_void, &mut written, &mut info) };
        if result.is_err() {
            // 取不到就沿用上一版形状：宁可光标晚一帧换样子，也不要整条采集链报错
            return false;
        }
        buffer.truncate((written as usize).min(buffer.len()));
        let shape = Shape { data: buffer, info };
        let changed = match self.shape.as_ref() {
            None => true,
            Some(old) => old.info != shape.info || old.data != shape.data,
        };
        self.shape = Some(shape);
        changed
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

/// 把指针形状合成到桌面像素上。三种形状各按微软给的排布解释：
/// - `COLOR`：32bpp 预乘 alpha，正常混合。现代 Windows 的箭头就是这一种。
/// - `MASKED_COLOR`：32bpp，alpha 位当掩码用——0 表示 RGB 直接顶替屏幕像素，
///   非 0（0xFF）表示与屏幕像素异或。
/// - `MONOCHROME`：1bpp AND 掩码紧跟同尺寸的 1bpp XOR 掩码，每行按 4 字节对齐。
///   AND 位为 1 保留背景，为 0 时由 XOR 位定颜色（1 白、0 黑）。高对比度经典主题才走到这。
fn blend(frame: &mut Frame, shape: &Shape, at_x: i32, at_y: i32) {
    let info = &shape.info;
    if info.Width == 0 || info.Height == 0 {
        return;
    }
    let pitch = info.Pitch as usize;
    // 行距至少容得下一行像素，且整块形状都在缓冲里。只给半截就整个不画——
    // 画出一只缺胳膊的箭头比看不见箭头更难解释
    let complete = pitch >= info.Width as usize * 4 && shape.data.len() >= pitch * info.Height as usize;
    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 && complete {
        blend_color(frame, &shape.data, info, at_x, at_y);
    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 && complete {
        blend_masked(frame, &shape.data, info, at_x, at_y);
    } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        blend_mono(frame, &shape.data, info, at_x, at_y);
    }
}

fn blend_color(frame: &mut Frame, data: &[u8], info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, at_x: i32, at_y: i32) {
    let pitch = info.Pitch as usize;
    for row in 0..info.Height {
        for col in 0..info.Width {
            let Some(pixel) = word(data, pitch * row as usize + col as usize * 4) else { continue };
            let alpha = pixel >> 24;
            if alpha == 0 {
                continue;
            }
            let Some(spot) = pixel_at(frame, at_x + col as i32, at_y + row as i32) else { continue };
            for channel in 0..3usize {
                let src = ((pixel >> (channel as u32 * 8)) & 0xFF) as u32;
                // 预乘过的颜色直接加，再按剩余不透明度留底
                let mixed = src + (spot[channel] as u32) * (255 - alpha) / 255;
                spot[channel] = mixed.min(255) as u8;
            }
            spot[3] = 255;
        }
    }
}

fn blend_masked(frame: &mut Frame, data: &[u8], info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, at_x: i32, at_y: i32) {
    let pitch = info.Pitch as usize;
    for row in 0..info.Height {
        for col in 0..info.Width {
            let Some(pixel) = word(data, pitch * row as usize + col as usize * 4) else { continue };
            let Some(spot) = pixel_at(frame, at_x + col as i32, at_y + row as i32) else { continue };
            for channel in 0..3usize {
                let src = ((pixel >> (channel as u32 * 8)) & 0xFF) as u8;
                spot[channel] = if pixel >> 24 == 0 { src } else { spot[channel] ^ src };
            }
            spot[3] = 255;
        }
    }
}

fn blend_mono(frame: &mut Frame, data: &[u8], info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, at_x: i32, at_y: i32) {
    // 单色掩码每行按 DWORD 对齐，AND 掩码整块在前、XOR 掩码整块在后
    let mask_pitch = ((info.Width as usize + 7) / 8 + 3) & !3;
    let mask_bytes = mask_pitch * info.Height as usize;
    if data.len() < mask_bytes * 2 {
        return;
    }
    for row in 0..info.Height {
        for col in 0..info.Width {
            let bit = 7 - (col % 8);
            let byte = col as usize / 8 + mask_pitch * row as usize;
            if data[byte] >> bit & 1 == 1 {
                continue;
            }
            let value = if data[mask_bytes + byte] >> bit & 1 == 1 { 0xFF } else { 0x00 };
            let Some(spot) = pixel_at(frame, at_x + col as i32, at_y + row as i32) else { continue };
            spot[..3].fill(value);
            spot[3] = 255;
        }
    }
}

/// 目标帧里 `(x, y)` 那一个像素。出界返回 `None`——光标经常有一半挂在屏幕边缘外。
fn pixel_at(frame: &mut Frame, x: i32, y: i32) -> Option<&mut [u8]> {
    if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
        return None;
    }
    let start = (y as usize * frame.width as usize + x as usize) * 4;
    frame.bgra.get_mut(start..start + 4)
}

/// 按小端读一个 32bpp 像素：内存里就是 B、G、R、A 四个字节，和帧的排布一致。
fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32;
    const MASKED: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
    const MONO: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;

    fn filled(width: u32, height: u32, b: u8, g: u8, r: u8) -> Frame {
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            bgra.extend_from_slice(&[b, g, r, 255]);
        }
        Frame { width, height, bgra }
    }

    fn shape(kind: u32, width: u32, height: u32, pitch: u32, data: Vec<u8>) -> Shape {
        Shape {
            data,
            info: DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: kind,
                Width: width,
                Height: height,
                Pitch: pitch,
                HotSpot: windows::Win32::Foundation::POINT::default(),
            },
        }
    }

    fn px(frame: &Frame, x: usize, y: usize) -> [u8; 4] {
        let at = (y * frame.width as usize + x) * 4;
        frame.bgra[at..at + 4].try_into().unwrap()
    }

    /// COLOR 是预乘 alpha：全不透明直接覆盖，半透明按剩余不透明度留底，全透明一格都不碰。
    #[test]
    fn color_shape_blends_premultiplied_alpha() {
        let data = vec![
            0x10, 0x20, 0x30, 0xFF, 0x00, 0x00, 0x00, 0x00, //
            0x40, 0x40, 0x40, 0x80, 0x00, 0x00, 0x00, 0x00, //
        ];
        let mut frame = filled(2, 2, 10, 20, 30);
        blend(&mut frame, &shape(COLOR, 2, 2, 8, data), 0, 0);
        assert_eq!(px(&frame, 0, 0), [0x10, 0x20, 0x30, 255]);
        assert_eq!(px(&frame, 1, 0), [10, 20, 30, 255], "alpha=0 不该留下任何痕迹");
        // 64 + 底 * 127/255：B 10→68，G 20→73，R 30→78
        assert_eq!(px(&frame, 0, 1), [68, 73, 78, 255]);
        assert_eq!(px(&frame, 1, 1), [10, 20, 30, 255]);
    }

    /// MASKED_COLOR 的 alpha 位是掩码而不是透明度：0 顶替，非 0 异或。
    #[test]
    fn masked_color_shape_replaces_or_xors() {
        let data = vec![0x01, 0x02, 0x03, 0x00, 0x0F, 0xF0, 0x55, 0xFF];
        let mut frame = filled(1, 2, 10, 20, 30);
        blend(&mut frame, &shape(MASKED, 1, 2, 4, data), 0, 0);
        assert_eq!(px(&frame, 0, 0), [1, 2, 3, 255]);
        assert_eq!(px(&frame, 0, 1), [10 ^ 15, 20 ^ 240, 30 ^ 85, 255]);
    }

    /// MONOCHROME 是两块 1bpp 掩码：AND 整块在前、XOR 整块在后，每行补齐到 4 字节。
    #[test]
    fn monochrome_shape_uses_and_then_xor_planes() {
        let mut data = vec![0u8; 8];
        data[0] = 0x80; // AND：只有最左那格保留背景
        data[4] = 0x60; // XOR：中间两格白、最右一格黑
        let mut frame = filled(4, 1, 10, 20, 30);
        blend(&mut frame, &shape(MONO, 4, 1, 4, data), 0, 0);
        assert_eq!(px(&frame, 0, 0), [10, 20, 30, 255]);
        assert_eq!(px(&frame, 1, 0), [255, 255, 255, 255]);
        assert_eq!(px(&frame, 2, 0), [255, 255, 255, 255]);
        assert_eq!(px(&frame, 3, 0), [0, 0, 0, 255]);
    }

    /// 光标可以有一半挂在屏幕外：只画得着的那部分要画对，越界的像素不能写崩。
    #[test]
    fn cursor_partly_offscreen_only_draws_the_inside() {
        let data = vec![
            0xAA, 0xBB, 0xCC, 0xFF, 0x00, 0x00, 0x00, 0x00, //
            0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF, //
        ];
        let mut frame = filled(2, 2, 10, 20, 30);
        blend(&mut frame, &shape(COLOR, 2, 2, 8, data.clone()), -1, -1);
        assert_eq!(px(&frame, 0, 0), [0x44, 0x55, 0x66, 255]);
        assert_eq!(px(&frame, 1, 0), [10, 20, 30, 255]);
        let mut off = filled(2, 2, 10, 20, 30);
        blend(&mut off, &shape(COLOR, 2, 2, 8, data), 4, 4);
        assert_eq!(px(&off, 0, 0), [10, 20, 30, 255]);
        assert_eq!(px(&off, 1, 1), [10, 20, 30, 255]);
    }

    /// 空形状和认不出的类型都得原地不动，不能拿越界的偏移去解释缓冲。
    #[test]
    fn empty_or_unknown_shape_is_ignored() {
        let mut frame = filled(1, 1, 10, 20, 30);
        blend(&mut frame, &shape(COLOR, 0, 0, 0, vec![]), 0, 0);
        blend(&mut frame, &shape(99, 1, 1, 4, vec![0xFF, 0xFF, 0xFF, 0xFF]), 0, 0);
        // 形状比声明的行数短：读不到就跳过，不能 panic
        blend(&mut frame, &shape(COLOR, 2, 2, 8, vec![0x01, 0x02, 0x03, 0xFF]), 0, 0);
        assert_eq!(px(&frame, 0, 0), [10, 20, 30, 255]);
    }
}
