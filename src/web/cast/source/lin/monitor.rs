//! 显示器探测：Wayland 会话里问不到 X11 那种「服务器口径」，sysfs 是公共真相。

use std::process::Command;

fn parse_mode(text: &str) -> Option<(u32, u32)> {
    // DRM `modes` 与 xrandr 都可能出现 "2560x1440"。取第一段 WxH。
    for token in text.split(|c: char| !(c.is_ascii_digit() || c == 'x' || c == 'X')) {
        if token.is_empty() || !(token.contains('x') || token.contains('X')) {
            continue;
        }
        let mut it = token.split(|c: char| c == 'x' || c == 'X');
        let w = it.next()?.parse::<u32>().ok()?;
        let h = it.next()?.parse::<u32>().ok()?;
        if w >= 320 && h >= 240 {
            return Some((w, h));
        }
    }
    None
}

/// 从 sysfs DRM 找已连接显示器里面积最大的一块：返回 (connector, w, h)。
///
/// Wayland 下没有 X11 那种「问服务器」的口径，sysfs 是谁都能读的真相机。
fn drm_monitor() -> Option<(String, u32, u32)> {
    let dir = std::fs::read_dir("/sys/class/drm").ok()?;
    let mut best: Option<(String, u32, u32)> = None;
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // 只看 cardN-CONNECTOR，跳过 renderD* / version。
        let (_, connector) = match name.split_once('-') {
            Some(pair) => pair,
            None => continue,
        };
        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let modes = std::fs::read_to_string(entry.path().join("modes")).unwrap_or_default();
        let (w, h) = match parse_mode(modes.lines().next().unwrap_or("")) {
            Some(size) => size,
            None => continue,
        };
        if best.as_ref().map_or(true, |(_, bw, bh)| w as u64 * h as u64 > *bw as u64 * *bh as u64) {
            best = Some((connector.to_owned(), w, h));
        }
    }
    best
}

/// sysfs 读不到时（虚拟机 / 虚拟显示器）退回 `xrandr --current`。
fn xrandr_monitor() -> Option<(String, u32, u32)> {
    let output = Command::new("xrandr").arg("--current").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let connector = match parts.next() {
            Some(name) => name,
            None => continue,
        };
        if parts.next() != Some("connected") {
            continue;
        }
        // 常见形态：  Meta-0 connected primary 2560x1440+0+0 ...
        let rest: Vec<&str> = parts.filter(|s| *s != "primary").collect();
        let (w, h) = match rest.first().and_then(|token| parse_mode(token.split('+').next().unwrap_or(token))) {
            Some(size) => size,
            None => continue,
        };
        return Some((connector.to_owned(), w, h));
    }
    None
}

/// 探测结果：(connector, 宽, 高)。connector 为空表示退回 RecordVirtual。
pub(super) fn detect() -> (String, u32, u32) {
    if let Some(found) = drm_monitor().or_else(xrandr_monitor) {
        crate::utils::trace_log::trace(&format!(
            "cast screen 显示器: {} {}x{}",
            if found.0.is_empty() { "虚拟" } else { &found.0 },
            found.1,
            found.2
        ));
        return found;
    }
    crate::utils::trace_log::trace("cast screen 显示器: 探测不到，按 1920x1080 虚拟屏采集");
    (String::new(), 1920, 1080)
}
