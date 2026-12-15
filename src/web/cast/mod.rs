//! 网页投屏 / 远程相机：与 Android 端共用同一套网页与播放器，PC 侧按
//! `docs/cast-protocol.md` 实现 `/screen`、`/camera` 两条 WebSocket 通道。
//!
//! 分层：`manager` 管会话与分发、`fmp4` 管字节封装、`source` 管采集编码。
//! 前两者是纯 Rust、与平台无关；只有 `source` 里的采集后端按平台隔离。

pub mod access;
#[cfg(windows)]
pub mod dxgi;
#[cfg(windows)]
pub(crate) mod feed;
#[cfg(windows)]
pub mod mf;
pub mod fmp4;
pub mod input;
pub mod manager;
pub mod pipeline;
pub mod scale;
pub mod source;

use std::sync::Arc;
use std::time::Duration;

use crate::lanshare::Engine;
use crate::utils::trace_log;
use crate::web::server::{http, ws};

use manager::Kind;

/// `GET /screen?token=…`：升级成 WebSocket 后跑到连接断开为止。
pub fn screen_socket(engine: &Arc<Engine>, request: &mut http::Request, _response: &mut http::Response) -> std::io::Result<()> {
    serve_channel(engine, request, Kind::Screen)
}

/// `GET /camera?token=…`
pub fn camera_socket(engine: &Arc<Engine>, request: &mut http::Request, _response: &mut http::Response) -> std::io::Result<()> {
    serve_channel(engine, request, Kind::Camera)
}

fn serve_channel(engine: &Arc<Engine>, request: &mut http::Request, kind: Kind) -> std::io::Result<()> {
    let key = request.header("sec-websocket-key").to_owned();
    ws::accept(&request.conn, &key)?;
    // 一个不读的客户端会把 write_all 卡死，而连接收尾要拿同一把写锁去 shutdown；
    // 给写方向设个超时，保证读循环和发送线程都能退出来。
    let _ = request.conn.set_write_timeout(Some(Duration::from_secs(5)));

    let channel = manager::channel(kind);
    let client = channel.add_client(request.conn.clone());
    while engine.is_running() && !client.is_closed() {
        let Ok(Some(frame)) = ws::read_frame(&request.conn) else { break };
        match frame.opcode {
            ws::OP_TEXT => {
                trace_command(kind, &frame.payload);
                channel.on_command(engine, &client, &frame.payload)
            }
            ws::OP_PING => {
                let _ = ws::write_frame(&request.conn, ws::OP_PONG, &frame.payload);
            }
            ws::OP_CLOSE => {
                ws::send_close(&request.conn);
                break;
            }
            _ => {}
        }
    }
    channel.remove_client(&client);
    Ok(())
}

/// 把网页发来的每条命令原样记一行。控制开不开、滚轮走 22 还是 23，第一件事都是确认
/// 「这条帧到底有没有到 PC、带的什么参数」——没这条记录就只能靠猜。
/// 17 的 `move` 有 60Hz、21 的抬键纯冗余、5 是心跳，都不记；17 的按下抬起交给 `input`
/// 层按 phase 记，那边连键位号和坐标一起带上。
fn trace_command(kind: Kind, payload: &[u8]) {
    if !trace_log::is_enabled() {
        return;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) else {
        trace_log::trace(&format!("cast {kind:?} 收到非 JSON 帧 len={}", payload.len()));
        return;
    };
    let Some(cmd) = value.get("cmd").and_then(serde_json::Value::as_i64) else {
        return;
    };
    let phase = value.get("phase").and_then(serde_json::Value::as_str);
    let noisy = cmd == manager::CMD_PING
        || (cmd == manager::CMD_SCREEN_TOUCH && phase == Some("move"))
        || (cmd == manager::CMD_SCREEN_KEY_EVENT
            && value.get("type").and_then(serde_json::Value::as_str) == Some("up"));
    if noisy {
        return;
    }
    let text = String::from_utf8_lossy(payload);
    trace_log::trace(&format!("cast {kind:?} 命令 {cmd} {}", text.chars().take(200).collect::<String>()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_routes_exist_in_the_table() {
        let table = crate::web::api::routes();
        for path in ["/screen", "/camera"] {
            assert!(table.iter().any(|entry| entry.pattern == path), "缺端点 {path}");
        }
    }

    #[test]
    fn guarded_list_contains_the_stream_paths() {
        assert!(crate::web::api::GUARDED.contains(&"/screen"));
        assert!(crate::web::api::GUARDED.contains(&"/camera"));
    }

    #[test]
    fn channels_are_singletons_and_distinct() {
        assert!(Arc::ptr_eq(&manager::channel(Kind::Screen), &manager::channel(Kind::Screen)));
        assert!(!Arc::ptr_eq(&manager::channel(Kind::Screen), &manager::channel(Kind::Camera)));
    }

    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    use serde_json::Value;

    use crate::lanshare::config::Config;
    use crate::lanshare::stream::Conn;
    use crate::lanshare::Engine;

    fn pair() -> (Conn, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (Conn::new(server).unwrap(), client)
    }

    /// 读服务端发来的帧（服务端方向不掩码）。
    fn frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).unwrap();
        let length = match head[1] & 0x7F {
            n if n < 126 => n as usize,
            126 => {
                let mut bytes = [0u8; 2];
                stream.read_exact(&mut bytes).unwrap();
                u16::from_be_bytes(bytes) as usize
            }
            _ => {
                let mut bytes = [0u8; 8];
                stream.read_exact(&mut bytes).unwrap();
                u64::from_be_bytes(bytes) as usize
            }
        };
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).unwrap();
        (head[0] & 0x0F, payload)
    }

    /// 验收清单：状态 → init → 分片严格有序，session 递增，心跳有 PONG，
    /// 不支持声音时服务端回 audio=false 纠正开关。
    #[test]
    fn screen_channel_keeps_the_wire_protocol_contract() {
        let (conn, mut client) = pair();
        let channel = manager::for_test(Kind::Screen);
        let handle = channel.add_client(conn);

        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_TEXT);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["cmd"], 9);
        assert_eq!(status["status"], "idle");
        assert_eq!(status["session"], 0);

        channel.on_capture_started(
            0,
            640,
            360,
            0,
            "video/mp4; codecs=\"avc1.42C01F\"".to_owned(),
            b"INIT".to_vec(),
        );
        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_TEXT);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["status"], "streaming");
        assert_eq!(status["session"], 1);
        assert_eq!(status["mime"], "video/mp4; codecs=\"avc1.42C01F\"");
        assert_eq!(status["audio"], false);

        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_BINARY, "init 必须紧跟在 streaming 状态之后");
        assert_eq!(payload[0], manager::TYPE_VIDEO_INIT);
        assert_eq!(&payload[1..], b"INIT");

        channel.on_frame(0, b"FRAGMENT", true);
        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_BINARY);
        assert_eq!(payload[0], manager::TYPE_VIDEO_FRAGMENT);
        assert_eq!(&payload[1..], b"FRAGMENT");

        let engine = Arc::new(Engine::for_test(Config::default()));
        channel.on_command(&engine, &handle, br#"{"cmd":5}"#);
        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_TEXT);
        assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["cmd"], 6);

        channel.on_command(&engine, &handle, br#"{"cmd":14,"on":true}"#);
        let (opcode, payload) = frame(&mut client);
        assert_eq!(opcode, ws::OP_TEXT);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["audio"], false, "能力不足时必须回 audio:false 纠正网页开关");

        channel.remove_client(&handle);
    }

    /// 服务端这段时间里一帧都没发。控制开关没打开时，输入命令必须静默丢弃——
    /// 回错误帧会把网页的状态机打断，回状态帧又会被当成「控制已开」。
    ///
    /// 超时的错误位分平台：非阻塞读到点是 `WouldBlock`，而 Windows 的 `SO_RCVTIMEO`
    /// 到点报的是 `TimedOut`（WSAETIMEDOUT / 10060），两边都算「没东西来」。
    fn quiet(stream: &mut TcpStream) -> bool {
        if stream.set_read_timeout(Some(Duration::from_millis(300))).is_err() {
            return false;
        }
        let mut byte = [0u8; 1];
        let quiet = matches!(stream.read(&mut byte), Err(ref error)
            if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        quiet
    }

    /// 状态帧要告诉网页三件事：本机吃哪种输入模型、现在有没有控制权、键盘走哪条通道。
    /// 网页全靠这几个字段决定滚轮、右键、导航键的语义，缺一个就会拿手机那套去点电脑。
    #[test]
    fn the_status_frame_advertises_the_input_model() {
        let (conn, mut client) = pair();
        let channel = manager::for_test(Kind::Screen);
        let handle = channel.add_client(conn);

        let (_, payload) = frame(&mut client);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["input"], serde_json::json!(manager::input_model()));
        assert_eq!(status["control"], false);
        assert_eq!(status["kb"], "none", "没开控制时不该宣称能打字");

        channel.remove_client(&handle);
    }

    /// 「控制」是输入注入的总开关：没开就把命令静默丢掉，开了才认。
    /// 不支持注入的平台上，开控制要回一条 `control:false` 把网页的按钮纠正回去。
    #[test]
    fn input_commands_are_dropped_until_control_is_granted() {
        // 开控制会往全局访问队列排一条事件，和 access 的测试串行，否则两边都在数条数
        let _guard = access::SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let _ = access::take();
        let (conn, mut client) = pair();
        let channel = manager::for_test(Kind::Screen);
        let handle = channel.add_client(conn);
        let _ = frame(&mut client);
        let engine = std::sync::Arc::new(Engine::for_test(Config::default()));

        // 没开控制：一条命令都不该换来状态
        channel.on_command(&engine, &handle, br#"{"cmd":17,"phase":"begin","x":0.5,"y":0.5,"btn":0}"#);
        channel.on_command(&engine, &handle, br#"{"cmd":17,"phase":"begin","x":0.5,"y":0.5,"btn":3}"#);
        channel.on_command(&engine, &handle, br#"{"cmd":22,"x":0.5,"y":0.5,"dx":0,"dy":-0.14}"#);
        channel.on_command(&engine, &handle, br#"{"cmd":23,"x":0.5,"y":0.5,"dx":0,"dy":-100}"#);
        channel.on_command(&engine, &handle, r#"{"cmd":20,"text":"拼音"}"#.as_bytes());
        assert!(quiet(&mut client), "控制没开时不该有任何回复");

        channel.on_command(&engine, &handle, br#"{"cmd":15}"#);
        let (_, payload) = frame(&mut client);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["cmd"], 9);
        let granted = manager::input_model() != "none";
        assert_eq!(status["control"], granted, "开关要如实回给网页");
        assert_eq!(status["kb"], if granted { "native" } else { "none" });

        channel.on_command(&engine, &handle, br#"{"cmd":16}"#);
        let (_, payload) = frame(&mut client);
        let status: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(status["control"], false);
        assert_eq!(status["kb"], "none");

        channel.remove_client(&handle);
    }
}
