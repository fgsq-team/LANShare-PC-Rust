#!/usr/bin/env python3
"""生成 Windows 的两份产物：免安装的 exe（双击即用）与安装向导式 exe。

用法：
    python scripts/windows/build-windows-exe.py           # 先 cargo build --release，再打包
    python scripts/windows/build-windows-exe.py --debug   # 打包 target/debug 的产物，验证打包流程用，不必等 release

产物（都落在 dist/）：
    LANShare-RS-<版本>-windows-<架构>.exe         免安装：拷走就能双击跑，不写注册表、不建快捷方式
    LANShare-RS-<版本>-windows-<架构>-setup.exe   安装向导：装进程序目录，带开始菜单 / 桌面快捷方式 / 卸载项

安装向导那一半靠 Inno Setup 的命令行编译器 ISCC.exe，它不在仓库里，得本机装一次：
    winget install --id JRSoftware.InnoSetup -e
找不到 ISCC 时脚本照样把免安装 exe 放进 dist，再报一句怎么装 Inno——两份产物互不拖累，
装向导只是发布那一环，不该卡住「先看看能不能跑」。

没做数字签名：未签名的 exe 首次运行会被 SmartScreen 拦一下（更多信息 → 仍要运行）。要发版
就在打包之后用 signtool 对两份产物各签一次，脚本不代劳——证书是发布方的东西，不该进仓库。
"""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path
from typing import NoReturn

ROOT = Path(__file__).resolve().parents[2]
DIST = ROOT / "dist"
BIN_NAME = "LANShare-RS.exe"

# Inno Setup 的 AppId 必须每版都一样：它靠这个认「同一个程序」，换了就会在机器上并排装出
# 两份、卸载项也各留一条。随机生成一个就定死在这儿。
APP_ID = "{7C9E2F41-6B38-4D5A-9E27-1F0A8D3C5B64}"

# platform.machine() 在 Windows 上给的是 "AMD64" 这类写法，产物名统一成 Rust 那边的三元组风格。
ARCH_ALIASES = {"AMD64": "x86_64", "ARM64": "arm64", "X86": "i686"}


def fail(message: str) -> NoReturn:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def run(command: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(command, check=True, **kwargs)


def read_versions() -> tuple[str, str]:
    """版本号与 build.rs 同源：version 给文件名，version-code 只用于打印核对。

    读不到就直接失败，不退回默认值——带错版本号的安装包只会表现为「装完和界面里对不上」。
    """
    with (ROOT / "Cargo.toml").open("rb") as handle:
        manifest = tomllib.load(handle)
    package = manifest.get("package", {})
    version = package.get("version")
    if not version:
        fail("Cargo.toml 的 [package] 里没读到 version")
    code = package.get("metadata", {}).get("lanshare", {}).get("version-code")
    if not code:
        fail("Cargo.toml 的 [package.metadata.lanshare] 里没读到 version-code")
    return version, str(code)


def find_cargo() -> str:
    return os.environ.get("CARGO") or shutil.which("cargo") or str(Path.home() / ".cargo" / "bin" / "cargo")


def iscc_from_registry() -> str | None:
    """注册表里的 InstallLocation 是最可靠的落点。

    Inno Setup 装到 D:\\APP 这类非默认目录时，PATH 与 Program Files 都指不到，只有卸载项里那条
    InstallLocation 记着它真在哪。
    """
    try:
        import winreg
    except ImportError:
        return None
    uninstall = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"
    for root in (winreg.HKEY_LOCAL_MACHINE, winreg.HKEY_CURRENT_USER):
        for view in (winreg.KEY_WOW64_64KEY, winreg.KEY_WOW64_32KEY):
            try:
                key = winreg.OpenKey(root, uninstall, 0, winreg.KEY_READ | view)
            except OSError:
                continue
            index = 0
            while True:
                try:
                    name = winreg.EnumKey(key, index)
                except OSError:
                    break
                index += 1
                if "inno setup" not in name.lower():
                    continue
                try:
                    with winreg.OpenKey(key, name) as entry:
                        location = winreg.QueryValueEx(entry, "InstallLocation")[0]
                except OSError:
                    continue
                candidate = Path(location) / "ISCC.exe"
                if candidate.is_file():
                    return str(candidate)
    return None


def find_iscc() -> str | None:
    """ISCC 优先认环境变量，其次 PATH，再次注册表里的 InstallLocation，最后才是默认落点。"""
    override = os.environ.get("ISCC")
    if override:
        if not Path(override).is_file():
            fail(f"环境变量 ISCC 指到了不存在的文件：{override}")
        return override
    for name in ("iscc", "ISCC.exe"):
        found = shutil.which(name)
        if found:
            return found
    registered = iscc_from_registry()
    if registered:
        return registered
    program_files = [os.environ.get("ProgramFiles(x86)"), os.environ.get("ProgramFiles"), os.environ.get("LOCALAPPDATA")]
    for base in filter(None, program_files):
        # 免安装的 Inno 落在 LOCALAPPDATA\Programs 下，多一层。
        for tail in (Path("Inno Setup 6") / "ISCC.exe", Path("Programs") / "Inno Setup 6" / "ISCC.exe"):
            candidate = Path(base) / tail
            if candidate.is_file():
                return str(candidate)
    return None


def chinese_language_file(iscc: str) -> str | None:
    """简体中文语言包不是每个 Inno 安装都带，也不都叫同一个名字。

    6.4 之前叫 ChineseSimplified.isl，之后并成 Chinese.isl；非官方翻译在 Unofficial/ 下。
    没有就退英文界面：编译失败比界面是英文糟得多，而中文界面不是「能不能装」的必要条件。
    返回值是 .iss 里 `compiler:` 之后要写的那一截相对路径。
    """
    compiler_dir = Path(iscc).parent
    for relative in (
        Path("Languages") / "ChineseSimplified.isl",
        Path("Languages") / "Chinese.isl",
        Path("Unofficial") / "ChineseSimplified.isl",
    ):
        if (compiler_dir / relative).is_file():
            return str(relative).replace("/", "\\")
    return None


def write_iss(path: Path, *, version: str, source_exe: Path, output_base: str, language: str | None) -> None:
    # 清单里除版本号与路径外没有动态内容，所以每次由脚本现写、不落仓库——手改的一份一旦和脚本
    # 走岔，下个版本就静默用回旧的那份。
    # Inno 的 VersionInfoVersion 只收四段数字，开发版 `2.2.2-dev` 要先截掉预发布后缀。
    numeric = version.split("-", 1)[0].split("+", 1)[0]
    languages = ""
    if language:
        languages = f'\n[Languages]\nName: "chinesesimplified"; MessagesFile: "compiler:{language}"\n'
    path.write_text(
        f"""; 由 scripts/windows/build-windows-exe.py 生成，勿手改。
#define MyAppName "LANShare"
#define MyAppExeName "{BIN_NAME}"
#define MyAppVersion "{version}"
#define SourceExe "{source_exe}"
#define SetupIcon "{ROOT / 'assets' / 'win' / 'LANShare.ico'}"

[Setup]
AppId={{{APP_ID}
AppName={{#MyAppName}}
AppVersion={{#MyAppVersion}}
; 版本资源要四段数字，semver 只有三段，补一位修订号；-dev 后缀已截掉。
VersionInfoVersion={numeric}.0
VersionInfoDescription={{#MyAppName}} 安装程序
DefaultDirName={{autopf}}\\{{#MyAppName}}
DefaultGroupName={{#MyAppName}}
DisableProgramGroupPage=yes
; 每用户安装、不要 UAC：程序的数据本来就落在 %LOCALAPPDATA%\\LANShareRust，装进 Program Files
; 反倒让「设置里改保存目录」之类的写操作受权限约束。
PrivilegesRequired=lowest
ArchitecturesInstallIn64BitMode=x64
OutputDir={DIST}
OutputBaseFilename={output_base}
SetupIconFile={{#SetupIcon}}
UninstallDisplayIcon={{app}}\\{{#MyAppExeName}}
Compression=lzma2/fast
SolidCompression=yes
WizardStyle=modern
{languages}
[Tasks]
Name: "desktopicon"; Description: "{{cm:CreateDesktopIcon}}"; GroupDescription: "{{cm:AdditionalIcons}}"

[Files]
Source: "{{#SourceExe}}"; DestDir: "{{app}}"; Flags: ignoreversion

[Icons]
Name: "{{group}}\\{{#MyAppName}}"; Filename: "{{app}}\\{{#MyAppExeName}}"
Name: "{{autodesktop}}\\{{#MyAppName}}"; Filename: "{{app}}\\{{#MyAppExeName}}"; Tasks: desktopicon

[Run]
Filename: "{{app}}\\{{#MyAppExeName}}"; Description: "{{cm:LaunchProgram,{{#MyAppName}}}}"; Flags: nowait postinstall skipifsilent

; 卸载不删用户数据：聊天记录（message_v2.db）与配置都在数据目录里，安装器顺手清掉的话，
; 用户重装就找不回历史了——那种事该由程序自己给入口，不该由安装器替他决定。
""",
        # 带 BOM：ISCC 见到 BOM 才按 UTF-8 读脚本，否则按系统 ANSI 码页（中文机器上是 GBK）解码，
        # 注释与版本说明里的中文就成了乱码。
        encoding="utf-8-sig",
    )


def main() -> int:
    profile = "release"
    if len(sys.argv) > 2 or (len(sys.argv) == 2 and sys.argv[1] != "--debug"):
        fail(f"用法：{sys.argv[0]} [--debug]")
    if len(sys.argv) == 2:
        profile = "debug"

    if platform.system() != "Windows":
        fail("只能在 Windows 上打包")

    version, version_code = read_versions()
    arch = ARCH_ALIASES.get(platform.machine().upper(), platform.machine())
    cargo = find_cargo()
    # 放在构建之前校验：缺 Inno 时不必先等一遍 release 编译才知道装不了向导。
    iscc = find_iscc()

    run([cargo, "build"] + (["--release"] if profile == "release" else []))
    binary = ROOT / "target" / profile / BIN_NAME
    if not binary.is_file():
        fail(f"找不到可执行文件 {binary}")

    DIST.mkdir(exist_ok=True)

    # 一、免安装版：就是 cargo 那颗 exe 本身（图标由 build.rs 嵌好，没有伴生 DLL），改名好认版本。
    # 文件名带上九位 version-code：GitHub 更新源靠它比对新旧，见 GITHUB_RELEASE.md。
    portable = DIST / f"LANShare-RS-{version}_{version_code}-windows-{arch}.exe"
    shutil.copyfile(binary, portable)
    print(f"已生成 {portable}")

    if iscc is None:
        print("没找到 Inno Setup 的 ISCC.exe，安装向导那一半没打：装完再跑一次本脚本即可。", file=sys.stderr)
        print("  winget install --id JRSoftware.InnoSetup -e", file=sys.stderr)
        print(f"  （或手动指定：ISCC='D:/Program Files (x86)/Inno Setup 6/ISCC.exe' {sys.argv[0]}）", file=sys.stderr)
        return 1

    # 二、安装向导版。
    language = chinese_language_file(iscc)
    if language is None:
        print("这份 Inno Setup 没带简体中文语言包，安装向导会是英文界面。", file=sys.stderr)

    setup_base = f"LANShare-RS-{version}_{version_code}-windows-{arch}-setup"
    with tempfile.TemporaryDirectory(prefix="lanshare-inno-") as work:
        iss = Path(work) / "LANShare-RS.iss"
        write_iss(iss, version=version, source_exe=binary, output_base=setup_base, language=language)
        run([iscc, str(iss)], stdout=subprocess.DEVNULL)

    setup = DIST / f"{setup_base}.exe"
    if not setup.is_file():
        fail(f"ISCC 跑完了却找不到 {setup}")
    print(f"已生成 {setup}")

    for artifact in (portable, setup):
        print(f"{artifact.stat().st_size:>10}  {artifact}")
    print(f"版本号 {version}（version-code {version_code}）")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
