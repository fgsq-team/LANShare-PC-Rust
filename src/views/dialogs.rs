//! 对话框：接收确认、网页授权、二维码、自由复制、选设备发送、设置、清空所有消息、访问明细、关于与更新提示。
//!
//! 这些都挂在根元素的 `stack` 上：[`Element::dialog`] 的遮罩是撑满整窗的，
//! 放进线性容器会跟着挤一排的位置。面板必须自带底色，否则空白处会穿透遮罩。

use windui::prelude::*;

use crate::app::Msg;
use crate::assets;
use crate::theme;
use crate::theme::Skin;
use super::state::{PickRow, PickThumb, TrustRow, Ui};
use super::{caption, device_avatar, paragraph};

/// 选择器里预览缩略图的边长。
///
/// 比消息区那 160 的图小得多：对话框总宽 380、面板左右各留 24，正文只剩 332，
/// 4 张 64 的图连间距一共 280，排得下且看得出来是哪张。
const PICK_THUMB: i32 = 64;

/// 接收确认：列出待发文件与总大小。拒绝时引擎会回 `1103`。
///
/// 只给「接收 / 拒绝」两个出口：按 ESC 顶多把遮罩收起，状态机里那条请求还在，
/// 下一次同步会把它重新摆回来，不会被误当成拒绝。
pub fn offer(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let key = ui.offer_key;
    Element::dialog(
        ui.offer_open,
        Element::col()
            .width(460)
            .padding(24)
            .spacing(14)
            .bg_role(Role::Surface)
            .corner(theme::RADIUS_CARD * 2.0)
            .child(
                Element::label(ui.offer_title)
                    .font_size(theme::FONT_TITLE)
                    .font_weight(600)
                    .fg_role(Role::Text)
                    .width_match(),
            )
            .child(
                Element::scroll()
                    .width_match()
                    .max_height(240)
                    .child(Element::label(ui.offer_body).font_size(theme::FONT_META).fg_role(Role::TextSubtle).line_height(1.6)),
            )
            .child(
                Element::row()
                    .width_match()
                    .spacing(8)
                    .child(Element::flex_spacer())
                    .child(press("拒绝", false, false, key, tx))
                    .child(press("接收", true, true, key, tx)),
            ),
    )
}

/// 对话框底部的「接收 / 拒绝」按钮。`key` 在点击时现取：对话框节点只建一次，
/// 而待确认请求的号是一条一条换的。
fn press(label: &str, accept: bool, primary: bool, key: Signal<u64>, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    let mut button = Element::button(label.to_owned()).height(38);
    if !primary {
        button = button.intent(Intent::Neutral);
    }
    button.on_click(move |_| {
        let _ = sender.send(Msg::Resolve { key: key.get(), accept });
    })
}

/// V5 直连投屏确认：对方（另一台 LANShare）想看你这台电脑的屏幕。
///
/// 与文件接收框同样只给两个出口，按 ESC 不算答复——请求还挂在 `cast` 那边，
/// 下一次同步会重新摆回来，90 秒没人点才由引擎自动拒绝。
///
/// 勾选行照安卓 `ScreenCastControlRequestActivity`：只有对端给了稳定标识（uuid 非空）才画，
/// 拿不到身份就宁可下次再问一遍；默认不勾，勾选与「同意」同时生效才写白名单。
pub fn cast_offer(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let key = ui.cast_key;
    let remember = ui.cast_trust;
    Element::dialog(
        ui.cast_open,
        Element::col()
            .width(460)
            .padding(24)
            .spacing(14)
            .bg_role(Role::Surface)
            .corner(theme::RADIUS_CARD * 2.0)
            .child(
                Element::label(ui.cast_title)
                    .font_size(theme::FONT_TITLE)
                    .font_weight(600)
                    .fg_role(Role::Text)
                    .width_match(),
            )
            .child(
                Element::scroll()
                    .width_match()
                    .max_height(200)
                    .child(Element::label(ui.cast_body).font_size(theme::FONT_META).fg_role(Role::TextSubtle).line_height(1.6)),
            )
            .child(Element::checkbox("以后自动允许这台设备", remember).width_match().visible_signal(ui.cast_can_trust))
            .child(
                paragraph("勾上后 30 天内这台设备再请求就不再询问；随时可在「设置 → 安全 → 已允许的投屏设备」里撤销。")
                    .width_match()
                    .visible_signal(ui.cast_can_trust),
            )
            .child(
                Element::row()
                    .width_match()
                    .spacing(8)
                    .child(Element::flex_spacer())
                    .child(cast_press("拒绝", false, false, key, remember, tx))
                    .child(cast_press("同意投屏并控制", true, true, key, remember, tx)),
            ),
    )
}

/// 投屏框的「同意 / 拒绝」：带回的是 `cast` 的请求号，与文件接收的 `key` 两码事。
/// 勾选与 `key` 同理都在点击时现取（节点只建一次），拒绝那一路由 `panels::resolve_cast`
/// 把 `remember` 丢掉。
fn cast_press(label: &str, accept: bool, primary: bool, key: Signal<u64>, remember: Signal<bool>, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    let mut button = Element::button(label.to_owned()).height(38);
    if !primary {
        button = button.intent(Intent::Neutral);
    }
    button.on_click(move |_| {
        let _ = sender.send(Msg::ResolveCast { key: key.get(), accept, remember: remember.get() });
    })
}

/// 网页客户端授权：对应原版 `LANShareWindow::newWebClient()`。默认「不同意」，
/// 而且按 ESC 把遮罩收起来不算答案：那条请求还在队列里，下一次同步会重新摆回来。
pub fn grant(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let token = ui.grant_token;
    Element::dialog(
        ui.grant_open,
        Element::col()
            .width(460)
            .padding(24)
            .spacing(14)
            .bg_role(Role::Surface)
            .corner(theme::RADIUS_CARD * 2.0)
            .child(
                Element::label("有新的客户端访问")
                    .font_size(theme::FONT_TITLE)
                    .font_weight(600)
                    .fg_role(Role::Text)
                    .width_match(),
            )
            .child(
                Element::label(ui.grant_body)
                    .font_size(theme::FONT_META)
                    .fg_role(Role::TextSubtle)
                    .line_height(1.6)
                    .width_match(),
            )
            .child(
                Element::row()
                    .width_match()
                    .spacing(8)
                    .child(Element::flex_spacer())
                    .child(grant_press("不同意", false, token, tx))
                    .child(grant_press("同意", true, token, tx)),
            ),
    )
}

/// 授权框底下的「同意 / 不同意」。令牌在点击时现取：对话框节点只建一次，
/// 而排队的问题是一条一条换的。
fn grant_press(label: &str, accept: bool, token: Signal<String>, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    let mut button = Element::button(label.to_owned()).height(38);
    if !accept {
        button = button.intent(Intent::Neutral);
    }
    button.on_click(move |_| {
        let _ = sender.send(Msg::ResolveWebGrant { token: token.get(), accept });
    })
}

/// 网页二维码：对应原版 `WebUrlQRDialog`。网卡下拉、那张码、底下的地址行，
/// 加「刷新 / 关闭」两个按钮。
pub fn qr(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.qr_open,
        "网页二维码",
        360,
        move |_| {
            let _ = close_tx.send(Msg::CloseQr);
        },
        qr_body(ui),
        qr_footer(tx),
    )
}

/// 二维码对话框正文：一句说明 → 网卡选择（多网卡才显）→ 居中的白底二维码与地址 → 未开启时的提醒。
///
/// 重点放在那张码上：把图与地址居中成一块，周围用留白拉开；单一网卡时不再摆一行下拉。
fn qr_body(ui: &Ui) -> Element {
    let side = crate::web::qr::DIALOG_SIDE as i32;
    // 图与那句失败文案叠在同一格里，换网卡时不会跳一下
    let shown = ui.qr_error.map(|error| error.is_empty());
    let hidden = ui.qr_error.map(|error| !error.is_empty());
    let image = ui.qr_svg.map(|svg| vec![svg.clone()]);
    // 只有一块网卡时那行下拉属于噪音，藏掉；多网卡才需要选。
    let multi = ui.qr_ips.map(|ips| ips.len() > 1);
    // 网页服务未勾选时码照样出，但在地址底下提醒一句（不进地址，地址才能整段复制）。
    let web_off = ui.web_service.map(|on| !on);
    // 地址用富文本：拖选高亮 + Ctrl+C，与侧栏那两块一致。
    let url = ui.qr_url.map(|text| RichDoc::new().para(text.clone()));
    Element::col()
        .width_match()
        .spacing(14)
        .child(
            Element::label("用手机相机或浏览器扫描下方二维码，即可打开电脑上的 LANShare 网页版。")
                .font_size(theme::FONT_META)
                .fg_role(Role::TextMuted)
                .line_height(1.55)
                .text_align(Align::Center)
                .width_match(),
        )
        .child(
            Element::field("网卡", Element::dropdown_signal(ui.qr_ips, ui.qr_index).weight(1.0))
                .visible_signal(multi),
        )
        // 居中一块：白底卡片托二维码（深浅主题都保证码落在亮底上、扫得出），底下是地址与提醒。
        .child(
            Element::col()
                .width_match()
                .cross(Align::Center)
                .spacing(10)
                .child(
                    Element::col()
                        .padding(12)
                        .bg(Color::WHITE)
                        .border_role(Role::Border, 1)
                        .corner(theme::RADIUS_CARD)
                        .child(
                            Element::stack()
                                .width(side)
                                .height(side)
                                // `target_width=None`：拿 SVG 自己的 240 当逻辑尺寸，按实际物理尺寸光栅，
                                // 高 DPI 下不会多一次重采样——二维码的模块边不直就会扫不出来
                                .child(
                                    Element::host_signal(image, move |svg: String| {
                                        Element::image_svg(svg.as_bytes(), None).size(side, side)
                                    })
                                    .visible_signal(shown),
                                )
                                .child(
                                    Element::label(ui.qr_error)
                                        .font_size(theme::FONT_META)
                                        .fg_role(Role::TextMuted)
                                        .text_align(Align::Center)
                                        .width(side)
                                        .height(side)
                                        .visible_signal(hidden),
                                ),
                        ),
                )
                .child(
                    Element::rich_signal(url)
                        .font_size(theme::FONT_SMALL)
                        .fg_role(Role::TextSubtle),
                )
                .child(
                    Element::label("未开启网页功能，请先在主页勾选“开启网页功能”后再扫码访问。")
                        .font_size(theme::FONT_META)
                        .fg_role(Role::Warning)
                        .text_align(Align::Center)
                        .line_height(1.5)
                        .width_match()
                        .visible_signal(web_off),
                ),
        )
}

/// 二维码对话框底栏。
fn qr_footer(tx: &Sender<Msg>) -> Element {
    let refresh = tx.clone();
    let close = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("刷新")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    let _ = refresh.send(Msg::RefreshQr);
                }),
        )
        .child(
            Element::button("关闭")
                .height(38)
                .on_click(move |_| {
                    let _ = close.send(Msg::CloseQr);
                }),
        )
}

/// 自由复制文本：对应原版 `CopyableTextDialog`。只读多行输入框（可拖选、Ctrl+A/Ctrl+C），
/// 底下一枚「复制全部文本」，复制后提示并关掉。
pub fn free_copy(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.free_copy_open,
        "自由复制文本",
        460,
        move |_| {
            let _ = close_tx.send(Msg::CloseFreeCopy);
        },
        Element::text_input(ui.free_copy_text, "")
            .multiline()
            .wrap(true)
            .read_only()
            .width_match()
            .height(240),
        free_copy_footer(tx),
    )
}

/// 自由复制对话框底栏：只有一枚「复制全部文本」，与原版一致；关闭走标题栏的 ×。
fn free_copy_footer(tx: &Sender<Msg>) -> Element {
    let copy = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("复制全部文本")
                .height(38)
                .on_click(move |_| {
                    let _ = copy.send(Msg::CopyFreeCopy);
                }),
        )
}

/// 合并（全部设备）模式下选完文件后弹出的「选择设备发送」：首行「全部设备」= 群发，
/// 其余一台在线设备一行。点一行就发出去并关掉，与原版 `DeviceSelecter` 的
/// 「itemClicked -> callback + close」一致；按 × 或「取消」则这批文件一个都不发。
pub fn picker(ui: &Ui, tx: &Sender<Msg>, skin: Skin) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.pick_open,
        "选择设备发送",
        380,
        move |_| {
            let _ = close_tx.send(Msg::ClosePicker);
        },
        picker_body(ui, tx, skin),
        picker_footer(tx),
    )
}

/// 选择器正文：顶上那句待发清单、待发图片的预览条，底下一排可点的设备行。
///
/// 行表用键控列表：设备上下线会改行集，但开着对话框期间大多数同步一行都没变，
/// `put` 比过值就不会重建。
///
/// 预览条单挂一个 `host_signal`：`dialog_panel` 的正文是建树那一刻就定下来的静态子树，
/// 不绑信号的内容不会因为「解码完成」而自行重画。绑上去的信号里除了路径还带着就绪态，
/// 值一变，这一排才整排重建并换上图（`PickThumb` 的注释里有完整理由）。
fn picker_body(ui: &Ui, tx: &Sender<Msg>, skin: Skin) -> Element {
    let sender = tx.clone();
    // `host_signal` 的容器是竖排 `col().fill()`，一个数据项占一行；这里要的是横着的
    // 一排，于是把整批缩略图当成「一项」交给它，由 `thumb_row` 自己排。
    let thumbs = ui.pick_thumbs.map(|list| vec![list.clone()]);
    let has_thumbs = ui.pick_thumbs.map(|list| !list.is_empty());
    Element::col()
        .width_match()
        .spacing(10)
        .child(
            Element::label(ui.pick_files)
                .font_size(theme::FONT_META)
                .fg_role(Role::TextMuted)
                .line_height(1.5)
                .width_match(),
        )
        // 尺寸必须写死在 `host_signal` 上：它内部是 `col().fill()`，不给定高度就会
        // Match 到对话框剩余高度。没有待发图片时整排不可见，不留一行空白。
        .child(
            Element::host_signal(thumbs, |list: Vec<PickThumb>| thumb_row(&list))
                .width_match()
                .height(PICK_THUMB)
                .visible_signal(has_thumbs),
        )
        // 行键就是点击要带回的目标，「全部设备」那行是 `None`，与任何会话号都不重号。
        // `list_signal` 自带 `fill`，再罩一层 `scroll` 会是双滚动条，直接给它定个上限。
        .child(
            Element::list_signal(ui.pick_rows, |row| row.target, move |row| pick_row(row, &sender, skin))
                .width_match()
                .max_height(300),
        )
}

/// 一排待发图片的预览，最多 4 格。
///
/// 解码任务在行构建时投：本行只挂着 `host_signal`，数据（含就绪态）不变就不重建，
/// 所以既不会每次同步都白投一轮，也不会漏掉新出现的那张图。没就绪（或解不出来）的那格
/// 画同尺寸的圆角深色块，等回包落地、这一排重建后再换上图。
fn thumb_row(list: &[PickThumb]) -> Element {
    let mut row = Element::row().width_match().height(PICK_THUMB).spacing(8);
    for thumb in list {
        if !thumb.ready {
            assets::queue_thumb(&thumb.path, PICK_THUMB);
        }
        row = row.child(match assets::thumbnail_element(&thumb.path, PICK_THUMB) {
            Some(image) => image,
            None => Element::stack()
                .size(PICK_THUMB, PICK_THUMB)
                .corner(theme::THUMB_RADIUS)
                .bg(theme::IMAGE_HOLD_BG),
        });
    }
    row
}

/// 一行目标设备。
fn pick_row(row: PickRow, tx: &Sender<Msg>, skin: Skin) -> Element {
    // 目标在建行时就算好了，闭包只带这个值：对话框节点只建一次，而行表会换。
    let target = row.target;
    let click_tx = tx.clone();
    Element::row()
        .width_match()
        .padding_edges(Insets::new(8, 6, 8, 6))
        .spacing(10)
        .cross(Align::Center)
        .corner(theme::RADIUS_CARD)
        .clickable()
        .on_click(move |_| {
            let _ = click_tx.send(Msg::PickTarget(target));
        })
        .child(match row.mode {
            Some(mode) => device_avatar(mode, theme::AVATAR_SIZE, false, true, skin),
            None => all_avatar(skin),
        })
        .child(
            Element::col()
                .weight(1.0)
                .spacing(2)
                .child(
                    Element::label(row.name)
                        .font_size(theme::FONT_BODY)
                        .font_weight(600)
                        .fg_role(Role::Text)
                        .max_lines(1)
                        .truncate(Truncate::End),
                )
                .child(caption(row.subtitle)),
        )
}

/// 首行「全部设备」的行首图块：与设备头像同尺寸的淡主色圆底 + `groups`（多人）矢量图标。
fn all_avatar(skin: Skin) -> Element {
    let size = theme::AVATAR_SIZE;
    let icon = size * theme::AVATAR_ICON / theme::AVATAR_SIZE;
    Element::stack()
        .size(size, size)
        .child(Element::leaf().fill().bg(skin.avatar_bg()).corner(size as f32 / 2.0))
        .child(assets::md_icon("groups", skin.icon_tint(), icon).align(Align::Center))
}

/// 选择器底栏：只有「取消」。发与不发全看有没有点中一行，与原版一样不设「确定」。
fn picker_footer(tx: &Sender<Msg>) -> Element {
    let cancel = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("取消")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    let _ = cancel.send(Msg::ClosePicker);
                }),
        )
}

/// 设置对话框：保存目录、设备名、端口、传输开关、外观、消息密钥。
pub fn settings(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.settings_open,
        "设置",
        560,
        move |_| {
            let _ = close_tx.send(Msg::CloseSettings);
        },
        settings_body(ui, tx),
        settings_footer(tx),
    )
}

/// 清空所有消息的确认框：关闭与 ESC 只收起面板，只有明确点「确认清空」才执行。
pub fn clear_all(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.clear_all_open,
        "清空所有消息",
        420,
        move |_| {
            let _ = close_tx.send(Msg::CloseClearAll);
        },
        Element::col()
            .width_match()
            .spacing(12)
            .child(
                Element::label("将清空全部设备的聊天记录和本地历史消息，清空后无法恢复。正在进行的文件传输也会取消；已经接收或发送的文件不会被删除。")
                    .font_size(theme::FONT_META)
                    .fg_role(Role::TextSubtle)
                    .line_height(1.6)
                    .width_match(),
            ),
        clear_all_footer(tx),
    )
}

fn clear_all_footer(tx: &Sender<Msg>) -> Element {
    let cancel = tx.clone();
    let confirm = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("取消")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    let _ = cancel.send(Msg::CloseClearAll);
                }),
        )
        .child(
            Element::button("确认清空")
                .height(38)
                .intent(Intent::Danger)
                .on_click(move |_| {
                    let _ = confirm.send(Msg::ConfirmClearAll);
                }),
        )
}

/// 点访问横幅展开的「是谁在这台电脑上」：一条通道一行，写清是谁、走的网页还是直连、
/// 已经持续多久。这里是纯只读，唯一的动作出口仍是横幅右侧那颗「停止共享」——
/// 框里再放一颗停止按钮，等于给同一个决定做两套入口，反而说不清哪颗才是真的。
pub fn access_detail(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.access_open,
        "谁在访问这台电脑",
        460,
        move |_| {
            let _ = close_tx.send(Msg::CloseAccessDetail);
        },
        Element::col()
            .width_match()
            .spacing(12)
            .child(
                Element::label(ui.access_body)
                    .font_size(theme::FONT_META)
                    .fg_role(Role::TextSubtle)
                    .line_height(1.7)
                    .width_match(),
            )
            .child(caption("不想继续被访问：点横幅右侧「停止共享」立即断掉所有通道。")),
        access_detail_footer(tx),
    )
}

fn access_detail_footer(tx: &Sender<Msg>) -> Element {
    let close = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("关闭")
                .height(38)
                .on_click(move |_| {
                    let _ = close.send(Msg::CloseAccessDetail);
                }),
        )
}

/// 「删除文件」确认框：正文里写清要删掉的是哪个路径、会有什么后果。按 × 与 ESC
/// 只收起面板，只有明确点「确认删除」才动磁盘。
pub fn delete_file(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.delete_file_open,
        "删除文件",
        460,
        move |_| {
            let _ = close_tx.send(Msg::CloseDeleteFile);
        },
        Element::col()
            .width_match()
            .spacing(12)
            .child(
                Element::label(ui.delete_file_body)
                    .font_size(theme::FONT_META)
                    .fg_role(Role::TextSubtle)
                    .line_height(1.6)
                    .width_match(),
            ),
        delete_file_footer(tx),
    )
}

fn delete_file_footer(tx: &Sender<Msg>) -> Element {
    let cancel = tx.clone();
    let confirm = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("取消")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    let _ = cancel.send(Msg::CloseDeleteFile);
                }),
        )
        .child(
            Element::button("确认删除")
                .height(38)
                .intent(Intent::Danger)
                .on_click(move |_| {
                    let _ = confirm.send(Msg::ConfirmDeleteFile);
                }),
        )
}

/// 设置页 → 安全 → 「已允许的投屏设备」：同意投屏时勾过「以后自动允许这台设备」的对端。
///
/// 与安卓 `SettingActivity.showCastTrustDialog` 同一件事，只是那边是一列可点的对话框、
/// 这边每行右侧给一颗「解除」——PC 上点一下行不等于要撤销，按钮才说得清。
/// 撤销与清空都是即点即落盘，不走设置页的「保存」（这份名单不在 `Config` 里）。
pub fn trust_list(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    let sender = tx.clone();
    let none = ui.trust_rows.map(|rows| rows.is_empty());
    Element::dialog_panel(
        ui.trust_open,
        "已允许的投屏设备",
        460,
        move |_| {
            let _ = close_tx.send(Msg::CloseTrust);
        },
        Element::col()
            .width_match()
            .spacing(10)
            .child(paragraph("这些设备再请求投屏与控制时不再弹确认，30 天后自动失效。"))
            .child(caption("暂无已允许的设备").width_match().visible_signal(none))
            // 行键就是设备码，撤销要带回的也是它。`list_signal` 自带 `fill`，定个上限免得长名单把面板顶出窗。
            .child(
                Element::list_signal(ui.trust_rows, |row| row.uuid.clone(), move |row| trust_row(row, &sender))
                    .width_match()
                    .max_height(300),
            ),
        trust_footer(tx),
    )
}

fn trust_row(row: TrustRow, tx: &Sender<Msg>) -> Element {
    // 目标在建行时就算好：面板节点只建一次，而名单会随撤销缩短。
    let uuid = row.uuid;
    let sender = tx.clone();
    Element::row()
        .width_match()
        .padding_edges(Insets::new(8, 6, 8, 6))
        .spacing(10)
        .cross(Align::Center)
        .corner(theme::RADIUS_CARD)
        .border_role(Role::Border, 1)
        .child(
            Element::col()
                .weight(1.0)
                .spacing(2)
                .child(
                    Element::label(row.name)
                        .font_size(theme::FONT_BODY)
                        .font_weight(600)
                        .fg_role(Role::Text)
                        .max_lines(1)
                        .truncate(Truncate::End),
                )
                .child(caption(row.subtitle)),
        )
        .child(
            Element::button("解除")
                .height(32)
                .intent(Intent::Danger)
                .on_click(move |_| {
                    let _ = sender.send(Msg::RevokeTrust(uuid.clone()));
                }),
        )
}

fn trust_footer(tx: &Sender<Msg>) -> Element {
    let clear = tx.clone();
    let close = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(
            Element::button("清空全部授权")
                .height(38)
                .intent(Intent::Danger)
                .on_click(move |_| {
                    let _ = clear.send(Msg::ClearTrust);
                }),
        )
        .child(Element::flex_spacer())
        .child(
            Element::button("关闭")
                .height(38)
                .on_click(move |_| {
                    let _ = close.send(Msg::CloseTrust);
                }),
        )
}

/// 对话框正文：按 tab 分类，一个 tab 一屏。
///
/// 原版 `Setting.ui` 用的就是 `QTabWidget`（基本设置 / 功能设置），这版此前把它压成了
/// 一节一节的长滚列表，找个开关全靠翻。分组名与安卓设置首页同序（通用 / 网络与传输 /
/// 外观 / 安全），两端对得上；那条长说明也拆到各自 tab 里，不再一句讲完四种开关。
///
/// 高度定死而不是沿用 `max_height`：切 tab 时面板不跳大小，且 `tabs_frame` 里标签条与
/// 内容区靠 `weight` 瓜分主轴，得先有一个确定高度。这个数是拿主窗最小高 620
/// （`app::run` 的 `min_size`）反推的：扣掉标题行、上下留白与底栏后仍留得住。
fn settings_body(ui: &Ui, tx: &Sender<Msg>) -> Element {
    Element::tabs(
        ui.settings_tab,
        vec![
            (
                "通用",
                settings_page(vec![
                    save_path_row(ui, tx),
                    field_text("设备名", ui.f_client_name, "局域网上显示的名字", false),
                    Element::checkbox("关闭主窗口时收进系统托盘（后台运行）", ui.f_hide_on_close).width_match(),
                    Element::checkbox("开机时自动启动（当前用户登录后）", ui.f_autostart).width_match(),
                    Element::checkbox("在资源管理器右键菜单加「通过LANShare发送」", ui.f_context_menu).width_match(),
                    Element::checkbox("保存聊天记录", ui.f_save_message).width_match(),
                    caption("收进系统托盘要重启程序才生效：托盘图标与关窗行为在启动时就定下了。开机自启挂在当前用户的启动项里，换安装位置后重新保存一次才会跟到新路径。")
                        .width_match(),
                    section("更新渠道"),
                    // 两档顺序与安卓设置页 `update_channel_*` 一一对应（0/1），保存后立即按新渠道检查一次。
                    Element::segmented(vec!["官方渠道", "GitHub 开发版"], ui.f_update_channel).width_match(),
                    caption("正式版从官方服务器检查；开发版从 GitHub 的发布列表检查，只认安装包文件名里的版本号。")
                        .width_match(),
                ]),
            ),
            (
                "网络与传输",
                settings_page(vec![
                    section("网络"),
                    field_text("TCP 端口", ui.f_tcp, "5856", true),
                    field_text("UDP 端口", ui.f_udp, "4573", true),
                    // 三档顺序与取值和安卓设置里那个单选对话框一一对应（0/1/2）。
                    // 标签单独占一行：三段文字照安卓 strings.xml 原文，最长那段十几个字，
                    // 和左侧标签列同排时 `Element::field` 的剩余宽度装不下，右缘会被裁掉。
                    // 分段控件是等分已分到宽度的，吃满整幅才刚好。
                    Element::col()
                        .width_match()
                        .spacing(6)
                        .child(Element::label("设备搜索模式".to_owned()))
                        .child(Element::segmented(vec!["仅 UDP 广播", "仅 mDNS", "混合（UDP + mDNS）"], ui.f_discovery_mode).width_match()),
                    caption("UDP 兼容性最好且承载局域网消息；仅 mDNS 上下线更及时但会停用 UDP 消息；混合两者兼顾（推荐）。").width_match(),
                    Element::checkbox("开启网页服务（浏览器局域网直接访问本机文件）", ui.f_web_service).width_match(),
                    Element::checkbox("免授权开放网页服务（不再弹确认框）", ui.f_open_web_service).width_match(),
                    caption("改端口要重启程序才生效；网页服务复用 TCP 端口，勾上立刻生效；搜索模式切完立刻重排两条通道并清空在线列表，由新通道重新发现。")
                        .width_match(),
                    section("传输"),
                    Element::checkbox("给文件数据块逐字节混淆", ui.f_enc_data).width_match(),
                    Element::checkbox("收到文件时不再询问，直接接收", ui.f_accept_recv).width_match(),
                    Element::checkbox("允许覆盖同名文件/文件夹", ui.f_overwrite_existing).width_match(),
                    Element::checkbox("允许与本机重复测试（不跳过自己发的包）", ui.f_same_host).width_match(),
                ]),
            ),
            (
                "外观",
                settings_page(vec![
                    field_text("字体", ui.f_font_family, "留空用内置字体", false),
                    field_text("字号", ui.f_font_size, "9", true),
                    // 四档与 `ThemePref::index` 一一对应：祖母绿是显式选的配色，不进「跟随系统」。
                    Element::field("主题", Element::segmented(vec!["跟随系统", "浅色", "深色", "祖母绿"], ui.f_theme)),
                    Element::checkbox("使用内置预览器打开图片", ui.f_internal_preview).width_match(),
                ]),
            ),
            (
                "安全",
                settings_page(vec![
                    field_text("消息密钥", ui.f_message_key, "用于消息文本的 AES 密钥", false),
                    caption("消息密钥换了要和对方一致，否则读不出正文。").width_match(),
                    trust_entry(ui, tx),
                    caption("同意投屏时勾选「以后自动允许这台设备」的对端记在这里，30 天后自动失效；撤销立即生效，不必点保存。").width_match(),
                ]),
            ),
        ],
    )
    .height(424)
}

/// 设置里的一页：整页可滚，右侧让出 12px 给滑动条，否则正文输入框的右边框会被它盖住。
/// 页高由外层 tab 区定死，所以这里不再设 `max_height`。
fn settings_page(rows: Vec<Element>) -> Element {
    Element::scroll()
        .width_match()
        .padding_edges(Insets::new(0, 0, 12, 0))
        .child(Element::col().width_match().spacing(8).children(rows))
}

/// 底栏：保存与取消。
fn settings_footer(tx: &Sender<Msg>) -> Element {
    let save = tx.clone();
    let cancel = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(
            Element::button("取消")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    let _ = cancel.send(Msg::CloseSettings);
                }),
        )
        .child(
            Element::button("保存")
                .height(38)
                .on_click(move |_| {
                    let _ = save.send(Msg::SaveSettings);
                }),
        )
}

/// 分组小标题。
fn section(title: &str) -> Element {
    Element::label(title.to_owned())
        .font_size(theme::FONT_META)
        .font_weight(600)
        .fg_role(Role::TextSubtle)
        .width_match()
        .margin_edges(Insets::new(0, 8, 0, 0))
}

/// 一行「标签 + 文本框」。`numeric` 只放行数字，端口与字号用。
///
/// 控件用 `weight` 而不是 `width_match`：`field` 那一行里标签已经占定一列，
/// 剩下的宽度得按权重分配，`width_match` 会拿整个父宽去量，把同行的其他控件顶出去。
fn field_text(label: &str, text: Signal<String>, placeholder: &str, numeric: bool) -> Element {
    let mut input = Element::text_input(text, placeholder.to_owned()).weight(1.0);
    if numeric {
        input = input.numeric();
    }
    Element::field(label.to_owned(), input)
}

/// 设置里「已允许的投屏设备」那一行：计数 + 「管理…」。名单不进 `Config`（见
/// [`crate::lanshare::cast::trust`] 的注释），所以这行不参与「保存」，点开就是当前磁盘上的那份。
fn trust_entry(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    Element::field(
        "已允许的投屏设备",
        Element::row()
            .weight(1.0)
            .spacing(8)
            .cross(Align::Center)
            .child(Element::label(ui.trust_label).weight(1.0).font_size(theme::FONT_META).fg_role(Role::TextMuted))
            .child(
                Element::button("管理…")
                    .height(32)
                    .intent(Intent::Neutral)
                    .on_click(move |_| {
                        let _ = sender.send(Msg::OpenTrust);
                    }),
            ),
    )
}

/// 保存目录一行：输入框 + 原生文件夹选择按钮。
///
/// 那一排用 `weight(1.0)` 而非 `width_match()`：`field` 已经把标签定成一列，
/// 按父宽去量会让输入框吃掉整列，把「浏览…」顶到面板外面去。
fn save_path_row(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    Element::field(
        "保存目录",
        Element::row()
            .weight(1.0)
            .spacing(8)
            .child(Element::text_input(ui.f_save_path, "收到的文件存到这里").weight(1.0))
            .child(
                Element::button("📂 浏览…")
                    .intent(Intent::Neutral)
                    .on_click(move |_| {
                        let _ = sender.send(Msg::PickSavePath);
                    }),
            ),
    )
}

// ————————————————————— 关于 —————————————————————

/// 原版 `about.ui` 底部那一排链接的地址。GitHub 指到 Rust 线自己的仓库
/// （`LANShare-PC-Rust`），而不是原版那套 Qt 代码。
const SITE_URL: &str = "http://lanshares.com";
/// QQ 群入群链接，与原版同一个（`qm.qq.com` 的二维码邀请串）。
const QQ_GROUP_URL: &str = "https://qm.qq.com/cgi-bin/qm/qr?k=J1R2CxT5897sZbGKAkpFB1HhDSkJl_Me&jump_from=webapi&authKey=+Z8FGpnK5z+NTeAIVrtvki9vgQ58VO07bHtDpo6ahWG9Wu4WqY7m2mae516k3HIH";
/// 本仓库主页。
const GITHUB_URL: &str = "https://github.com/fgsq-team/LANShare-PC-Rust";

// 检查更新按设置页选的渠道走：官方 `GET http://lanshares.com/get_version`（type=release_windows_rust）
// 或 GitHub `api.github.com/repos/fgsq-team/LANShare-PC-Rust/releases`，两边都只认九位 versionCode；
// 请求与判定都在 `utils::update` 里，与安卓 UpdateSource / AppUpdater 对齐。

/// 版本号那一行。原版是 `"V" + LANSHARE_VERSION_NAME` 那个另写的常量，这里直接取包版本，
/// 只留 `Cargo.toml` 一处真值（exe 的版本资源也是它）。
fn version_text() -> String {
    format!("V{}", env!("CARGO_PKG_VERSION"))
}

/// 关于：对应原版 `About`（`about.ui`）。图标、版本号、捐赠一句、两枚捐赠码、版权两行，
/// 底栏一排链接。宽度取原版 `setFixedSize(384, 350)` 的那个 384。
///
/// 与原版两处不一样：原版是模态子窗口、这里是遮罩面板（本程序只有一棵 windui 元素树）；
/// 原版那个「检查更新」是个 `QPushButton`，这里跟其他三项一样是链接样式，发一条消息出去查。
pub fn about(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.about_open,
        "关于",
        384,
        move |_| {
            let _ = close_tx.send(Msg::CloseAbout);
        },
        about_body(),
        about_footer(tx),
    )
}

/// 正文：自上而下与 `about.ui` 里那几个 `horizontalLayoutWidget` 同序，整列居中。
fn about_body() -> Element {
    Element::col()
        .width_match()
        .spacing(12)
        .cross(Align::Center)
        .child(Element::image_bytes(assets::APP_ICON).size(48, 48).corner(10.0))
        .child(
            Element::label(version_text())
                .font_size(theme::FONT_BODY)
                .font_weight(600)
                .fg_role(Role::Text),
        )
        // 原版给这行硬刷了 `#FF5722` 加粗，走主题的警示档而不是定色：深色下照样看得清。
        .child(
            Element::label("感谢您的捐赠支持！")
                .font_size(theme::FONT_META)
                .font_weight(600)
                .fg_role(Role::Warning),
        )
        .children([donate_column("微信", assets::DONATE_WECHAT), donate_column("支付宝", assets::DONATE_ALIPAY)])
        .child(copyright_line("Copyright © 2021-2025 By FGSQ"))
        .child(copyright_line("All Rights Reserved"))
}

/// 一枚捐赠码：图 + 底下那行名字，对应原版 `wechatQRCode` / `wechatLabel` 那一组。
///
/// 两枚并排靠外层 `col` 的 `cross(Align::Center)` 居中，尺寸照原版的 100×100。
fn donate_column(name: &str, picture: &'static [u8]) -> Element {
    Element::col()
        .spacing(4)
        .cross(Align::Center)
        .child(
            Element::image_bytes(picture)
                .size(100, 100)
                .corner(theme::RADIUS_CARD)
                .border_role(Role::Border, 1),
        )
        .child(Element::label(name.to_owned()).font_size(theme::FONT_META).fg_role(Role::TextSubtle))
}

/// 版权那两行，与原版同样是次要文字。
fn copyright_line(text: &str) -> Element {
    Element::label(text.to_owned()).font_size(theme::FONT_META).fg_role(Role::TextMuted)
}

/// 底栏的链接行：`官网 | QQ群 | GitHub | 检查更新`。两头各垫一个 `flex_spacer` 让它居中，
/// 而不是像设置那样把按钮推到右边。
fn about_footer(tx: &Sender<Msg>) -> Element {
    Element::row()
        .width_match()
        .spacing(6)
        .cross(Align::Center)
        .child(Element::flex_spacer())
        .child(about_link("官网", SITE_URL))
        .child(link_separator())
        .child(about_link("QQ群", QQ_GROUP_URL))
        .child(link_separator())
        .child(about_link("GitHub", GITHUB_URL))
        .child(link_separator())
        .child(check_update_link(tx))
        .child(Element::flex_spacer())
}

/// 一枚链接：`Element::link` 自带链接色、下划线与手型光标，点击由 windui 交系统默认
/// 浏览器（`EventCtx::open_url`），不需要这里起进程、也不发一条消息。
fn about_link(text: &str, url: &str) -> Element {
    Element::link(text.to_owned()).font_size(theme::FONT_META).url(url.to_owned())
}

/// 「检查更新」长得和前三个一样，行为不一样：它不开浏览器，而是发一条消息去后台查
/// （查回什么由 `dialogs::update` 那个面板说）。`Element::link` 的 `on_click` 优先于 `url`，
/// 所以这里不写 `.url()`，点了不会出现「既开浏览器又发消息」的双重动作。
///
/// `manual: true`：用户主动问的，要实话——没新版也得报一句。
fn check_update_link(tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    Element::link("检查更新".to_owned())
        .font_size(theme::FONT_META)
        .on_click(move |_| {
            let _ = sender.send(Msg::CheckUpdate { manual: true });
        })
}

/// 链接之间那道竖线。原版是普通 `QLabel` 写的 `" | "`，这里压成弱化色免得抢链接的分量。
fn link_separator() -> Element {
    Element::label(" | ").font_size(theme::FONT_META).fg_role(Role::TextMuted)
}

// ————————————————————— 更新提示 —————————————————————

/// 更新提示：对应原版 `UpdateChecker::handleReply` 里那个 `QMessageBox`。标题是
/// 「有新版本更新: <版本名>」，正文是服务端那段更新说明（可拖选，也能整段拷走），底栏
/// 「不更新 / 复制全文 / 打开下载链接」；强更时左边那一枚换成「退出」——原版那条路也没有
/// 退路，记下「已拒过」同样没用。
///
/// 与原版三处不一样：原版是系统模态框、这里是遮罩面板（本程序只有一棵 windui 元素树）；
/// 那段说明在 Qt 里是 HTML 直接排版，这里显的是折出来的纯文本；「已是最新 / 检测失败」
/// 那两句走轻提示而不是这个面板。
pub fn update(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let close_tx = tx.clone();
    Element::dialog_panel(
        ui.update_open,
        ui.update_title,
        460,
        move |_| {
            // 按 × 与按 ESC 都只算「先不看」，不等于「不更新」：不记那一版，下次照样提。
            let _ = close_tx.send(Msg::CloseUpdate);
        },
        update_body(ui),
        update_footer(ui, tx),
    )
}

/// 正文：那段说明可以很长（服务端存的是整页 HTML，折过来还有几十行），给一个定高的框，
/// 多的内容由控件自己滚，面板不至于被顶到窗外。
///
/// 用只读多行输入框而不是 `rich`，是为了拖选能住：富文本控件只要布局缓存 miss 就连带
/// 清选区（windui `rich::ensure_layout`），而 `width_match` 套在 `scroll` 里恰好是它最容易
/// miss 的形状——竖向滚动条让 measure 与 paint 拿到不同的具体宽度，于是每帧交替重排；
/// 拖动靠 pointer 事件逐帧重新高亮所以看得见，一松手下一帧就没了（实际反馈如此）。
/// 只读输入框的选区不依赖那个缓存键，自带滚动、`wrap`、拖选与 Ctrl+A/Ctrl+C，与
/// 「自由复制文本」同一款控件、同一口径。
fn update_body(ui: &Ui) -> Element {
    Element::text_input(ui.update_body, "")
        .multiline()
        .wrap(true)
        .read_only()
        .width_match()
        .height(300)
}

/// 底栏：「不更新」与「打开下载链接」，强更时前者换成「退出」。两枚都常挂在树上、按
/// `update_force` 决定谁可见——省得为一档开关来回重建子树。中间那枚「复制全文」不带开关，
/// 因为正文里那些链接能不能拷走与强不强更无关。
fn update_footer(ui: &Ui, tx: &Sender<Msg>) -> Element {
    let force = ui.update_force;
    let url = ui.update_url;
    let body = ui.update_body;
    let download_tx = tx.clone();
    let copy_tx = tx.clone();
    Element::row()
        .width_match()
        .spacing(8)
        .child(Element::flex_spacer())
        .child(update_press("不更新", Msg::DeclineUpdate, tx).visible_signal(force.map(|force| !*force)))
        .child(update_press("退出", Msg::QuitForUpdate, tx).visible_signal(force.map(|force| *force)))
        .child(
            Element::button("复制全文")
                .height(38)
                .intent(Intent::Neutral)
                .on_click(move |_| {
                    // 同样按下时现取：对话框节点只建一次，每次提示的是不同版本。空正文不发消息，
                    // 否则会得到一句「已复制到剪贴板」而剪贴板里其实没东西。
                    let text = body.get();
                    if !text.is_empty() {
                        let _ = copy_tx.send(Msg::Copy(text));
                    }
                }),
        )
        .child(
            Element::button("打开下载链接")
                .height(38)
                .on_click(move |ctx| {
                    // 地址点击时现取：对话框节点只建一次，而每次提示的是不同版本。
                    // 空地址不去叫浏览器（服务端那一行偶尔真没填下载地址），但提示照样收掉——
                    // 说明正文里通常还列着镜像地址。
                    let link = url.get();
                    if !link.is_empty() {
                        ctx.open_url(&link);
                    }
                    let _ = download_tx.send(Msg::CloseUpdate);
                }),
        )
}

/// 底栏那两枚只需发一条消息的按钮：面板由状态机的下一次同步收掉。都是次要档，
/// 主操作让给右边的「打开下载链接」，与原版的默认按钮一致。
fn update_press(label: &str, action: Msg, tx: &Sender<Msg>) -> Element {
    let sender = tx.clone();
    Element::button(label.to_owned()).height(38).intent(Intent::Neutral).on_click(move |_| {
        let _ = sender.send(action.clone());
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 版本行只能跟着包版本：原版那种另写一份常量的做法，迟早和 `Cargo.toml`、
    /// 以及 exe 里的版本资源对不上。
    #[test]
    fn version_text_follows_the_package_version() {
        assert_eq!(version_text(), format!("V{}", env!("CARGO_PKG_VERSION")));
    }

    /// 三处链接得是完整绝对地址：QQ 群那条一长串参数，复制时漏个 `&` 后面的就断了，
    /// 而断掉的链接点开会落到一个报错页，肉眼在界面上看不出来。
    #[test]
    fn about_links_are_complete_absolute_urls() {
        for url in [SITE_URL, QQ_GROUP_URL, GITHUB_URL] {
            // 割出主机名那一段：没有它就只能断定「开头像个协议」，测不出域名写坏了。
            let (scheme, rest) = url.split_once("://").unwrap_or_else(|| panic!("链接不是绝对地址：{url}"));
            assert!(matches!(scheme, "http" | "https"), "链接协议不对：{url}");
            let host = rest.split('/').next().unwrap_or_default();
            assert!(!host.is_empty() && host.contains('.'), "链接少了域名：{url}");
        }
        assert!(QQ_GROUP_URL.contains("&jump_from=webapi&authKey="), "QQ 群链接的参数字符串被截断了");
    }

    /// 两枚捐赠码要能走通运行期那条真正的路：`Element::image_bytes` → windui 自己的解码器
    /// 注册表。那里只内置 PNG 与 SVG，递 JPEG 进去会得到 `UnsupportedFormat`、画面上就是一块
    /// 空白——所以故意不用 `image` crate 自己解：那条路解得开 JPEG，恰好把问题掩盖掉。
    #[test]
    fn donation_pictures_decode_through_windui() {
        for (name, bytes) in [("wx.png", assets::DONATE_WECHAT), ("alipay.png", assets::DONATE_ALIPAY)] {
            let picture =
                Image::from_bytes(bytes).unwrap_or_else(|error| panic!("{name} 过不了 windui 解码：{error}"));
            assert!(picture.width() >= 100 && picture.height() >= 100, "{name} 分辨率太低，拉到 100×100 会糊");
        }
    }
}
