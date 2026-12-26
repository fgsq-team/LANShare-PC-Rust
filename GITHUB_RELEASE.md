# GitHub Release 发布规定（PC / Rust 版）

仓库 `fgsq-team/LANShare-PC-Rust`。本文件规定 PC 端发版时的版本编排、资产命名、Release 正文与服务端同步动作。

## 1. 固定字段

| 字段 | 规定 | 示例 |
|---|---|---|
| Tag | `v<version>`，`v` 前缀，与 `Cargo.toml` 的 `[package] version` 逐字一致 | `v2.2.1` |
| 标题 | `LANShare-RS v<version>` | `LANShare-RS v2.2.1` |
| Prerelease | 历史上含 `-dev` 的 `v2.0.0-Rust-dev` 也是正式发布；PC 端默认**不勾** `--prerelease`。只有明确发测试版时才勾 | 不加 `--prerelease` |
| 资产 | 免安装 zip（必带）+ 安装版 setup.exe（建议带）；命名见第 3 节 | `LANShare-RS-v2.2.1-win64.zip` |
| 正文 | 中文，数字编号列表，见第 4 节 | — |

**tag 必须在版本号提交之后打**，先 `git push origin main`，再 `gh release create ... --target main`。否则 tag 写新版本、包里却是旧版本。

## 2. 版本号与 version-code

两处一起改，缺一不可：

```toml
[package]
version = "2.2.1"

[package.metadata.lanshare]
version-code = 2612026
```

- `version` 是 semver 三段，供界面「关于」、查询串 `versionName`、exe 版本资源使用（`env!("CARGO_PKG_VERSION")`）。
- `version-code` 是七位纯数字，编排为**前四位 `YYMM` + 末三位流水**（`src/utils/update.rs` 的 `VERSION_CODE` 与单测 `version_code_keeps_the_original_yymm_sequence_encoding` 会校验前两位年份、第 3~4 位月份、末三位 0~999）。实践中末三位取当日日号，如 2026-12-26 为 `2612026`；同日二次发版须顺延流水，不能重号。
- 不能从 `2.2.1` 换算成 `2002001` 之类的数：服务端 `release_windows_rust` 行的 `versionCode` 走的是 `YYMM + 流水` 这套编排，换算出来的数会比它小，端内永远提示「已是最新」。
- `build.rs` 读 `[package.metadata.lanshare] version-code` 注成 `LANSHARE_VERSION_CODE`；表名、键名、纯数字一处不对都会直接让构建失败，不允许静默退回默认值。

## 3. 资产命名与打包

Windows 打包脚本 `scripts/windows/build-windows-exe.py` **必须在项目根目录运行**（脚本内 `cargo build --release` 未指定 `cwd`）：

```bash
cd D:/Project/rust/LANShare-RS
python scripts/windows/build-windows-exe.py
```

`dist/` 下生成：

| 文件 | 用途 | 是否上传 GitHub |
|---|---|---|
| `LANShare-RS-<version>-windows-x86_64.exe` | 免安装版（cargo 产物改名） | 否，用来打 zip |
| `LANShare-RS-<version>-windows-x86_64-setup.exe` | Inno Setup 安装向导（需要本机装了 ISCC） | 是 |
| `LANShare-RS-v<version>-win64.zip` | 免安装 zip，包内只有一个 `LANShare-RS.exe`（由上面的 portable exe 改名） | 是 |

zip 由脚本外的步骤生成，沿用 `ZipFile(..., ZIP_DEFLATED)`，包内条目名固定为 `LANShare-RS.exe`，不要改成带版本的文件名——与 `v2.2.0` 及以前保持一致。

上传时把 zip 放第一个、setup.exe 放第二个；`contentType` 由 GitHub 自动识别（`application/zip` / `application/x-msdownload`），`label` 留空。**不要把 `dist/` 下的 portable exe 一并上传**。

## 4. 正文模板

延续 PC 仓库既有格式，用数字编号列表，不用 Android 那份的「## 更新内容」标题式：

```markdown
1. 新增「允许覆盖同名文件/文件夹」设置开关，开启后接收同名文件或文件夹直接覆盖，不再自动创建 xxx(1) 副本
```

- 一条一件事，动词开头，写用户能感知的变化；重要项放前面。
- 中英文之间留空格，标点用全角。
- 不用表格、代码块、脚注、任务列表。

## 5. 端内更新检查与服务端同步（关键）

**PC 端内检查更新不消费 GitHub Releases**。它请求的是版本服务器（`src/utils/update.rs`）：

```text
GET http://lanshares.com/get_version?type=release_windows_rust&versionCode=<VERSION_CODE>&versionName=<version>
```

`decide()` 的判据：

- `isdel = 1` 的行不提示；
- 强更 = `isForceUpdate && localCode < forceUpdateMinVersion`；
- 普通更新 = `remoteCode > localCode && (manual || remoteCode > skipped)`，其中 `skipped` 是用户点过「不更新」记下的码，手动检测不受这道闸限制。

因此**只发 GitHub Release，端内不会弹更新窗**。要让端内提示，发版时还必须同步生产库 `lversion` 的 `release_windows_rust` 行：

| 字段 | 要求 |
|---|---|
| `versionCode` | 大于本次 exe 内嵌的 `VERSION_CODE`（如 2.2.1 为 `2612026`，服务端须更高） |
| `version` | 与 `Cargo.toml` 的 `version` 一致 |
| `fileUrl` | 指向新安装包，例如 `http://fgsqw.com/release/LANShare-RS-2.2.1-windows-x86_64-setup.exe?device=web&type=windows`；文件须已上传到服务器 |
| `updateContent` | 更新说明 HTML，端内会折成纯文本显示 |
| `isdel` | `0` |

官网 `src/main/resources/index.html` 的 Windows 安装版与免安装版链接也需一并替换（本地改完还要同步到线上读取的那份）。

## 6. 创建与核验命令

```bash
GH="/c/Program Files/GitHub CLI/gh.exe"
DIST="D:/Project/rust/LANShare-RS/dist"

"$GH" release create v2.2.1 \
  "$DIST/LANShare-RS-v2.2.1-win64.zip" \
  "$DIST/LANShare-RS-2.2.1-windows-x86_64-setup.exe" \
  -R fgsq-team/LANShare-PC-Rust --target main \
  --title "LANShare-RS v2.2.1" --notes-file RELEASE_NOTES.md
```

上传后用 API 核对，不要只看仓库首页：

```bash
"$GH" release view v2.2.1 -R fgsq-team/LANShare-PC-Rust --json tagName,name,isPrerelease,assets,body
"$GH" api repos/fgsq-team/LANShare-PC-Rust/git/ref/tags/v2.2.1 --jq '.object.sha'
sha256sum "$DIST/LANShare-RS-v2.2.1-win64.zip" "$DIST/LANShare-RS-2.2.1-windows-x86_64-setup.exe"
```

核验点：`assets[].name` 符合第 3 节命名、`assets[].digest` 等于本地 `sha256sum`、tag 指向包含本次版本号提交的 commit。
