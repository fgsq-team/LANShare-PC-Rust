# LANShare-RS

[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-edition%202024-orange.svg)](Cargo.toml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-green.svg)]()
[![Protocol](https://img.shields.io/badge/LANShare%20protocol-V1~V5-informational.svg)](src/lanshare/proto.rs)

**LANShare 的 PC 客户端**：同一个局域网内的电脑与手机之间互传文件、互发消息，全程不经过互联网、不依赖任何服务器。纯 Rust 实现，UI 用 [windui](https://crates.io/crates/windui) 自绘，单文件即可分发运行。

## 界面预览

| 主窗口 | 设置 |
|:---:|:---:|
| ![LANShare-RS 主窗口](img/main-window.png) | ![LANShare-RS 设置](img/settings-window.png) |

## 功能

- **设备发现与传输** — UDP 广播自动发现设备，无需手填 IP；文件 / 文件夹拖进窗口或 `Ctrl+V` 粘贴即发，支持进度、取消、重发与断点续传
- **消息** — 文本消息、聊天记录持久化（SQLite）、已读管理、内置图片预览器
- **网页端** — 与传输共用一个端口，浏览器里浏览 / 下载 / 上传、发消息、扫码连接，也能看屏幕与摄像头
- **系统集成** — 托盘常驻、单实例、资源管理器右键发送、检查更新、三套配色与跟随系统
- **协议兼容** — V1~V5 全兼容，能和老版本客户端互通

## 目录结构

```
LANShare-RS/
├── src/
│   ├── lanshare/           # 引擎层：不认识界面
│   │   ├── mod.rs          #   Engine 中心对象、事件队列、收发调度、落库
│   │   ├── proto.rs        #   包头 / 包体编解码与混淆
│   │   ├── crypto.rs       #   AES-256-ECB/PKCS7、密钥派生、UUID
│   │   ├── config.rs       #   config.ini 读写、数据目录与缓存目录
│   │   ├── db.rs           #   聊天记录（SQLite）
│   │   ├── walk.rs         #   目录遍历与传输清单
│   │   ├── manager/        #   设备表 / UDP / TCP / 旧版协议 / 网卡与电量
│   │   └── version/        #   V4、V5 收发与断点续传
│   ├── web/                # 网页服务：HTTP/WS 栈、路由、multipart、zip、二维码、会话与令牌
│   │   └── cast/           #   网页看屏幕 / 看摄像头：采集、H.264、fMP4 封装
│   ├── app/                # 应用层：状态机、消息分发、事件泵、托盘、更新、设置、剪贴板入口
│   ├── views/              # 视图层：侧栏、消息流、输入区、对话框、图片预览
│   ├── utils/              # 剪贴板、文件选择、单实例、公网 IPv6、运行日志、更新检测
│   ├── assets.rs           # 图标 / SVG / 缩略图队列
│   ├── theme.rs            # 配色档案、尺寸 token、窗口自适应
│   └── model.rs            # 设备 / 消息 / 传输的数据模型
├── assets/                 # 图标、Material 图标集、内嵌网页前端、exe 资源
├── img/                    # README 界面截图
├── scripts/                # Windows / macOS / Linux 打包脚本
├── build.rs                # 注入数值版本号 + Windows 嵌图标
└── Cargo.toml
```

## 构建

### 环境要求

- Rust 稳定版，需支持 `edition = "2024"`（1.85 以上）
- Windows 在 `x86_64-pc-windows-msvc` 上开发与验证（需要 VS 的链接器与 Windows SDK）；Linux / macOS 的依赖用 `cfg` 隔离
- 打包脚本需要 Python 3.11 以上（读 `Cargo.toml` 用的是 `tomllib`）

### 编译

```bash
cargo run                 # 调试运行
cargo build --release     # 产物 target/release/LANShare-RS.exe
cargo test --lib          # 单元测试
```

### Windows 打包

```bash
python scripts/windows/build-windows-exe.py           # cargo build --release 后打包
python scripts/windows/build-windows-exe.py --debug   # 打包 target/debug 的产物，验证流程用
```

产物落在 `dist/`：

- `LANShare-RS-<版本>-windows-<架构>.exe` — 免安装，拷走双击即用
- `LANShare-RS-<版本>-windows-<架构>-setup.exe` — 安装向导：每用户安装、不弹 UAC，带开始菜单 / 桌面快捷方式 / 卸载项，卸载不删用户数据

安装向导那一半靠 Inno Setup 的 `ISCC.exe`，本机装一次即可：`winget install --id JRSoftware.InnoSetup -e`；找不到时脚本只出免安装版并提示。两份产物都没做数字签名，首次运行会被 SmartScreen 拦一下。

### macOS 打包

```bash
python scripts/macos/build-macos-dmg.py           # 产物 dist/LANShare-RS-<版本>-macos-<架构>.dmg
python scripts/macos/build-macos-dmg.py --debug
```

默认 ad-hoc 签名，本机双击可跑；正式发布要 Developer ID 证书与公证：

```bash
CODESIGN_IDENTITY="Developer ID Application: …（TEAMID）" NOTARY_PROFILE=lanshare python scripts/macos/build-macos-dmg.py
```

### Linux 打包

```bash
python scripts/linux/build-linux-packages.py           # cargo build --release 后打包
python scripts/linux/build-linux-packages.py --debug
```

产物落在 `dist/`：`.deb`、`.rpm`、`.AppImage` 三份，装进去或带走的都是同一套（`/usr/bin/lanshare-rs` + 桌面项 + 图标）。分别要 `dpkg-deb`、`rpmbuild`、`appimagetool`，缺哪个只跳过那一份并提示怎么装。

### 版本号

包版本走 `[package] version`；数值版本号另存在 `[package.metadata.lanshare] version-code`（前四位 YYMM + 末三位流水），由 `build.rs` 注入 `LANSHARE_VERSION_CODE`。发版时两处都要改，服务端对应发布行的 `versionCode` 也要填得比它大。

## 相关项目

- **LANShare 移动端**（Android）— [fgsq-team/LANShare](https://github.com/fgsq-team/LANShare)
- **官方网站** — [lanshares.com](http://lanshares.com)

## 问题反馈

- QQ 群：538809905
- [GitHub Issues](https://github.com/fgsq-team/LANShare-PC-Rust/issues)

## 赞助支持

如果 LANShare 对你有帮助，欢迎请作者喝杯咖啡 ☕

| 微信 | 支付宝 |
|:---:|:---:|
| ![微信打赏](assets/img/wx.png) | ![支付宝打赏](assets/img/alipay.png) |

## 许可证

本项目基于 [Apache License 2.0](LICENSE) 开源。
