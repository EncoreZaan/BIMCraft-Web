//! Integration tests: a real relay on loopback, real WebSocket clients.
//! Limits are shrunk through `Config` so the tests stay fast; the
//! production values are asserted in the unit tests.

use std::net::SocketAddr;
use std::time::Duration;

use cowork_relay::{serve, Config};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

const ROOM: &str = "test-room-0123456789abcdef";

async fn spawn(config: Config) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, config, std::future::pending()));
    addr
}

fn url(addr: SocketAddr, path: &str, room: &str) -> String {
    format!("ws://{addr}{path}?room={room}")
}

async fn connect(addr: SocketAddr, path: &str, room: &str) -> Client {
    connect_async(url(addr, path, room)).await.unwrap_or_else(|e| panic!("connect {path} failed: {e}")).0
}

/// HTTP status of a refused handshake.
async fn refused(addr: SocketAddr, path: &str, room: &str) -> u16 {
    match connect_async(url(addr, path, room)).await {
        Ok(_) => panic!("connect {path}?room={room} unexpectedly succeeded"),
        Err(WsError::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("expected HTTP refusal, got {other:?}"),
    }
}

/// Next binary message, skipping ping/pong. Panics on close/timeout.
async fn recv_binary(client: &mut Client) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match timeout(deadline - tokio::time::Instant::now(), client.next()).await {
            Ok(Some(Ok(Message::Binary(data)))) => return data.to_vec(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            other => panic!("expected binary message, got {other:?}"),
        }
    }
}

/// Wait until the connection is closed by the relay; returns the close code
/// if a close frame arrived.
async fn expect_closed(client: &mut Client) -> Option<CloseCode> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match timeout(deadline - tokio::time::Instant::now(), client.next()).await {
            Ok(Some(Ok(Message::Close(frame)))) => return frame.map(|f| f.code),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            Ok(Some(Ok(other))) => panic!("expected close, got {other:?}"),
            Ok(Some(Err(_))) | Ok(None) => return None,
            Err(_) => panic!("connection was not closed in time"),
        }
    }
}

async fn send(client: &mut Client, data: Vec<u8>) {
    client.send(Message::Binary(data.into())).await.unwrap();
}

fn joined(id: u32) -> Vec<u8> {
    let mut v = vec![0x01];
    v.extend_from_slice(&id.to_be_bytes());
    v
}

fn left(id: u32) -> Vec<u8> {
    let mut v = vec![0x02];
    v.extend_from_slice(&id.to_be_bytes());
    v
}

fn data(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0x03];
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

#[tokio::test]
async fn routes_between_host_and_guests_with_increasing_ids() {
    let addr = spawn(Config::default()).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest1 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));
    let mut guest2 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(2));

    // Guest -> host: raw payload wrapped in [0x03][id].
    send(&mut guest1, b"hello".to_vec()).await;
    assert_eq!(recv_binary(&mut host).await, data(1, b"hello"));
    // Empty and non-UTF8 payloads pass through untouched.
    send(&mut guest2, vec![0, 255, 1, 254]).await;
    assert_eq!(recv_binary(&mut host).await, data(2, &[0, 255, 1, 254]));
    send(&mut guest1, Vec::new()).await;
    assert_eq!(recv_binary(&mut host).await, data(1, b""));

    // Host -> one guest only, payload delivered raw.
    send(&mut host, data(2, b"for two")).await;
    assert_eq!(recv_binary(&mut guest2).await, b"for two");
    assert!(timeout(Duration::from_millis(250), guest1.next()).await.is_err(), "guest1 must not receive guest2's data");

    // Host -> unknown guest id: dropped, host connection stays usable.
    send(&mut host, data(999, b"nobody")).await;
    send(&mut host, data(1, b"still here")).await;
    assert_eq!(recv_binary(&mut guest1).await, b"still here");

    // Guest leaves: host is told, and the id is never reused.
    guest1.close(None).await.unwrap();
    assert_eq!(recv_binary(&mut host).await, left(1));
    let mut guest3 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(3));
    send(&mut guest3, b"third".to_vec()).await;
    assert_eq!(recv_binary(&mut host).await, data(3, b"third"));
}

#[tokio::test]
async fn handshake_refusals() {
    let addr = spawn(Config::default()).await;
    // Guest before any host: no such room.
    assert_eq!(refused(addr, "/join", ROOM).await, 404);
    // Invalid room ids.
    assert_eq!(refused(addr, "/host", "short").await, 400);
    assert_eq!(refused(addr, "/host", "has.dots.in.it.123456").await, 400);
    assert_eq!(refused(addr, "/host", "percent%20encoded1234").await, 400);
    assert_eq!(refused(addr, "/host", &"a".repeat(65)).await, 400);
    // Unknown path.
    assert_eq!(refused(addr, "/nope", ROOM).await, 404);

    let _host = connect(addr, "/host", ROOM).await;
    // Second host for the same room.
    assert_eq!(refused(addr, "/host", ROOM).await, 409);
    // A different room is fine.
    let _host2 = connect(addr, "/host", "other-room-0123456789abcde").await;
}

#[tokio::test]
async fn room_full_at_max_guests() {
    let mut config = Config::default();
    config.max_guests_per_room = 2; // production: 8
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest1 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));
    let _guest2 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(2));
    assert_eq!(refused(addr, "/join", ROOM).await, 429);

    // A place frees up when a guest leaves.
    guest1.close(None).await.unwrap();
    assert_eq!(recv_binary(&mut host).await, left(1));
    let _guest3 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(3));
}

#[tokio::test]
async fn host_leaving_closes_guests_and_frees_the_room() {
    let addr = spawn(Config::default()).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    host.close(None).await.unwrap();
    assert_eq!(expect_closed(&mut guest).await, Some(CloseCode::Away));

    // The room id can be hosted again, guest ids restart at 1.
    let mut host2 = connect(addr, "/host", ROOM).await;
    let mut guest2 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host2).await, joined(1));
    send(&mut guest2, b"again".to_vec()).await;
    assert_eq!(recv_binary(&mut host2).await, data(1, b"again"));
}

#[tokio::test]
async fn text_messages_and_bad_host_frames_close_the_connection() {
    let addr = spawn(Config::default()).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    guest.send(Message::Text("hello".into())).await.unwrap();
    assert_eq!(expect_closed(&mut guest).await, Some(CloseCode::Unsupported));
    assert_eq!(recv_binary(&mut host).await, left(1));

    // Host sending a non-data tag is a protocol violation: the room dies.
    let mut guest2 = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(2));
    send(&mut host, vec![0x7f, 0, 0, 0, 2]).await;
    assert_eq!(expect_closed(&mut host).await, Some(CloseCode::Policy));
    assert_eq!(expect_closed(&mut guest2).await, Some(CloseCode::Away));
}

#[tokio::test]
async fn oversized_message_closes_the_connection() {
    let mut config = Config::default();
    config.max_message_size = 1024; // production: 1 MiB
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    // Exactly at the limit: fine.
    send(&mut guest, vec![7u8; 1024]).await;
    assert_eq!(recv_binary(&mut host).await, data(1, &vec![7u8; 1024]));

    // Over the limit: closed, host told the guest left.
    send(&mut guest, vec![7u8; 1025]).await;
    let _ = expect_closed(&mut guest).await;
    assert_eq!(recv_binary(&mut host).await, left(1));
}

#[tokio::test]
async fn message_rate_limit_closes_the_connection() {
    let mut config = Config::default();
    config.max_msgs_per_sec = 3; // production: 200
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    for _ in 0..3 {
        send(&mut guest, b"x".to_vec()).await;
    }
    // Burst exhausted: the next message trips the limiter.
    send(&mut guest, b"x".to_vec()).await;
    assert_eq!(expect_closed(&mut guest).await, Some(CloseCode::Again));
}

#[tokio::test]
async fn byte_rate_limit_closes_the_connection() {
    let mut config = Config::default();
    config.max_bytes_per_min = 10; // production: 64 MiB
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    send(&mut guest, vec![0u8; 11]).await;
    assert_eq!(expect_closed(&mut guest).await, Some(CloseCode::Again));
    assert_eq!(recv_binary(&mut host).await, left(1));
}

#[tokio::test]
async fn per_ip_room_limit() {
    let mut config = Config::default();
    config.max_rooms_per_ip = 2; // production: 8
    let addr = spawn(config).await;
    let mut host1 = connect(addr, "/host", "room-one-0123456789abcdef").await;
    let _host2 = connect(addr, "/host", "room-two-0123456789abcdef").await;
    assert_eq!(refused(addr, "/host", "room-three-0123456789abcd").await, 429);

    // Closing a room frees the IP's allowance (poll: cleanup is async).
    host1.close(None).await.unwrap();
    let mut ok = false;
    for _ in 0..50 {
        if connect_async(url(addr, "/host", "room-three-0123456789abcd")).await.is_ok() {
            ok = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "room allowance was not freed after host left");
}

#[tokio::test]
async fn idle_connection_is_closed_but_ponging_one_lives() {
    let mut config = Config::default();
    config.idle_timeout = Duration::from_millis(400); // production: 10 min
    config.ping_interval = Duration::from_millis(100); // production: 30 s
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    // Keep answering pings (host and guest) for well over the idle
    // timeout: both stay open.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            message = host.next() => match message {
                Some(Ok(Message::Ping(payload))) => {
                    host.send(Message::Pong(payload)).await.unwrap();
                }
                Some(Ok(_)) => {}
                other => panic!("host died while ponging: {other:?}"),
            },
            message = guest.next() => match message {
                Some(Ok(Message::Ping(payload))) => {
                    guest.send(Message::Pong(payload)).await.unwrap();
                }
                Some(Ok(_)) => {}
                other => panic!("guest died while ponging: {other:?}"),
            },
            _ = sleep(Duration::from_millis(50)) => {}
        }
    }

    // Stop reading the guest entirely (reading it would make the client
    // library answer pings by itself) but keep the host alive: the relay
    // closes the guest for idleness and tells the host.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(tokio::time::Instant::now() < deadline, "guest was not idled out in time");
        match timeout(Duration::from_millis(300), host.next()).await {
            Ok(Some(Ok(Message::Ping(payload)))) => {
                host.send(Message::Pong(payload)).await.unwrap();
            }
            Ok(Some(Ok(Message::Binary(data)))) => {
                assert_eq!(data.to_vec(), left(1));
                break;
            }
            Ok(Some(Ok(_))) => {}
            Ok(other) => panic!("host died: {other:?}"),
            Err(_) => {} // no host traffic yet; keep waiting for `left`
        }
    }
    // The guest socket was unread while pings piled up, so its late pongs
    // can race the relay's close frame into a TCP reset: either the Away
    // close frame or a bare disconnect proves the relay closed it.
    let code = expect_closed(&mut guest).await;
    assert!(matches!(code, Some(CloseCode::Away) | None), "code: {code:?}");
}

#[tokio::test]
async fn room_expires_at_max_lifetime() {
    let mut config = Config::default();
    config.room_lifetime = Duration::from_millis(400); // production: 12 h
    let addr = spawn(config).await;
    let mut host = connect(addr, "/host", ROOM).await;
    let mut guest = connect(addr, "/join", ROOM).await;
    assert_eq!(recv_binary(&mut host).await, joined(1));

    assert_eq!(expect_closed(&mut host).await, Some(CloseCode::Away));
    assert_eq!(expect_closed(&mut guest).await, Some(CloseCode::Away));

    // And the room can be hosted again afterwards.
    let _host2 = connect(addr, "/host", ROOM).await;
}

#[tokio::test]
async fn healthz_and_plain_http() {
    let addr = spawn(Config::default()).await;

    async fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(5), stream.read_to_string(&mut response)).await.unwrap().unwrap();
        response
    }

    let health = raw(addr, "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(health.starts_with("HTTP/1.1 200"), "healthz: {health:?}");
    assert!(health.ends_with("ok\n"), "healthz body: {health:?}");

    let missing = raw(addr, "GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(missing.starts_with("HTTP/1.1 404"), "404: {missing:?}");

    let no_upgrade = raw(addr, &format!("GET /host?room={ROOM} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
    assert!(no_upgrade.starts_with("HTTP/1.1 426"), "426: {no_upgrade:?}");
}
