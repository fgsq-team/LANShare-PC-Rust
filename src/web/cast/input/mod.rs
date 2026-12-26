//! 网页端 → 本机的鼠标键盘注入，对应 Android 端 `TouchController` 的手势注入。
//!
//! 两端共用同一套线协议（`WSCmd.js` 的 15~23）和同一个网页，但**输入模型不一样**：
//! 安卓上没有光标，网页指针必须拼成触摸轨迹才能生效，滚轮得折成滑动手势、右键得折成
//! 长按；PC 有原生光标和原生键鼠，网页的鼠标事件本来就一一对应，不该再套那层折算。
//! 这个差别由 `/initConfig` 的 `input` 字段告诉网页端（`"touch"` / `"cursor"`），网页
//! 据此在 `lanshareStream.js`（触屏）和 `lanshareCursor.js`（光标）两个组件之间分流。
//!
//! 落到服务端的区别只有滚轮单位和 17 号的 `via` 字段：22 号是「滚了零点几屏」（触屏折算），
//! 23 号是「滚轮像素」（原生），两者符号约定一致（正 = 向上/向右）。`btn` 则是同一套键位号：
//! 0 左、1 中、2 右、3 后退、4 前进。带 `via:"touch"` 的 17 号先试真触摸注入（手机端选了
//! 「触摸映射」）：Windows 走 `InjectTouchInput`，Linux 走 mutter RemoteDesktop 的虚拟触摸屏
//! （`lin/touch.rs`）。本机注入不了（没有触摸栈 / 不是 GNOME Wayland）就退回鼠标事件，同时让
//! 抓帧侧不把箭头合成进投屏画面（见 `touch_mapped`）——手机看到的是「点哪动哪、没有箭头」，
//! 本机物理屏幕上仍有箭头。不带的按原生鼠标事件处理，箭头照常画。
//!
//! 注入只在网页显式开了「控制」之后才发生（见 `manager` 的 `control` 状态），
//! 关掉控制或连接断开时会把还按着的键鼠抬起来，不给本机留一个卡住的鼠标。
//!
//! 平台实现：`win.rs`（SendInput + 触摸）、`lin.rs`（X11 XTest 鼠标键盘，外加
//! `lin/touch.rs` 的 mutter RemoteDesktop 真触摸）、`mac.rs`（CoreGraphics CGEvent，
//! 需「辅助功能」授权；没有真触摸接口，`via:"touch"` 回退鼠标事件）。

#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod lin;
#[cfg(target_os = "macos")]
mod mac;

use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use crate::utils::trace_log;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use super::manager::{
    CMD_SCREEN_KEY, CMD_SCREEN_KEY_EVENT, CMD_SCREEN_SCROLL, CMD_SCREEN_TEXT, CMD_SCREEN_TOUCH,
    CMD_SCREEN_WHEEL,
};

/// 手机「触摸映射」是否正在进行：带 `via:"touch"` 的鼠标帧置位，光标组件的帧和结束控制清零。
/// 抓帧侧用它决定投屏画面里要不要合成硬件光标——本机没有触摸硬件时（`InitializeTouchInjection`
/// 直接报参数错误），这条路会退回鼠标事件，光标照样在动，但手机用户要的「当触摸屏用」的画面
/// 里不该出现鼠标箭头。
static TOUCH_MAPPED: AtomicBool = AtomicBool::new(false);

pub fn touch_mapped() -> bool {
    TOUCH_MAPPED.load(Ordering::Relaxed)
}

/// 请求系统弹出输入注入授权框（macOS 的「辅助功能」）。其它平台无需授权，空操作。
pub fn request_permission() {
    #[cfg(target_os = "macos")]
    mac::prompt_permission();
}

/// 本机的指针输入模型；`None` = 这台机器还没有注入实现，网页端不该显示「控制」。
/// Windows 和 X11 会话都是原生光标（`cursor`）；没有 X11/XTest 的纯 Wayland 会话返回
/// `None`——XTest 注入不透传给 Wayland 原生客户端，那种机器得走 portal，补上之前
/// 不能让网页以为控制已经拿到。macOS 在拿到「辅助功能」授权后同样是 `cursor`。
pub fn model() -> Option<&'static str> {
    #[cfg(windows)]
    {
        Some("cursor")
    }
    #[cfg(target_os = "linux")]
    {
        lin::available().then_some("cursor")
    }
    #[cfg(target_os = "macos")]
    {
        mac::available().then_some("cursor")
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// 单条文本注入的上限：粘贴一整篇文档不该变成几千次假按键。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const MAX_TEXT_LEN: usize = 2000;

/// 处理一条已授权「控制」之后的输入命令。调用方负责 `control` 开关与通道归属。
pub fn on_command(cmd: i64, value: &Value) {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    dispatch(cmd, value);
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (cmd, value);
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn dispatch(cmd: i64, value: &Value) {
    match cmd {
        CMD_SCREEN_TOUCH => {
            // 只认实时协议（phase + 归一化坐标）。老的多指 `pointers` 协议是安卓手势的
            // 表达方式，PC 侧的多指已由网页折算成滚轮，这里收到就忽略。
            let Some(phase) = value.get("phase").and_then(Value::as_str) else { return };
            let x = unit(value, "x");
            let y = unit(value, "y");
            // 0 左 1 中 2 右 3 后退 4 前进：五个键位都能原样落到 PC，
            // 越界的键位号按左键处理，不给本机乱点
            let button = value.get("btn").and_then(Value::as_i64).unwrap_or(0).clamp(0, 4) as u8;
            // 手机端的「触摸映射」在帧里标 `via:"touch"`：Windows 走 InjectTouchInput，
            // Linux 走 mutter RemoteDesktop 的虚拟触摸屏（见 `lin/touch.rs`），
            // 本机建不起那条会话时退回鼠标事件。
            let via = value.get("via").and_then(Value::as_str).unwrap_or("");
            let touch = via == "touch";
            TOUCH_MAPPED.store(touch, Ordering::Relaxed);
            // 按下/抬起/取消是低频事件，记下来就能对着日志确认网页发的键位对不对；
            // move 有 60Hz，不记。`pt` 用来分辨滚轮到底是被派发成滚轮还是被浏览器编成拖拽。
            if phase != "move" && trace_log::is_enabled() {
                let pt = value.get("pt").and_then(Value::as_str).unwrap_or("-");
                #[cfg(windows)]
                let tag = if touch { "触摸" } else { "指针" };
                #[cfg(target_os = "linux")]
                let tag = if touch { "触摸(mutter)" } else { "指针(X11)" };
                #[cfg(target_os = "macos")]
                let tag = if touch { "触摸(鼠标回退)" } else { "指针(CGEvent)" };
                trace_log::trace(&format!(
                    "input {tag} {phase} id={} btn={button} pt={pt} x={x:.3} y={y:.3}",
                    value.get("id").and_then(Value::as_i64).unwrap_or(0).max(0)
                ));
            }
            #[cfg(windows)]
            {
                let id = value.get("id").and_then(Value::as_i64).unwrap_or(0).max(0) as u32;
                // 注入成功就到此为止；本机不支持或这一帧被系统拒了，就接着走鼠标通路，功能不断
                if touch && win::touch_supported() && win::touch(phase, id, x, y) {
                    return;
                }
            }
            #[cfg(target_os = "linux")]
            {
                let id = value.get("id").and_then(Value::as_i64).unwrap_or(0).max(0) as u32;
                // 同上：mutter 触摸注入成功就到此为止，否则这一帧退回 XTest 鼠标事件
                if touch && lin::touch(phase, id, x, y) {
                    return;
                }
            }
            match phase {
                #[cfg(windows)]
                "begin" => win::press(x, y, button),
                #[cfg(windows)]
                "end" => win::release(x, y, button),
                #[cfg(windows)]
                "cancel" => win::release_pressed(),
                #[cfg(windows)]
                _ => win::move_to(x, y),
                #[cfg(target_os = "linux")]
                "begin" => lin::press(x, y, button),
                #[cfg(target_os = "linux")]
                "end" => lin::release(x, y, button),
                #[cfg(target_os = "linux")]
                "cancel" => lin::release_pressed(),
                #[cfg(target_os = "linux")]
                _ => lin::move_to(x, y),
                #[cfg(target_os = "macos")]
                "begin" => mac::press(x, y, button),
                #[cfg(target_os = "macos")]
                "end" => mac::release(x, y, button),
                #[cfg(target_os = "macos")]
                "cancel" => mac::release_pressed(),
                #[cfg(target_os = "macos")]
                _ => mac::move_to(x, y),
            }
        }
        // 触屏组件的滚轮：位移按「屏高比例」报，先还原成像素再折算
        CMD_SCREEN_SCROLL => {
            let (dx, dy) = (value_of(value, "dx"), value_of(value, "dy"));
            if trace_log::is_enabled() {
                trace_log::trace(&format!("input 滚轮22(屏比例) dx={dx:.3} dy={dy:.3}"));
            }
            #[cfg(windows)]
            win::wheel(dx, dy);
            #[cfg(target_os = "linux")]
            lin::wheel(dx, dy);
            #[cfg(target_os = "macos")]
            mac::wheel(dx, dy);
        }
        // 光标组件的滚轮：像素位移直接进系统滚轮刻度，不经过手势，也不动光标
        CMD_SCREEN_WHEEL => {
            let (dx, dy) = (value_of(value, "dx"), value_of(value, "dy"));
            if trace_log::is_enabled() {
                trace_log::trace(&format!("input 滚轮23(像素) dx={dx:.0} dy={dy:.0}"));
            }
            #[cfg(windows)]
            win::wheel_pixels(dx, dy);
            #[cfg(target_os = "linux")]
            lin::wheel_pixels(dx, dy);
            #[cfg(target_os = "macos")]
            mac::wheel_pixels(dx, dy);
        }
        CMD_SCREEN_KEY_EVENT => {
            // 组合键一次性合成（按下修饰键 → 敲键 → 全部抬起），所以只吃 down，
            // 抬键事件可以完全不发，也就不会出现「断线后 Ctrl 还按着」的残局。
            if value.get("type").and_then(Value::as_str).unwrap_or("down") != "down" {
                return;
            }
            let code = value.get("code").and_then(Value::as_str).unwrap_or("");
            let key = value.get("key").and_then(Value::as_str).unwrap_or("");
            let mods = value.get("mods").and_then(Value::as_i64).unwrap_or(0) as u32;
            if trace_log::is_enabled() {
                trace_log::trace(&format!("input 键 code={code} key={key} mods={mods}"));
            }
            #[cfg(windows)]
            win::key(code, key, mods);
            #[cfg(target_os = "linux")]
            lin::key(code, key, mods);
            #[cfg(target_os = "macos")]
            mac::key(code, key, mods);
        }
        CMD_SCREEN_TEXT => {
            let text = value.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() {
                #[cfg(windows)]
                win::text(&take(text, MAX_TEXT_LEN));
                #[cfg(target_os = "linux")]
                lin::text(&take(text, MAX_TEXT_LEN));
                #[cfg(target_os = "macos")]
                mac::text(&take(text, MAX_TEXT_LEN));
            }
        }
        // CMD_SCREEN_KEY（最近任务 / 主页 / 返回）是安卓导航键，PC 没有对应物，
        // 网页端也不会在这种目标上显示那三个按钮。
        CMD_SCREEN_KEY => {}
        _ => {}
    }
}

/// 抬起所有还压着的鼠标键、揭掉还贴在屏幕上的手指（关闭控制、断开连接、停止投屏时）。
pub fn release_all() {
    TOUCH_MAPPED.store(false, Ordering::Relaxed);
    #[cfg(windows)]
    {
        win::release_pressed();
        win::touch_release_all();
    }
    #[cfg(target_os = "linux")]
    {
        lin::release_pressed();
        lin::touch_release_all();
    }
    #[cfg(target_os = "macos")]
    {
        mac::release_pressed();
        mac::touch_release_all();
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn value_of(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// 归一化坐标：越界就贴边，别让网页侧的一次浮点误差把光标甩到别的显示器上。
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn unit(value: &Value, key: &str) -> f64 {
    value_of(value, key).clamp(0.0, 1.0)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn take(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
