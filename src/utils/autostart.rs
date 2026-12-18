//! 开机自启（当前用户登录后自动运行）。
//!
//! 对应 Qt 版 `Setting::setAutoStart`（`Setting.cpp:227`）与它的 ini 键 `auto_start`
//! （`Config.hpp:104`，默认关）。三处有意偏离原版，都写在下面：
//! - 原版只有 `#ifdef Q_OS_WIN` 那一支，类 Unix 上这个勾选框是死的。本仓引擎与 UI 都跨平台，
//!   所以补齐各自的标准做法：Windows 写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`、
//!   macOS 落一个 `RunAtLoad` 的 LaunchAgent、Linux 落 `~/.config/autostart` 的桌面项。
//! - 注册表值名不沿用 `APP_NAME`（"LANShare"）而是 `LANShareRust`：两版程序各自独立安装，
//!   共用一个值名会让 Qt 版取消勾选时顺手把这份的启动项一起摘掉。数据目录同理，见 `Config::dir`。
//! - 写进注册表的路径带引号。原版直接存裸路径，装在 `C:\Program Files\` 这类带空格的目录下
//!   登录时那条命令行会被拆断，起不来且没有任何提示。
//!
//! 只在设置页保存时应用，不在启动时重放（这点与 `shell_menu` 不同）：`current_exe()` 是
//! 「这一次从哪跑的」，开发时从 `target\release\` 直接起一次，就会把自启永久指到一个
//! `cargo clean` 就删掉的副本上；右键菜单没有这个问题，因为它本来就要带 `%1` 唤起当前 exe。

/// 注册表里放启动项的键（原版同款）。
#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// 启动项的值名。刻意与 Qt 版不同名，见模块头。
#[cfg(windows)]
const VALUE_NAME: &str = "LANShareRust";
/// 桌面项 / LaunchAgent 的标识，同样带上 Rust 版后缀以免与 Qt 版互相覆盖。
#[cfg(unix)]
const ITEM_NAME: &str = "lanshare-rs";

/// 打开或关闭自启。失败静默：理由同 `shell_menu::set_file_association`，写不进去顶多是
/// 开机少启动一次，不该让「保存设置」整个报错。
pub fn set_autostart(enable: bool) {
    #[cfg(windows)]
    {
        let Some(exe) = std::env::current_exe().ok() else {
            return;
        };
        apply(&run_value(&native_path(exe)), enable);
    }
    #[cfg(target_os = "macos")]
    {
        let Some(exe) = std::env::current_exe().ok() else {
            return;
        };
        apply(&plist_path(), &plist_text(&exe), enable);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let Some(exe) = std::env::current_exe().ok() else {
            return;
        };
        apply(&desktop_path(), &desktop_text(&exe), enable);
    }
}

/// `Run` 键的值：带引号的绝对路径。
#[cfg(windows)]
fn run_value(exe: &str) -> String {
    format!("\"{exe}\"")
}

/// 转成本地分隔符（原版 `QDir::toNativeSeparators`）。
#[cfg(windows)]
fn native_path(path: std::path::PathBuf) -> String {
    path.to_string_lossy().replace('/', "\\")
}

#[cfg(windows)]
fn apply(value: &str, enable: bool) {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enable {
        // `Run` 键在正常用户上一向存在，create 只是兜底；写不进去就交给静默
        if let Ok((key, _)) = hkcu.create_subkey(RUN_KEY) {
            let _ = key.set_value(VALUE_NAME, &value);
        }
        return;
    }
    // 关的时候不去 `delete_subkey`：那个键里还有别的软件的启动项。
    // 键本身都不存在说明从来没挂上，删值返回 NotFound，同样算已经关掉。
    if let Ok(key) = hkcu.open_subkey(RUN_KEY) {
        let _ = key.delete_value(VALUE_NAME);
    }
}

/// LaunchAgent 落点：`~/Library/LaunchAgents/<标识>.plist`，登录后 launchd 自动读。
#[cfg(target_os = "macos")]
fn plist_path() -> std::path::PathBuf {
    home_dir().join("Library").join("LaunchAgents").join(format!("{ITEM_NAME}.plist"))
}

/// `RunAtLoad` 就够：登录时拉起一次，不要 `KeepAlive`——那是「退出就重启」，
/// 用户从托盘退出会被 launchd 立刻拽回来。
#[cfg(target_os = "macos")]
fn plist_text(exe: &std::path::Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         <key>Label</key><string>{ITEM_NAME}</string>\n\
         <key>ProgramArguments</key><array><string>{}</string></array>\n\
         <key>RunAtLoad</key><true/>\n\
         </dict>\n\
         </plist>\n",
        exe.display()
    )
}

/// 自启桌面项落点：`$XDG_CONFIG_HOME/autostart/<标识>.desktop`，没设 XDG 就用 `~/.config`。
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("autostart").join(format!("{ITEM_NAME}.desktop"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_text(exe: &std::path::Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=LANShare\n\
         Comment=局域网文件与消息传输\n\
         Exec={}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exe.display()
    )
}

/// 写文件或删文件。父目录要先建出来：干净系统上没有 `~/.config/autostart` 这种目录。
#[cfg(unix)]
fn apply(path: &std::path::Path, text: &str, enable: bool) {
    if !enable {
        // 本来就没挂过（NotFound）就是已经关掉，不必区分
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let _ = std::fs::write(path, text);
}

/// 家目录：两个变量都问一遍，全拿不到时退回相对路径（`Config::dir` 同一口径）。
#[cfg(unix)]
fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

#[cfg(all(test, windows))]
mod tests {
    use super::{RUN_KEY, VALUE_NAME, native_path, run_value};

    /// 路径必须整体加引号：`Run` 值是按命令行拆的，`C:\Program Files\` 下不加引号起不来。
    #[test]
    fn the_run_value_wraps_the_path_in_quotes() {
        assert_eq!(run_value(r"C:\Program Files\LANShare\LANShare-RS.exe"), "\"C:\\Program Files\\LANShare\\LANShare-RS.exe\"");
    }

    #[test]
    fn mixed_separators_are_normalized_before_writing() {
        assert_eq!(native_path(std::path::PathBuf::from("D:/a b/LANShare-RS.exe")), r"D:\a b\LANShare-RS.exe");
    }

    /// 值名不能与 Qt 版重名，否则一边取消勾选会把另一边的启动项摘掉。
    #[test]
    fn the_value_name_is_scoped_to_the_rust_build() {
        assert_eq!(VALUE_NAME, "LANShareRust");
        assert_eq!(RUN_KEY, r"Software\Microsoft\Windows\CurrentVersion\Run");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{ITEM_NAME, plist_text};

    #[test]
    fn the_launch_agent_starts_once_at_login_and_does_not_restart() {
        let text = plist_text(std::path::Path::new("/Applications/LANShare-RS.app/Contents/MacOS/LANShare-RS"));
        assert!(text.contains(&format!("<string>{ITEM_NAME}</string>")));
        assert!(text.contains("RunAtLoad</key><true/>"));
        assert!(!text.contains("KeepAlive"), "带 KeepAlive 会让 launchd 在用户主动退出后立刻重拉");
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::desktop_text;

    #[test]
    fn the_autostart_entry_is_a_enabled_app_without_a_terminal() {
        let text = desktop_text(std::path::Path::new("/opt/lanshare/LANShare-RS"));
        assert!(text.contains("[Desktop Entry]"));
        assert!(text.contains("Exec=/opt/lanshare/LANShare-RS"));
        assert!(text.contains("X-GNOME-Autostart-enabled=true"));
        assert!(text.contains("Terminal=false"));
    }
}
