//! 消息分发：把一条 `Msg` 打到状态机上，再把两边对齐。

use windui::core::EventCtx;

use crate::utils::pick;

use crate::app::pump::Pump;
use crate::app::update::Verdict;
use crate::app::{ChatMode, Msg};
use crate::lanshare::device::Device;
use crate::lanshare::NetEvent;
use crate::web::cast::access;

impl Pump {
    /// 一条消息的完整处理：改状态 → 对齐信号。
    pub(super) fn dispatch(&self, ctx: &mut EventCtx, message: Msg) {
        let ui = self.ui;
        match message {
            Msg::Events(events) => {
                crate::utils::trace_log::trace(&format!("dispatch Events: {}", events.len()));
                // 投屏连上之后要开窗，而开窗要 `EventCtx`：状态借用必须先结束。
                // 一次事件批里可能连着好几台（同时看多台），每台一个窗。
                let mut opened: Vec<Device> = Vec::new();
                // 转屏重开也只走同一条路：主窗开完新窗，那个旧窗自己已经在上一拍关掉了
                let mut reshaped: Vec<Device> = Vec::new();
                {
                    let mut state = self.state.borrow_mut();
                    for event in events {
                        match &event {
                            NetEvent::CastOpened { device, ok: true, .. } => opened.push(device.clone()),
                            NetEvent::CastReshape { device } => reshaped.push(device.clone()),
                            _ => {}
                        }
                        state.on_event(event);
                    }
                }
                for device in opened.iter().chain(reshaped.iter()) {
                    crate::views::cast::open(ctx, device);
                }
            }
            Msg::Select(id) => {
                self.stash_draft();
                let draft = self.state.borrow_mut().select(id);
                ui.draft.set(draft);
                ui.focus_draft.update(|count| *count += 1);
            }
            Msg::LoadOlder(id) => {
                // 顶部探针滑到顶：往前补一页。不推 reveal——翻页是往回看，不该把视口弹到底。
                // 合并模式下探针带的是哨兵会话号：按模式分流，合并流走独立全局分页。
                let mut app = self.state.borrow_mut();
                let merged = app.mode() == ChatMode::Merged;
                crate::utils::trace_log::trace(&format!("dispatch LoadOlder id={id} merged={merged}"));
                if merged {
                    app.load_older_merged();
                } else {
                    app.load_older(id);
                }
            }
            Msg::ThumbsReady(thumbs) => {
                // 回包落缓存；末尾的 `sync(true)` 重建行，`ImageCard.ready` 翻真，那一行才换上图。
                crate::assets::store_thumbs(thumbs);
            }
            Msg::Send => {
                let text = ui.draft.get();
                // 同上：写借用在取结果时就地结束，别把它拖过整个 if。
                let sent = self.state.borrow_mut().submit(&text);
                if sent {
                    ui.draft.set(String::new());
                    ui.focus_draft.update(|count| *count += 1);
                }
            }
            Msg::InsertText(text) => {
                ui.draft.update(|draft| draft.push_str(&text));
                ui.focus_draft.update(|count| *count += 1);
            }
            Msg::Clipboard(on) => self.state.borrow_mut().set_clipboard(on),
            Msg::PickFiles => self.pick_files(ctx),
            Msg::PickFolder => self.pick_folder(ctx),
            Msg::PickSavePath => self.pick_save_path(ctx),
            Msg::SavePathPicked(path) => {
                ui.f_save_path.set(path.clone());
                self.state.borrow_mut().set_save_path(&path);
            }
            Msg::SendPaths(paths) => self.state.borrow_mut().send_paths(&paths),
            Msg::PickTarget(target) => self.state.borrow_mut().pick_target(target),
            Msg::ClosePicker => self.state.borrow_mut().close_picker(),
            Msg::Cancel(id) => self.state.borrow_mut().cancel(&id),
            Msg::Resend(id) => self.state.borrow_mut().resend(&id),
            Msg::OpenFile(path) => {
                // 起外部进程看文件，放到事件栈之外去做
                if path.exists() {
                    ctx.defer_blocking(move || pick::open(&path));
                } else {
                    self.state.borrow_mut().set_notice(Some("文件不存在或已经被删除".to_owned()));
                }
            }
            Msg::OpenPath(path) => {
                // 与原版一致：文件不在就提示（explorer 对不存在的路径也会静默开错地方）
                if path.exists() {
                    ctx.defer_blocking(move || pick::reveal(&path));
                } else {
                    self.state.borrow_mut().set_notice(Some("文件不存在或已经被删除".to_owned()));
                }
            }
            Msg::FreeCopyText(text) => self.state.borrow_mut().open_free_copy(text),
            Msg::CopyFreeCopy => {
                let text = ui.free_copy_text.get();
                // 复制失败就留着对话框：关掉它用户只剩一句报错，连自己拖选着拷都没得选。
                if copy_text(ctx, &text) {
                    self.state.borrow_mut().close_free_copy();
                }
            }
            Msg::CloseFreeCopy => self.state.borrow_mut().close_free_copy(),
            Msg::PreviewImage(path) => self.open_preview(ctx, path),
            Msg::DeleteMessage(id) => self.state.borrow_mut().delete_message(id),
            Msg::MarkRead(id) => self.state.borrow_mut().mark_read(id),
            Msg::MarkAll => self.state.borrow_mut().mark_all(),
            Msg::ClearChat(id) => {
                crate::utils::trace_log::trace(&format!("dispatch ClearChat id={id}"));
                self.state.borrow_mut().clear_chat(id)
            }
            Msg::OpenClearAll => ui.clear_all_open.set(true),
            Msg::CloseClearAll => ui.clear_all_open.set(false),
            Msg::ConfirmClearAll => {
                ui.clear_all_open.set(false);
                self.state.borrow_mut().clear_all();
                ctx.toast_ok("已清空所有消息");
            }
            Msg::AskDeleteFile(id) => {
                // 路径按 id 现查：菜单项建得早，文件可能在用户点开右键之前就被改名或移走。
                let target = self.state.borrow().deletable(id);
                match target {
                    None => ctx.toast_err("这条消息没有可删除的本机文件"),
                    Some(target) => {
                        let what = if target.is_dir { "该文件夹及其中的全部内容" } else { "这个文件" };
                        ui.delete_file_id.set(id);
                        ui.delete_file_body.set(format!(
                            "{}\n{}\n\n删除后{what}会从本机消失，无法恢复；这条消息也一并删掉。\
                             只影响本机，对方设备上的那份不受影响。",
                            target.name,
                            target.path.display(),
                        ));
                        ui.delete_file_open.set(true);
                    }
                }
            }
            Msg::CloseDeleteFile => ui.delete_file_open.set(false),
            Msg::ConfirmDeleteFile => {
                let id = ui.delete_file_id.get();
                ui.delete_file_open.set(false);
                // 框开着的那段时间里这条消息可能已被清空会话带走，也可能文件已不在，
                // 所以确认时重新按 id 取一次，取不到就说实话。
                let target = self.state.borrow().deletable(id);
                match target {
                    None => ctx.toast_err("这条消息已经不在了"),
                    Some(target) => match self.state.borrow_mut().delete_message_with_file(&target, id) {
                        Ok(()) => ctx.toast_ok("已删除文件与消息"),
                        Err(error) => ctx.toast_err(error),
                    },
                }
            }
            Msg::Resolve { key, accept } => self.state.borrow_mut().resolve(key, accept),
            Msg::ResolveWebGrant { token, accept } => self.state.borrow_mut().resolve_grant(&token, accept),
            Msg::ResolveCast { key, accept, remember } => {
                self.state.borrow_mut().resolve_cast(key, accept, remember);
                ui.cast_trust.set(false);
                // 刚勾着同意的那一台要立刻出现在设置页那份名单里，不然开着设置页看是旧的
                if accept && remember {
                    ui.sync_trust();
                }
            }
            Msg::OpenTrust => {
                ui.sync_trust();
                ui.trust_open.set(true);
            }
            Msg::CloseTrust => ui.trust_open.set(false),
            // 授权表不在 `Config` 里，撤销与清空都是点一下就落盘，不等设置页那个「保存」。
            Msg::RevokeTrust(uuid) => {
                crate::lanshare::cast::trust::revoke(&uuid);
                ui.sync_trust();
                ctx.toast_ok("已撤销这台设备的免确认授权");
            }
            Msg::ClearTrust => {
                crate::lanshare::cast::trust::clear();
                ui.sync_trust();
                ctx.toast_ok("已清空全部投屏授权");
            }
            Msg::CastDevice(id) => {
                if let Some(error) = self.state.borrow_mut().dial_cast(id) {
                    ctx.toast_err(error);
                }
            }
            Msg::OpenQr => {
                self.state.borrow_mut().open_qr();
                self.spawn_v6_query();
            }
            Msg::CloseQr => self.state.borrow_mut().close_qr(),
            Msg::RefreshQr => {
                self.state.borrow_mut().refresh_qr();
                self.spawn_v6_query();
            }
            Msg::QrV6(ip) => self.state.borrow_mut().set_qr_v6(ip),
            Msg::OpenSettings => {
                self.state.borrow_mut().open_settings();
                ui.fill_form(&self.state.borrow());
                ui.settings_open.set(true);
            }
            Msg::CloseSettings => ui.settings_open.set(false),
            // 「关于」整页都是静态内容，开关只活在界面层，不进状态机。
            Msg::OpenAbout => ui.about_open.set(true),
            Msg::CloseAbout => ui.about_open.set(false),
            Msg::CheckUpdate { manual } => self.spawn_update_check(manual),
            Msg::UpdateReport { result, manual } => {
                // 写借用先在这一行结束：`report_update` 里面要读引擎配置、要改状态，出来以后这条
                // arm 还要再拿 `ctx` 弹提示。不要写成 `match self.state.borrow_mut()…`：scrutinee
                // 的临时借用会活到整条 `match` 结束（参见 `SaveSettings` 那一段的注释）。
                let verdict = self.state.borrow_mut().report_update(*result, manual);
                // 「已是最新 / 检测失败」那两句原版用的是模态框，这里走轻提示：一句话说完的
                // 事不必拦住人。要弹的新版面板则由末尾那次 `sync` 摆上来。
                match verdict {
                    Verdict::Silent => {}
                    Verdict::Latest => ctx.toast_ok("当前已是最新版本"),
                    Verdict::Failed(error) => ctx.toast_err(error),
                }
            }
            Msg::CloseUpdate => self.state.borrow_mut().close_update(),
            Msg::DeclineUpdate => self.state.borrow_mut().decline_update(),
            Msg::QuitForUpdate => {
                // 强更没有退路：先让引擎广播下线，再走和托盘那个「退出」同一条路。
                // 不用 `ctx.force_close`：那个仍然受 `hide_on_close` 约束，开着后台常驻时
                // 「退出」会变成「窗口不见了、进程还在跑」。`TrayHandle::quit` 排的是
                // `TrayOp::Quit`，平台层在它那里销毁全部窗口并**绕过那个开关**，没装托盘
                // 时照样生效（退出指令在切队列时就拿走了，不等托盘目标）。
                self.state.borrow().engine().shutdown();
                self.tray.quit();
            }
            Msg::SaveSettings => {
                // 先记下改动前的常驻开关与更新渠道：前者动了要提醒重启，后者动了要立刻按新渠道查一次。
                let prev_hide = self.state.borrow().settings().hide_on_close;
                let prev_channel = self.state.borrow().engine().config().update_channel;
                let draft = ui.read_form(&self.state.borrow());
                // `apply_settings` 的写借用必须在 `match` 之前结束：match 的 scrutinee
                // 临时值会活到整条语句结束，而成功分支里要 `apply_theme`（读借用）、
                // 失败分支里还要再 `borrow_mut`，留着不放就是 RefCell 二次借用崩溃。
                let result = {
                    let mut state = self.state.borrow_mut();
                    state.apply_settings(&draft)
                };
                match result {
                    Ok(()) => {
                        ui.settings_open.set(false);
                        self.apply_theme();
                        // 「关闭主窗口时收进托盘」靠的是 windui 两个构建期声明（见 `run`）：图标
                        // 造不出也摘不掉，开关没有 setter，改完只能重启。这一项动了就不能只说
                        // 「已保存」，否则用户对着还留在托盘区的图标猜哪儿没生效。
                        if prev_hide != draft.config.hide_on_close {
                            ctx.toast_ok("设置已保存：托盘那一项要重启程序才生效");
                        } else {
                            ctx.toast_ok("设置已保存");
                        }
                        // 对齐安卓 SettingActivity：选完「更新渠道」保存后立刻按新渠道检查一次，
                        // 不用等下次启动或去「关于」里再点。
                        if prev_channel != draft.config.update_channel {
                            self.spawn_update_check(true);
                        }
                    }
                    Err(error) => {
                        ctx.toast_err(&error);
                        self.state.borrow_mut().set_notice(Some(error));
                    }
                }
            }
            Msg::CycleTheme => {
                self.state.borrow_mut().cycle_theme();
                self.apply_theme();
            }
            Msg::SystemTheme(dark) => self.system_theme(dark),
            Msg::Refresh => self.state.borrow_mut().refresh(),
            Msg::Copy(text) => {
                copy_text(ctx, &text);
            }
            Msg::CopyFile(path) => {
                // 与「打开」同理：菜单项建得早，点下去时文件可能已被移走或删掉。
                if path.exists() {
                    copy_file(ctx, &path);
                } else {
                    ctx.toast_err("文件不存在或已经被删除");
                }
            }
            Msg::OpenAccessDetail => {
                // 明细按点开这一刻现算：横幅那份是上一次状态边界时算的，留着只会越看越旧
                let lines = access::active().detail();
                ui.access_body.set(if lines.is_empty() {
                    "现在没有设备在访问这台电脑。".to_owned()
                } else {
                    lines.join("\n")
                });
                ui.access_open.set(true);
            }
            Msg::CloseAccessDetail => ui.access_open.set(false),
            Msg::StopCast => {
                // 停在通道这一层：网页端会收到同一条 `stopped` 状态，播放器自己收摊，
                // 与它在自己页面上点「停止投屏」完全等价。
                let stopped = crate::web::cast::manager::stop_active();
                // 横幅是两条链路共用的，所以这颗按钮也是两条一起停：
                // 只掐网页那条会让人以为点了没效果。
                let direct = crate::lanshare::cast::stop_incoming();
                crate::utils::trace_log::trace(&format!("dispatch StopCast: stopped={stopped} direct={direct}"));
                if stopped == 0 && !direct {
                    ctx.toast_err("现在没有正在进行的投屏或相机共享");
                } else {
                    ctx.toast_ok("已停止共享，对方会立即断开");
                }
            }
            Msg::Notice(text) => self.state.borrow_mut().set_notice(Some(text)),
            Msg::DismissNotice => self.state.borrow_mut().set_notice(None),
        }
        // 拖放、选择框之类的动作可能悄悄改了提示条，一律同步一次
        self.sync(true);
        crate::utils::trace_log::trace("dispatch done+sync");
    }
}

/// 把文本写进剪贴板，并按**真实结果**给提示。返回是否真的写进去了。
///
/// 不用 `ctx.clipboard_set`：它只试一次 `OpenClipboard`，被别的进程占着就静默什么都不做，
/// 而调用点过去照样弹「已复制」——用户看到的就是「按钮点了没反应」。Windows 走
/// `utils::clipboard` 的重试版并把失败阶段说给用户；其余平台仍交给 windui 的跨平台实现。
fn copy_text(ctx: &mut EventCtx, text: &str) -> bool {
    match crate::utils::clipboard::set_text(text) {
        Ok(()) => {
            ctx.toast_ok("已复制到剪贴板");
            true
        }
        Err(crate::utils::clipboard::Error::Unsupported) => {
            ctx.clipboard_set(text);
            ctx.toast_ok("已复制到剪贴板");
            true
        }
        Err(error) => {
            crate::utils::trace_log::trace(&format!("复制文本失败：{error}"));
            ctx.toast_err(format!("复制失败：{error}"));
            false
        }
    }
}

/// 把文件/文件夹路径写进剪贴板（`CF_HDROP`），与 `copy_text` 一样如实播报结果。
///
/// 传的是 `std::slice::from_ref`：只复制当前这一条气泡对应的那一份，不会把同目录别的文件带出去。
fn copy_file(ctx: &mut EventCtx, path: &std::path::Path) -> bool {
    let paths = [path.to_path_buf()];
    match crate::utils::clipboard::set_files(&paths) {
        Ok(()) => {
            ctx.toast_ok("已复制文件到剪贴板");
            true
        }
        Err(error) => {
            crate::utils::trace_log::trace(&format!("复制文件失败：{error}"));
            ctx.toast_err(format!("复制失败：{error}"));
            false
        }
    }
}
