//! 更新检测：官方服务器与 GitHub 开发版两条渠道，与安卓 `update/UpdateSource.java` 对齐。
//!
//! 两条渠道返回的字段不同，统一折算成一份 [`Report`]，界面只管展示：
//! - 官方（`CHANNEL_OFFICIAL`）：`GET /get_version?type=release_windows_rust&versionCode=<九位码>
//!   &versionName=<名>`，JSON 里直接给 `versionCode`，`updateContent` 是整页 HTML，先折成纯文本
//!   （[`html_to_text`]）；
//! - GitHub 开发版（`CHANNEL_GITHUB`）：查 `fgsq-team/LANShare-PC-Rust` 的 Release 列表，
//!   安装包文件名末尾带同样的九位 `versionCode`（如 `LANShare-RS-2.2.2-dev_126122801.zip`），
//!   从文件名取码、取最大的那个，正文用 Release body。
//!
//! 判定与安卓一致：只认 `versionCode` 比大小，取不到就不比、也不假装比过；官方的强更要同时
//! 满足 `isForceUpdate` 与 `localCode < forceUpdateMinVersion`；「不更新」记下远端码，自动检测
//! 跳过、手动检测无视。GitHub 匿名接口限流单独报错，不混进「已是最新」。
//!
//! 整条路径都要出网且完全阻塞，绝不能放在 UI 线程上：调用方把它丢后台线程，结果再发回界面
//! （见 `app::pump::Pump::spawn_update_check`）。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::Deserialize;

/// 版本服务器，与原版 `LANSHARE_SERVER` 同一个。明文 HTTP：下面手写的客户端不做 TLS，
/// 这个常量要改成 `https` 得连带换实现，不是换个串就完事。
pub const SERVER: &str = "http://lanshares.com";
/// 主机与端口：从 `SERVER` 里拆出来写死，省掉一个 URL 解析器。改上面那个就得改这里。
const HOST: &str = "lanshares.com";
const PORT: u16 = 80;
/// 建连与单次读写的兜底超时。后台线程也不该被一条半开的连接永久挂住。
const TIMEOUT: Duration = Duration::from_secs(6);
/// 响应体量级只有 1~2 KB，多给一档上限：坏服务回吐超大 body 时不至于把内存吃穿。
const MAX_BODY: usize = 4 << 20;

/// 更新渠道：官方服务器 `lanshares.com/get_version`（与安卓 `CHANNEL_OFFICIAL` 一致）。
pub const CHANNEL_OFFICIAL: i32 = 0;
/// 更新渠道：GitHub 开发版 `fgsq-team/LANShare-PC-Rust` 的 Release（与安卓 `CHANNEL_GITHUB` 一致）。
pub const CHANNEL_GITHUB: i32 = 1;

/// 渠道显示名，设置页「更新渠道」分段控件与安卓 `update_channel_*` 文案逐字一致。
pub fn channel_label(channel: i32) -> &'static str {
    if channel == CHANNEL_GITHUB { "GitHub 开发版" } else { "官方渠道" }
}

/// GitHub 开发版所在仓库。
pub const GITHUB_REPO: &str = "fgsq-team/LANShare-PC-Rust";
/// Release 列表接口。不能用 `/releases/latest`：开发版将来标成 prerelease 时那条路径会 404。
const GITHUB_API: &str = "https://api.github.com/repos/fgsq-team/LANShare-PC-Rust/releases?per_page=20";
/// GitHub 走 WinHTTP 的超时，比局域网官方接口宽一档。
#[cfg(windows)]
const GITHUB_TIMEOUT: Duration = Duration::from_secs(12);

/// 本程序的数值版本号，与安卓 `versionCode` 完全对齐：**首位 `1` + 六位 `YYMMDD` + 两位当日构建序号**
/// （九位，如 `126122801`），见 `app/build.gradle`。
///
/// 值不在这里写：它在 `Cargo.toml` 的 `[package.metadata.lanshare] version-code`，由 build.rs
/// 读出来注成 `LANSHARE_VERSION_CODE`，发版时和那里的 `version` 一起改。不能从 semver 换算——
/// `2.2.2` 换出来的数远小于服务端登记的同日九位码，会变成「每次启动都提示有新版」。
pub const VERSION_CODE: i64 = digits(env!("LANSHARE_VERSION_CODE"));

/// 编译期把注入的那串数字转成 `i64`：`str::parse` 不是 `const fn`，只能自己按位累加。
/// 任何一位不是数字（包括空串）都 panic 在编译期——宁可构建失败，也不要带着 0 跑起来：
/// 后者的现象只是「每次启动都提示有新版」，在界面上根本查不出原因。
const fn digits(raw: &str) -> i64 {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        panic!("注入的 LANSHARE_VERSION_CODE 是空的");
    }
    let mut out: i64 = 0;
    let mut i = 0;
    while i < bytes.len() {
        // 先 `wrapping_sub` 再比大小：非数字的字节（引号、符号、空格）会落到 0..=9 之外
        let digit = bytes[i].wrapping_sub(b'0');
        if digit > 9 {
            panic!("注入的 LANSHARE_VERSION_CODE 不是纯数字");
        }
        out = out * 10 + digit as i64;
        i += 1;
    }
    out
}

/// 版本名：直接取包版本，「关于」页显示的、查询串里报的、exe 版本资源里的都是它。
pub fn version_name() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 官方渠道在版本服务器上的类型名，对应原版 `APP_TYPE`。`_rust` 后缀把这条线和 C++ 那套代码
/// 隔开，服务端两行各自维护，互不干扰。
///
/// 不学原版按 debug 分叉出 `debug_windows_rust`：那条线没人登记过，`cargo run` 出来的调试版
/// 去查只会得到「没更新」，看着像这功能坏了。
fn official_type() -> &'static str {
    if cfg!(windows) {
        "release_windows_rust"
    } else if cfg!(target_os = "macos") {
        "release_macos_rust"
    } else {
        "release_linux_rust"
    }
}

/// 两条渠道统一折算后的更新信息。对应安卓 `UpdateInfo`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// 取自哪条渠道（[`CHANNEL_OFFICIAL`] / [`CHANNEL_GITHUB`]）。
    pub channel: i32,
    /// 远端数值版本号；没有可比对的版本号时保持 `-1`，不参与比大小。
    pub version_code: i64,
    /// 给人看的版本名，进标题「有新版本更新: …」。官方是 `version`，GitHub 是 `tag_name`。
    pub version: String,
    /// 安装包直链；官方偶尔给相对路径，见 [`download_url`]。
    pub file_url: String,
    /// 更新说明正文（官方 HTML 折成纯文本，GitHub 用 Release body）。
    pub content: String,
    /// 服务端标的「必须更新」开关，GitHub 侧恒为 false。单看它不够，见 [`decide`]。
    pub force: bool,
    /// 低于这个数值版本才真的强更，对应 `forceUpdateMinVersion`。
    pub force_min: i64,
    /// 官方这一行已经下架（`isdel = 1`）。
    pub deleted: bool,
    /// 发布页（GitHub 侧用于没有可比版本号时给用户自己去看）。
    pub page_url: String,
    /// 安装包字节数，未知为 `-1`。
    pub size: i64,
    /// 远端是否带可比对的版本号：对应安卓 `ST_NO_CODE` / `ST_NO_RELEASE` 之外的 `ST_OK`。
    pub has_code: bool,
}

/// 要弹给用户的提示。`code` 留着给「不更新」写进配置，`force` 为真时不给退路。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    /// 服务端那一行的数值版本号。
    pub code: i64,
    pub version: String,
    pub body: String,
    pub url: String,
    pub force: bool,
}

/// 按渠道查一次更新。阻塞，只准在后台线程上调；`Err` 里那句直接拼进「检测更新失败：」。
pub fn query(channel: i32) -> Result<Report, String> {
    if channel == CHANNEL_GITHUB {
        github()
    } else {
        official()
    }
}

/// 官方渠道：版本服务器那一行。
fn official() -> Result<Report, String> {
    let path = request_path();
    let body = get(path.as_str())?;
    parse(body.as_str())
}

/// 请求路径。拆出来是为了能单测：通道名、参数名、数值码只要有一位写错，服务端就挑不到
/// 属于这条线的行，而现象只是「没更新」，不看请求串根本查不出来。
fn request_path() -> String {
    format!("/get_version?type={}&versionCode={version_code}&versionName={}", official_type(), encode(version_name()), version_code = VERSION_CODE)
}

/// 手写一次 HTTP/1.1 取回：`Connection: close` 读完即断，本项目没有 HTTP client 依赖，
/// 与 `utils::public_ip` 同一套做法。
fn get(path: &str) -> Result<String, String> {
    let address = (HOST, PORT)
        .to_socket_addrs()
        .map_err(|error| format!("域名解析失败：{error}"))?
        .next()
        .ok_or_else(|| format!("{HOST} 解析不到地址"))?;
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).map_err(|error| format!("连不上 {HOST}：{error}"))?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: LANShare/{}\r\nAccept: application/json\r\nConnection: close\r\n\r\n", version_name());
    stream.write_all(request.as_bytes()).map_err(|error| format!("请求发不出去：{error}"))?;
    stream.flush().map_err(|error| format!("请求发不出去：{error}"))?;
    let mut raw = Vec::new();
    // 读满为止，但带上限：`read_to_end` 本身不设限，坏服务可以一直吐。这里不用 `by_ref`，
    // 那个名字在 `Read` 与 `Write` 上各有一个，直接写会撞出歧义。
    (&mut stream).take(MAX_BODY as u64).read_to_end(&mut raw).map_err(|error| format!("响应读不完：{error}"))?;
    if raw.len() >= MAX_BODY {
        return Err("响应超过 4MB，判定为异常".to_owned());
    }
    take_body(&raw)
}

/// 把响应切成正文：先看状态行，非 2xx 直接报错（301 那种跳转会回一段 HTML，硬喂 JSON
/// 解析只会得到一句看不懂的话）；再按空行剥头，最后按 `Transfer-Encoding` 决定要不要拆 chunk。
fn take_body(raw: &[u8]) -> Result<String, String> {
    // 头部与正文之间一定有一个空行；没有就是响应被截断了，正文一段都取不到
    let Some(at) = index_of(raw, b"\r\n\r\n") else {
        return Err("响应不完整：找不到头部与正文的分隔空行".to_owned());
    };
    let head = String::from_utf8_lossy(&raw[..at]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default();
    let code: u16 = status.parse().map_err(|_| format!("响应没有状态码（开头是 {:?}）", &head[..head.len().min(40)]))?;
    if !(200..300).contains(&code) {
        return Err(format!("服务器回了 {code}"));
    }
    let lower = head.to_ascii_lowercase();
    let rest = if lower.contains("transfer-encoding: chunked") || lower.contains("transfer-encoding:chunked") {
        // 长度行与 chunk 之间的边界都是 ASCII，按字节切完再合起来解码正文
        String::from_utf8_lossy(&dechunk(&raw[at + 4..])).into_owned()
    } else {
        String::from_utf8_lossy(&raw[at + 4..]).into_owned()
    };
    if rest.trim().is_empty() {
        return Err("服务器回了空正文".to_owned());
    }
    Ok(rest)
}

/// 解 chunked 传输：`<十六进制长度>\r\n<那么多字节>\r\n` 一段一段接，遇到 0 长度即止。
/// 半包（截断）就拿已齐的部分，后面的长度行解不出来就停。
fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // 读到没有长度行为止（截断的尾巴、结束 chunk 之后的余数），下面每一处 `break` 都是提前收手
    while let Some(line_end) = index_of(data, b"\r\n") {
        let head = String::from_utf8_lossy(&data[..line_end]).into_owned();
        // 长度行可以带 `;扩展`
        let digits = head.split(';').next().unwrap_or_default().trim();
        let Ok(size) = usize::from_str_radix(digits, 16) else { break };
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        let Some(end) = start.checked_add(size) else { break };
        if data.len() < end {
            out.extend_from_slice(&data[start..]);
            break;
        }
        out.extend_from_slice(&data[start..end]);
        // 跳过这个 chunk 尾上的 `\r\n`，接着读下一个长度行
        data = &data[end..];
        data = data.strip_prefix(b"\r\n".as_slice()).unwrap_or(data);
    }
    out
}

/// 在字节串里找子串的第一处位置。为上面这两个切分动作专门写的：`str::find` 只吃字符串，
/// 而正文按字节切才不会在多字节汉字的中间劈开。
fn index_of(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|window| window == needle)
}

/// 查询串取值的最小百分号编码：只留 unreserved 那几个字符，其余按 UTF-8 逐字节转 `%XX`。
/// 版本号里出现 `+` 时不编码会被服务端当成空格。
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => out.push(*byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 服务端那一行的原始形状。每一个 `rename` 都是契约的一部分：字段名写成蛇形就全默认成
/// 零值，而现象只是「一直已是最新」。
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "versionCode", default)]
    version_code: i64,
    #[serde(rename = "version", default)]
    version: String,
    #[serde(rename = "fileUrl", default)]
    file_url: String,
    #[serde(rename = "updateContent", default)]
    content: String,
    #[serde(rename = "isForceUpdate", default)]
    force: bool,
    #[serde(rename = "forceUpdateMinVersion", default)]
    force_min: i64,
    #[serde(rename = "isdel", default)]
    deleted: bool,
}

/// JSON -> [`Report`]，顺带把那段 HTML 说明折成纯文本。
fn parse(body: &str) -> Result<Report, String> {
    let payload: Payload = serde_json::from_str(body.trim()).map_err(|error| format!("响应不是预期的 JSON：{error}"))?;
    Ok(Report {
        channel: CHANNEL_OFFICIAL,
        version_code: if payload.version_code > 0 { payload.version_code } else { -1 },
        has_code: payload.version_code > 0,
        version: payload.version,
        file_url: payload.file_url,
        content: html_to_text(&payload.content),
        force: payload.force,
        force_min: payload.force_min,
        deleted: payload.deleted,
        page_url: String::new(),
        size: -1,
    })
}

/// GitHub Release 列表里我们用到的字段。
#[derive(Deserialize)]
struct GhRelease {
    draft: Option<bool>,
    tag_name: Option<String>,
    html_url: Option<String>,
    body: Option<String>,
    assets: Option<Vec<GhAsset>>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: Option<i64>,
}

/// GitHub 开发版：在发布列表里挑安装包文件名带得出 `versionCode`、且码最大的那个。
fn github() -> Result<Report, String> {
    let (status, body) = github_get(GITHUB_API)?;
    if !(200..300).contains(&status) {
        if status == 403 && body.to_ascii_lowercase().contains("rate limit") {
            return Err("GitHub 接口限流（每 IP 每小时 60 次），稍后再试".to_owned());
        }
        return Err(format!("GitHub 返回 HTTP {status}"));
    }
    let releases: Vec<GhRelease> = serde_json::from_str(body.trim())
        .map_err(|error| format!("GitHub 返回不是预期的 JSON：{error}"))?;
    let mut report = Report { channel: CHANNEL_GITHUB, version_code: -1, size: -1, ..Default::default() };
    pick_github(&mut report, &releases);
    Ok(report)
}

/// 纯解析，不碰网络，方便单测：与安卓 `UpdateSource.pickGithub` 同一套选法。
fn pick_github(report: &mut Report, releases: &[GhRelease]) {
    let mut best = -1i64;
    let mut best_url = String::new();
    let mut best_tag = String::new();
    let mut best_body = String::new();
    let mut best_size = -1i64;
    let mut newest_page = String::new();
    let mut newest_tag = String::new();
    let mut newest_body = String::new();

    for release in releases {
        if release.draft.unwrap_or(false) {
            continue;
        }
        if newest_page.is_empty() {
            newest_page = release.html_url.clone().unwrap_or_default();
            newest_tag = release.tag_name.clone().unwrap_or_default();
            newest_body = release.body.clone().unwrap_or_default();
        }
        let Some(assets) = &release.assets else { continue };
        for asset in assets {
            let lower = asset.name.to_ascii_lowercase();
            if !(lower.ends_with(".zip") || lower.ends_with(".exe")) {
                continue;
            }
            let code = parse_asset_version_code(&asset.name);
            if code > best {
                best = code;
                best_url = asset.browser_download_url.clone();
                best_size = asset.size.unwrap_or(-1);
                best_tag = release.tag_name.clone().unwrap_or_default();
                best_body = release.body.clone().unwrap_or_default();
            }
        }
    }

    report.page_url = if newest_page.is_empty() {
        format!("https://github.com/{GITHUB_REPO}/releases")
    } else {
        newest_page
    };
    if best > 0 {
        report.version_code = best;
        report.has_code = true;
        report.version = best_tag;
        report.content = best_body;
        report.file_url = best_url;
        report.size = best_size;
    } else {
        // 有发布但文件名里没标版本号：不参与比对，按「已是最新版」收场（安卓 ST_NO_CODE）
        report.version = newest_tag;
        report.content = newest_body;
    }
}

/// 从 GitHub 安装包文件名里取九位 `versionCode`，取不到返回 -1。
///
/// 与安卓 `UpdateSource.parseApkVersionCode` 同一原则：**只认文件名里的数字码，不拿 tag 或
/// 发布时间猜**。PC 资产后缀不同但都含同一段九位码：
/// `LANShare-RS-2.2.2-dev_126122801.zip` / `LANShare-RS-2.2.2-dev_126122801-setup.exe`。
/// 按非数字切段，取最后一段 ≥6 位纯数字；`LANShare-RS-v2.2.1-win64.zip` 这类旧命名返回 -1。
pub fn parse_asset_version_code(name: &str) -> i64 {
    let lower = name.to_ascii_lowercase();
    if !(lower.ends_with(".zip") || lower.ends_with(".exe")) {
        return -1;
    }
    let stem = &name[..name.len() - 4];
    let mut last = None;
    for segment in stem.split(|ch: char| !ch.is_ascii_digit()) {
        if segment.len() >= 6 {
            last = segment.parse::<i64>().ok();
        }
    }
    last.unwrap_or(-1)
}

/// 拆出 HTTPS 的主机与路径（含查询串），供 WinHTTP 连接使用。
fn split_https(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    Some((host, path))
}

/// 拉 GitHub API：Windows 上先用系统 WinHTTP（走系统代理、零外部进程），
/// 失败再回退系统自带的 `curl.exe`（认 `HTTPS_PROXY` 等环境变量代理，Clash 之类终端代理也能用）。
#[cfg(windows)]
fn github_get(url: &str) -> Result<(u16, String), String> {
    match winhttp_get(url) {
        Ok(ok) => Ok(ok),
        Err(winhttp_error) => curl_get(url).map_err(|curl_error| {
            format!("{winhttp_error}；回退 curl 也失败：{curl_error}")
        }),
    }
}

/// Windows 10 1803 起自带的 curl.exe：回退通路，专门兼容只设了环境变量代理的环境。
#[cfg(windows)]
fn curl_get(url: &str) -> Result<(u16, String), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    // 程序是 windows_subsystem = "windows" 的 GUI，直接起控制台子进程会闪出命令行黑框；
    // CREATE_NO_WINDOW 让 curl 不分配控制台窗口，静默完成请求。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = Command::new("curl.exe")
        .args([
            "-sS",
            "-L",
            "--max-time",
            "12",
            "-H",
            "Accept: application/vnd.github+json",
            "-w",
            "\n%{http_code}",
            url,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("起不了 curl.exe：{error}"))?;
    let raw = String::from_utf8_lossy(&output.stdout);
    let (body, code) = raw.rsplit_once('\n').ok_or_else(|| "curl 响应里没有状态码".to_owned())?;
    let status: u16 = code.trim().parse().map_err(|_| "curl 状态码不是数字".to_owned())?;
    Ok((status, body.to_owned()))
}

/// Windows 上用系统 WinHTTP 走 HTTPS 拉 GitHub API，零新增依赖；超时与状态码都拿得到。
#[cfg(windows)]
fn winhttp_get(url: &str) -> Result<(u16, String), String> {
    use windows::core::{PCWSTR, w};
    use windows::Win32::Networking::WinHttp::*;

    let (host, path) = split_https(url).ok_or_else(|| "GitHub 地址不是 HTTPS".to_owned())?;
    let agent: Vec<u16> = format!("LANShare/{}", version_name()).encode_utf16().chain(Some(0)).collect();
    let host_wide: Vec<u16> = host.encode_utf16().chain(Some(0)).collect();
    let path_wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let headers: Vec<u16> = "Accept: application/vnd.github+json\r\n".encode_utf16().collect();

    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(format!("WinHttpOpen 失败：{}", windows::core::Error::from_thread()));
        }
        let ms = GITHUB_TIMEOUT.as_millis() as u32;
        for option in [WINHTTP_OPTION_CONNECT_TIMEOUT, WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_OPTION_RECEIVE_TIMEOUT] {
            let _ = WinHttpSetOption(Some(session as *const _), option, Some(&ms.to_ne_bytes()));
        }
        let connect = WinHttpConnect(session, PCWSTR(host_wide.as_ptr()), 443, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err(format!("WinHttpConnect 失败：{}", windows::core::Error::from_thread()));
        }
        let request = WinHttpOpenRequest(
            connect,
            w!("GET"),
            PCWSTR(path_wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("WinHttpOpenRequest 失败：{}", windows::core::Error::from_thread()));
        }
        let result = (|| -> Result<(u16, String), String> {
            // 部分网络环境访问不到 CRL/OCSP，WinHTTP 默认会因吊销检查失败（0x80072F76）
            // 连证书链都不往下验；只跳过吊销检查，证书链与主机名照样严格校验。
            const SECURITY_FLAG_IGNORE_REVOCATION: u32 = 0x80;
            let _ = WinHttpSetOption(
                Some(request as *const _),
                WINHTTP_OPTION_SECURITY_FLAGS,
                Some(&SECURITY_FLAG_IGNORE_REVOCATION.to_ne_bytes()),
            );
            WinHttpSendRequest(request, Some(&headers), None, 0, 0, 0)
                .map_err(|error| format!("请求发不出去：{error}"))?;
            WinHttpReceiveResponse(request, std::ptr::null_mut())
                .map_err(|error| format!("等不到响应：{error}"))?;
            let mut status_text = [0u16; 32];
            let mut length = (status_text.len() * 2) as u32;
            let mut index = u32::MAX; // WINHTTP_NO_HEADER_INDEX
            WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE,
                PCWSTR::null(),
                Some(status_text.as_mut_ptr() as *mut core::ffi::c_void),
                &mut length,
                &mut index,
            )
            .map_err(|error| format!("读不到状态码：{error}"))?;
            let status: u16 = String::from_utf16_lossy(&status_text)
                .trim_end_matches('\0')
                .parse()
                .map_err(|_| "状态码不是数字".to_owned())?;
            let mut body = Vec::new();
            loop {
                let mut available = 0u32;
                WinHttpQueryDataAvailable(request, &mut available)
                    .map_err(|error| format!("响应读不完：{error}"))?;
                if available == 0 {
                    break;
                }
                let chunk = (available as usize).min(8192);
                let mut buffer = vec![0u8; chunk];
                let mut read = 0u32;
                WinHttpReadData(
                    request,
                    buffer.as_mut_ptr() as *mut core::ffi::c_void,
                    chunk as u32,
                    &mut read,
                )
                .map_err(|error| format!("响应读不完：{error}"))?;
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&buffer[..read as usize]);
                if body.len() >= MAX_BODY {
                    return Err("响应超过 4MB，判定为异常".to_owned());
                }
            }
            Ok((status, String::from_utf8_lossy(&body).into_owned()))
        })();
        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        result
    }
}

#[cfg(not(windows))]
fn github_get(_url: &str) -> Result<(u16, String), String> {
    Err("当前平台暂未实现 GitHub 更新源".to_owned())
}

/// 该不该提示、提示成什么样。与安卓 `AppUpdater.show` / `UpdateInfo.isUpgrade` 对齐：
/// - 没有可比对的版本号（`has_code = false`）或下架的行不提；
/// - 强更的判据是「开关开着 **且** 本地码低于 `forceUpdateMinVersion`」，单看那个布尔不够；
/// - 「远端码更大」还要过一道闸：这一版是不是用户之前点过「不更新」的（`skipped`）。
///   **手动检测不看这道闸**，否则用户在「关于」里点检查会得到一句「已是最新」，而他明明拒过。
pub fn decide(report: &Report, current: i64, skipped: i64, manual: bool) -> Option<Prompt> {
    if report.deleted || report.version_code <= 0 {
        return None;
    }
    let force = report.force && current < report.force_min;
    let newer = report.version_code > current && (manual || report.version_code > skipped);
    if !newer {
        return None;
    }
    Some(Prompt {
        code: report.version_code,
        version: report.version.clone(),
        body: report.content.clone(),
        url: download_url(&report.file_url),
        force,
    })
}

/// 下载地址：原版给不是 `http` 开头的值会前拼上服务器地址，照做（服务端偶尔真写相对路径）。
fn download_url(file_url: &str) -> String {
    let trimmed = file_url.trim();
    if trimmed.is_empty() || trimmed.starts_with("http") {
        return trimmed.to_owned();
    }
    if trimmed.starts_with('/') {
        format!("{SERVER}{trimmed}")
    } else {
        format!("{SERVER}/{trimmed}")
    }
}

/// 标签里在这一行之后要断行的那几个。`<li>` 另外补一个圆点，剩下的只换行——原版那份说明
/// 就是标题 + 列表 + 一段下载渠道，压平到这种程度够用。
const BLOCKS: [&str; 14] = ["p", "div", "li", "ul", "ol", "br", "hr", "tr", "table", "pre", "h1", "h2", "h3", "h4"];

/// 把服务端那段 HTML 折成纯文本：剥掉所有标签，块级标签处换行，`<head>`/`<style>`/`<script>`
/// 里的文字整段跳过，常见实体还原。`<a>` 的 `href` 属性丢掉，只留可见文字——那份通告里
/// 可见文字本身就是下载链接。
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2 + 16);
    let mut rest = html;
    // 正在 `<head>`/`<style>`/`<script>` 里头：那些文字不是给用户看的
    let mut hidden = false;
    while let Some(start) = rest.find('<') {
        let (text, after) = rest.split_at(start);
        if !hidden {
            out.push_str(text);
        }
        let Some(end) = after.find('>') else {
            // 没有闭合的尖括号：剩下的当正文尾巴处理
            if !hidden {
                out.push_str(&after[1..]);
            }
            return tidy(out.as_str());
        };
        let tag = &after[1..end];
        rest = &after[end + 1..];
        let closing = tag.starts_with('/');
        let name = tag.trim_start_matches('/').trim_start().split([' ', '\t', '\r', '\n', '/', '>']).next().unwrap_or_default();
        match name {
            "head" | "style" | "script" | "title" => hidden = !closing,
            "br" => out.push('\n'),
            _ if hidden => {}
            _ if BLOCKS.contains(&name) => {
                out.push('\n');
                if name == "li" && !closing {
                    out.push_str("· ");
                }
            }
            _ => {}
        }
    }
    if !hidden {
        out.push_str(rest);
    }
    tidy(out.as_str())
}

/// 收拾成能看的文本：行内连续空白压成一个空格，连续空行压成一个，整段去首尾空行。
fn tidy(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.is_empty() && lines.last().is_some_and(|last| last.is_empty()) {
            continue;
        }
        lines.push(flat);
    }
    decode_entities(lines.join("\n").as_str()).trim_matches('\n').trim().to_owned()
}

/// 只还原这份通告里真会出现的那几个实体，外加 `&#十进制;` / `&#x十六进制;`。认不出的原样留着，
/// 好过把一个乱码当数字吃掉。
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(offset) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        // 下面切的全是 `rest`，而 `offset` 是从 `after` 算的：两处都得带上 `start`，
        // 否则正文里有汉字时这一步会切到多字节字符中间去（直接 panic）。
        let end = start + offset;
        let entity = &rest[start + 1..end];
        let decoded: Option<&str> = match entity {
            "amp" => Some("&"),
            "lt" => Some("<"),
            "gt" => Some(">"),
            "quot" => Some("\""),
            "apos" => Some("'"),
            "nbsp" => Some(" "),
            _ => None,
        };
        match decoded {
            Some(text) => out.push_str(text),
            None => match entity.strip_prefix('#') {
                Some(digits) => {
                    let code = digits
                        .strip_prefix(['x', 'X'])
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| digits.parse::<u32>().ok());
                    match code.and_then(char::from_u32) {
                        Some(ch) => out.push(ch),
                        None => out.push_str(&rest[start..=end]),
                    }
                }
                None => out.push_str(&rest[start..=end]),
            },
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端那一行的原文形状（字段名与真实响应一致，正文截取过）。
    const ROW: &str = r#"{"createTs":1713669866000,"fileUrl":"http://fgsqw.com/release/LANShare_windows_x64_1.4.zip?device=web&type=windows","forceUpdateMinVersion":2400212,"id":38,"isForceUpdate":false,"isdel":false,"type":"release_windows_rust","updateContent":"<h1>更新：V2.0</h1><ol><li>修复一个问题</li></ol>","updateTs":1791466298000,"version":"2.0","versionCode":2601008}"#;

    /// 数值码与安卓 `versionCode` 完全一致：首位 `1` + 六位 `YYMMDD` + 两位当日序号（九位）。
    #[test]
    fn version_code_matches_android_nine_digit_layout() {
        assert!((100_000_000..=199_999_999).contains(&VERSION_CODE), "首位必须是 1：{VERSION_CODE}");
        let rest = VERSION_CODE - 100_000_000;
        let yymmdd = rest / 100;
        let sequence = rest % 100;
        assert!((24..=99).contains(&(yymmdd / 10_000)), "第 2~3 位不是年份：{yymmdd}");
        assert!((1..=12).contains(&((yymmdd / 100) % 100)), "第 4~5 位不是月份：{yymmdd}");
        assert!((1..=31).contains(&(yymmdd % 100)), "第 6~7 位不是日期：{yymmdd}");
        assert!((1..=99).contains(&sequence), "末两位是当日构建序号：{sequence}");
    }

    /// 查询串的三个参数名一个都不能错，且 `type` 要带上 Rust 线的后缀。
    #[test]
    fn request_path_names_the_rust_channel() {
        let path = request_path();
        assert!(path.starts_with("/get_version?"), "{path}");
        assert!(path.contains("type=release_windows_rust") || path.contains("type=release_macos_rust") || path.contains("type=release_linux_rust"), "通道名少了 _rust 后缀：{path}");
        assert!(path.contains(&format!("versionCode={VERSION_CODE}")), "{path}");
        assert!(path.contains("versionName="), "{path}");
    }

    /// `+` 在查询串里是空格，得编码；`-` 和点号本来就好，别多此一举变成 `%2D`。
    #[test]
    fn plus_signs_in_a_version_are_escaped_but_safe_characters_are_not() {
        assert_eq!(encode("2.0.0-dev"), "2.0.0-dev");
        assert_eq!(encode("2.0.0+dev"), "2.0.0%2Bdev");
    }

    /// 字段名全是驼峰外加一个 `isdel`：serde 的 `rename` 就是契约本身，这一条直接喂真响应
    /// 的形状，改名漏一个会立刻在这里露出来（界面上只是「永远已是最新」，查不出来）。
    #[test]
    fn a_real_row_parses_into_every_field_we_read() {
        let report = parse(ROW).expect("这一行应当解得开");
        assert_eq!(report.version_code, 2601008);
        assert_eq!(report.version, "2.0");
        assert_eq!(report.file_url, "http://fgsqw.com/release/LANShare_windows_x64_1.4.zip?device=web&type=windows");
        assert_eq!(report.force_min, 2400212);
        assert!(!report.force);
        assert!(!report.deleted);
        assert_eq!(report.channel, CHANNEL_OFFICIAL);
        assert!(report.has_code);
        assert_eq!(report.content, "更新：V2.0\n\n· 修复一个问题");
    }

    /// 缺字段的行不能炸：全都退回零值/空串，顶多不提。
    #[test]
    fn a_partial_row_still_parses() {
        let report = parse(r#"{"versionCode":2612001}"#).expect("缺字段应当走默认值");
        assert_eq!(report.version_code, 2612001);
        assert_eq!(report.version, "");
    }

    /// 非 JSON（错误页、网关页）要回一句人话，而不是 serde 那种长篇内部描述。
    #[test]
    fn a_non_json_body_says_so() {
        let error = parse("<html><body>502 Bad Gateway</body></html>").unwrap_err();
        assert!(error.starts_with("响应不是预期的 JSON"), "{error}");
    }

    #[test]
    fn headers_are_stripped_and_only_2xx_gets_through() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}".to_vec();
        assert_eq!(take_body(&ok).unwrap(), "{}");
        // 301 回的是跳转页：不能拿去喂 JSON 解析，要报「服务器回了 301」
        let redirect = b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://x\r\n\r\n<html>".to_vec();
        assert_eq!(take_body(&redirect).unwrap_err(), "服务器回了 301");
        let empty = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        assert!(take_body(&empty).unwrap_err().contains("空正文"));
        // 只有头没有空行的截断响应：不能去切越界的正文
        assert!(take_body(b"HTTP/1.1 200 OK\r").unwrap_err().contains("找不到头部"));
    }

    /// chunked 传输里混着十六进制长度行和 chunk 之间的 CRLF，不拆干净就喂不进 JSON 解析。
    /// 三段长度 6/7/4 拼起来恰好是那个 17 字节的对象。
    #[test]
    fn chunked_body_is_assembled_from_its_pieces() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\n{\"vers\r\n7\r\nion\":\"2\r\n4\r\n.0\"}\r\n0\r\n\r\n".to_vec();
        assert_eq!(take_body(&raw).unwrap(), r#"{"version":"2.0"}"#);
    }

    /// 下载链接是给用户点出去的，相对路径必须补全成绝对地址。
    #[test]
    fn relative_download_urls_get_the_server_prefix() {
        assert_eq!(download_url("http://a/b.zip"), "http://a/b.zip");
        assert_eq!(download_url("https://a/b.zip"), "https://a/b.zip");
        assert_eq!(download_url("/release/a.zip"), "http://lanshares.com/release/a.zip");
        assert_eq!(download_url("release/a.zip"), "http://lanshares.com/release/a.zip");
    }

    /// 提不提，取决于「服务端码更大」+「不是刚拒过的那一版」；手动检测无视拒绝记录。
    #[test]
    fn a_strictly_newer_code_prompts_unless_that_version_was_declined() {
        let report = Report { version_code: 2612001, ..Default::default() };
        assert!(decide(&report, 2611001, -1, false).is_some());
        // 同号、更小，都不提
        assert!(decide(&Report { version_code: 2611001, ..Default::default() }, 2611001, -1, true).is_none());
        assert!(decide(&Report { version_code: 2610001, ..Default::default() }, 2611001, -1, true).is_none());
        // 自动检测遇到用户拒过的那一版：闭嘴
        assert!(decide(&report, 2611001, 2612001, false).is_none());
        // 手动检测同一个版本照样提——用户主动问的，得给实话
        assert!(decide(&report, 2611001, 2612001, true).is_some());
    }

    /// 强更是「远端码更大 + 开关 + 本地码低于那一道线」三个条件一起：与安卓 `isUpgrade()`
    /// 那道闸对齐，只有开关不够，否则一台已经够新的机器也会被拦下来。
    #[test]
    fn force_needs_the_flag_and_the_local_code_under_the_minimum() {
        let report = Report { version_code: 2612001, has_code: true, force: true, force_min: 2613001, ..Default::default() };
        let prompt = decide(&report, 2611001, -1, false).expect("强更时应挂出提示");
        assert!(prompt.force);
        // 已经高过那道线：这次不算强更，但普通更新仍会提
        let fresh = Report { version_code: 2612001, has_code: true, force: true, force_min: 2600000, ..Default::default() };
        assert!(!decide(&fresh, 2611001, -1, false).unwrap().force);
        // 只有开关没有那条线（`force_min` 为 0）也不算强更
        let no_min = Report { version_code: 2612001, has_code: true, force: true, ..Default::default() };
        assert!(!decide(&no_min, 2611001, -1, false).unwrap().force);
        // 远端码不比本地大：即使标了强更也不提
        let same = Report { version_code: 2611001, has_code: true, force: true, force_min: 2613001, ..Default::default() };
        assert!(decide(&same, 2611001, -1, true).is_none());
    }

    /// GitHub 发布没有可比对的版本号时，不弹窗也不假装比过（安卓 ST_NO_CODE / ST_NO_RELEASE）。
    #[test]
    fn a_release_without_version_code_is_never_shown() {
        let report = Report { channel: CHANNEL_GITHUB, version_code: -1, version: "v2.2.1".to_owned(), ..Default::default() };
        assert!(!report.has_code);
        assert!(decide(&report, 126122801, -1, true).is_none());
    }

    /// 拒过的那条记录由「不更新」写回配置，得带上服务端那一行的码。
    #[test]
    fn the_prompt_carries_the_code_to_record() {
        let prompt = decide(&Report { version_code: 2612001, version: "2.1".to_owned(), ..Default::default() }, 2611001, -1, false).unwrap();
        assert_eq!(prompt.code, 2612001);
        assert_eq!(prompt.version, "2.1");
    }

    /// 下架的行不提——那是运维已经撤回的通告。
    #[test]
    fn a_retired_row_is_never_shown() {
        let report = Report { version_code: 2612001, deleted: true, ..Default::default() };
        assert!(decide(&report, 2611001, -1, true).is_none());
    }

    /// 服务端那份 HTML 说明折成文本：标签、`<head>` 里的 meta 都不该留在正文里，
    /// 标题与列表项各占一行，实体还原。
    #[test]
    fn a_real_html_note_folds_to_plain_text() {
        let html = r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
    <meta charset="UTF-8">
    <title>更新通知</title>
</head>
<body>
<h1>版本：V1.4.0</h1>

<h2>更新内容</h2>
<ol>
    <li>优化主题配色，增加绿色主题</li>
    <li>修复网页端文件传输 &gt;50MB 失败的问题（A&amp;B）</li>
</ol>

<h2>下载渠道</h2>
<ul>
    <li>蓝奏云：<a href="https://wwazz.lanzouw.com/iqky84b6cl6b">https://wwazz.lanzouw.com/iqky84b6cl6b</a></li>
</ul>
</body>
</html>"#;
        let text = html_to_text(html);
        assert!(!text.contains('<'), "标签没剥干净：{text}");
        assert!(!text.contains("charset"), "head 里的内容混进正文了：{text}");
        assert!(!text.contains("href="), "属性混进正文了：{text}");
        assert!(text.contains("版本：V1.4.0\n"), "标题要单独一行：{text:?}");
        assert!(text.contains("· 优化主题配色，增加绿色主题"), "列表项要带圆点：{text:?}");
        assert!(text.contains(">50MB"), "`&gt;` 没还原：{text:?}");
        assert!(text.contains("A&B"), "`&amp;` 没还原：{text:?}");
        assert!(text.contains("https://wwazz.lanzouw.com/iqky84b6cl6b"), "链接文字要留着：{text:?}");
        assert!(!text.contains("\n\n\n"), "空行没压掉：{text:?}");
    }

    /// 数字实体与不认识的串：前者还原，后者原样留着，不能吃掉半句。
    #[test]
    fn entities_decode_when_recognised_and_survive_when_not() {
        assert_eq!(html_to_text("&#20184; &#xZZ; &unknown; &amp;"), "付 &#xZZ; &unknown; &");
    }

    /// 没有闭合尖括号的残破 HTML 也不能 panic，剩下的当正文。
    #[test]
    fn an_unclosed_tag_does_not_panic() {
        assert_eq!(html_to_text("<p>前半段<b>后半段"), "前半段后半段");
        assert_eq!(html_to_text(""), "");
    }

    /// GitHub 安装包文件名尾段的九位码：zip / setup 两种命名都认，旧命名和无关扩展名不认。
    #[test]
    fn asset_version_code_reads_the_nine_digit_tail() {
        assert_eq!(parse_asset_version_code("LANShare-RS-2.2.2-dev_126122801-win64.zip"), 126122801);
        assert_eq!(parse_asset_version_code("LANShare-RS-2.2.2-dev_126122801-windows-x86_64-setup.exe"), 126122801);
        assert_eq!(parse_asset_version_code("LANShare-RS-2.2.2-dev_126122801-setup.exe"), 126122801);
        assert_eq!(parse_asset_version_code("LANShare-RS-v2.2.1-win64.zip"), -1);
        assert_eq!(parse_asset_version_code("LANShare-RS-v2.2.1-windows-x86_64-setup.exe"), -1);
        assert_eq!(parse_asset_version_code("LANShare_1.4.2_dev_126122602.apk"), -1);
        assert_eq!(parse_asset_version_code("readme.md"), -1);
    }

    /// HTTPS 拆主机与路径：查询串要一并带进 WinHTTP 请求。
    #[test]
    fn split_https_keeps_host_and_query() {
        assert_eq!(
            split_https(GITHUB_API),
            Some(("api.github.com", "repos/fgsq-team/LANShare-PC-Rust/releases?per_page=20"))
        );
        assert_eq!(split_https("http://lanshares.com/get_version"), None);
    }

    /// Release 列表里挑名字带得出 versionCode 的最大那个，跳过 draft 和无码旧资产。
    #[test]
    fn pick_github_chooses_the_largest_coded_asset() {
        let json = r#"[
            {"draft":true,"tag_name":"v9.9.9","html_url":"https://github.com/draft","assets":[
                {"name":"LANShare-RS-9.9.9_199999999.zip","browser_download_url":"https://github.com/draft.zip","size":99}]},
            {"tag_name":"v2.2.2-dev","html_url":"https://github.com/v222","body":"1. 新功能","assets":[
                {"name":"LANShare-RS-v2.2.2-dev_126122801-win64.zip","browser_download_url":"https://github.com/old.zip","size":10},
                {"name":"LANShare-RS-2.2.2-dev_126122802.zip","browser_download_url":"https://github.com/new.zip","size":12345},
                {"name":"LANShare-RS-2.2.2-dev_126122802-setup.exe","browser_download_url":"https://github.com/setup.exe","size":23456},
                {"name":"readme.md","browser_download_url":"https://github.com/readme","size":1}]}
        ]"#;
        let releases: Vec<GhRelease> = serde_json::from_str(json).unwrap();
        let mut report = Report { channel: CHANNEL_GITHUB, version_code: -1, size: -1, ..Default::default() };
        pick_github(&mut report, &releases);
        assert!(report.has_code);
        assert_eq!(report.version_code, 126122802, "同码时 zip 在前，取到的仍是最大码");
        assert_eq!(report.file_url, "https://github.com/new.zip");
        assert_eq!(report.version, "v2.2.2-dev");
        assert_eq!(report.content, "1. 新功能");
        assert_eq!(report.page_url, "https://github.com/v222");
        assert!(!report.force, "GitHub 渠道没有强更");
        assert!(decide(&report, VERSION_CODE, -1, false).is_some());
    }

    /// 端到端：真走 WinHTTP 拉一次 GitHub Release 列表。
    ///
    /// `#[ignore]`：会出网并占匿名接口额度，只在排查 GitHub 更新源时手动跑一次。
    #[test]
    #[ignore = "会访问 GitHub 匿名接口"]
    fn github_api_reaches_release_list() {
        let (status, body) = github_get(GITHUB_API).expect("WinHTTP 请求失败");
        assert_eq!(status, 200, "HTTP {status}：{}", &body[..body.len().min(200)]);
        let releases: Vec<GhRelease> = serde_json::from_str(body.trim()).expect("返回不是 Release 数组");
        println!("GitHub 返回 {} 条 Release，最新 tag={:?}", releases.len(), releases.first().and_then(|r| r.tag_name.as_deref()));
    }

    /// 全是旧命名资产时按「无可比对版本号」收场，不拿 tag 或发布时间猜。
    #[test]
    fn pick_github_without_coded_assets_has_no_code() {
        let json = r#"[{"tag_name":"v2.2.1","html_url":"https://github.com/v221","body":"旧版","assets":[
            {"name":"LANShare-RS-v2.2.1-win64.zip","browser_download_url":"https://github.com/old.zip","size":10}]}]"#;
        let releases: Vec<GhRelease> = serde_json::from_str(json).unwrap();
        let mut report = Report { channel: CHANNEL_GITHUB, version_code: -1, size: -1, ..Default::default() };
        pick_github(&mut report, &releases);
        assert!(!report.has_code);
        assert_eq!(report.version_code, -1);
        assert_eq!(report.version, "v2.2.1");
        assert_eq!(report.page_url, "https://github.com/v221");
    }
}
