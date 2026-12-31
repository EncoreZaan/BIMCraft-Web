//! Blind WebSocket relay for BIMCraft Co-Work sessions.
//!
//! One host and up to 8 guests meet in a "room" named by an unguessable id
//! carried in the URL (`/host?room=<id>`, `/join?room=<id>`). The relay only
//! routes opaque binary payloads between the host and individual guests: it
//! never decrypts, inspects, logs or stores payload content, and it keeps no
//! state beyond the live connections. End-to-end encryption (and therefore
//! confidentiality against this relay) is the clients' job; the room id in
//! the link is the only access control, so it must be a long random token.
//!
//! Wire protocol (binary WebSocket messages only):
//!   guest -> relay : raw payload
//!   relay -> guest : raw payload
//!   relay -> host  : [0x01][guest_id: u32 BE]            guest joined
//!                    [0x02][guest_id: u32 BE]            guest left
//!                    [0x03][guest_id: u32 BE][payload]   guest data
//!   host  -> relay : [0x03][guest_id: u32 BE][payload]   routed to that guest
//!                    [0x04][guest_id: u32 BE]            hang up on that guest
//!
//! See README.md for the full specification, limits and deployment notes.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, sleep_until, timeout, Instant};
use tokio_tungstenite::tungstenite::error::CapacityError;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{accept_hdr_async_with_config, WebSocketStream};

/// Tag byte: a guest joined (relay -> host).
pub const TAG_JOINED: u8 = 0x01;
/// Tag byte: a guest left (relay -> host).
pub const TAG_LEFT: u8 = 0x02;
/// Tag byte: guest data (both directions, host side only).
pub const TAG_DATA: u8 = 0x03;
/// Host -> relay: hang up on this guest (kicked or dismissed; the goodbye data went before it).
pub const TAG_CLOSE_GUEST: u8 = 0x04;

/// Length of the host-side frame header: 1 tag byte + 4 guest-id bytes.
pub const HOST_HEADER_LEN: usize = 5;

/// Server configuration. `Config::default()` is the production profile
/// described in the README; tests shrink individual limits.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address to listen on (used by `main`; `serve` takes a bound listener).
    pub bind: SocketAddr,
    /// Trust `CF-Connecting-IP` / `X-Forwarded-For` for per-IP limits.
    /// Only enable behind a reverse proxy that sets/overwrites those headers;
    /// otherwise any client could spoof its IP and dodge the limits.
    pub trust_proxy: bool,
    /// Maximum guests in one room.
    pub max_guests_per_room: usize,
    /// Maximum simultaneous rooms on this relay.
    pub max_rooms: usize,
    /// Maximum rooms hosted from one IP at once.
    pub max_rooms_per_ip: usize,
    /// Maximum guest connections from one IP at once (across all rooms).
    pub max_guests_per_ip: usize,
    /// Maximum size of one incoming WebSocket message, in bytes.
    pub max_message_size: usize,
    /// Per-connection message rate (token bucket: burst = 1 second's worth).
    pub max_msgs_per_sec: u32,
    /// Per-connection byte rate (token bucket: burst = 1 minute's worth).
    pub max_bytes_per_min: u64,
    /// Close a connection that receives nothing (data or pong) for this long.
    pub idle_timeout: Duration,
    /// How often the relay pings each connection.
    pub ping_interval: Duration,
    /// Maximum lifetime of a room, from the host's connection.
    pub room_lifetime: Duration,
    /// Bounded outbound queue per connection, in messages.
    pub outbound_queue_msgs: usize,
    /// Bounded outbound queue per connection, in queued payload bytes.
    /// A peer that does not read fast enough is disconnected instead of
    /// letting the relay buffer without bound.
    pub outbound_queue_bytes: usize,
    /// Deadline for the HTTP/WebSocket handshake to complete.
    pub handshake_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            bind: SocketAddr::from(([127, 0, 0, 1], 8787)),
            trust_proxy: false,
            max_guests_per_room: 8,
            max_rooms: 512,
            max_rooms_per_ip: 8,
            max_guests_per_ip: 16,
            max_message_size: 1024 * 1024, // 1 MiB
            max_msgs_per_sec: 200,
            max_bytes_per_min: 64 * 1024 * 1024, // 64 MiB/min
            idle_timeout: Duration::from_secs(10 * 60),
            ping_interval: Duration::from_secs(30),
            room_lifetime: Duration::from_secs(12 * 60 * 60),
            outbound_queue_msgs: 256,
            outbound_queue_bytes: 16 * 1024 * 1024,
            handshake_timeout: Duration::from_secs(10),
        }
    }
}

impl Config {
    /// Configuration from the environment: `BIND` (IP, optionally `IP:port`),
    /// `PORT`, and `TRUST_PROXY=1`. Everything else keeps the defaults.
    pub fn from_env() -> Result<Config, String> {
        let mut cfg = Config::default();
        if let Ok(bind) = std::env::var("BIND") {
            if let Ok(addr) = bind.parse::<SocketAddr>() {
                cfg.bind = addr;
            } else if let Ok(ip) = bind.parse::<IpAddr>() {
                cfg.bind.set_ip(ip);
            } else {
                return Err(format!("BIND={bind:?} is not an IP address or IP:port"));
            }
        }
        if let Ok(port) = std::env::var("PORT") {
            let port: u16 = port.parse().map_err(|_| format!("PORT={port:?} is not a valid port"))?;
            cfg.bind.set_port(port);
        }
        if let Ok(v) = std::env::var("TRUST_PROXY") {
            cfg.trust_proxy = matches!(v.as_str(), "1" | "true" | "TRUE" | "yes");
        }
        Ok(cfg)
    }
}

/// A room id is 16-64 chars of `[A-Za-z0-9_-]`. Clients must generate it
/// with a CSPRNG (e.g. 32 random bytes, base64url): knowing the id is the
/// only credential, for hosting as well as for joining.
pub fn valid_room_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn host_frame(tag: u8, guest_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HOST_HEADER_LEN + payload.len());
    frame.push(tag);
    frame.extend_from_slice(&guest_id.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

// ---------------------------------------------------------------------------
// Connection endpoints and rooms
// ---------------------------------------------------------------------------

enum Out {
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(CloseCode, &'static str),
}

impl Out {
    fn payload_len(&self) -> usize {
        match self {
            Out::Binary(data) | Out::Ping(data) | Out::Pong(data) => data.len(),
            Out::Close(_, _) => 0,
        }
    }
}

/// The sending half of one connection, as seen by the rest of the relay.
/// Enqueueing never blocks: a full queue disconnects the slow peer.
#[derive(Clone)]
struct Endpoint {
    tx: mpsc::Sender<Out>,
    queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: usize,
    kill: watch::Sender<Option<(CloseCode, &'static str)>>,
}

impl Endpoint {
    fn new(tx: mpsc::Sender<Out>, kill: watch::Sender<Option<(CloseCode, &'static str)>>, max_queued_bytes: usize) -> Endpoint {
        Endpoint { tx, queued_bytes: Arc::new(AtomicUsize::new(0)), max_queued_bytes, kill }
    }

    /// Queue a data message. Returns false (and disconnects this peer as a
    /// slow consumer) if the queue is full in messages or in bytes.
    fn enqueue(&self, msg: Out) -> bool {
        let len = msg.payload_len();
        let queued = self.queued_bytes.fetch_add(len, Ordering::SeqCst) + len;
        if queued > self.max_queued_bytes {
            self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
            self.kill(CloseCode::Again, "slow consumer");
            return false;
        }
        if self.tx.try_send(msg).is_err() {
            self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
            self.kill(CloseCode::Again, "slow consumer");
            return false;
        }
        true
    }

    /// Queue a control message (ping/pong/close), bypassing the byte cap.
    /// Still bounded by the message-count cap; failure just drops it.
    fn enqueue_control(&self, msg: Out) -> bool {
        self.tx.try_send(msg).is_ok()
    }

    fn kill(&self, code: CloseCode, reason: &'static str) {
        let _ = self.kill.send_replace(Some((code, reason)));
    }
}

struct RoomInner {
    guests: HashMap<u32, Endpoint>,
    next_guest_id: u32,
}

struct Room {
    created: Instant,
    host: Endpoint,
    inner: Mutex<RoomInner>,
}

#[derive(Default)]
struct IpCounts {
    rooms: usize,
    guests: usize,
}

struct State {
    config: Config,
    rooms: Mutex<HashMap<String, Arc<Room>>>,
    ips: Mutex<HashMap<IpAddr, IpCounts>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Host,
    Guest(u32),
}

/// A reserved place in a room, created during the handshake so that two
/// racing handshakes cannot both become host / overfill the room.
struct Session {
    role: Role,
    room_id: String,
    room: Arc<Room>,
    ip: IpAddr,
    endpoint: Endpoint,
    /// Guest only: the host has been told about this guest (0x01 sent),
    /// so it must also be told when the guest leaves (0x02).
    announced: bool,
}

impl State {
    fn reserve(&self, role_is_host: bool, room_id: &str, ip: IpAddr, endpoint: Endpoint) -> Result<Session, (StatusCode, &'static str)> {
        let mut rooms = self.rooms.lock().unwrap();
        if role_is_host {
            if rooms.contains_key(room_id) {
                return Err((StatusCode::CONFLICT, "room already has a host"));
            }
            if rooms.len() >= self.config.max_rooms {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "relay is full"));
            }
            {
                let mut ips = self.ips.lock().unwrap();
                let counts = ips.entry(ip).or_default();
                if counts.rooms >= self.config.max_rooms_per_ip {
                    return Err((StatusCode::TOO_MANY_REQUESTS, "too many rooms from this IP"));
                }
                counts.rooms += 1;
            }
            let room = Arc::new(Room {
                created: Instant::now(),
                host: endpoint.clone(),
                inner: Mutex::new(RoomInner { guests: HashMap::new(), next_guest_id: 1 }),
            });
            rooms.insert(room_id.to_string(), room.clone());
            Ok(Session { role: Role::Host, room_id: room_id.to_string(), room, ip, endpoint, announced: false })
        } else {
            let room = match rooms.get(room_id) {
                Some(room) => room.clone(),
                None => return Err((StatusCode::NOT_FOUND, "no such room")),
            };
            let mut inner = room.inner.lock().unwrap();
            if inner.guests.len() >= self.config.max_guests_per_room {
                return Err((StatusCode::TOO_MANY_REQUESTS, "room is full"));
            }
            if inner.next_guest_id == u32::MAX {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "room is exhausted"));
            }
            {
                let mut ips = self.ips.lock().unwrap();
                let counts = ips.entry(ip).or_default();
                if counts.guests >= self.config.max_guests_per_ip {
                    return Err((StatusCode::TOO_MANY_REQUESTS, "too many guests from this IP"));
                }
                counts.guests += 1;
            }
            let guest_id = inner.next_guest_id;
            inner.next_guest_id += 1;
            inner.guests.insert(guest_id, endpoint.clone());
            drop(inner);
            Ok(Session { role: Role::Guest(guest_id), room_id: room_id.to_string(), room, ip, endpoint, announced: false })
        }
    }

    /// Release a session exactly once: remove it from its room and from the
    /// per-IP counts, notify the other side, and (for the host) delete the
    /// room and disconnect every guest.
    fn release(&self, session: &Session) {
        match session.role {
            Role::Host => {
                {
                    let mut rooms = self.rooms.lock().unwrap();
                    if let Some(current) = rooms.get(&session.room_id) {
                        if Arc::ptr_eq(current, &session.room) {
                            rooms.remove(&session.room_id);
                        }
                    }
                }
                let guests: Vec<Endpoint> = {
                    let mut inner = session.room.inner.lock().unwrap();
                    inner.guests.drain().map(|(_, ep)| ep).collect()
                };
                for guest in guests {
                    guest.kill(CloseCode::Away, "host left");
                }
                self.dec_ip(session.ip, true);
            }
            Role::Guest(guest_id) => {
                {
                    let mut inner = session.room.inner.lock().unwrap();
                    inner.guests.remove(&guest_id);
                }
                if session.announced {
                    session.room.host.enqueue(Out::Binary(host_frame(TAG_LEFT, guest_id, &[])));
                }
                self.dec_ip(session.ip, false);
            }
        }
    }

    fn dec_ip(&self, ip: IpAddr, was_room: bool) {
        let mut ips = self.ips.lock().unwrap();
        if let Some(counts) = ips.get_mut(&ip) {
            if was_room {
                counts.rooms = counts.rooms.saturating_sub(1);
            } else {
                counts.guests = counts.guests.saturating_sub(1);
            }
            if counts.rooms == 0 && counts.guests == 0 {
                ips.remove(&ip);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Rate limiting (token buckets)
// ---------------------------------------------------------------------------

struct RateLimiter {
    msg_tokens: f64,
    byte_tokens: f64,
    last: Instant,
}

impl RateLimiter {
    fn new(config: &Config) -> RateLimiter {
        RateLimiter { msg_tokens: config.max_msgs_per_sec as f64, byte_tokens: config.max_bytes_per_min as f64, last: Instant::now() }
    }

    /// One incoming message of `bytes` payload bytes. Both buckets must
    /// have room; on refusal the connection is closed by the caller.
    fn allow(&mut self, config: &Config, bytes: usize) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        let msg_cap = config.max_msgs_per_sec as f64;
        let byte_cap = config.max_bytes_per_min as f64;
        self.msg_tokens = (self.msg_tokens + elapsed * msg_cap).min(msg_cap);
        self.byte_tokens = (self.byte_tokens + elapsed * byte_cap / 60.0).min(byte_cap);
        if self.msg_tokens >= 1.0 && self.byte_tokens >= bytes as f64 {
            self.msg_tokens -= 1.0;
            self.byte_tokens -= bytes as f64;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP front door: /healthz, upgrade detection, then the WebSocket handshake
// ---------------------------------------------------------------------------

/// Accept loop. Runs until `shutdown` resolves or the listener fails.
pub async fn serve(listener: TcpListener, config: Config, shutdown: impl Future<Output = ()>) -> std::io::Result<()> {
    let state = Arc::new(State { config, rooms: Mutex::new(HashMap::new()), ips: Mutex::new(HashMap::new()) });
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, peer, state).await;
                        });
                    }
                    Err(_) => {
                        // Transient accept error (e.g. fd exhaustion): back
                        // off briefly instead of spinning. Never log peer or
                        // room details: the room id is a credential.
                        sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
}

const MAX_HEADER_BYTES: usize = 8192;

async fn handle_connection(mut stream: TcpStream, peer: SocketAddr, state: Arc<State>) {
    let config = &state.config;
    // Peek at the request headers without consuming them: /healthz and plain
    // HTTP errors are answered here, WebSocket upgrades are handed to
    // tungstenite untouched.
    let deadline = Instant::now() + config.handshake_timeout;
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let mut peeked: usize;
    loop {
        match timeout(deadline.saturating_duration_since(Instant::now()), stream.peek(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => peeked = n,
        }
        let head = &buf[..peeked];
        if head.windows(4).any(|w| w == b"\r\n\r\n") || peeked == MAX_HEADER_BYTES {
            break;
        }
        if Instant::now() >= deadline {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let head = String::from_utf8_lossy(&buf[..peeked]).into_owned();
    let mut first_line = head.lines().next().unwrap_or("").split_whitespace();
    let method = first_line.next().unwrap_or("").to_string();
    let target = first_line.next().unwrap_or("").to_string();
    let path = target.split('?').next().unwrap_or("").to_string();
    let is_upgrade = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("upgrade:") && lower.contains("websocket")
    });

    if path == "/healthz" {
        let (status, body) =
            if method == "GET" || method == "HEAD" { ("200 OK", "ok\n") } else { ("405 Method Not Allowed", "method not allowed\n") };
        respond_plain(&mut stream, status, body, method == "HEAD").await;
        return;
    }
    if !is_upgrade {
        let (status, body) = if path == "/host" || path == "/join" {
            ("426 Upgrade Required", "websocket upgrade required\n")
        } else {
            ("404 Not Found", "not found\n")
        };
        respond_plain(&mut stream, status, body, false).await;
        return;
    }

    // WebSocket upgrade: reserve the place in the room inside the handshake
    // callback, which runs synchronously before the 101 response is sent.
    let (tx, rx) = mpsc::channel::<Out>(config.outbound_queue_msgs.max(1));
    let (kill_tx, kill_rx) = watch::channel(None);
    let endpoint = Endpoint::new(tx, kill_tx, config.outbound_queue_bytes);
    let slot: Arc<Mutex<Option<Session>>> = Arc::new(Mutex::new(None));
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(config.max_message_size))
        .max_frame_size(Some(config.max_message_size))
        .read_buffer_size(64 * 1024)
        .write_buffer_size(64 * 1024)
        .max_write_buffer_size(config.max_message_size + 64 * 1024);

    let callback_state = state.clone();
    let callback_endpoint = endpoint.clone();
    let callback_slot = slot.clone();
    let trust_proxy = config.trust_proxy;
    let callback = move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let uri = request.uri();
        let role_is_host = match uri.path() {
            "/host" => true,
            "/join" => false,
            _ => return Err(error_response(StatusCode::NOT_FOUND, "not found")),
        };
        let mut room_id: Option<&str> = None;
        for pair in uri.query().unwrap_or("").split('&') {
            if let Some(value) = pair.strip_prefix("room=") {
                if room_id.is_some() {
                    return Err(error_response(StatusCode::BAD_REQUEST, "duplicate room"));
                }
                room_id = Some(value);
            }
        }
        let room_id = match room_id {
            Some(id) if valid_room_id(id) => id,
            _ => return Err(error_response(StatusCode::BAD_REQUEST, "invalid room id")),
        };
        let ip = if trust_proxy { proxy_ip(request).unwrap_or_else(|| peer.ip()) } else { peer.ip() };
        match callback_state.reserve(role_is_host, room_id, ip, callback_endpoint.clone()) {
            Ok(session) => {
                *callback_slot.lock().unwrap() = Some(session);
                Ok(response)
            }
            Err((status, message)) => Err(error_response(status, message)),
        }
    };

    let handshake =
        timeout(deadline.saturating_duration_since(Instant::now()), accept_hdr_async_with_config(stream, callback, Some(ws_config))).await;
    let ws = match handshake {
        Ok(Ok(ws)) => ws,
        _ => {
            // Handshake failed or timed out after a reservation was made:
            // give the place back (the host was never told about a guest).
            if let Some(session) = slot.lock().unwrap().take() {
                state.release(&session);
            }
            return;
        }
    };
    let mut session = match slot.lock().unwrap().take() {
        Some(session) => session,
        None => return, // cannot happen: Ok handshake implies reservation
    };

    if let Role::Guest(guest_id) = session.role {
        session.announced = session.room.host.enqueue(Out::Binary(host_frame(TAG_JOINED, guest_id, &[])));
    }

    run_session(ws, rx, kill_rx, &session, &state).await;
    state.release(&session);
}

fn error_response(status: StatusCode, message: &'static str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(message.to_string()));
    *response.status_mut() = status;
    response
}

/// Client IP from proxy headers. Only consulted when `trust_proxy` is on.
fn proxy_ip(request: &Request) -> Option<IpAddr> {
    let headers = request.headers();
    if let Some(value) = headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()) {
        if let Ok(ip) = value.trim().parse() {
            return Some(ip);
        }
    }
    if let Some(value) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = value.split(',').next() {
            if let Ok(ip) = first.trim().parse() {
                return Some(ip);
            }
        }
    }
    None
}

/// Consume the request headers and answer a plain HTTP response, then close.
async fn respond_plain(stream: &mut TcpStream, status: &str, body: &str, head_only: bool) {
    // Drain whatever the client sent (bounded) so the response is not lost
    // to a TCP reset caused by unread data.
    let mut scratch = [0u8; 4096];
    let mut drained = 0usize;
    loop {
        match timeout(Duration::from_millis(200), stream.read(&mut scratch)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                drained += n;
                if drained >= MAX_HEADER_BYTES {
                    break;
                }
            }
        }
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        if head_only { "" } else { body }
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

// ---------------------------------------------------------------------------
// One live connection
// ---------------------------------------------------------------------------

async fn run_session(
    ws: WebSocketStream<TcpStream>,
    mut rx: mpsc::Receiver<Out>,
    mut kill_rx: watch::Receiver<Option<(CloseCode, &'static str)>>,
    session: &Session,
    state: &State,
) {
    let config = &state.config;
    let (mut sink, mut stream) = ws.split();
    let queued_bytes = session.endpoint.queued_bytes.clone();
    let writer = tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            let len = out.payload_len();
            let message = match out {
                Out::Binary(data) => Message::Binary(data.into()),
                Out::Ping(data) => Message::Ping(data.into()),
                Out::Pong(data) => Message::Pong(data.into()),
                Out::Close(code, reason) => Message::Close(Some(CloseFrame { code, reason: reason.into() })),
            };
            let is_close = matches!(message, Message::Close(_));
            let sent = sink.send(message).await;
            if len > 0 {
                queued_bytes.fetch_sub(len, Ordering::SeqCst);
            }
            if sent.is_err() || is_close {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let mut rate = RateLimiter::new(config);
    let mut last_activity = Instant::now();
    let room_deadline = session.room.created + config.room_lifetime;
    let mut ping_tick = tokio::time::interval(config.ping_interval);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await; // consume the immediate first tick

    let (mut close_code, mut close_reason) = (CloseCode::Normal, "bye");
    'read: loop {
        if let Some((code, reason)) = *kill_rx.borrow() {
            close_code = code;
            close_reason = reason;
            break;
        }
        tokio::select! {
            incoming = stream.next() => {
                let message = match incoming {
                    Some(Ok(message)) => message,
                    Some(Err(WsError::Capacity(CapacityError::MessageTooLong { .. }))) => {
                        close_code = CloseCode::Size;
                        close_reason = "message too big";
                        break 'read;
                    }
                    Some(Err(_)) | None => break 'read,
                };
                last_activity = Instant::now();
                let payload_len = match &message {
                    Message::Binary(data) => data.len(),
                    Message::Text(text) => text.len(),
                    Message::Ping(data) | Message::Pong(data) => data.len(),
                    _ => 0,
                };
                if !rate.allow(config, payload_len) {
                    close_code = CloseCode::Again;
                    close_reason = "rate limit";
                    break 'read;
                }
                match message {
                    Message::Binary(data) => {
                        if data.len() > config.max_message_size {
                            close_code = CloseCode::Size;
                            close_reason = "message too big";
                            break 'read;
                        }
                        match session.role {
                            Role::Guest(guest_id) => {
                                session.room.host.enqueue(Out::Binary(
                                    host_frame(TAG_DATA, guest_id, &data),
                                ));
                            }
                            Role::Host => {
                                if data.len() < HOST_HEADER_LEN || (data[0] != TAG_DATA && data[0] != TAG_CLOSE_GUEST) {
                                    close_code = CloseCode::Policy;
                                    close_reason = "bad host frame";
                                    break 'read;
                                }
                                let guest_id = u32::from_be_bytes(
                                    data[1..HOST_HEADER_LEN].try_into().unwrap(),
                                );
                                let target = {
                                    let inner = session.room.inner.lock().unwrap();
                                    inner.guests.get(&guest_id).cloned()
                                };
                                // Unknown guest id: drop silently. The guest
                                // may have left while the host was sending.
                                if let Some(target) = target {
                                    if data[0] == TAG_CLOSE_GUEST {
                                        target.kill(CloseCode::Normal, "host ended your session");
                                    } else {
                                        target.enqueue(Out::Binary(
                                            data[HOST_HEADER_LEN..].to_vec(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Message::Text(_) => {
                        close_code = CloseCode::Unsupported;
                        close_reason = "binary only";
                        break 'read;
                    }
                    Message::Ping(data) => {
                        // tungstenite also queues its own pong; sending ours
                        // through the writer is what actually flushes a pong
                        // while the writer would otherwise sit idle. A
                        // duplicate pong is harmless.
                        session.endpoint.enqueue_control(Out::Pong(data.to_vec()));
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break 'read,
                    Message::Frame(_) => {}
                }
            }
            changed = kill_rx.changed() => {
                if changed.is_ok() {
                    if let Some((code, reason)) = *kill_rx.borrow() {
                        close_code = code;
                        close_reason = reason;
                    }
                }
                break 'read;
            }
            _ = ping_tick.tick() => {
                if !session.endpoint.enqueue_control(Out::Ping(Vec::new())) {
                    close_code = CloseCode::Again;
                    close_reason = "slow consumer";
                    break 'read;
                }
            }
            _ = sleep_until(last_activity + config.idle_timeout) => {
                close_code = CloseCode::Away;
                close_reason = "idle timeout";
                break 'read;
            }
            _ = sleep_until(room_deadline) => {
                close_code = CloseCode::Away;
                close_reason = "room expired";
                break 'read;
            }
        }
    }

    session.endpoint.enqueue_control(Out::Close(close_code, close_reason));
    // Give the writer a moment to flush the close frame; a peer that does
    // not read gets its socket dropped instead.
    let mut writer = writer;
    if timeout(Duration::from_secs(2), &mut writer).await.is_err() {
        writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_id_rules() {
        assert!(valid_room_id("0123456789abcdef")); // 16 chars, minimum
        assert!(valid_room_id(&"a".repeat(64))); // maximum
        assert!(valid_room_id("AbC_123-xyz_ABC-123")); // full charset
        assert!(!valid_room_id("0123456789abcde")); // 15 chars
        assert!(!valid_room_id(&"a".repeat(65)));
        assert!(!valid_room_id("0123456789abcde!")); // bad char
        assert!(!valid_room_id("0123456789abcde.")); // bad char
        assert!(!valid_room_id(""));
    }

    #[test]
    fn host_frames_are_tag_plus_big_endian_id() {
        assert_eq!(host_frame(TAG_JOINED, 1, &[]), vec![0x01, 0, 0, 0, 1]);
        assert_eq!(host_frame(TAG_DATA, 0x0102_0304, b"hi"), vec![0x03, 1, 2, 3, 4, b'h', b'i']);
        assert_eq!(host_frame(TAG_LEFT, u32::MAX, &[])[1..], [255, 255, 255, 255]);
    }

    #[test]
    fn production_defaults_match_the_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.bind, SocketAddr::from(([127, 0, 0, 1], 8787)));
        assert_eq!(cfg.max_guests_per_room, 8);
        assert_eq!(cfg.max_rooms_per_ip, 8);
        assert_eq!(cfg.max_message_size, 1024 * 1024);
        assert_eq!(cfg.max_msgs_per_sec, 200);
        assert_eq!(cfg.max_bytes_per_min, 64 * 1024 * 1024);
        assert_eq!(cfg.idle_timeout, Duration::from_secs(600));
        assert_eq!(cfg.room_lifetime, Duration::from_secs(12 * 3600));
    }

    #[tokio::test]
    async fn rate_limiter_bursts_then_refills() {
        let mut cfg = Config::default();
        cfg.max_msgs_per_sec = 3;
        cfg.max_bytes_per_min = 10;
        let mut rate = RateLimiter::new(&cfg);
        assert!(rate.allow(&cfg, 4));
        assert!(rate.allow(&cfg, 4));
        assert!(!rate.allow(&cfg, 4)); // byte bucket: 2 left
        assert!(rate.allow(&cfg, 2));
        assert!(!rate.allow(&cfg, 0)); // message bucket empty
        sleep(Duration::from_millis(400)).await; // ~1.2 msg tokens back
        assert!(rate.allow(&cfg, 0));
    }
}
