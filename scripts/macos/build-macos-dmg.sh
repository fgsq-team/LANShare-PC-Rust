#!/usr/bin/env bash
# 生成 macOS 安装包：把 cargo 的产物装进 LANShare-RS.app，再压成 .dmg。
#
# 用法：
#   scripts/macos/build-macos-dmg.sh           # 先 cargo build --release，再打包
#   scripts/macos/build-macos-dmg.sh --debug   # 打包 target/debug 的产物，验证打包流程用，不必等 release
#
# 产物：dist/LANShare-RS-<版本>-macos-<架构>.dmg
#
# 签名默认是 ad-hoc（`codesign -s -`）：本机双击能跑，但 ad-hoc 的指定要求是按 cdhash 认身份，
# 每次重新构建都会变，所以屏幕录制 / 摄像头授权要重新给一遍。
#
# 正式发布要同时给三样，缺一样都过不了 Gatekeeper：
#   CODESIGN_IDENTITY="Developer ID Application: …（TEAMID）"
#   NOTARY_PROFILE=<名字>    # xcrun notarytool store-credentials 存下来的那份
#     或 NOTARY_KEY=<AuthKey_xxx.p8> 配 NOTARY_KEY_ID、NOTARY_ISSUER（App Store Connect API Key）
# 给了证书才会开 hardened runtime + 时间戳 + scripts/macos/entitlements.plist；配了公证凭据就提交
# 公证并把票据钉进 dmg。Developer ID 证书得用付费开发者账号去 Apple 申请，本脚本造不出来；
# Apple Development 证书只能本机用，公证会被拒。

set -euo pipefail

PROFILE=release
case "${1:-}" in
	"") ;;
	--debug) PROFILE=debug ;;
	*) echo "用法：$0 [--debug]" >&2; exit 2 ;;
esac

[[ "$(uname -s)" == "Darwin" ]] || { echo "只能在 macOS 上打包" >&2; exit 1; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CARGO="${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}"

# 两处版本号与 build.rs 同源：`version` 给 CFBundleShortVersionString，`version-code` 给
# CFBundleVersion（App Store 之外也要求它是纯数字串）。都只认这一种写法，读不到就直接失败。
version=$(awk '
	/^\[/ { in_package = ($0 ~ /^\[package\][ \t]*$/) }
	in_package && /^[ \t]*version[ \t]*=/ { print; exit }
' "$ROOT/Cargo.toml" | sed -E 's/^[^"]*"([^"]*)".*/\1/')
[[ -n "$version" ]] || { echo "Cargo.toml 的 [package] 里没读到 version" >&2; exit 1; }

version_code=$(awk '
	/^\[/ { section = $0 }
	section ~ /^\[package\.metadata\.lanshare\][ \t]*$/ && /^[ \t]*version-code[ \t]*=/ { print; exit }
' "$ROOT/Cargo.toml" | sed -E 's/^[^=]*=[ \t]*//; s/[ \t]*#.*$//; s/"//g')
[[ -n "$version_code" ]] || { echo "Cargo.toml 的 [package.metadata.lanshare] 里没读到 version-code" >&2; exit 1; }

# 签名身份留空就是 ad-hoc；公证凭据两种给法二选一。放在构建之前校验，配置写错时不必先等一遍
# release 编译。
IDENTITY="${CODESIGN_IDENTITY:--}"
NOTARY_ARGS=()
if [[ -n "${NOTARY_PROFILE:-}" ]]; then
	NOTARY_ARGS=(--keychain-profile "$NOTARY_PROFILE")
elif [[ -n "${NOTARY_KEY:-}" ]]; then
	NOTARY_ARGS=(--key "$NOTARY_KEY" --key-id "${NOTARY_KEY_ID:?给了 NOTARY_KEY 就要给 NOTARY_KEY_ID}" --issuer "${NOTARY_ISSUER:?给了 NOTARY_KEY 就要给 NOTARY_ISSUER}")
fi

if [[ "$IDENTITY" != "-" ]]; then
	identities="$(security find-identity -v -p codesigning)"
	if ! grep -qF "$IDENTITY" <<<"$identities"; then
		echo "钥匙串里没有这个签名身份：$IDENTITY" >&2
		echo "$identities" >&2
		exit 1
	fi
	if [[ "$IDENTITY" == Apple\ Development* ]]; then
		echo "注意：Apple Development 证书只能本机用，提交公证会被 Apple 拒。" >&2
	fi
elif [[ ${#NOTARY_ARGS[@]} -gt 0 ]]; then
	echo "配了公证凭据却没给 CODESIGN_IDENTITY：ad-hoc 签名的包过不了公证。" >&2
	exit 1
fi

if [[ "$PROFILE" == release ]]; then
	"$CARGO" build --release
else
	"$CARGO" build
fi
BIN="$ROOT/target/$PROFILE/LANShare-RS"
[[ -x "$BIN" ]] || { echo "找不到可执行文件 $BIN" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/lanshare-dmg.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

APP="$WORK/stage/LANShare-RS.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/LANShare-RS"

# 图标：只有 256×256 的 app_icon.png，够不到 512 / 1024 那两档，放大补齐整套 iconset。
ICONSET="$WORK/AppIcon.iconset"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
	sips -z "$size" "$size" "$ROOT/assets/img/app_icon.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
	sips -z $((size * 2)) $((size * 2)) "$ROOT/assets/img/app_icon.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

BUNDLE_ID="com.fgsq.lanshare.rs"
# NSCameraUsageDescription 不能省：没有它，macOS 在应用碰摄像头的那一刻直接杀掉进程。
# 屏幕录制没有对应的必填键，系统按应用名弹授权框。
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>zh_CN</string>
	<key>CFBundleExecutable</key>
	<string>LANShare-RS</string>
	<key>CFBundleIdentifier</key>
	<string>$BUNDLE_ID</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>LANShare-RS</string>
	<key>CFBundleDisplayName</key>
	<string>LANShare</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version_code</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>LSMinimumSystemVersion</key>
	<string>11.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSCameraUsageDescription</key>
	<string>局域网内的网页端需要通过本机摄像头查看画面</string>
</dict>
</plist>
PLIST
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# 放在所有文件就位之后签：签名覆盖整个 bundle，后放进去的文件会把它弄失效。
if [[ "$IDENTITY" == "-" ]]; then
	codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
else
	# 公证要求 hardened runtime 与可信时间戳；hardened runtime 下摄像头必须显式给 entitlement。
	codesign --force --sign "$IDENTITY" --options runtime --timestamp \
		--entitlements "$ROOT/scripts/macos/entitlements.plist" --identifier "$BUNDLE_ID" "$APP"
	codesign --verify --strict --verbose=2 "$APP"
fi

# 拖进「应用程序」是这类 dmg 的惯例：一个 .app 加一个指向 /Applications 的软链。
ln -s /Applications "$WORK/stage/Applications"

DMG="$ROOT/dist/LANShare-RS-$version-macos-$(uname -m).dmg"
mkdir -p "$(dirname "$DMG")"
rm -f "$DMG"
hdiutil create -volname "LANShare-RS" -srcfolder "$WORK/stage" -ov -format UDZO "$DMG" >/dev/null

# 公证的是 dmg 本身：Apple 只看包里的 .app 有没有 Developer ID 签名，票据钉在 dmg 上，用户
# 离线也能过 Gatekeeper。
if [[ ${#NOTARY_ARGS[@]} -gt 0 ]]; then
	xcrun notarytool submit "$DMG" "${NOTARY_ARGS[@]}" --wait
	xcrun stapler staple "$DMG"
	xcrun stapler validate "$DMG"
elif [[ "$IDENTITY" != "-" ]]; then
	echo "没配公证凭据（NOTARY_PROFILE 或 NOTARY_KEY…），dmg 未公证：别人下载后首次打开会被 Gatekeeper 拦。" >&2
fi

echo "已生成 $DMG"
