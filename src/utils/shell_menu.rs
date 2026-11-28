//! 系统右键菜单（静态 shell verb）：在资源管理器给文件与文件夹的右键菜单加
//! 「通过LANShare发送」，点击后以选中对象为参数唤起本程序。
//!
//! 对应 Qt 版 `mUtils::setFileAssociation`（`mUtils.cpp:94`）：往注册表写
//! `OpenWithLANShare` verb 的 `MUIVerb` / `icon` / `Position` 与 `command` 子键。
//! 与原版唯一的差别是文件夹键不再写 `HKCR\Directory`（合并视图，实际落 HKLM，
//! 要管理员权限），两个键都写 `HKCU\Software\Classes`——普通权限即可生效。
//! 类 Unix 上整个模块是空操作，对应原版的 `#if defined(PLATFORM_WINDOWS)`。

/// 按 `enable` 注册或注销系统右键菜单。失败静默：原版 `QSettings` 同样不检查
/// 写入结果，写不进顶多是菜单不出现，不该打断启动。
pub fn set_file_association(enable: bool) {
    #[cfg(windows)]
    {
        let Some(exe) = std::env::current_exe().ok().map(native_path) else {
            return;
        };
        apply(&exe, enable);
    }
    #[cfg(not(windows))]
    {
        let _ = enable;
    }
}

/// 点击菜单项时执行的命令：`"exe路径" "%1"`，`%1` 由系统替换成右键对象的路径。
#[cfg(windows)]
fn command_text(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

/// 转成本地分隔符（原版 `QDir::toNativeSeparators`）。
#[cfg(windows)]
fn native_path(path: std::path::PathBuf) -> String {
    path.to_string_lossy().replace('/', "\\")
}

#[cfg(windows)]
fn apply(exe: &str, enable: bool) {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    // `\*` 通配所有文件类型；文件夹那把对应原版的 `HKCR\Directory`，这里落 HKCU。
    for subkey in [format!(r"Software\Classes\*\{VERB}"), format!(r"Software\Classes\Directory\{VERB}")] {
        if !enable {
            // 先删 command 子键再删主键（RegDeleteKeyEx 不接受还挂着子键的键）；
            // 键不存在返回 NotFound，等于已经注销，直接忽略。
            let _ = hkcu.delete_subkey(&format!(r"{subkey}\command"));
            let _ = hkcu.delete_subkey(&subkey);
            continue;
        }
        let Ok((key, _)) = hkcu.create_subkey(&subkey) else {
            continue;
        };
        let _ = key.set_value("MUIVerb", &MENU_TEXT);
        let _ = key.set_value("icon", &exe);
        let _ = key.set_value("Position", &0u32);
        if let Ok((command, _)) = key.create_subkey("command") {
            let _ = command.set_value("", &command_text(exe));
        }
    }
}

/// 两个键位共用的 verb 名（原版同款）。
#[cfg(windows)]
const VERB: &str = r"shell\OpenWithLANShare";
/// 菜单文字（原版 `MUIVerb`）。
#[cfg(windows)]
const MENU_TEXT: &str = "通过LANShare发送";

#[cfg(all(test, windows))]
mod tests {
    use super::command_text;

    /// exe 与 `%1` 占位符都要带引号：路径含空格时不加引号会被系统拆成两个参数。
    #[test]
    fn command_quotes_both_the_exe_and_the_verb_placeholder() {
        assert_eq!(command_text("D:/a b/LANShare-RS.exe"), "\"D:/a b/LANShare-RS.exe\" \"%1\"");
    }
}
