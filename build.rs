//! 构建脚本：两件事。
//!
//! 1. 把数值版本号从 `Cargo.toml` 的 `[package.metadata.lanshare]` 搬进编译期，注成
//!    `LANSHARE_VERSION_CODE`（代码那头见 `utils::update::VERSION_CODE`）。那个数放不进
//!    `version` 字段（Cargo 只收三段 semver），而 `[package.metadata]` 又是 Cargo 明确不解析的
//!    自定义区，`env!` 那类内置变量读不到它，只能这里中转。
//! 2. 仅在 Windows 下生成 exe 的 Win32 资源：LANShare 图标（资源 id 1）+ 属性页里的版本信息，
//!    让资源管理器、任务栏固定项与快捷方式显示正确的应用图标。
//!
//! 运行期的窗口标题栏 / 任务栏活动图标 / Alt-Tab 是另一条路径：由 `assets::window_icon()`
//! 在 `app.rs` 里通过 `App::icon(..)` 设置，不依赖这里。

use std::path::Path;

/// 数值版本号在清单里的那张表。表名与键名都是契约：写错任何一处，下面的扫描得**报错**，
/// 不能退回某个默认值——带错的版本号跑起来只会表现为「永远没更新」或「每次启动都提示有新版」。
const VERSION_TABLE: &str = "[package.metadata.lanshare]";
const VERSION_KEY: &str = "version-code";

fn main() {
    // `Cargo.toml` 必须挂在监视列表里：脚本只要输出过 `rerun-if-changed`，Cargo 就不再默认
    // 盯着整个包目录，那时改了数值版本号却不重跑本脚本，编出来的 exe 里还是旧值——
    // 比写错常量更难查，因为构建全程一声不吭。
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/win/LANShare.ico");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("构建脚本总能拿到清单目录");
    let manifest = Path::new(&manifest_dir).join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap_or_else(|error| panic!("读不了清单 {manifest:?}：{error}"));
    let code = version_code(&text).unwrap_or_else(|| panic!("{manifest:?} 里没读到可用的版本号，要长这样：\n{VERSION_TABLE}\n{VERSION_KEY} = 126122801（纯数字）"));
    println!("cargo:rustc-env=LANSHARE_VERSION_CODE={code}");

    #[cfg(windows)]
    embed_exe_resources(Path::new(&manifest_dir));
}

/// exe 里的图标与版本信息。
///
/// 只做两件事：按当前 `CARGO_PKG_VERSION` 生成 VERSIONINFO，再把 `assets/win/LANShare.ico`
/// 作为资源 id 1 的图标编进去。id 1 是资源管理器与快捷方式取「第一个图标」的位置，写别的
/// 编号就会在属性页看得见图标、列表里却仍是白纸。
///
/// 这里不吞错：编不出 .res 就直接 panic。2.2.0 那次构建环境里 `WindowsSdkVerBinPath` 是个
/// 相对值 `bin\`，资源编译器定位成 `bin\x64\rc.exe` 扑空，失败只落进 `cargo:warning`，
/// 结果发出去的 exe 连 `.rsrc` 段都没有——没图标没人报错，全靠事后有人盯着看才发现。
#[cfg(windows)]
fn embed_exe_resources(manifest_dir: &Path) {
    use std::process::Command;

    let icon = manifest_dir.join("assets/win/LANShare.ico");
    if !icon.exists() {
        panic!("找不到图标 {icon:?}，exe 会没有图标。");
    }
    let out_dir = std::env::var("OUT_DIR").expect("构建脚本总能拿到 OUT_DIR");
    let script = Path::new(&out_dir).join("lanshare.rc");
    let resource = Path::new(&out_dir).join("lanshare.res");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    std::fs::write(&script, resource_script(&icon, &version)).expect("写 .rc 到 OUT_DIR 不该失败");

    let compiler = find_rc_exe().unwrap_or_else(|| {
        panic!(
            "找不到 Windows SDK 的 rc.exe，无法给 exe 嵌图标。\
             用 VS 开发者命令行，或把 RC_PATH 指到 rc.exe（如 \
             C:\\Program Files (x86)\\Windows Kits\\10\\bin\\10.0.26100.0\\x64\\rc.exe）。"
        )
    });
    let output = Command::new(&compiler)
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg(&script)
        .output()
        .unwrap_or_else(|error| panic!("跑不了 {compiler:?}：{error}"));
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    if !output.status.success() || !resource.exists() || resource.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        panic!("资源编译失败（{compiler:?}）：\n{text}");
    }
    // 只挂给二进制，别把 .res 塞进 proc-macro 或测试产物的链接命令里。
    println!("cargo:rustc-link-arg-bins={}", resource.display());
}

#[cfg(windows)]
fn resource_script(icon: &Path, version: &str) -> String {
    let numeric = version.split(['-', '+']).next().unwrap_or(version);
    let parts: Vec<&str> = numeric.split('.').collect();
    let at = |i: usize| parts.get(i).copied().unwrap_or("0");
    let quadruple = format!("{},{},{},{}", at(0), at(1), at(2), at(3));
    // .rc 的字符串里反斜杠是转义符，得翻倍；图标路径是本机绝对路径，不进版本库比对。
    let icon_path = icon.display().to_string().replace('\\', "\\\\");
    format!(
        "#pragma code_page(65001)\n\
         1 VERSIONINFO\n\
         FILEVERSION {quadruple}\n\
         PRODUCTVERSION {quadruple}\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         FILESUBTYPE 0x0\n\
         FILEFLAGSMASK 0x3f\n\
         FILEFLAGS 0x0\n\
         {{\n\
         BLOCK \"StringFileInfo\"\n\
         {{\n\
         BLOCK \"000004b0\"\n\
         {{\n\
         VALUE \"FileDescription\", \"LANShare-RS\"\n\
         VALUE \"FileVersion\", \"{numeric}\"\n\
         VALUE \"ProductName\", \"LANShare-RS\"\n\
         VALUE \"ProductVersion\", \"{numeric}\"\n\
         }}\n\
         }}\n\
         BLOCK \"VarFileInfo\" {{\n\
         VALUE \"Translation\", 0x0, 0x04b0\n\
         }}\n\
         }}\n\
         1 ICON \"{icon_path}\"\n"
    )
}

/// 定位 rc.exe，逐个候选都验一遍存在性，不把「看着像」的路径交给链接器。
/// `RC_PATH` 优先（手工指定的出口），其次开发者命令行给的环境变量，最后按标准安装位置
/// 取版本号最大的那份——版本号大的头文件与图标格式支持都更全。
#[cfg(windows)]
fn find_rc_exe() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("RC_PATH") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            return Some(path);
        }
    }
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default().as_str() {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for dir in ["WindowsSdkVerBinPath", "WindowsSdkBinPath"] {
        if let Some(root) = std::env::var_os(dir) {
            let root = std::path::PathBuf::from(root);
            candidates.push(root.join(arch).join("rc.exe"));
            candidates.push(root.join("rc.exe"));
        }
    }
    let program_files = std::env::var("ProgramFiles(x86)")
        .or_else(|_| std::env::var("ProgramFiles"))
        .unwrap_or_else(|_| r"C:\Program Files (x86)".to_owned());
    let bin = std::path::Path::new(&program_files).join(r"Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(&bin) {
        let mut versions: Vec<String> = entries.flatten().filter_map(|e| e.file_name().to_str().map(str::to_owned)).collect();
        // 10.0.26100.0 这种四段号按数字位比，字典序会把 10.0.9.0 排到 10.0.10.0 后面。
        versions.sort_by(|a, b| {
            let nums = |s: &String| s.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
            nums(b).cmp(&nums(a))
        });
        for version in versions {
            candidates.push(bin.join(version).join(arch).join("rc.exe"));
        }
    }
    candidates.push(bin.join(arch).join("rc.exe"));
    candidates.into_iter().find(|path| path.exists())
}

/// 从清单里挑出数值版本号。不拉 `toml` 依赖：只要「目标表里那一个键」——认识得越宽，
/// 写错时越有可能撞上别的表里的同名键，拿到一个错的数。三种 `None` 都要让构建失败：
/// 表里没这个键、键找到了但等号后面的值不是纯数字、值是空的。
fn version_code(manifest: &str) -> Option<String> {
    let mut section = "";
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line;
            continue;
        }
        if section != VERSION_TABLE {
            continue;
        }
        // 进了目标表就只等这一个键：在下一个 `[…]` 行之前还不中就是没有，不要接着往下猜
        // 键找到了却没紧跟 `=`：形状不对，直接判失败，不往下碰运气
        let Some(rest) = line.strip_prefix(VERSION_KEY) else { continue };
        let rest = rest.trim_start().strip_prefix('=')?;
        // 值可以写成 `2611001`、`"2611001"`，后面可以跟 `#` 注释
        let value = rest.split('#').next().unwrap_or_default().trim().trim_matches('"');
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        return Some(value.to_owned());
    }
    None
}
