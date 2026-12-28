# GitHub Release 发布规定（PC / Rust 版）

仓库 `fgsq-team/LANShare-PC-Rust`。本文件规定 PC 端发版时的版本编排、资产命名、Release 正文与服务端同步动作；版本号与更新判定均与安卓 `app/build.gradle`、`update/AppUpdater.java`、`update/UpdateSource.java` 对齐。

## 1. 固定字段

| 字段 | 规定 | 示例 |
|---|---|---|
| Tag | `v<version>`，`v` 前缀，与 `Cargo.toml` 的 `[package] version` 逐字一致 | `v2.2.2-dev` |
| 标题 | `LANShare-RS v<version>` | `LANShare-RS v2.2.2-dev` |
| Prerelease | 带 `-dev` 的开发版勾 `--prerelease`；正式版不勾 | 开发版加 `--prerelease` |
| 资产 | 免安装 zip（必带）+ 安装版 setup.exe（建议带）；**文件名必须带九位 version-code**，命名见第 3 节 | `LANShare-RS-2.2.2-dev_126122801-win64.zip` |
| 正文 | 中文，数字编号列表，见第 4 节 | — |

**tag 必须在版本号提交之后打**，先 `git push origin main`，再 `gh release create ... --target main`。否则 tag 写新版本、包里却是旧版本。

## 2. 版本号与 version-code

两处一起改，缺一不可：

```toml
[package]
version = "2.2.2-dev"

[package.metadata.lanshare]
version-code = 126122801
```

- `version` 是 semver 三段（开发版带 `-dev` 后缀，对应安卓的 `_dev`），供界面「关于」、查询串 `versionName`、exe 版本资源使用（`env!("CARGO_PKG_VERSION")`；`build.rs` 写 PE 版本资源时自动截去 `-dev`）。
- `version-code` 与安卓 `versionCode` 完全一致：**首位 `1` + 六位 `YYMMDD` + 两位当日构建序号**（九位，如 2026-12-28 首版 `126122801`）。同日二次发版把末两位顺延，不能重号。`src/utils/update.rs` 的 `VERSION_CODE` 与单测 `version_code_matches_android_nine_digit_layout` 会校验这个编排。
- 不能从 semver 换算，也不能退回旧的七位 `YYMM + 三位流水`：两处渠道（官方服务器与 GitHub 资产名）都按九位码比对，编排不一致就会「每次启动提示有新版」或「永远已是最新」。
- `build.rs` 读 `[package.metadata.lanshare] version-code` 注成 `LANSHARE_VERSION_CODE`；表名、键名、纯数字一处不对都会直接让构建失败，不允许静默退回默认值。

## 3. 资产命名与打包

Windows 打包脚本 `scripts/windows/build-windows-exe.py` **必须在项目根目录运行**（脚本内 `cargo build --release` 未指定 `cwd`）：

```bash
cd D:/Project/rust/LANShare-RS
python scripts/windows/build-windows-exe.py
```

`dist/` 下生成的 cargo / Inno Setup 原始产物改名后上传：

| 上传文件 | 用途 | 是否上传 GitHub |
|---|---|---|
| `LANShare-RS-<version>_<version-code>-windows-x86_64.exe` | 免安装版（cargo 产物改名） | 否，用来打 zip |
| `LANShare-RS-<version>_<version-code>-windows-x86_64-setup.exe` | Inno Setup 安装向导（需要本机装了 ISCC） | 是 |
| `LANShare-RS-<version>_<version-code>-win64.zip` | 免安装 zip，包内只有一个 `LANShare-RS.exe` | 是 |

**命名铁律**：两个上传文件的文件名里都要带上九位 `version-code`，且它是文件名中最后一段 ≥6 位纯数字（如 `126122801`）。GitHub 更新源 `parse_asset_version_code` 按此取码，只挑带码资产里码最大的那个；**文件名没写码的发布对端内不可见**，相当于发了个空公告。zip 包内条目名固定为 `LANShare-RS.exe`，不要改成带版本的文件名。

上传时把 zip 放第一个、setup.exe 放第二个；`contentType` 由 GitHub 自动识别（`application/zip` / `application/x-msdownload`），`label` 留空。**不要把 `dist/` 下的 portable exe 一并上传**。

## 4. 正文模板

延续 PC 仓库既有格式，用数字编号列表，不用 Android 那份的「## 更新内容」标题式：

```markdown
1. 新增「允许覆盖同名文件/文件夹」设置开关，开启后接收同名文件或文件夹直接覆盖，不再自动创建 xxx(1) 副本
```

- 一条一件事，动词开头，写用户能感知的变化；重要项放前面。
- 中英文之间留空格，标点用全角。
- 不用表格、代码块、脚注、任务列表。

## 5. 端内更新检查（双渠道）与服务端同步

设置页「通用 → 更新渠道」提供两档，与安卓一致，默认官方；保存设置后若渠道变了，立即按新渠道检查一次。

| 渠道 | 取值 | 来源与判据 |
|---|---|---|
| 官方渠道 | `0`（`CHANNEL_OFFICIAL`） | `GET http://lanshares.com/get_version?type=release_windows_rust&versionCode=<VERSION_CODE>&versionName=<version>`，读服务端 `versionCode` |
| GitHub 开发版 | `1`（`CHANNEL_GITHUB`） | `https://api.github.com/repos/fgsq-team/LANShare-PC-Rust/releases?per_page=20`，从安装包文件名尾段取九位 `versionCode`，取最大的那个；无强更 |

两条渠道统一折算成 `utils::update::Report`，判定与安卓 `AppUpdater.show` 对齐：

- 只认 `versionCode` 比大小，取不到就不比、也不假装比过（GitHub 侧全是旧命名资产或一条发布都没有 → 手动检查报「已是最新」）；
- 强更 = `isForceUpdate && localCode < forceUpdateMinVersion`（仅官方渠道），且仍要求远端码大于本地码；
- 普通更新 = `remoteCode > localCode && (manual || remoteCode > skipped)`，`skipped` 是用户点「不更新」记下的码，手动检测不看这道闸；
- 官方 `isdel = 1` 的行不提示；GitHub 匿名接口限流单独报「接口限流」，不混进「已是最新」。

**只发 GitHub Release，选官方渠道的用户不会收到提示**。要让官方渠道提示，发版时还必须同步生产库 `lversion` 的 `release_windows_rust` 行：

| 字段 | 要求 |
|---|---|
| `versionCode` | 九位，大于本次 exe 内嵌的 `VERSION_CODE`（如 2.2.2-dev 为 `126122801`，服务端须更高） |
| `version` | 与 `Cargo.toml` 的 `version` 一致 |
| `fileUrl` | 指向新安装包，例如 `http://fgsqw.com/release/LANShare-RS-2.2.2-dev_126122801-windows-x86_64-setup.exe?device=web&type=windows`；文件须已上传到服务器 |
| `updateContent` | 更新说明 HTML，端内会折成纯文本显示 |
| `isdel` | `0` |

官网 `src/main/resources/index.html` 的 Windows 安装版与免安装版链接也需一并替换（本地改完还要同步到线上读取的那份）。

## 6. 创建与核验命令

```bash
GH="/c/Program Files/GitHub CLI/gh.exe"
DIST="D:/Project/rust/LANShare-RS/dist"
VER="2.2.2-dev"
CODE="126122801"

"$GH" release create "v$VER" \
  "$DIST/LANShare-RS-${VER}_${CODE}-win64.zip" \
  "$DIST/LANShare-RS-${VER}_${CODE}-windows-x86_64-setup.exe" \
  -R fgsq-team/LANShare-PC-Rust --target main \
  --prerelease --title "LANShare-RS v$VER" --notes-file RELEASE_NOTES.md
```

上传后用 API 核对，不要只看仓库首页：

```bash
"$GH" release view "v$VER" -R fgsq-team/LANShare-PC-Rust --json tagName,name,isPrerelease,assets,body
"$GH" api repos/fgsq-team/LANShare-PC-Rust/git/ref/tags/"v$VER" --jq '.object.sha'
sha256sum "$DIST/LANShare-RS-${VER}_${CODE}-win64.zip" "$DIST/LANShare-RS-${VER}_${CODE}-windows-x86_64-setup.exe"
```

核验点：`assets[].name` 符合第 3 节命名且含九位码、`assets[].digest` 等于本地 `sha256sum`、tag 指向包含本次版本号提交的 commit。
