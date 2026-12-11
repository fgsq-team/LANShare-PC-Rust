//! 网页投屏 / 远程相机：与 Android 端共用同一套网页与播放器，PC 侧按
//! `docs/cast-protocol.md` 实现 `/screen`、`/camera` 两条 WebSocket 通道。
//!
//! 分层：`manager` 管会话与分发、`fmp4` 管字节封装、`source` 管采集编码。
//! 前两者是纯 Rust、与平台无关；只有 `source` 里的采集后端按平台隔离。

pub mod access;
#[cfg(windows)]
pub mod dxgi;
#[cfg(windows)]
pub mod mf;
pub mod fmp4;
pub mod manager;
pub mod pipeline;
pub mod scale;
pub mod source;

use std::sync::Arc;
use std::time::Duration;

use crate::lanshare::Engine;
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
            ws::OP_TEXT => channel.on_command(engine, &client, &frame.payload),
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
}
