#!/usr/bin/env python3
"""生成 Linux 的三份产物：deb、rpm、AppImage。

用法：
    python scripts/linux/build-linux-packages.py           # 先 cargo build --release，再打包
    python scripts/linux/build-linux-packages.py --debug   # 打包 target/debug 的产物，验证打包流程用，不必等 release

产物（都落在 dist/）：
    LANShare-RS-<版本>-linux-<架构>.deb        Debian / Ubuntu 系：装进 /usr，带桌面项与图标
    LANShare-RS-<版本>-linux-<架构>.rpm        Fedora / openSUSE 系：内容与 deb 一致
    LANShare-RS-<版本>-linux-<架构>.AppImage   免安装：单文件，赋可执行权限即可跑，不碰系统目录

三份共用同一棵安装树（`/usr/bin/lanshare-rs` + 桌面项 + 256×256 图标），所以 deb 与 rpm 装出来的
东西一模一样，只是包管理器不同；AppImage 是把同一棵树塞进 AppDir 再压成单文件。

三样互不拖累：缺哪个工具就只跳过那一份，其余照出——打包工具是发布那一环的事，不该卡住「先看看
能不能跑」。缺的那份会报一句怎么装。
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
BIN_NAME = "LANShare-RS"
# 装进系统的那份叫小写连字符：包名、命令名、桌面项与图标名在 Linux 上习惯这么写，
# 大写带点号的 `LANShare-RS` 只留给 cargo 产物与 dist 里的文件名。
INSTALL_NAME = "lanshare-rs"
ICON_SOURCE = ROOT / "assets" / "img" / "app_icon.png"
HOMEPAGE = "https://github.com/fgsq-team/LANShare-PC-Rust"
SUMMARY = "LANShare 的 PC 客户端"
DESCRIPTION = "同一个局域网内的电脑与手机之间互传文件、互发消息，全程不经过互联网、不依赖任何服务器。"

# Debian 的架构名和 uname -m 不是一套写法。
DEB_ARCH = {"x86_64": "amd64", "aarch64": "arm64", "i686": "i386", "armv7l": "armhf"}

DESKTOP_ENTRY = """[Desktop Entry]
Type=Application
Name=LANShare
GenericName=局域网文件与消息互传
Comment={description}
Exec={name}
Icon={name}
Terminal=false
Categories=Utility;Network;FileTransfer;
Keywords=LANShare;局域网;文件传输;消息;投屏;
"""

# 预编译二进制的 spec：不做 %build，%install 直接把摆好的安装树拷进 buildroot。
# debug_package 关掉，免得 rpmbuild 对一个没带调试信息的现成二进制报 debuginfo 缺失。
RPM_SPEC = """Name:           @@NAME@@
Version:        @@VERSION@@
Release:        1
Summary:        @@SUMMARY@@
License:        Apache-2.0
URL:            @@HOMEPAGE@@
Packager:       fgsq-team

%global debug_package %{nil}

%description
@@DESCRIPTION@@

%install
mkdir -p "%{buildroot}"
cp -a "@@STAGE@@/." "%{buildroot}/"

%files
/usr/bin/@@NAME@@
/usr/share/applications/@@NAME@@.desktop
/usr/share/icons/hicolor/256x256/apps/@@NAME@@.png
"""

TOOL_HINTS = {
    "deb": ("DPKG_DEB", ("dpkg-deb",), "sudo apt install dpkg-dev   （Debian / Ubuntu 一般自带）"),
    "rpm": ("RPMBUILD", ("rpmbuild",), "sudo apt install rpm   或   sudo dnf install rpm-build"),
    "AppImage": (
        "APPIMAGETOOL",
        ("appimagetool",),
        "从 AppImage/AppImageKit 的 Releases 下 appimagetool-<架构>.AppImage，放进 PATH 或用 APPIMAGETOOL 指过去",
    ),
}


def fail(message: str) -> NoReturn:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def run(command: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(command, check=True, **kwargs)


def read_versions() -> tuple[str, str]:
    """版本号与 build.rs 同源：version 给包名与文件名，version-code 只用于打印核对。

    读不到就直接失败，不退回默认值——带错版本号的包只会表现为「装完和界面里对不上」。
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


def find_tool(env: str, names: tuple[str, ...]) -> str | None:
    """工具优先认环境变量（方便指向刚下载的 AppImage），其次 PATH。"""
    override = os.environ.get(env)
    if override:
        if not Path(override).is_file():
            fail(f"环境变量 {env} 指到了不存在的文件：{override}")
        return override
    for name in names:
        found = shutil.which(name)
        if found:
            return found
    return None


def stage_tree(stage: Path, binary: Path) -> None:
    """把二进制、桌面项、图标摆成 /usr 下的安装树，三份包共用这一棵。"""
    executable = stage / "usr" / "bin" / INSTALL_NAME
    executable.parent.mkdir(parents=True)
    shutil.copyfile(binary, executable)
    executable.chmod(0o755)

    desktop = stage / "usr" / "share" / "applications" / f"{INSTALL_NAME}.desktop"
    desktop.parent.mkdir(parents=True)
    desktop.write_text(DESKTOP_ENTRY.format(name=INSTALL_NAME, description=DESCRIPTION), encoding="utf-8")

    icon = stage / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps" / f"{INSTALL_NAME}.png"
    icon.parent.mkdir(parents=True)
    shutil.copyfile(ICON_SOURCE, icon)


def installed_size_kb(tree: Path) -> int:
    return sum(item.stat().st_size for item in tree.rglob("*") if item.is_file()) // 1024 + 1


def build_deb(tool: str, stage: Path, work: Path, *, version: str, arch: str, output: Path) -> None:
    package = work / "deb" / f"{INSTALL_NAME}_{version}_{arch}"
    shutil.copytree(stage, package)
    control = package / "DEBIAN" / "control"
    control.parent.mkdir()
    # 不写 Depends：运行时只用到桌面系统都自带的基础库，凭印象写错一行，装的时候反而会硬失败。
    control.write_text(
        f"Package: {INSTALL_NAME}\n"
        f"Version: {version}\n"
        "Section: utils\n"
        "Priority: optional\n"
        f"Architecture: {arch}\n"
        f"Maintainer: fgsq-team <fgsq-team@users.noreply.github.com>\n"
        f"Homepage: {HOMEPAGE}\n"
        f"Installed-Size: {installed_size_kb(package)}\n"
        f"Description: {SUMMARY}\n"
        f" {DESCRIPTION}\n",
        encoding="utf-8",
    )
    run([tool, "--root-owner-group", "--build", str(package), str(output)])


def build_rpm(tool: str, stage: Path, work: Path, *, version: str, output: Path) -> None:
    topdir = work / "rpm"
    (topdir / "SPECS").mkdir(parents=True)
    spec = topdir / "SPECS" / f"{INSTALL_NAME}.spec"
    spec.write_text(
        RPM_SPEC.replace("@@NAME@@", INSTALL_NAME)
        .replace("@@VERSION@@", version)
        .replace("@@SUMMARY@@", SUMMARY)
        .replace("@@HOMEPAGE@@", HOMEPAGE)
        .replace("@@DESCRIPTION@@", DESCRIPTION)
        .replace("@@STAGE@@", str(stage)),
        encoding="utf-8",
    )
    run([tool, "-bb", "--define", f"_topdir {topdir}", str(spec)], stdout=subprocess.DEVNULL)
    built = sorted((topdir / "RPMS").rglob("*.rpm"))
    if not built:
        fail(f"rpmbuild 跑完了却找不到 rpm：{topdir / 'RPMS'}")
    shutil.move(built[0], output)


def build_appimage(tool: str, stage: Path, work: Path, *, arch: str, output: Path) -> None:
    appdir = work / "AppDir"
    shutil.copytree(stage, appdir)
    # 桌面项与图标要同时出现在 AppDir 根上：appimagetool 按 Icon= 的名字在根目录找图，找不到就拒编。
    shutil.copyfile(
        stage / "usr" / "share" / "applications" / f"{INSTALL_NAME}.desktop", appdir / f"{INSTALL_NAME}.desktop"
    )
    shutil.copyfile(ICON_SOURCE, appdir / f"{INSTALL_NAME}.png")
    (appdir / ".DirIcon").symlink_to(f"{INSTALL_NAME}.png")
    # AppRun 用 $APPDIR 而不是相对路径：AppImage 挂载点每次都不一样。
    apprun = appdir / "AppRun"
    apprun.write_text(f'#!/bin/sh\nexec "$APPDIR/usr/bin/{INSTALL_NAME}" "$@"\n', encoding="utf-8")
    apprun.chmod(0o755)
    run([tool, str(appdir), str(output)], env={**os.environ, "ARCH": arch})


def main() -> int:
    profile = "release"
    if len(sys.argv) > 2 or (len(sys.argv) == 2 and sys.argv[1] != "--debug"):
        fail(f"用法：{sys.argv[0]} [--debug]")
    if len(sys.argv) == 2:
        profile = "debug"

    if platform.system() != "Linux":
        fail("只能在 Linux 上打包")

    version, version_code = read_versions()
    machine = platform.machine()
    deb_arch = DEB_ARCH.get(machine, machine)
    cargo = find_cargo()
    # 放在构建之前校验：缺工具时不必先等一遍 release 编译才知道打不了。
    tools = {kind: find_tool(*hint[:2]) for kind, hint in TOOL_HINTS.items()}

    run([cargo, "build"] + (["--release"] if profile == "release" else []))
    binary = ROOT / "target" / profile / BIN_NAME
    if not os.access(binary, os.X_OK):
        fail(f"找不到可执行文件 {binary}")

    DIST.mkdir(exist_ok=True)
    artifacts: list[Path] = []
    skipped: list[str] = []

    with tempfile.TemporaryDirectory(prefix="lanshare-linux-") as work_dir:
        work = Path(work_dir)
        stage = work / "stage"
        stage_tree(stage, binary)

        if tools["deb"]:
            output = DIST / f"LANShare-RS-{version}-linux-{machine}.deb"
            build_deb(tools["deb"], stage, work, version=version, arch=deb_arch, output=output)
            artifacts.append(output)
        else:
            skipped.append("deb")

        if tools["rpm"]:
            output = DIST / f"LANShare-RS-{version}-linux-{machine}.rpm"
            build_rpm(tools["rpm"], stage, work, version=version, output=output)
            artifacts.append(output)
        else:
            skipped.append("rpm")

        if tools["AppImage"]:
            output = DIST / f"LANShare-RS-{version}-linux-{machine}.AppImage"
            build_appimage(tools["AppImage"], stage, work, arch=machine, output=output)
            artifacts.append(output)
        else:
            skipped.append("AppImage")

    for kind in skipped:
        env, _, hint = TOOL_HINTS[kind]
        print(f"没找到 {kind} 的打包工具，这份没出。装法：{hint}（或 {env}=<可执行文件路径>）", file=sys.stderr)
    for artifact in artifacts:
        print(f"已生成 {artifact}")
    for artifact in artifacts:
        print(f"{artifact.stat().st_size:>10}  {artifact}")
    print(f"版本号 {version}（version-code {version_code}）")
    return 1 if skipped else 0


if __name__ == "__main__":
    raise SystemExit(main())
