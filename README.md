# LANShare-RS

[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-edition%202024-orange.svg)](Cargo.toml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-green.svg)]()
[![Protocol](https://img.shields.io/badge/LANShare%20protocol-V1~V5-informational.svg)](src/lanshare/proto.rs)

**LANShare 的 PC 客户端**：同一个局域网内的电脑与手机之间互传文件、互发消息，全程不经过互联网、不依赖任何服务器。纯 Rust 实现，UI 用 [windui](https://crates.io/crates/windui) 自绘，单文件即可分发运行。

本仓库是 LANShare 在 PC 端的唯一实现，桌面端的功能演进、问题修复与发布都以这里为准。

## 界面预览

| 主窗口 | 设置 |
|:---:|:---:|
| ![LANShare-RS 主窗口](img/main-window.png) | ![LANShare-RS 设置](img/settings-window.png) |

---

## 功能特性

### 设备与传输

- **自动设备发现** — UDP 广播心跳，IPv4 与 IPv6 各一条 socket，无需手填 IP；退出前向所有在线设备广播下线
- **文件 / 文件夹传输** — TCP 传输、进度实时刷新、可中途取消；目录按遍历清单逐项推进，接收端按原目录结构落地
- **协议 V1~V5 全兼容** — 入站按首 4 字节魔数分流（`-2` = V4、`-3` = V5、其余按 V1~V3 旧式分帧），出站统一走 V5，能和老版本客户端互通
- **断点续传** — V5 支持，续传状态存在接收目录下，启动时清理过期项
- **拖拽发送** — 文件或文件夹拖进窗口即可发起；「全部设备」下先弹「选择设备发送」，指定设备时直接开传
- **剪贴板发送（Ctrl+V）** — 剪贴板里是文件时直接引用原路径发送；是截图 / 图片时落盘到缓存目录后按图片发送，并可在「选择设备」对话框里预览缩略图
- **重发与取消** — 失败的文件气泡可一键重发，进行中的传输可取消
- **发送状态持久化** — 收尾状态实时落库，重启后成功仍是成功、失败仍是失败，不会因为进程退出而丢失

### 消息与界面

- **文本消息** — `Enter` 换行、`Ctrl+Enter` 发送；可选「发到对方剪贴板」，对方系统剪贴板直接被写入
- **聊天记录持久化** — SQLite（`rusqlite` bundled，不依赖系统库）；按设备分页 + 「全部设备」合并流独立分页，顶部探针触发上翻
- **已读管理** — 单会话标已读、一键全部已读、删除单条气泡、清空当前会话或全部消息，同步清理历史库
- **内置图片预览器** — 缩放 / 适应窗口 / 原始大小 / 左右旋转 / 全屏 / 上下张切换 / 复制到剪贴板 / 另存为 / 系统程序打开；缩略图在解码线程池后台生成，不挡 UI
- **表情面板** — 点一下把字符追加到草稿末尾，同时把焦点还给输入框
- **三套配色 + 跟随系统** — 浅色 / 深色 / 祖母绿；侧栏一枚按钮循环切换，跟随系统时响应深浅色变化
- **字体可调** — 字体族与字号在设置里改，整棵树跟着重排
- **窗口自适应** — 初始尺寸与侧栏宽度按屏幕工作区算，高 DPI 下不溢出屏底
- **可选中复制** — 气泡正文、本机地址、网页地址均可拖选；另有「自由复制文本」对话框与「复制全文」按钮
- **系统托盘** — 关窗收进托盘后台常驻（这项改动要重启程序才生效）
- **单实例** — 重复启动不建新窗口，而是把已有窗口唤到前台

### 网页端

- **同一端口共存** — TCP 服务读到首 4 字节是 `GET ` / `POST` 就交给 HTTP 栈，网页与局域网传输共用 5856，不必再开一个端口
- **前端内嵌 exe** — `assets/web/` 在构建期打进二进制，运行时不落地文件
- **能力齐全** — 浏览目录、图片预览、单个文件下载、多文件 / 媒体打包 zip 下载、上传文件、给指定设备发消息，WebSocket 推送设备表与传输进度
- **令牌授权** — 新客户端要用户点「同意」才放行，也可在设置里改为免授权
- **扫码连接** — 「网页二维码」对话框画出地址二维码，下拉可在本机网卡 IPv4 与查回的公网 IPv6 之间切换
- **网页看屏幕 / 看摄像头** — 被控端授权后，网页里实时看屏幕投屏与摄像头画面（WebSocket + fMP4/H.264，屏幕采集 1080p / 30fps）；可开关声音、切换摄像头，点画面即全屏播放
- **被访问有提示** — 屏幕或摄像头被打开时，系统通知 + 主界面常驻横幅一起提示「谁在看」，横幅上可一键停止共享

### 系统集成

- **检查更新** — 启动时静默查一次、「关于」里可手动再查；更新说明在界面上折成纯文本排版，强更档位下「不更新」会变成「退出」
- **资源管理器右键菜单** — 「通过 LANShare 发送」文件与文件夹两键都写 HKCU，普通权限即可生效，开关保存后立即可用
- **设备信息展示** — 设备类型（Android / Windows / Linux / macOS / iOS）、电量与充电状态图标、未读计数
- **运行日志** — 设环境变量 `LANSHARE_TRACE` 才写盘（默认零开销），落在数据目录 `lanshare_trace.log`；panic 的 message 与 backtrace 也进同一个文件

## 软件架构

### 分层与数据流

程序按「引擎不认识界面、界面不碰 IO」切成三层，跨层只走单向事件流：

```
┌─────────────────────────────────────────────────────────────┐
│  视图层  src/views                                          │
│  侧栏 / 消息流 / 输入区 / 对话框 / 图片预览                   │
│  纯绘制：从 views::state::Ui 读状态，自身不做任何 IO          │
└──────────────────────────▲──────────────────────────────────┘
                           │ 读 Ui
┌──────────────────────────┴──────────────────────────────────┐
│  应用层  src/app                                            │
│  ChatApp（windui App）+ 消息分发 dispatch + 后台事件泵 pump   │
│  收拢 NetEvent 与 UI 消息 Msg，改 Ui、调引擎、发通知           │
└────────────▲───────────────────────────────┬────────────────┘
             │ NetEvent 事件队列              │ 命令式调用
┌────────────┴───────────────────────────────▼────────────────┐
│  引擎层  src/lanshare                                       │
│  Engine：设备表 / 配置 / 历史库 / 活动传输 / 取消标记         │
│  UDP 发现、TCP 监听、V4/V5 收发、断点续传、加密、落库         │
│  发（只往队列 push，不认识 UI）                               │
└─────────────────────────────────────────────────────────────┘
```

配套的还有一层独立的 **网页服务 `src/web`**：自研 HTTP/WebSocket 栈，与引擎一样不依赖 UI，接受 HTTP 请求、推送传输进度，并把网页端的操作转成引擎调用。

### 线程模型

所有网络与磁盘的工作都在后台线程，UI 线程只消费事件、渲染帧：

| 线程 | 职责 |
|---|---|
| UI 线程 | windui 事件循环；消费 `Msg` channel，改状态、算布局、绘制 |
| 事件泵 | 把引擎队列里的 `NetEvent` 与各后台线程的结果汇总进 `Msg` |
| UDP 发现 | 收发心跳、维护在线设备表 |
| TCP 监听 | 接连接、按首 4 字节分流给传输或 HTTP |
| 传输 worker | 每个文件传输一条，负责切块、加密、发送、进度回传、取消响应 |
| 缩略图解码 | 线程池，图片解码在后台做，解码完回一帧让对应气泡换图 |
| 剪贴板观察 | 读键态，判定 Ctrl+V 按下沿，把剪贴板内容转成待发路径 |

跨线程共享的状态一律 `Arc<Mutex<..>>` 或者干脆只走 channel；`views::state::Ui` 只属于 UI 线程，别处只能通过 `Msg` 请求修改。

### 单端口复用

文件传输、文本消息、网页 HTTP、网页 WebSocket 全部走同一个 TCP 5856。服务端读出首 4 字节后分流：是 `GET ` / `POST` 就交给 HTTP 栈，是协议魔数就交给对应版本的传输处理。部署和防火墙只需要放行一个端口。

### 关键落点

- **协议编解码**：`lanshare/proto.rs`（包头 / 包体混淆）+ `lanshare/crypto.rs`（AES-256-ECB/PKCS7、密钥派生）
- **传输收尾统一入口**：`Engine::publish_finish` —— 收发两侧的成功/失败收尾都汇聚到这里，顺手把完成态写进历史库，避免「内存里成功、重启后失败」
- **历史库**：`lanshare/db.rs`，`note_active` / `note_file` / `touch_progress` / `mark_done` 四步覆盖「发起 → 传输中 → 收尾」，`mark_done` 定点更新，不改写入时刻
- **窗口与快捷键**：`app/run.rs` 装配窗口、处理全局快捷键；`app/paste.rs` 统一剪贴板入口
- **数据模型**：`model.rs` 里的设备 / 消息 / 文件元素，UI 与引擎共用

## 项目结构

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
├── scripts/                # macOS 安装包（.app + .dmg）打包脚本
├── build.rs                # 注入数值版本号 + Windows 嵌图标
└── Cargo.toml
```

## 技术栈

| 组件 | 技术 |
|------|------|
| 语言 | Rust（edition 2024） |
| GUI 框架 | [windui](https://crates.io/crates/windui) 0.33（自绘、跨平台，自带托盘 / 文件对话框 / 剪贴板 / 快捷键） |
| 加密 | `aes` + `cipher` + `md-5`：AES-256 / ECB / PKCS7 |
| 数据库 | `rusqlite`（`bundled`，自带 SQLite，不依赖系统库） |
| 图像 | `image`（纯 Rust 解码：PNG / JPEG / GIF / WebP / BMP / TIFF） |
| 视频编码 | `openh264`（源码构建，不依赖系统 FFmpeg） |
| 屏幕 / 摄像头采集 | `xcap`（Windows Graphics Capture）、`nokhwa`（Media Foundation） |
| 二维码 | `qrcode`（只开 SVG 特性，界面按矢量画） |
| 平台 API | `windows` 0.62（Win32：网卡枚举、时区、电量、剪贴板 CF_DIB / CF_HDROP、命名互斥体） |
| HTTP / WebSocket | 自研，无框架依赖 |
| 构建 | `cargo` + `build.rs`（注入数值版本号、Windows 嵌图标） |

依赖选择上刻意保持「零系统库」：数据库、图像、压缩、网络全是 Rust 实现或源码构建，复制一个 exe 就能跑。体积也有专门控制——手写的缩放器替代通用图像缩放库、二维码只开矢量输出，都是为了压 release 体积。

## 构建与运行

### 环境要求

- **Rust** 稳定版工具链，需支持 `edition = "2024"`（1.85 以上）
- **Windows**：本项目在 `x86_64-pc-windows-msvc` 上开发与验证（需要 VS 的链接器与 Windows SDK）
- Linux / macOS 相关依赖用 `cfg` 隔离，可用但验证以 Windows 为主

### 构建

```bash
# 调试运行
cargo run

# 发布构建，产物 target/release/LANShare-RS.exe
cargo build --release
```

`build.rs` 在 Windows 上会把 `assets/win/LANShare.ico` 嵌进 exe；这一步失败只报 `cargo:warning`，不影响构建结果。

### macOS 安装包（DMG）

```bash
scripts/macos/build-macos-dmg.sh           # cargo build --release 后打成 dist/LANShare-RS-<版本>-macos-<架构>.dmg
scripts/macos/build-macos-dmg.sh --debug   # 打包 target/debug 的产物，验证打包流程用
```

脚本把可执行文件装进 `LANShare-RS.app`（`Info.plist`、由 `assets/img/app_icon.png` 生成的 `AppIcon.icns`、`NSCameraUsageDescription`），签名后连同一个指向 `/Applications` 的软链压成只读 dmg。默认是 ad-hoc 签名，本机双击可跑，但 ad-hoc 按 cdhash 认身份，每次重新构建后屏幕录制 / 摄像头授权要重新给。

正式发布要 Developer ID 证书加公证，脚本都接好了：

```bash
CODESIGN_IDENTITY="Developer ID Application: …（TEAMID）" NOTARY_PROFILE=lanshare scripts/macos/build-macos-dmg.sh
```

给了证书才会开 hardened runtime、时间戳与 [`scripts/macos/entitlements.plist`](scripts/macos/entitlements.plist)（hardened runtime 下摄像头必须显式给 entitlement，屏幕录制走 TCC 不需要）。`NOTARY_PROFILE` 是 `xcrun notarytool store-credentials` 存下来的那份凭据，也可以换成 `NOTARY_KEY` + `NOTARY_KEY_ID` + `NOTARY_ISSUER`（App Store Connect API Key）；公证通过后票据钉进 dmg。Developer ID 证书要用付费开发者账号在 Apple 申请，脚本造不出来；Apple Development 证书只能本机用，过不了公证。

### 测试

```bash
cargo test --lib
```

协议编解码、AES、ini 往返、分页、HTML 折叠、更新报文、路由表、历史库落盘等都在单元测试里（当前 288 项）。引擎与 UI 都在库里、`main.rs` 只负责拉起窗口，就是为了让这些测试不依赖图形环境。

### 版本号（发版要动的两处）

包版本走 Cargo 的 semver（`[package] version`），**数值版本号另存在自定义区**：

```toml
[package.metadata.lanshare]
version-code = 2612001   # 前四位 YYMM + 末三位流水
```

`build.rs` 把它读出来注入 `LANSHARE_VERSION_CODE`，代码那头是 `utils::update::VERSION_CODE`。这个数不能从 semver 换算（换算出来位数不够，服务端一比就会「每次启动都提示有新版」）。发版时还要请服务端把对应发布行的 `versionCode` 填得比它大，否则用户永远等不到提示。

## 使用说明

1. 两端连同一个局域网（Windows 防火墙首次运行请允许专用网络）
2. 启动后自动开始 UDP 广播发现，左侧列出在线设备；点设备即切到该会话，「全部设备」是合并流
3. 发消息：输入框写完按 `Ctrl+Enter`；发文件：点工具栏按钮选文件 / 文件夹、直接拖进窗口，或复制后在窗口里按 `Ctrl+V`
4. 收文件：默认不询问直接落盘（`accept_recv_files=true`），想先问一句就在设置里关掉「收到文件时不再询问，直接接收」；落盘目录在设置里改
5. 网页端：侧栏勾「开启网页功能」，点二维码图标扫码或复制地址，浏览器直接打开

### 剪贴板发送（Ctrl+V）

| 剪贴板内容 | 行为 |
|---|---|
| 资源管理器里复制的文件 / 文件夹 | 直接引用原路径发送，不复制副本 |
| 截图或图片（带 PNG / CF_DIB 格式） | 落盘到 `%LOCALAPPDATA%\LANShareRust\cache\images\clip-<时间戳>.png`，按图片文件发送 |
| 纯文本 | 交给输入框正常粘贴，不触发发送 |

触发后按当前标签页分流：在**「全部设备」**下弹出「选择设备发送」列表（带待发图片缩略图预览），点一行即发；在**指定设备**下直接发给该设备。输入框聚焦、窗口未聚焦时都可触发，同一次按键只发一遍。

### 快捷键

| 位置 | 按键 | 作用 |
|------|------|------|
| 主窗口 | `Ctrl+Enter` | 发送草稿 |
| 主窗口 | `Enter` | 换行（不发送） |
| 主窗口 | `Ctrl+V` | 发送剪贴板里的文件 / 图片 |
| 主窗口 | `Ctrl+L` | 光标回到设备搜索框 |
| 主窗口 | `Esc` | 收起当前遮罩面板（接收与网页授权确认不算答复，那条请求下次同步会重新摆回） |
| 图片预览 | `+` / `-` | 放大 / 缩小（滚轮同效） |
| 图片预览 | `0` / `1` | 适应窗口 / 原始大小 |
| 图片预览 | `←` `→` 或 `A` `D` | 上一张 / 下一张 |
| 图片预览 | `R` / `Shift+R` | 顺时针 / 逆时针旋转 |
| 图片预览 | `F` | 全屏切换 |
| 图片预览 | `C` / `S` / `O` | 复制到剪贴板 / 另存为 / 系统程序打开 |
| 图片预览 | `Esc` | 关闭（全屏时先退出全屏） |

### 端口与数据目录

| 用途 | 值 |
|------|------|
| UDP（设备发现） | 4573 |
| TCP（文件传输 / 消息） | 5856 |
| HTTP / WebSocket（网页端） | 与 TCP 同一个 5856，按首 4 字节分流 |
| 接收文件默认目录 | `C:/LANShare/`（非 Windows 为 `~/LANShare/`） |
| 数据目录 | Windows `%LOCALAPPDATA%\LANShareRust`、macOS `~/Library/Application Support/LANShareRust`、其余 `$XDG_DATA_HOME/LANShareRust` |
| 配置 / 历史库 | 数据目录下 `config.ini` / `message_v2.db` |
| 剪贴板图片缓存 | 数据目录下 `cache/images/`（按时间戳命名，暂不自动清理） |

### 配置项（`config.ini`）

| 键 | 默认值 | 说明 |
|------|--------|------|
| `filePath` | `C:/LANShare/` | 接收文件保存目录 |
| `userName` | 当前用户名 | 本机在局域网里的显示名 |
| `uniqueUUid` | 首次启动生成 | 设备唯一码，变了会被当成新设备 |
| `tcpPort` / `udpPort` | `5856` / `4573` | 传输与发现端口 |
| `messageKey` | 内置默认密钥的密文 | 消息文本密钥，落盘前用固定密钥 AES 加密 |
| `enc_data` | `false` | 文件数据块是否逐字节混淆 |
| `accept_recv_files` | `true` | 收到文件免确认直接接收 |
| `save_message` | `true` | 聊天记录写入 SQLite |
| `theme` | 空 = 跟随系统 | 可填 `light` / `dark` / `emerald` |
| `font_family` / `font_size` | `幼圆` / `9` | 界面字体 |
| `web_service` | `true` | 是否在 TCP 端口上接受 HTTP / WebSocket 访问 |
| `open_web_service` | `false` | 网页客户端免授权 |
| `use_internal_image_preview` | `true` | 点图片走内置预览器，关掉退回系统默认程序 |
| `hide_on_close` | `true` | 关窗收进托盘后台常驻，**改动要重启才生效** |
| `contextMenu` | `true` | 资源管理器右键菜单「通过 LANShare 发送」（文件与文件夹两键都写 HKCU，开关保存后立即生效） |
| `force_version` | `-1` | 用户在更新提示上点过「不更新」的那个数值版本 |
| `allow_same_host_test` | `false` | 放行自己发的包，方便同机开两个实例互传 |

## 已知限制

- **远程媒体控制未接** — 静音 / 恢复音量的命令字与配置项保留着，收到即忽略（`manager/udp.rs`）
- **非 Windows 平台「图片复制到剪贴板」不可用** — 那条通路是 Win32 的 `CF_DIB`，其他平台返回 `Unsupported`
- **只带 `CF_BITMAP` 的图片读不到** — 截图工具与浏览器复制都给 PNG / CF_DIB，能正常发；画图一类只给 `HBITMAP` 的程序剪贴板内容会被忽略
- **输入框聚焦且剪贴板同时含文本与文件时优先粘文本** — windui 的输入控件先处理文本粘贴，这类组合下走「直接粘文本」而非发送文件
- **「选择设备发送」是单选语义** — 点一行即发，暂不支持勾选多台定向群发
- **剪贴板图片缓存不做自动清理** — 长期使用会累积截图副本，需要时手动清 `cache/images/`
- **弹框走程序自己的遮罩面板** — 不起系统模态框，观感与主界面统一
- **只有 zip 发布物** — 更新通道里的 `fileUrl` 指向 zip；macOS 的 dmg 由 `scripts/macos/build-macos-dmg.sh` 手工出，不进更新通道

## 故障排查

- **看不到设备** — 检查两端是否同一子网、防火墙是否放行、`udpPort` 是否被改得两边不一致
- **收不到文件或网页打不开** — 两者共用 TCP 端口，`netstat -ano | findstr 5856` 看有没有监听；被别的程序占了就在设置里换端口
- **Ctrl+V 没反应** — 先确认剪贴板里确实是文件或截图（纯文本不触发发送）；仍无反应就设 `LANSHARE_TRACE=1` 重启，看日志里有没有「Ctrl+V」相关行
- **界面卡住 / 崩溃** — 设 `LANSHARE_TRACE=1` 重新启动，把数据目录下的 `lanshare_trace.log` 附上来。release 是无控制台构建，出问题的现场只在这个文件里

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
