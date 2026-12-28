//! 系统剪贴板：把文本/位图/文件列表写进去，也把文件列表与位图读出来。
//!
//! 文本写在 Windows 上也归这里（[`set_text`]）：windui 的 `EventCtx::clipboard_set`
//! 只试一次 `OpenClipboard`，失败静默，而气泡的 Ctrl+C 正是走它。控件树里的那一份
//! 由 [`install`] 换成转发版，于是「控件内建复制」与「右键菜单复制」落到同一个重试实现。
//! 图片它没有，而 `arboard` 这类跨平台剪贴板 crate 在当前环境装不上（cargo 到镜像源的
//! TLS 握手失败，本地缓存里也没有对应的 crate），所以写侧走 Win32 的 `CF_DIB`——
//! `windows` crate 本项目本来就有，只多开三个 feature，零下载。
//!
//! 读侧同样手写：windui 只给输入框喂位图、完全不看 `CF_HDROP`，而「Ctrl+V 发文件」
//! 正是靠它。手解 `DROPFILES`/`BITMAPINFOHEADER` 比为一个结构开 `Win32_UI_Shell`
//! 之类的 feature 划算，也让读取逻辑在单测里能拿合成字节直接验。
//!
//! 封装成「几个函数、一个 `Result`」的形状：日后网络恢复想换回 arboard，只改本文件，
//! 调用点一行都不用动。

use std::path::{Path, PathBuf};

/// 剪贴板操作失败的原因。
///
/// 「这个平台没有这条通路」与「Win32 调用失败了」必须分开说：调用方原先把两者都
/// 渲染成一句「该平台暂不支持复制图片」，于是 Windows 上真出错时也在把用户往
/// 「平台不行」上引——本项目第一版就是这么被带偏的。
#[derive(Debug)]
pub enum Error {
    /// 非 Windows：这里只有 `CF_DIB` 一条通路，其余平台的 API 没实现。
    Unsupported,
    /// Win32 某一步没成，带上是哪一步与它的错误。
    Failed { stage: &'static str, message: String },
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("该平台暂不支持复制到剪贴板"),
            // 写侧与读侧共用一个 `Failed`：带着 stage 说清是哪一步，别把读失败也念成「复制」。
            Self::Failed { stage, message } => write!(f, "剪贴板操作失败（{stage}）：{message}"),
        }
    }
}

/// 把非预乘 RGBA8 位图写进剪贴板。
///
/// 只有 Windows 有实现；其余平台直接返 `Err(Unsupported)`，由调用方把原因透给用户，
/// 而不是静默什么都不做——用户点了「复制」却什么都没发生，比报错更难排查。
pub fn set_image(rgba: &[u8], width: u32, height: u32) -> Result<(), Error> {
    #[cfg(windows)]
    {
        win32_set_image(rgba, width, height)
    }
    #[cfg(not(windows))]
    {
        let _ = (rgba, width, height);
        Err(Error::Unsupported)
    }
}

/// 把纯文本写进剪贴板。
///
/// 和 `set_image` 一样只有 Windows 有实现，其余平台返 `Err(Unsupported)` 让调用方决定
/// 退回 windui 的跨平台实现（`EventCtx::clipboard_set`）。
///
/// 为什么不直接用 windui 的那个：它只试一次 `OpenClipboard`，撞上别人占着剪贴板就
/// **静默返回**，调用点却照样弹「已复制」。文本复制的失败率比图片高得多——浏览器、
/// 输入法、剪贴板历史、各种托盘工具随时都在开合它——所以这里带重试，并且如实报错。
pub fn set_text(text: &str) -> Result<(), Error> {
    #[cfg(windows)]
    {
        win32_set_text(text)
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Err(Error::Unsupported)
    }
}

/// 把本机文件/文件夹路径列表写进剪贴板（`CF_HDROP`），供资源管理器、聊天窗口等
/// Ctrl+V 粘贴出原文件。
///
/// 与 [`set_text`] 共用带重试的 `OpenClipboard` 和「成功后不 `GlobalFree`」的约定；
/// 读侧 [`read_files`] 早已走 `CF_HDROP`，写侧补上后「复制文件 → Ctrl+V 发文件」
/// 在同一应用内也能闭环。
pub fn set_files(paths: &[PathBuf]) -> Result<(), Error> {
    #[cfg(windows)]
    {
        win32_set_files(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err(Error::Unsupported)
    }
}

/// 把项目自己的剪贴板后端装进控件树。
///
/// 富文本气泡的 **Ctrl+C 与内建右键「复制 / 复制全部」都不经过本模块的菜单**——
/// 它们在控件内部直接调 `Tree.clipboard`（windui `ui/rich.rs` 的 `on_event`：
/// `ctx.clipboard_set(&text)`），而那份实现是 windui 自带的：`OpenClipboard` 只试
/// 一次，撞上占用就**静默返回**，控件却照样当复制成功。用户于是看到「选中了、按了，
/// 一点反应没有」。
///
/// 换掉这一份之后，同一条路径改走 [`set_text`] 的重试写入，右键菜单与本模块自己那条
/// 通道也终于共用同一个后端，不存在「一边能复制、一边不能」的分裂。
///
/// 注入时机由调用方定（`run.rs` 的首拍）；本函数可以重复调用，幂等。
pub fn install(tree: &mut windui::core::Tree) {
    tree.clipboard = Some(Box::new(ReliableClipboard));
}

/// `Tree.clipboard` 的实现：读取一律转发给 windui（跨平台且读失败无副作用），
/// 写入在 Windows 上换成带重试的本模块实现。
struct ReliableClipboard;

impl windui::core::ClipboardProvider for ReliableClipboard {
    fn get_text(&self) -> Option<String> {
        windui::platform::Clipboard.get_text()
    }

    fn set_text(&self, text: &str) {
        #[cfg(windows)]
        {
            // 这条接口没有返回值也没有回调，写不进去也没法当场弹提示——只能留一行
            // 日志，用户说「按了没反应」时好判断是没走到这儿，还是走到了却没写进去。
            let chars = text.chars().count();
            match set_text(text) {
                Ok(()) => crate::utils::trace_log::trace(&format!("控件复制 ok len={chars}")),
                Err(error) => {
                    crate::utils::trace_log::trace(&format!("控件复制失败 len={chars}：{error}"))
                }
            }
        }
        #[cfg(not(windows))]
        {
                windui::platform::Clipboard.set_text(text);
        }
    }

    fn get_image(&self) -> Option<windui::render::DecodedImage> {
        windui::platform::Clipboard.get_image()
    }

    fn set_image(&self, img: &windui::render::DecodedImage) -> bool {
        windui::platform::Clipboard.set_image(img)
    }
}

/// 剪贴板被占用时的重试节奏：5 次、间隔 3/6/9/12 ms，最坏多花 30ms。
///
/// `OpenClipboard` 的争用窗口极短（对方 `EmptyClipboard` 到 `CloseClipboard` 之间），
/// 几十毫秒足够让过去；再久就不该让用户等着了，直接报错更有用。
#[cfg(windows)]
fn open_clipboard_retry() -> bool {
    for attempt in 0..5u64 {
        // 不绑窗口句柄：`None` 即传 NULL，剪贴板不归某一台窗口所有，关掉本窗后内容仍在。
        if unsafe { windows::Win32::System::DataExchange::OpenClipboard(None) }.is_ok() {
            return true;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(3 * (attempt + 1)));
        }
    }
    false
}

#[cfg(windows)]
fn win32_set_text(text: &str) -> Result<(), Error> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    let failed = |stage: &'static str| Error::Failed {
        stage,
        message: windows::core::Error::from_thread().to_string(),
    };

    // 空串也要写：用户点了「复制空文本」，剪贴板就该变空，而不是留着上一次的内容。
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    // 先分配再开剪贴板：`OpenClipboard` 期间整台机器的剪贴板都被我们占着，
    // 分配失败之类的小错没必要在它里面反复进出。
    let memory = match unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) } {
        Ok(memory) => memory,
        Err(_) => return Err(failed("GlobalAlloc")),
    };
    unsafe {
        let target = GlobalLock(memory) as *mut u16;
        if target.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("GlobalLock"));
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
        let _ = GlobalUnlock(memory);

        if !open_clipboard_retry() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("OpenClipboard"));
        }
        // 清空失败不致命：紧随的 `SetClipboardData` 成功即由我们接管内容。
        let _ = EmptyClipboard();
        let delivered = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(memory.0)));
        let _ = CloseClipboard();
        match delivered {
            Ok(_) => Ok(()),
            Err(error) => {
                // 失败才由我们回收：成功时它已经是剪贴板的内容。
                let _ = GlobalFree(Some(memory));
                Err(Error::Failed { stage: "SetClipboardData", message: error.to_string() })
            }
        }
    }
}

/// 从剪贴板读到的一张位图：像素统一是**非预乘 RGBA8、自顶向下**。
///
/// `png` 有值表示剪贴板本来就给的是 PNG 字节（Windows 的 `"PNG"` 注册格式）：落盘可以
/// 原样写，省一次解码重编码，也绕开 DIB 在 alpha 上的历史歧义。
#[derive(Debug, Clone)]
pub struct ClipBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub png: Option<Vec<u8>>,
}

/// 读剪贴板里的文件列表（`CF_HDROP`）：只留仍然存在的路径，去重并保持原顺序。
///
/// 不筛「是文件还是文件夹」——目录交给 `walk::to_items` 展开，与拖放、文件选择框
/// 完全同一条路。
pub fn read_files() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        win32_read_files()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}
/// 剪贴板里有没有文本（`CF_UNICODETEXT`）。
///
/// 只给「按键观察线程」用：输入框的 Ctrl+V 是先看文本、有文本就自己粘掉，那种情况下
/// 观察线程不该再插一手把同一份剪贴板当文件发出去。应用层（`on_shortcut`）不走这条
/// 判断——那里没有控件会去粘文本，有文件就该照发。
pub fn has_text() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;

        const CF_UNICODETEXT: u32 = 13;
        // SAFETY: 纯查询，不开剪贴板、不碰任何句柄。
        unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}


/// 读剪贴板里的位图，顺序是 `"PNG"` 注册格式 → `CF_DIBV5` → `CF_DIB`。
pub fn read_image() -> Option<ClipBitmap> {
    #[cfg(windows)]
    {
        win32_read_image()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 把 RGBA8 位图编码成 PNG 写进 `path`；重名规避与目录创建由调用方负责。
pub fn save_png(rgba: &[u8], width: u32, height: u32, path: &Path) -> Result<(), Error> {
    #[cfg(windows)]
    {
        let Some(buffer) = image::RgbaImage::from_raw(width, height, rgba.to_vec()) else {
            return Err(mismatch(width, height, rgba.len()));
        };
        image::DynamicImage::ImageRgba8(buffer)
            .save(path)
            .map_err(|error| Error::Failed { stage: "写 PNG", message: error.to_string() })
    }
    #[cfg(not(windows))]
    {
        let _ = (rgba, width, height, path);
        Err(Error::Unsupported)
    }
}

/// 剪贴板本来给的就是 PNG 时直接落盘，不解码也不重编码。
pub fn save_png_bytes(bytes: &[u8], path: &Path) -> Result<(), Error> {
    #[cfg(windows)]
    {
        std::fs::write(path, bytes)
            .map_err(|error| Error::Failed { stage: "写 PNG", message: error.to_string() })
    }
    #[cfg(not(windows))]
    {
        let _ = (bytes, path);
        Err(Error::Unsupported)
    }
}

/// 给这次粘贴分配一个不重名的缓存路径：`<dir>/clip-YYYYMMDD-HHMMSS.png`。
///
/// 同一秒内连按两次就由 `walk::avoid_duplication` 退成 `clip-...(1).png`：旧文件一律
/// 留着——它可能正被预览窗或对端读着，覆盖掉等于把一次发送改成发半张图。
pub fn clip_target(dir: &Path) -> PathBuf {
    crate::lanshare::walk::avoid_duplication(&dir.join(format!("clip-{}.png", clip_stamp())))
}

/// 本地时间戳 `YYYYMMDD-HHMMSS`。
///
/// 不用 `GetLocalTime`：它在 `Win32_System_SystemInformation`，本项目没开那个 feature，
/// 为一行文件名开一整片 API 不划算。改用已开的 `Win32_System_Time`：UNIX 秒 → FILETIME →
/// UTC `SYSTEMTIME` → `SystemTimeToTzSpecificLocalTime(None, ..)` 落到本地时区。
fn clip_stamp() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        // 1601-01-01 到 1970-01-01 之间的 100 纳秒数。
        let ticks = secs.saturating_mul(10_000_000).saturating_add(116_444_736_000_000_000);
        let file_time =
            FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: 两个调用只读写本函数栈上的结构体。
        let converted = unsafe {
            FileTimeToSystemTime(&file_time, &mut utc).is_ok()
                && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok()
        };
        if converted {
            format!(
                "{:04}{:02}{:02}-{:02}{:02}{:02}",
                local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
            )
        } else {
            format!("{secs}")
        }
    }
    #[cfg(not(windows))]
    {
        // 其余平台本就读不到剪贴板位图，这里只要不撞名即可，UTC 秒足够。
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        format!("{secs}")
    }
}

/// `DROPFILES` 头固定 20 字节：`pFiles`(4) + `pt`(8) + `fNC`(4) + `fWide`(4)。
#[cfg(windows)]
const DROPFILES_SIZE: usize = 20;

/// 按 `CF_HDROP` 规范拼出剪贴板字节：20 字节头 + UTF-16LE 路径表，
/// 每条路径以 NUL 结尾，整张表再以额外一个 NUL 收尾。
///
/// 纯字节函数：不碰 Win32，测试拿合成路径就能与 [`parse_drop_files`] 对拍。
#[cfg(windows)]
fn build_drop_files(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    let mut buffer = vec![0u8; DROPFILES_SIZE];
    buffer[0..4].copy_from_slice(&(DROPFILES_SIZE as u32).to_le_bytes()); // pFiles
    buffer[16..20].copy_from_slice(&1u32.to_le_bytes()); // fWide = 1（UTF-16）
    for path in paths {
        for unit in path.as_os_str().encode_wide() {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        buffer.extend_from_slice(&0u16.to_le_bytes());
    }
    buffer.extend_from_slice(&0u16.to_le_bytes());
    buffer
}

/// 手解 `CF_HDROP` 的内容：`pFiles` 是路径表在本块里的字节偏移，`fWide` 非 0 表示
/// 路径是宽字符。路径表以空串（一个 NUL 或一个全 0 的宽字符）收尾。
///
/// 纯字节函数：不查存在性、不去重，测试拿合成缓冲就能直接断言。
#[cfg(windows)]
fn parse_drop_files(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.len() < DROPFILES_SIZE {
        return Vec::new();
    }
    let offset = u32_at(bytes, 0) as usize;
    let wide = u32_at(bytes, 16) != 0;
    let Some(table) = bytes.get(offset..) else {
        return Vec::new();
    };

    let mut paths = Vec::new();
    if wide {
        let mut units: Vec<u16> = Vec::new();
        for pair in table.chunks_exact(2) {
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            if unit == 0 {
                if units.is_empty() {
                    break;
                }
                paths.push(PathBuf::from(String::from_utf16_lossy(&units)));
                units.clear();
            } else {
                units.push(unit);
            }
        }
        // 末尾缺收尾 NUL 的畸形清单只认已完整读到的部分，半条路径丢掉。
    } else {
        for chunk in table.split(|&byte| byte == 0) {
            if chunk.is_empty() {
                break;
            }
            // 窄字符清单按系统 ANSI 代码页存放；这类来源极罕见，按 UTF-8 尽力解读即可。
            paths.push(PathBuf::from(String::from_utf8_lossy(chunk).into_owned()));
        }
    }
    paths
}

/// 只留真实存在的路径并去重（保持首次出现的顺序）。
#[cfg(windows)]
fn existing_unique(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths.into_iter().filter(|path| path.exists() && seen.insert(path.clone())).collect()
}

#[cfg(windows)]
fn win32_read_files() -> Vec<PathBuf> {
    use windows::Win32::System::Ole::CF_HDROP;

    match clipboard_bytes(CF_HDROP.0 as u32) {
        Some(bytes) => existing_unique(parse_drop_files(&bytes)),
        None => Vec::new(),
    }
}

/// Windows：`CF_HDROP` 的内容必须放在 `GMEM_MOVEABLE` 全局内存里，由
/// `SetClipboardData` 接管所有权；成功后绝不再 `GlobalFree`，失败才回收。
#[cfg(windows)]
fn win32_set_files(paths: &[PathBuf]) -> Result<(), Error> {
    use windows::Win32::Foundation::{
        GetLastError, GlobalFree, SetLastError, ERROR_NOT_LOCKED, ERROR_SUCCESS, HANDLE,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_HDROP;

    if paths.is_empty() {
        return Err(Error::Failed { stage: "文件列表", message: "没有可复制的文件".to_owned() });
    }
    let bytes = build_drop_files(paths);
    let failed = |stage: &'static str| Error::Failed {
        stage,
        message: windows::core::Error::from_thread().to_string(),
    };

    let memory = match unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) } {
        Ok(memory) => memory,
        Err(_) => return Err(failed("GlobalAlloc")),
    };
    unsafe {
        let data = GlobalLock(memory) as *mut u8;
        if data.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("GlobalLock"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        // `GlobalUnlock` 的返回值不能直接当败判据：锁计数减到 0 时按文档返回 0，
        // 真失败只看错误码是否为 NO_ERROR / ERROR_NOT_LOCKED（同 `win32_set_text`）。
        SetLastError(ERROR_SUCCESS);
        if GlobalUnlock(memory).is_err() {
            let code = GetLastError();
            if code != ERROR_SUCCESS && code != ERROR_NOT_LOCKED {
                let _ = GlobalFree(Some(memory));
                return Err(failed("GlobalUnlock"));
            }
        }

        if !open_clipboard_retry() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("OpenClipboard"));
        }
        let _ = EmptyClipboard();
        let delivered = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(memory.0)));
        let _ = CloseClipboard();
        match delivered {
            Ok(_) => Ok(()),
            Err(error) => {
                let _ = GlobalFree(Some(memory));
                Err(Error::Failed { stage: "SetClipboardData", message: error.to_string() })
            }
        }
    }
}

#[cfg(windows)]
fn win32_read_image() -> Option<ClipBitmap> {
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5};

    // PNG 优先：Win+Shift+S 之类截图工具给的就是它，字节直拷、落盘原样写。
    let png = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    if png != 0 {
        if let Some(bytes) = clipboard_bytes(png) {
            if let Some(bitmap) = png_to_bitmap(bytes) {
                return Some(bitmap);
            }
        }
    }
    for format in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
        if let Some(bytes) = clipboard_bytes(format) {
            if let Some((width, height, rgba)) = dib_to_rgba(&bytes) {
                return Some(ClipBitmap { width, height, rgba, png: None });
            }
        }
    }
    None
}

/// 剪贴板给的是 PNG 时借 `image` 解一把：既留下 `png` 原始字节，也顺手给出 RGBA。
/// 解不开就当这个格式没有，交给调用方继续试 DIB。
#[cfg(windows)]
fn png_to_bitmap(bytes: Vec<u8>) -> Option<ClipBitmap> {
    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (width, height) = decoded.dimensions();
    Some(ClipBitmap { width, height, rgba: decoded.into_raw(), png: Some(bytes) })
}

/// 开剪贴板最多试三次：输入法、截图工具常把它占着一小会儿，一次失败就判死会漏掉
/// 用户这次粘贴。
#[cfg(windows)]
fn open_clipboard_retrying() -> bool {
    use windows::Win32::System::DataExchange::OpenClipboard;

    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
    }
    false
}

/// 把某种剪贴板格式的整块内容拷出来；格式不在就直接 `None`，连剪贴板都不开。
#[cfg(windows)]
fn clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    if unsafe { IsClipboardFormatAvailable(format) }.is_err() || !open_clipboard_retrying() {
        return None;
    }
    // SAFETY: 剪贴板已开，句柄在关闭前有效；锁到的指针按 `GlobalSize` 切一次即整块拷走。
    let copied = unsafe {
        match GetClipboardData(format) {
            Ok(handle) => {
                let memory = HGLOBAL(handle.0);
                let data = GlobalLock(memory);
                let size = GlobalSize(memory);
                let bytes = if data.is_null() || size == 0 {
                    None
                } else {
                    Some(std::slice::from_raw_parts(data as *const u8, size).to_vec())
                };
                // 与写入侧同理：锁计数减到 0 时返回 `Err`，但错误码是 NO_ERROR，不是失败。
                let _ = GlobalUnlock(memory);
                bytes
            }
            Err(_) => None,
        }
    };
    let _ = unsafe { CloseClipboard() };
    copied
}

/// 手解 `CF_DIB` / `CF_DIBV5`（`BITMAPINFOHEADER` 或 `BITMAPV5HEADER` 紧跟像素），
/// 统一成 RGBA8、自顶向下。
///
/// 只认 `BI_RGB`：`BI_BITFIELDS` 之类要走逐通道掩码解包，剪贴板里少见，硬解更容易
/// 出「颜色对但alpha全错」这种半对的结果，不如返回 `None` 让上层当没有图。
#[cfg(windows)]
fn dib_to_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < INFO_HEADER_SIZE as usize {
        return None;
    }
    let header_size = u32_at(bytes, 0) as usize;
    let width = i32_at(bytes, 4);
    let height = i32_at(bytes, 8);
    let bit_count = u16::from_le_bytes([bytes[14], bytes[15]]) as usize;
    let compression = u32_at(bytes, 16);
    let colors_used = u32_at(bytes, 32) as usize;
    if header_size < INFO_HEADER_SIZE as usize
        || width <= 0
        || height == 0
        || compression != BI_RGB
        || (bit_count != 24 && bit_count != 32)
    {
        return None;
    }

    let cols = width as usize;
    // `biHeight` 为负是自顶向下；取绝对值时走 unsigned_abs，避免 i32::MIN 溢出。
    let rows = height.unsigned_abs() as usize;
    // 24/32 位在 BI_RGB 下不带调色板；`biClrUsed` 若被填了值，像素仍排在它后面。
    let offset = header_size.checked_add(colors_used.checked_mul(4)?)?;
    // DIB 每行按 4 字节对齐。
    let stride = (cols * bit_count).div_ceil(32) * 4;
    if bytes.len() < offset.checked_add(stride.checked_mul(rows)?)? {
        return None;
    }

    let mut rgba = vec![0u8; cols * rows * 4];
    let top_down = height < 0;
    let mut all_alpha_zero = bit_count == 32;
    for row in 0..rows {
        let source_row = if top_down { row } else { rows - 1 - row };
        let line = &bytes[offset + source_row * stride..];
        let target = &mut rgba[row * cols * 4..(row + 1) * cols * 4];
        for col in 0..cols {
            let from = col * (bit_count / 8);
            target[col * 4] = line[from + 2];
            target[col * 4 + 1] = line[from + 1];
            target[col * 4 + 2] = line[from];
            let alpha = if bit_count == 32 { line[from + 3] } else { 255 };
            target[col * 4 + 3] = alpha;
            if alpha != 0 {
                all_alpha_zero = false;
            }
        }
    }
    // 32 位 DIB 的 alpha 在很多来源里根本没填（全是 0），照搬会让整张图变全透明：
    // 只有「一个不透明的像素都没有」时才判定为「alpha 未使用」，整张补成不透明。
    if all_alpha_zero {
        for pixel in rgba.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
    }
    Some((cols as u32, rows as u32, rgba))
}

/// 小端读一个 DWORD。读取侧全程按偏移手解，单测也用它核对合成缓冲。
#[cfg(windows)]
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("偏移越界"))
}

/// 小端读一个 LONG（`biWidth`/`biHeight` 是有符号的）。
#[cfg(windows)]
fn i32_at(bytes: &[u8], at: usize) -> i32 {
    i32::from_le_bytes(bytes[at..at + 4].try_into().expect("偏移越界"))
}

/// 40 字节 `BITMAPINFOHEADER`。
///
/// 类型钉在 `u32`：它同时是头里 `biSize` 那一个 DWORD 的值，而 `usize::to_le_bytes()`
/// 在 64 位上吐 8 字节——多出的 4 字节会把整张头撑到 44，写最后一个字段时越界 panic。
#[cfg(windows)]
const INFO_HEADER_SIZE: u32 = 40;

/// BI_RGB：32 位无压缩 DIB，通道顺序是 BGRA。
#[cfg(windows)]
const BI_RGB: u32 = 0;

/// Windows：`CF_DIB` 的内容是「`BITMAPINFOHEADER` 紧跟像素」，必须放在一块
/// `GMEM_MOVEABLE` 的全局内存里，因为 `SetClipboardData` 会**接管**这块内存的所有权。
///
/// 四个必须照办的细节，错了就表现为「粘出来是黑的 / 花色 / 直接失败」：
/// - 成功后绝不能再 `GlobalFree`——那时它已经是剪贴板的内容，释放就是踩别人的内存；
///   只有失败路径才由我们回收。
/// - `biHeight` 取**正值**，即自底向上的传统形态，所以填像素时把行序倒过来。负值
///   （top-down）虽然合法，但剪贴板的老消费者里有一批不认，倒行的成本极低，不值得赌。
/// - 我们的像素是 RGBA，DIB 要的是 BGRA，故逐像素换 R 与 B；alpha 在 `CF_DIB` 里被忽略。
/// - `GlobalUnlock` 的返回值**不能直接当成败判据**，见下面那段。
#[cfg(windows)]
fn win32_set_image(rgba: &[u8], width: u32, height: u32) -> Result<(), Error> {
    use windows::Win32::Foundation::{
        GetLastError, GlobalFree, SetLastError, ERROR_NOT_LOCKED, ERROR_SUCCESS, HANDLE,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_DIB;

    // 把 `GetLastError` 包装成给用户看的那一句：失败阶段 + 系统给出的原因。
    let failed = |stage: &'static str| Error::Failed {
        stage,
        message: windows::core::Error::from_thread().to_string(),
    };

    let (rows, cols) = (height as usize, width as usize);
    let Some(pixels_len) = cols.checked_mul(rows).and_then(|count| count.checked_mul(4)) else {
        return Err(mismatch(width, height, rgba.len()));
    };
    if cols == 0 || rows == 0 || rgba.len() < pixels_len {
        return Err(mismatch(width, height, rgba.len()));
    }
    let Some(total) = pixels_len.checked_add(INFO_HEADER_SIZE as usize) else {
        return Err(mismatch(width, height, rgba.len()));
    };

    // 先分配再开剪贴板：`OpenClipboard` 期间整台机器的剪贴板都被我们占着，
    // 分配失败之类的小错没必要在它里面反复进出。
    let memory = match unsafe { GlobalAlloc(GMEM_MOVEABLE, total) } {
        Ok(memory) => memory,
        Err(_) => return Err(failed("GlobalAlloc")),
    };

    // SAFETY: `GlobalLock` 返回的指针在本函数内使用，长度按 `total` 算好后一次性切出
    // 两段互不重叠的子切片；用完立刻 `GlobalUnlock`。剪贴板调用逐条判返回。
    unsafe {
        let data = GlobalLock(memory);
        if data.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("GlobalLock"));
        }
        let buffer = std::slice::from_raw_parts_mut(data as *mut u8, total);
        let (header, body) = buffer.split_at_mut(INFO_HEADER_SIZE as usize);
        write_header(header, width as i32, height as i32, pixels_len as u32);
        write_pixels(body, rgba, cols, rows);

        // `GlobalUnlock` 的返回值**不能**直接当成败判据：按文档，把锁计数从 1 减到 0——也就是
        // 我们只 `GlobalLock` 一次时唯一会走到的情况——返回的就是 0（本机实测：报 `Err` 时 last
        // error 正是 `0x00000000`），只有减完还剩锁才返回非零。
        // 于是旧写法 `if GlobalUnlock(memory).is_err()` 在 Windows 上**每次复制都判死**，内存被
        // 提前回收、调用方拿到 false，而提示语把它念成「该平台暂不支持复制图片」——问题从来不是
        // 平台。真失败的特征只写在错误码上：文档规定减到 0 时错误码是 `NO_ERROR`、对象本来就没锁
        // 时是 `ERROR_NOT_LOCKED`，两者都无害；其余值才是 Handle 无效之类的硬失败。
        SetLastError(ERROR_SUCCESS);
        if GlobalUnlock(memory).is_err() {
            let code = GetLastError();
            if code != ERROR_SUCCESS && code != ERROR_NOT_LOCKED {
                let _ = GlobalFree(Some(memory));
                return Err(failed("GlobalUnlock"));
            }
        }

        // 不绑窗口句柄：`None` 即传 NULL，剪贴板不归某一台窗口所有，关掉本窗后内容仍在。
        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(Some(memory));
            return Err(failed("OpenClipboard"));
        }
        // 清空失败不致命：紧随的 `SetClipboardData` 成功即由我们接管内容。
        let _ = EmptyClipboard();
        let delivered = SetClipboardData(CF_DIB.0 as u32, Some(HANDLE(memory.0)));
        let _ = CloseClipboard();
        match delivered {
            Ok(_) => Ok(()),
            Err(error) => {
                // 失败才由我们回收：成功时它已经是剪贴板的内容。
                let _ = GlobalFree(Some(memory));
                Err(Error::Failed { stage: "SetClipboardData", message: error.to_string() })
            }
        }
    }
}

/// 尺寸与像素数对不上时的诊断。走到这一步说明连一块像样的 DIB 都拼不出来，
/// 一个 Win32 调用都不用碰。
#[cfg(windows)]
fn mismatch(width: u32, height: u32, have: usize) -> Error {
    Error::Failed {
        stage: "像素缓冲区",
        message: format!("{width}×{height} 的 RGBA8 数据不完整（只有 {have} 字节）"),
    }
}

/// 就地写好 40 字节的 `BITMAPINFOHEADER`（小端，与内存布局一致）。
///
/// 11 个字段合计正好 40：4 + 4 + 4 + 2 + 2 + 4 + 4 + 4 + 4 + 4 + 4。写完恰好填满，
/// 少一格都会留脏字节，多一格就是当初那场越界 panic。
#[cfg(windows)]
fn write_header(header: &mut [u8], width: i32, height: i32, image_size: u32) {
    let mut at = 0usize;
    let mut put = |value: &[u8]| {
        header[at..at + value.len()].copy_from_slice(value);
        at += value.len();
    };
    put(&INFO_HEADER_SIZE.to_le_bytes()); // biSize
    put(&width.to_le_bytes()); // biWidth
    put(&height.to_le_bytes()); // biHeight：正值 = 自底向上
    put(&1u16.to_le_bytes()); // biPlanes
    put(&32u16.to_le_bytes()); // biBitCount
    put(&BI_RGB.to_le_bytes()); // biCompression
    put(&image_size.to_le_bytes()); // biSizeImage
    put(&0i32.to_le_bytes()); // biXPelsPerMeter
    put(&0i32.to_le_bytes()); // biYPelsPerMeter
    put(&0u32.to_le_bytes()); // biClrUsed
    put(&0u32.to_le_bytes()); // biClrImportant
    debug_assert_eq!(at, INFO_HEADER_SIZE as usize, "字段长度算错了");
}

/// RGBA -> BGRA，并按自底向上的行序写进 `body`。
#[cfg(windows)]
fn write_pixels(body: &mut [u8], rgba: &[u8], cols: usize, rows: usize) {
    for (row, line) in body.chunks_exact_mut(cols * 4).enumerate() {
        // 第 `row` 行（自底向上）取原图自顶向下的第 `rows - 1 - row` 行。
        let source = (rows - 1 - row) * cols * 4;
        for (index, pixel) in line.chunks_exact_mut(4).enumerate() {
            let at = source + index * 4;
            pixel[0] = rgba[at + 2];
            pixel[1] = rgba[at + 1];
            pixel[2] = rgba[at];
            pixel[3] = rgba[at + 3];
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 造一份 `CF_HDROP` 内容：头 20 字节 + 若干宽字符路径，末尾再一个全 0 的宽字符。
    fn drop_files_buffer(paths: &[&str]) -> Vec<u8> {
        let mut buffer = vec![0u8; DROPFILES_SIZE];
        // pFiles：路径表紧跟在头后面
        buffer[0..4].copy_from_slice(&(DROPFILES_SIZE as u32).to_le_bytes());
        buffer[16..20].copy_from_slice(&1u32.to_le_bytes()); // fWide
        for path in paths {
            for unit in path.encode_utf16() {
                buffer.extend_from_slice(&unit.to_le_bytes());
            }
            buffer.extend_from_slice(&0u16.to_le_bytes());
        }
        buffer.extend_from_slice(&0u16.to_le_bytes());
        buffer
    }

    /// 造一块 DIB：40 字节头 + 调用方给的像素。
    fn dib_buffer(width: i32, height: i32, bit_count: u16, pixels: &[u8]) -> Vec<u8> {
        let mut dib = vec![0u8; INFO_HEADER_SIZE as usize];
        dib[0..4].copy_from_slice(&INFO_HEADER_SIZE.to_le_bytes()); // biSize
        dib[4..8].copy_from_slice(&width.to_le_bytes()); // biWidth
        dib[8..12].copy_from_slice(&height.to_le_bytes()); // biHeight
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib[14..16].copy_from_slice(&bit_count.to_le_bytes()); // biBitCount
        dib[16..20].copy_from_slice(&BI_RGB.to_le_bytes()); // biCompression
        dib.extend_from_slice(pixels);
        dib
    }
    /// 头必须正好填满 40 字节，且每个字段落在 `BITMAPINFOHEADER` 规定的偏移上。
    ///
    /// 这条测试是为了当初那场 panic 立的：`biSize` 拿 `usize::to_le_bytes()` 写，
    /// 64 位下多写 4 字节，最后一个字段越到 44 > 40。缓冲区按 40 定长给，写超就会在这里崩。
    #[test]
    fn header_fields_land_on_the_documented_offsets() {
        let mut header = [0xAAu8; INFO_HEADER_SIZE as usize];
        write_header(&mut header, 3, 2, 24);

        assert_eq!(u32_at(&header, 0), 40, "biSize");
        assert_eq!(i32_at(&header, 4), 3, "biWidth");
        assert_eq!(i32_at(&header, 8), 2, "biHeight：正值即自底向上");
        assert_eq!(u16::from_le_bytes(header[12..14].try_into().unwrap()), 1, "biPlanes");
        assert_eq!(u16::from_le_bytes(header[14..16].try_into().unwrap()), 32, "biBitCount");
        assert_eq!(u32_at(&header, 16), BI_RGB, "biCompression");
        assert_eq!(u32_at(&header, 20), 24, "biSizeImage");
        // 剩下的分辨率与调色板字段全是 0：留 0xAA 就说明有字段没写、或写漏了一格。
        assert!(header[24..].iter().all(|&byte| byte == 0), "尾部字段该被清零");
    }

    /// 像素要同时做两件事：RGBA 换成 BGRA、行序倒过来。任何一件做反了，粘出来的图
    /// 要么颜色错，要么上下颠倒。
    #[test]
    fn pixels_are_swapped_to_bgra_and_flipped_upside_down() {
        let rgba = [
            10, 20, 30, 255, 40, 50, 60, 255, // 第一行（自顶向下）
            70, 80, 90, 255, 100, 110, 120, 255, // 第二行
        ];
        let mut body = [0u8; 16];
        write_pixels(&mut body, &rgba, 2, 2);

        assert_eq!(&body[0..8], &[90, 80, 70, 255, 120, 110, 100, 255], "DIB 首行 = 原图末行");
        assert_eq!(&body[8..16], &[30, 20, 10, 255, 60, 50, 40, 255], "DIB 末行 = 原图首行");
    }

    /// `CF_HDROP` 解析：两条宽字符路径按顺序解出；不存在的被过滤、重复的只留一条。
    #[test]
    fn drop_files_reads_wide_paths_and_keeps_existing_unique() {
        let existing = std::env::temp_dir().to_string_lossy().into_owned();
        let missing = "Z:\\lanshare-does-not-exist\\x.bin".to_owned();
        let buffer = drop_files_buffer(&[&existing, &missing, &existing]);

        let parsed = parse_drop_files(&buffer);
        assert_eq!(
            parsed,
            vec![PathBuf::from(&existing), PathBuf::from(&missing), PathBuf::from(&existing)]
        );

        let kept = existing_unique(parsed);
        assert_eq!(kept, vec![PathBuf::from(&existing)], "不存在的丢掉、重复的只留第一条");
    }

    /// 写侧拼出的 `CF_HDROP` 能被读侧原样解回：含中文、空格与多条路径。
    #[test]
    fn build_drop_files_roundtrips_through_parse_drop_files() {
        let paths = vec![
            PathBuf::from(r"C:\Users\16508\Desktop\项目 汇总.zip"),
            PathBuf::from(r"D:\LANShare\图片 01.png"),
        ];
        let buffer = build_drop_files(&paths);
        assert_eq!(parse_drop_files(&buffer), paths);
    }

    /// 端到端：真把一条路径写进系统剪贴板再读回来。
    ///
    /// `#[ignore]`：会覆盖用户真实的剪贴板，只在排查「复制文件」时手动跑一次。
    #[test]
    #[ignore = "会写用户真实的剪贴板"]
    fn a_file_path_reaches_the_clipboard() {
        let path = std::env::temp_dir().join("lanshare-clipboard-probe.txt");
        std::fs::write(&path, b"probe").expect("写临时文件失败");
        set_files(&[path.clone()]).expect("写剪贴板失败");
        assert_eq!(read_files(), vec![path.clone()]);
        let _ = std::fs::remove_file(path);
    }

    /// 24 位 DIB：每行按 4 字节对齐，`biHeight` 为正要上下翻转，通道 BGR → RGBA。
    #[test]
    fn twenty_four_bit_dib_arrives_as_rgba_bottom_up() {
        // 3×2：每行 9 字节像素 + 3 字节对齐
        let mut pixels = Vec::new();
        pixels.extend_from_slice(&[3, 2, 1, 6, 5, 4, 9, 8, 7]); // 缓冲区首行 = 原图末行
        pixels.extend_from_slice(&[0, 0, 0]);
        pixels.extend_from_slice(&[30, 20, 10, 60, 50, 40, 90, 80, 70]);
        pixels.extend_from_slice(&[0, 0, 0]);
        let dib = dib_buffer(3, 2, 24, &pixels);

        let (width, height, rgba) = dib_to_rgba(&dib).expect("24 位 DIB 该能解");
        assert_eq!((width, height), (3, 2));
        assert_eq!(&rgba[0..4], &[10, 20, 30, 255], "自顶向下第一行的第一个像素");
        assert_eq!(&rgba[8..12], &[70, 80, 90, 255]);
        assert_eq!(&rgba[12..16], &[1, 2, 3, 255], "第二行取自缓冲区第一条像素行");
    }

    /// 32 位 DIB：`biHeight` 为负即自顶向下、alpha 照搬；alpha 全是 0 时按「没填」补成不透明。
    #[test]
    fn thirty_two_bit_dib_keeps_alpha_and_handles_empty_alpha() {
        let pixels = [1u8, 2, 3, 128, 4, 5, 6, 255, 7, 8, 9, 0, 10, 11, 12, 255];
        let dib = dib_buffer(2, -2, 32, &pixels);

        let (_, _, rgba) = dib_to_rgba(&dib).expect("32 位 DIB 该能解");
        assert_eq!(&rgba[0..4], &[3, 2, 1, 128], "BGRA → RGBA 且 alpha 保留");
        assert_eq!(&rgba[4..8], &[6, 5, 4, 255]);

        let blank_alpha = [1u8, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
        let dib = dib_buffer(2, -2, 32, &blank_alpha);
        let (_, _, rgba) = dib_to_rgba(&dib).expect("alpha 全 0 也该能解");
        assert!(rgba.chunks_exact(4).all(|pixel| pixel[3] == 255), "没填 alpha 要补成不透明");
    }

    /// 非 `BI_RGB`（这里用 BI_BITFIELDS=3）不硬解：通道要走掩码，猜错比不解更糟。
    #[test]
    fn compressed_dib_is_refused() {
        let mut masked = dib_buffer(1, 1, 32, &[1, 2, 3, 255]);
        masked[16..20].copy_from_slice(&3u32.to_le_bytes());
        assert!(dib_to_rgba(&masked).is_none());
    }

    /// 落盘通路：`save_png` 编出来的 PNG 能被 `image` 原样读回，尺寸与像素不丢。
    ///
    /// 用系统临时目录而不是 `Config::image_cache_dir()`：单测不往用户数据目录扔文件。
    #[test]
    fn save_png_writes_a_readable_png() {
        let path = std::env::temp_dir().join("lanshare-clipboard-save-png.png");
        save_png(&[10, 20, 30, 255, 40, 50, 60, 255], 1, 2, &path).expect("写 PNG 失败");
        let decoded = image::open(&path).expect("刚写的 PNG 该能读回").to_rgba8();
        assert_eq!(decoded.dimensions(), (1, 2));
        let _ = std::fs::remove_file(path);
    }

    /// 端到端：真把一块 2×2 写进系统剪贴板。
    ///
    /// `#[ignore]`：它会覆盖用户当前的剪贴板，不能混在 `cargo test` 里默认跑。
    /// 怀疑剪贴板通路坏了就手动跑一次（错误信息里带着是哪一步、什么错）：
    /// `cargo test --lib -- --ignored clipboard`
    #[test]
    #[ignore = "会写用户真实的剪贴板"]
    fn a_two_by_two_bitmap_reaches_the_clipboard() {
        let rgba: [u8; 16] = [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ];
        set_image(&rgba, 2, 2).expect("剪贴板写入失败");
    }

    /// 端到端（读侧）：把当前真实剪贴板里的文件/位图打印出来。
    ///
    /// 与上面那条写侧用例对称，同为 `#[ignore]`：它读的是用户此刻的剪贴板，只在排查
    /// 「Ctrl+V 发文件没反应」时手动跑一次，看是读不出来还是按键没到：
    /// `cargo test --lib probe_real_clipboard -- --ignored --nocapture`
    #[test]
    #[ignore = "读用户真实剪贴板，仅排查用"]
    fn probe_real_clipboard() {
        let files = read_files();
        println!("read_files -> {} 个: {:?}", files.len(), files);
        match read_image() {
            Some(bitmap) => println!(
                "read_image -> {}×{}，PNG 原始字节={}",
                bitmap.width,
                bitmap.height,
                bitmap.png.is_some()
            ),
            None => println!("read_image -> None"),
        }
    }
}



