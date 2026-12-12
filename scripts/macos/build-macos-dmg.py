#!/usr/bin/env python3
"""生成 macOS 安装包：把 cargo 的产物装进 LANShare-RS.app，再压成 .dmg。

用法：
    python scripts/macos/build-macos-dmg.py           # 先 cargo build --release，再打包
    python scripts/macos/build-macos-dmg.py --debug   # 打包 target/debug 的产物，验证打包流程用，不必等 release

产物：dist/LANShare-RS-<版本>-macos-<架构>.dmg

签名默认是 ad-hoc（`codesign -s -`）：本机双击能跑，但 ad-hoc 的指定要求是按 cdhash 认身份，
每次重新构建都会变，所以屏幕录制 / 摄像头授权要重新给一遍。

正式发布要同时给三样，缺一样都过不了 Gatekeeper：
    CODESIGN_IDENTITY="Developer ID Application: …（TEAMID）"
    NOTARY_PROFILE=<名字>    # xcrun notarytool store-credentials 存下来的那份
      或 NOTARY_KEY=<AuthKey_xxx.p8> 配 NOTARY_KEY_ID、NOTARY_ISSUER（App Store Connect API Key）
给了证书才会开 hardened runtime + 时间戳 + scripts/macos/entitlements.plist；配了公证凭据就提交
公证并把票据钉进 dmg。Developer ID 证书得用付费开发者账号去 Apple 申请，本脚本造不出来；
Apple Development 证书只能本机用，公证会被拒。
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
BUNDLE_ID = "com.fgsq.lanshare.rs"
ENTITLEMENTS = ROOT / "scripts" / "macos" / "entitlements.plist"
ICON_SOURCE = ROOT / "assets" / "img" / "app_icon.png"

INFO_PLIST = """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>CFBundleDevelopmentRegion</key>
\t<string>zh_CN</string>
\t<key>CFBundleExecutable</key>
\t<string>LANShare-RS</string>
\t<key>CFBundleIdentifier</key>
\t<string>{bundle_id}</string>
\t<key>CFBundleInfoDictionaryVersion</key>
\t<string>6.0</string>
\t<key>CFBundleName</key>
\t<string>LANShare-RS</string>
\t<key>CFBundleDisplayName</key>
\t<string>LANShare</string>
\t<key>CFBundlePackageType</key>
\t<string>APPL</string>
\t<key>CFBundleShortVersionString</key>
\t<string>{version}</string>
\t<key>CFBundleVersion</key>
\t<string>{version_code}</string>
\t<key>CFBundleIconFile</key>
\t<string>AppIcon</string>
\t<key>LSMinimumSystemVersion</key>
\t<string>11.0</string>
\t<key>NSHighResolutionCapable</key>
\t<true/>
\t<key>NSCameraUsageDescription</key>
\t<string>局域网内的网页端需要通过本机摄像头查看画面</string>
</dict>
</plist>
"""


def fail(message: str) -> NoReturn:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def run(command: list[str], **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(command, check=True, **kwargs)


def quiet(command: list[str]) -> None:
    run(command, stdout=subprocess.DEVNULL)


def read_versions() -> tuple[str, str]:
    """两处版本号与 build.rs 同源：`version` 给 CFBundleShortVersionString，`version-code` 给
    CFBundleVersion（App Store 之外也要求它是纯数字串）。都只认这一种写法，读不到就直接失败。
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


def main() -> int:
    profile = "release"
    if len(sys.argv) > 2 or (len(sys.argv) == 2 and sys.argv[1] != "--debug"):
        fail(f"用法：{sys.argv[0]} [--debug]")
    if len(sys.argv) == 2:
        profile = "debug"

    if platform.system() != "Darwin":
        fail("只能在 macOS 上打包")

    cargo = os.environ.get("CARGO") or shutil.which("cargo") or str(Path.home() / ".cargo" / "bin" / "cargo")
    version, version_code = read_versions()

    # 签名身份留空就是 ad-hoc；公证凭据两种给法二选一。放在构建之前校验，配置写错时不必先等一遍
    # release 编译。
    identity = os.environ.get("CODESIGN_IDENTITY") or "-"
    notary_args: list[str] = []
    if os.environ.get("NOTARY_PROFILE"):
        notary_args = ["--keychain-profile", os.environ["NOTARY_PROFILE"]]
    elif os.environ.get("NOTARY_KEY"):
        key_id = os.environ.get("NOTARY_KEY_ID")
        issuer = os.environ.get("NOTARY_ISSUER")
        if not key_id or not issuer:
            fail("给了 NOTARY_KEY 就要给 NOTARY_KEY_ID 与 NOTARY_ISSUER")
        notary_args = ["--key", os.environ["NOTARY_KEY"], "--key-id", key_id, "--issuer", issuer]

    if identity != "-":
        identities = run(["security", "find-identity", "-v", "-p", "codesigning"], capture_output=True, text=True).stdout
        if identity not in identities:
            fail(f"钥匙串里没有这个签名身份：{identity}\n{identities}")
        if identity.startswith("Apple Development"):
            print("注意：Apple Development 证书只能本机用，提交公证会被 Apple 拒。", file=sys.stderr)
    elif notary_args:
        fail("配了公证凭据却没给 CODESIGN_IDENTITY：ad-hoc 签名的包过不了公证。")

    run([cargo, "build"] + (["--release"] if profile == "release" else []))
    binary = ROOT / "target" / profile / "LANShare-RS"
    if not os.access(binary, os.X_OK):
        fail(f"找不到可执行文件 {binary}")

    with tempfile.TemporaryDirectory(prefix="lanshare-dmg-") as work:
        stage = Path(work) / "stage"
        app = stage / "LANShare-RS.app"
        (app / "Contents" / "MacOS").mkdir(parents=True)
        (app / "Contents" / "Resources").mkdir(parents=True)
        shutil.copyfile(binary, app / "Contents" / "MacOS" / "LANShare-RS")
        (app / "Contents" / "MacOS" / "LANShare-RS").chmod(0o755)

        # 图标：只有 256×256 的 app_icon.png，够不到 512 / 1024 那两档，放大补齐整套 iconset。
        iconset = Path(work) / "AppIcon.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            quiet(["sips", "-z", str(size), str(size), str(ICON_SOURCE), "--out", str(iconset / f"icon_{size}x{size}.png")])
            quiet(["sips", "-z", str(size * 2), str(size * 2), str(ICON_SOURCE), "--out", str(iconset / f"icon_{size}x{size}@2x.png")])
        quiet(["iconutil", "-c", "icns", str(iconset), "-o", str(app / "Contents" / "Resources" / "AppIcon.icns")])

        # NSCameraUsageDescription 不能省：没有它，macOS 在应用碰摄像头的那一刻直接杀掉进程。
        # 屏幕录制没有对应的必填键，系统按应用名弹授权框。
        plist = app / "Contents" / "Info.plist"
        plist.write_text(INFO_PLIST.format(bundle_id=BUNDLE_ID, version=version, version_code=version_code), encoding="utf-8")
        quiet(["plutil", "-lint", str(plist)])

        # 放在所有文件就位之后签：签名覆盖整个 bundle，后放进去的文件会把它弄失效。
        if identity == "-":
            run(["codesign", "--force", "--sign", "-", "--identifier", BUNDLE_ID, str(app)])
        else:
            # 公证要求 hardened runtime 与可信时间戳；hardened runtime 下摄像头必须显式给 entitlement。
            run([
                "codesign", "--force", "--sign", identity, "--options", "runtime", "--timestamp",
                "--entitlements", str(ENTITLEMENTS), "--identifier", BUNDLE_ID, str(app),
            ])
            run(["codesign", "--verify", "--strict", "--verbose=2", str(app)])

        # 拖进「应用程序」是这类 dmg 的惯例：一个 .app 加一个指向 /Applications 的软链。
        (stage / "Applications").symlink_to("/Applications")

        dmg = DIST / f"LANShare-RS-{version}-macos-{platform.machine()}.dmg"
        DIST.mkdir(exist_ok=True)
        dmg.unlink(missing_ok=True)
        quiet(["hdiutil", "create", "-volname", "LANShare-RS", "-srcfolder", str(stage), "-ov", "-format", "UDZO", str(dmg)])

    # 公证的是 dmg 本身：Apple 只看包里的 .app 有没有 Developer ID 签名，票据钉在 dmg 上，用户
    # 离线也能过 Gatekeeper。
    if notary_args:
        run(["xcrun", "notarytool", "submit", str(dmg), *notary_args, "--wait"])
        run(["xcrun", "stapler", "staple", str(dmg)])
        run(["xcrun", "stapler", "validate", str(dmg)])
    elif identity != "-":
        print("没配公证凭据（NOTARY_PROFILE 或 NOTARY_KEY…），dmg 未公证：别人下载后首次打开会被 Gatekeeper 拦。", file=sys.stderr)

    print(f"已生成 {dmg}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
