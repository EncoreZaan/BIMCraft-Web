//! The host's side: a listening port, a thread for each guest that reads what it says, a writer thread for each that sends
//! what the window queues, and the discovery answer. The window takes [`HostEvent`]s and sends with [`Host::send`] and
//! [`Host::broadcast`]; presence is relayed to the other guests by the guest's own thread, without waiting for a frame.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use web_time::Instant;

use serde_json::{Value, json};

use crate::noise::{self, PROLOGUE};
use crate::wire::{self, Latest, Out, QUEUE};
use crate::{Code, KNOCK_WAIT, MAX_GUESTS, MAX_NAME, MAX_RATE, Timing, Wake, discovery, knock};

/// How many connections may be in their handshake at once: the rest are closed as they come.
const MAX_PENDING: usize = 16;
/// Wrong codes from one address before it waits.
const LOCKOUT_AFTER: u32 = 5;
/// The most knocks waiting for the host's window at once.
const MAX_KNOCKS: usize = 3;
/// What guests are told when the host goes without saying why.
const CLOSED: &str = "the host closed the session";

pub struct HostConfig {
    /// Where it listens: 0.0.0.0 and the session port, unless the user says otherwise.
    pub addr: SocketAddr,
    /// The host's version: a guest must have the same.
    pub version: String,
    /// What the LAN is told: the host's name and the project's.
    pub name: String,
    pub project: String,
    /// The UDP port it answers "who hosts?" on, or none when it isn't visible on the network (0: any, for tests).
    pub discovery: Option<u16>,
    pub timing: Timing,
    pub wake: Wake,
}

/// What happened, for the host's window.
#[derive(Debug)]
pub enum HostEvent {
    /// A guest came in: its number, its name (made safe), its colour (by join order, the host's is 0) and its hello as it said it.
    Joined { peer: u32, name: String, colour: usize, hello: Value },
    /// A guest said something (presence too, which the other guests already have).
    Message { peer: u32, msg: Value },
    /// A guest went: it left, was kicked, fell silent, flooded or broke the line.
    Left { peer: u32, why: String },
    /// Someone without the code asks to join, as `name`: the window lets it in or not ([`Host::answer_knock`]) once the person
    /// knocking has read out the same `digits`.
    Knock { knock: u32, name: String, digits: String },
    /// A knock nobody answered in [`KNOCK_WAIT`] is over.
    KnockGone { knock: u32 },
}

/// A guest in the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub id: u32,
    pub name: String,
    pub colour: usize,
}

struct Peer {
    person: Person,
    ip: IpAddr,
    tx: SyncSender<Out>,
    /// The others' presence waiting for its writer, the latest of each.
    latest: Arc<Latest>,
    /// The connection, on the desktop; a guest through the relay has none (its bytes go through [`WebConn`]).
    stream: Option<TcpStream>,
    writer: Option<JoinHandle<()>>,
    /// What waits to go to a relay guest, drained by the window's pump instead of a writer thread.
    rx: Option<Receiver<Out>>,
    /// The relay's number for this guest, when it came through one.
    web_id: Option<u32>,
}

/// What the window must send to the relay for a web guest, in order.
#[derive(Debug)]
pub enum WebOut {
    /// Sealed bytes for the guest the relay numbers this.
    Data(u32, Vec<u8>),
    /// The relay should hang up on this guest (it was kicked, dismissed, or the session ended).
    Close(u32),
}

/// One guest connection through the relay, as a state machine the window pumps: the same handshake, hello
/// and frames as a TCP guest's, fed bytes instead of reading a socket. The relay only carries the sealed
/// stream; it never sees the code or the model.
struct WebConn {
    buf: Vec<u8>,
    stage: WebStage,
    send: Option<crate::noise::Cipher>,
    recv: Option<crate::noise::Cipher>,
    /// The person number once in.
    person: Option<u32>,
    out: Vec<u8>,
    next_bg: u32,
    since: Instant,
    last_heard: Instant,
    last_sent: Instant,
    rate_since: Instant,
    rate: u32,
    closing: bool,
}

#[derive(PartialEq)]
enum WebStage {
    Handshake,
    Hello,
    In,
    Done,
}

/// What the host's threads share.
struct Shared {
    code: Code,
    version: String,
    timing: Timing,
    wake: Wake,
    events: Sender<HostEvent>,
    stop: AtomicBool,
    peers: Mutex<Vec<Peer>>,
    next: AtomicU32,
    pending: AtomicUsize,
    /// Wrong codes by address: how many, and when the last was.
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    /// The addresses of guests kicked: not let in again while the session lasts.
    banned: Mutex<HashSet<IpAddr>>,
    /// Whether it takes knocks; the addresses knocking now, and where each knock's answer goes.
    knocks: AtomicBool,
    knocking: Mutex<HashSet<IpAddr>>,
    answers: Mutex<HashMap<u32, Sender<bool>>>,
    /// Guests through the relay, by the relay's number for each.
    web: Mutex<HashMap<u32, WebConn>>,
    /// What a closed web host still had to say, for the window to send before it hangs up.
    web_final: Mutex<Vec<WebOut>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sends to the guests from any thread, as [`Host::send`] does: the assistant's, whose turn runs on a guest's key.
#[derive(Clone)]
pub struct Mailer(Arc<Shared>);

impl Mailer {
    pub fn send(&self, peer: u32, msg: &Value) -> bool {
        let peers = lock(&self.0.peers);
        peers.iter().find(|p| p.person.id == peer).is_some_and(|p| Shared::queue(p, Out::of(msg)))
    }
}

impl Shared {
    fn event(&self, e: HostEvent) {
        let _ = self.events.send(e);
        (self.wake)();
    }

    fn locked_out(&self, ip: IpAddr) -> bool {
        let mut failures = lock(&self.failures);
        match failures.get(&ip) {
            Some((n, last)) if *n >= LOCKOUT_AFTER && last.elapsed() < self.timing.lockout => true,
            Some((n, _)) if *n >= LOCKOUT_AFTER => {
                failures.remove(&ip);
                false
            }
            _ => false,
        }
    }

    fn failed(&self, ip: IpAddr) {
        let mut failures = lock(&self.failures);
        let entry = failures.entry(ip).or_insert((0, Instant::now()));
        *entry = (entry.0 + 1, Instant::now());
    }

    /// Takes `id` out of the session, once: the writer hangs up after what it has queued, and the window hears why.
    fn remove(&self, id: u32, why: &str) -> Option<Peer> {
        let peer = {
            let mut peers = lock(&self.peers);
            let at = peers.iter().position(|p| p.person.id == id)?;
            peers.remove(at)
        };
        let _ = peer.tx.try_send(Out::End);
        // A relay guest has no writer thread: what was queued for it is sealed now, and the relay is told
        // to hang up once those bytes are out (`drain_web`).
        if let (Some(web_id), Some(rx)) = (peer.web_id, &peer.rx) {
            let mut web = lock(&self.web);
            if let Some(conn) = web.get_mut(&web_id) {
                seal_queued(conn, rx, &peer.latest);
                conn.closing = true;
                conn.person = None;
            }
        }
        self.event(HostEvent::Left { peer: id, why: why.to_string() });
        Some(peer)
    }

    /// Queues `out` for `peer`; one that isn't keeping up is hung up on.
    fn queue(peer: &Peer, out: Out) -> bool {
        match peer.tx.try_send(out) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                if let Some(stream) = &peer.stream {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

pub struct Host {
    shared: Arc<Shared>,
    events: Receiver<HostEvent>,
    /// Where the listener is, as this machine reaches it: to wake its thread when the host closes.
    local: SocketAddr,
    discovery: Option<u16>,
    closed: bool,
    /// Guests come through the relay instead of a listening port (a browser cannot listen).
    web: bool,
}

impl Host {
    /// Listens where `config` says, with a new code, and answers on the LAN if it says so. A discovery port that can't be had
    /// (another host on this machine has it) leaves the host listening but out of sight: [`Host::discovery_port`] says none.
    pub fn start(config: HostConfig) -> io::Result<Host> {
        let code = Code::new().map_err(io::Error::other)?;
        let listener = TcpListener::bind(config.addr)?;
        let at = listener.local_addr()?;
        let local = match at.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => SocketAddr::from((Ipv4Addr::LOCALHOST, at.port())),
            IpAddr::V6(ip) if ip.is_unspecified() => SocketAddr::from((Ipv6Addr::LOCALHOST, at.port())),
            _ => at,
        };
        let (tx, events) = channel();
        let shared = Arc::new(Shared {
            code,
            version: config.version.clone(),
            timing: config.timing,
            wake: config.wake,
            events: tx,
            stop: AtomicBool::new(false),
            peers: Mutex::new(Vec::new()),
            next: AtomicU32::new(1),
            pending: AtomicUsize::new(0),
            failures: Mutex::new(HashMap::new()),
            banned: Mutex::new(HashSet::new()),
            knocks: AtomicBool::new(true),
            knocking: Mutex::new(HashSet::new()),
            answers: Mutex::new(HashMap::new()),
            web: Mutex::new(HashMap::new()),
            web_final: Mutex::new(Vec::new()),
        });
        let discovery = config.discovery.and_then(|port| {
            let socket = UdpSocket::bind((at.ip(), port)).ok()?;
            let port = socket.local_addr().ok()?.port();
            let here = discovery::here(&config.name, &config.project, &config.version, at.port(), &shared.code.tag());
            let held = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("cowork-discovery".into())
                .spawn(move || discovery::answer(&socket, &here, &held.stop))
                .ok()?;
            Some(port)
        });
        let held = Arc::clone(&shared);
        std::thread::Builder::new().name("cowork-accept".into()).spawn(move || accept(&listener, &held))?;
        Ok(Host { shared, events, local, discovery, closed: false, web: false })
    }

    pub fn code(&self) -> &Code {
        &self.shared.code
    }

    /// The port guests connect to.
    pub fn port(&self) -> u16 {
        self.local.port()
    }

    /// The UDP port the host answers on, while it is visible on the network.
    pub fn discovery_port(&self) -> Option<u16> {
        self.discovery
    }

    /// The next thing that happened, if any.
    pub fn try_event(&self) -> Option<HostEvent> {
        self.events.try_recv().ok()
    }

    /// The guests, in join order.
    pub fn people(&self) -> Vec<Person> {
        lock(&self.shared.peers).iter().map(|p| p.person.clone()).collect()
    }

    /// Sends `msg` to one guest; false when it isn't there, or isn't keeping up (then it is hung up on).
    pub fn send(&self, peer: u32, msg: &Value) -> bool {
        self.mailer().send(peer, msg)
    }

    /// Whether someone without the code may knock (they may, until this says otherwise).
    pub fn set_knocks(&self, on: bool) {
        self.shared.knocks.store(on, Ordering::SeqCst);
    }

    /// The window's answer to a knock: let in (told the code) or turned away.
    pub fn answer_knock(&self, knock: u32, let_in: bool) {
        if let Some(tx) = lock(&self.shared.answers).get(&knock) {
            let _ = tx.send(let_in);
        }
    }

    /// Where guest `peer` connects from, as this machine sees it.
    pub fn ip_of(&self, peer: u32) -> Option<IpAddr> {
        lock(&self.shared.peers).iter().find(|p| p.person.id == peer).map(|p| p.ip)
    }

    /// What sends to a guest from another thread than the window's.
    pub fn mailer(&self) -> Mailer {
        Mailer(Arc::clone(&self.shared))
    }

    /// Sends a message already packed ([`wire::packed`]) to one guest: one packed for several, which share it.
    pub(crate) fn send_packed(&self, peer: u32, bytes: Arc<[u8]>) -> bool {
        lock(&self.shared.peers).iter().find(|p| p.person.id == peer).is_some_and(|p| Shared::queue(p, Out::Frame(bytes)))
    }

    /// The host window's presence (`msg`) to every guest, as the latest of the host's: it waits for each guest's writer in place
    /// of the one before, so it never fills a queue.
    pub fn present(&self, msg: &Value) {
        let bytes = wire::packed(msg);
        for p in lock(&self.shared.peers).iter() {
            p.latest.put(0, Arc::clone(&bytes), &p.tx);
        }
    }

    /// Sends `msg` to every guest but `except`, packed once for all of them.
    pub fn broadcast(&self, msg: &Value, except: Option<u32>) {
        self.broadcast_packed(&wire::packed(msg), except);
    }

    /// Sends a message already packed ([`wire::packed`]) to every guest but `except`.
    pub(crate) fn broadcast_packed(&self, bytes: &Arc<[u8]>, except: Option<u32>) {
        for p in lock(&self.shared.peers).iter().filter(|p| Some(p.person.id) != except) {
            Shared::queue(p, Out::Frame(Arc::clone(bytes)));
        }
    }

    /// Tells a guest it must go, and why, lets it go, and keeps its address out while the session lasts: the code alone would
    /// let it straight back in.
    pub fn kick(&self, peer: u32, why: &str) {
        let Some((p, ip)) = lock(&self.shared.peers).iter().find(|p| p.person.id == peer).map(|p| (p.tx.clone(), p.ip)) else { return };
        lock(&self.shared.banned).insert(ip);
        let _ = p.try_send(Out::of(&json!({"op": "ended", "why": why})));
        self.shared.remove(peer, &format!("kicked: {why}"));
    }

    /// Tells a guest its session is over, and why, and lets it go, for the host's own trouble (it couldn't send its project):
    /// unlike [`Host::kick`], its address may come back.
    pub fn dismiss(&self, peer: u32, why: &str) {
        let Some(p) = lock(&self.shared.peers).iter().find(|p| p.person.id == peer).map(|p| p.tx.clone()) else { return };
        let _ = p.try_send(Out::of(&json!({"op": "ended", "why": why})));
        self.shared.remove(peer, why);
    }

    /// Ends the session, telling every guest `why`.
    pub fn end(mut self, why: &str) {
        self.shut(why);
    }

    fn shut(&mut self, why: &str) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        self.shared.stop.store(true, Ordering::SeqCst);
        let peers = std::mem::take(&mut *lock(&self.shared.peers));
        for p in &peers {
            let _ = p.tx.try_send(Out::of(&json!({"op": "ended", "why": why})));
            let _ = p.tx.try_send(Out::End);
        }
        // What was said goes out before the window does: each writer is held to its write timeout.
        for mut p in peers {
            if let (Some(web_id), Some(rx)) = (p.web_id, &p.rx) {
                let mut web = lock(&self.shared.web);
                if let Some(conn) = web.get_mut(&web_id) {
                    seal_queued(conn, rx, &p.latest);
                    conn.closing = true;
                    conn.person = None;
                }
            }
            if let Some(w) = p.writer.take() {
                let _ = w.join();
            }
        }
        if self.web {
            // The window sends these, then hangs up its relay connection.
            let outs = self.drain_web();
            *lock(&self.shared.web_final) = outs;
            return;
        }
        // The listening thread sees the stop when its next connection comes: this one.
        let _ = TcpStream::connect_timeout(&self.local, Duration::from_millis(500));
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shut(CLOSED);
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else {
            // Out of file descriptors, say: waited out, not spun on.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if shared.pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING {
            shared.pending.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let held = Arc::clone(shared);
        let spawned = std::thread::Builder::new().name("cowork-guest".into()).spawn(move || {
            let mut joined = None;
            let _ = serve(stream, &held, &mut joined);
            if joined.is_none() {
                held.pending.fetch_sub(1, Ordering::SeqCst);
            }
        });
        if spawned.is_err() {
            shared.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A name as the session shows it: no control characters and none of Unicode's format ones, at most `max` characters,
/// `fallback` for one left with nothing. A format character can be invisible while it reorders or joins what is drawn, so
/// two people's names can be made to look alike.
pub(crate) fn clean(name: Option<&str>, max: usize, fallback: &str) -> String {
    let name: String = name.unwrap_or("").chars().filter(|c| !c.is_control() && !is_format(*c)).take(max).collect();
    let name = name.trim();
    if name.is_empty() { fallback.into() } else { name.to_string() }
}

/// Unicode's format characters (`\p{Cf}`), which std has no test for: overrides, isolates, zero-width spaces and joiners,
/// soft hyphens, tags. Most render as nothing but can reorder or join what is drawn, so one name can be made to look like
/// another's; the few that do show (U+0600, U+06DD, U+070F) go with them, because a name needs none of them.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// One connection: the handshake and the hello, then what the guest says until it goes. `joined` is its number once it is in.
fn serve(mut s: TcpStream, shared: &Shared, joined: &mut Option<u32>) -> io::Result<()> {
    let ip = s.peer_addr()?.ip();
    if shared.locked_out(ip) || lock(&shared.banned).contains(&ip) {
        return Ok(());
    }
    let timing = shared.timing;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(timing.handshake))?;
    s.set_write_timeout(Some(timing.handshake))?;
    let msg1 = wire::read_raw(&mut s)?;
    let rng = crate::rand::SysRand;
    // The code, or a knock under the key everyone knows (while the host takes them); anything else is a wrong code.
    let (msg2, mut t, knocked) = match noise::respond(&shared.code.psk(), PROLOGUE, &msg1, b"", &rng) {
        Ok((_, msg2, t)) => (msg2, t, false),
        Err(_) => match noise::respond(&knock::psk(), PROLOGUE, &msg1, b"", &rng) {
            Ok((_, msg2, t)) if shared.knocks.load(Ordering::SeqCst) => (msg2, t, true),
            _ => {
                shared.failed(ip);
                return Ok(());
            }
        },
    };
    wire::write_raw(&mut s, &msg2)?;
    if knocked {
        return answer_knock(&mut s, t, shared, ip);
    }
    let hello = wire::read_frame(&mut s, &mut t.recv)?;
    lock(&shared.failures).remove(&ip);
    let version = hello["version"].as_str().unwrap_or("none");
    let refused = if hello["op"] != "hello" {
        Some("a guest says hello first".to_string())
    } else if version != shared.version {
        Some(format!(
            "the host runs BIMCraft {} and you run {}: a session needs the same version on both",
            shared.version,
            version.chars().take(32).collect::<String>()
        ))
    } else if shared.stop.load(Ordering::SeqCst) {
        Some(CLOSED.to_string())
    } else {
        None
    };
    let name = clean(hello["name"].as_str(), MAX_NAME, "Guest");
    // In, under the lock so two can't take the last place, unless refused or full.
    let mut peers = lock(&shared.peers);
    if let Some(why) = refused.or_else(|| (peers.len() >= MAX_GUESTS).then(|| format!("the session is full: it takes {MAX_GUESTS} guests")))
    {
        drop(peers);
        return wire::write_frame(&mut s, &mut t.send, &json!({"op": "ended", "why": why}));
    }
    let colour = (1..).find(|c| peers.iter().all(|p| p.person.colour != *c)).unwrap_or(0);
    let person = Person { id: shared.next.fetch_add(1, Ordering::SeqCst), name: name.clone(), colour };
    let (tx, rx) = sync_channel(QUEUE);
    let (w, ping, frame) = (s.try_clone()?, timing.ping, timing.frame);
    let latest = Arc::new(Latest::default());
    let held = Arc::clone(&latest);
    let writer =
        std::thread::Builder::new().name("cowork-writer".into()).spawn(move || wire::writer(w, t.send, rx, &held, ping, frame, true))?;
    peers.push(Peer {
        person: person.clone(),
        ip,
        tx: tx.clone(),
        latest,
        stream: Some(s.try_clone()?),
        writer: Some(writer),
        rx: None,
        web_id: None,
    });
    drop(peers);
    let id = person.id;
    *joined = Some(id);
    shared.pending.fetch_sub(1, Ordering::SeqCst);
    s.set_read_timeout(Some(timing.silence))?;
    s.set_write_timeout(Some(timing.silence))?;
    shared.event(HostEvent::Joined { peer: id, name, colour: person.colour, hello });
    let why = listen(&mut s, &mut t.recv, shared, id, &tx);
    shared.remove(id, &why);
    Ok(())
}

/// A knock: the guest's commitment, the host's nonce, the guest's, the digits for the window, and its answer.
fn answer_knock(s: &mut TcpStream, mut t: noise::Transport, shared: &Shared, ip: IpAddr) -> io::Result<()> {
    let said = wire::read_frame(s, &mut t.recv)?;
    let mut end = |why: &str| wire::write_frame(s, &mut t.send, &json!({"op": "ended", "why": why}));
    let version = said["version"].as_str().unwrap_or("none");
    let Some(commitment) = knock::unhex(&said["commit"]).filter(|_| said["op"] == "knock") else {
        return end("a knock says knock first, with its commitment");
    };
    if version != shared.version {
        return end(&format!("the host runs BIMCraft {} and you run {}", shared.version, version.chars().take(32).collect::<String>()));
    }
    {
        let mut knocking = lock(&shared.knocking);
        if knocking.contains(&ip) || knocking.len() >= MAX_KNOCKS {
            drop(knocking);
            return end("the host has knocks waiting: try again in a moment");
        }
        knocking.insert(ip);
    }
    let result = knocked(s, &mut t, shared, ip, commitment, clean(said["name"].as_str(), MAX_NAME, "Guest"));
    lock(&shared.knocking).remove(&ip);
    result
}

/// [`answer_knock`] once the address holds its place among the knocks.
fn knocked(s: &mut TcpStream, t: &mut noise::Transport, shared: &Shared, ip: IpAddr, commitment: [u8; 32], name: String) -> io::Result<()> {
    let mine = knock::nonce().map_err(io::Error::other)?;
    wire::write_frame(s, &mut t.send, &json!({"op": "nonce", "nonce": mine.iter().map(|b| format!("{b:02x}")).collect::<String>()}))?;
    let said = wire::read_frame(s, &mut t.recv)?;
    let Some(theirs) = knock::unhex(&said["nonce"]).filter(|n| said["op"] == "reveal" && knock::kept(&commitment, n)) else {
        shared.failed(ip);
        return wire::write_frame(s, &mut t.send, &json!({"op": "ended", "why": "the knock's nonce isn't the one it promised"}));
    };
    let digits = knock::digits(&t.hash, &theirs, &mine);
    let (tx, rx) = channel();
    let id = shared.next.fetch_add(1, Ordering::SeqCst);
    lock(&shared.answers).insert(id, tx);
    shared.event(HostEvent::Knock { knock: id, name, digits });
    let answer = rx.recv_timeout(KNOCK_WAIT);
    lock(&shared.answers).remove(&id);
    let said = match answer {
        Ok(true) => json!({"op": "let_in", "code": shared.code.to_string()}),
        Ok(false) => {
            shared.failed(ip);
            json!({"op": "ended", "why": "the host didn't let you in"})
        }
        Err(_) => {
            shared.event(HostEvent::KnockGone { knock: id });
            json!({"op": "ended", "why": "the host didn't answer the knock"})
        }
    };
    wire::write_frame(s, &mut t.send, &said)
}

/// What a guest says, until it goes; why it went.
fn listen(s: &mut TcpStream, recv: &mut noise::Cipher, shared: &Shared, id: u32, tx: &SyncSender<Out>) -> String {
    let (mut since, mut count) = (Instant::now(), 0u32);
    loop {
        let msg = match wire::read_frame(s, recv) {
            Ok(msg) => msg,
            Err(e) if wire::timed_out(&e) => return "sent nothing for a while: the line may have broken".into(),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "the connection closed".into(),
            Err(e) => return format!("the connection broke: {e}"),
        };
        if since.elapsed() >= Duration::from_secs(1) {
            (since, count) = (Instant::now(), 0);
        }
        count += 1;
        if count > MAX_RATE {
            let _ = tx.try_send(Out::of(&json!({"op": "ended", "why": "you sent too many messages"})));
            return "sent too many messages".into();
        }
        match msg["op"].as_str() {
            Some("ping") => {}
            Some("bye") => return "left".into(),
            Some("presence") => {
                let mut relayed = msg.clone();
                relayed["from"] = json!(id);
                let bytes = wire::packed(&relayed);
                for p in lock(&shared.peers).iter().filter(|p| p.person.id != id) {
                    // Presence is the latest of a stream: only the last waits, and one that doesn't fit is let go.
                    p.latest.put(id, Arc::clone(&bytes), &p.tx);
                }
                shared.event(HostEvent::Message { peer: id, msg });
            }
            _ => shared.event(HostEvent::Message { peer: id, msg }),
        }
    }
}

/// What was queued for a relay guest, sealed into its outgoing bytes: the writer thread's work, done by
/// the window's pump. Presence goes as the latest of each sender, as on TCP.
fn seal_queued(conn: &mut WebConn, rx: &Receiver<Out>, latest: &Latest) {
    let Some(send) = &mut conn.send else { return };
    loop {
        let bytes = match rx.try_recv() {
            Ok(Out::Frame(bytes)) => bytes,
            Ok(Out::Latest(from)) => match latest.take(from) {
                Some(bytes) => bytes,
                None => continue,
            },
            Ok(Out::End) | Err(_) => break,
        };
        match wire::seal_packed(send, &bytes, true, &mut conn.next_bg) {
            Ok(sealed) => conn.out.extend(sealed),
            Err(_) => break,
        }
    }
    if !conn.out.is_empty() {
        conn.last_sent = Instant::now();
    }
}

impl Host {
    /// A host whose guests come through the relay (a browser tab, or a desktop window sharing a link):
    /// no listening port, no discovery, no knocks (the link carries the code). `config.addr` and
    /// `config.discovery` are ignored. The window feeds each guest's sealed bytes with [`Host::feed_web`]
    /// and sends what [`Host::drain_web`] gives it, once a pass.
    pub fn start_web(config: HostConfig) -> io::Result<Host> {
        let code = Code::new().map_err(io::Error::other)?;
        let (tx, events) = channel();
        let shared = Arc::new(Shared {
            code,
            version: config.version.clone(),
            timing: config.timing,
            wake: config.wake,
            events: tx,
            stop: AtomicBool::new(false),
            peers: Mutex::new(Vec::new()),
            next: AtomicU32::new(1),
            pending: AtomicUsize::new(0),
            failures: Mutex::new(HashMap::new()),
            banned: Mutex::new(HashSet::new()),
            knocks: AtomicBool::new(false),
            knocking: Mutex::new(HashSet::new()),
            answers: Mutex::new(HashMap::new()),
            web: Mutex::new(HashMap::new()),
            web_final: Mutex::new(Vec::new()),
        });
        Ok(Host { shared, events, local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), discovery: None, closed: false, web: true })
    }

    /// Whether guests come through the relay.
    pub fn is_web(&self) -> bool {
        self.web
    }

    /// Sealed bytes from the guest the relay numbers `web_id` (a new number is a new guest). The same
    /// handshake, hello and frames as a TCP guest's; a wrong code is hung up on before a byte is read.
    pub fn feed_web(&self, web_id: u32, bytes: &[u8]) {
        let mut conn = lock(&self.shared.web).remove(&web_id).unwrap_or_else(|| WebConn {
            buf: Vec::new(),
            stage: WebStage::Handshake,
            send: None,
            recv: None,
            person: None,
            out: Vec::new(),
            next_bg: 0,
            since: Instant::now(),
            last_heard: Instant::now(),
            last_sent: Instant::now(),
            rate_since: Instant::now(),
            rate: 0,
            closing: false,
        });
        if conn.stage != WebStage::Done {
            conn.buf.extend_from_slice(bytes);
            conn.last_heard = Instant::now();
            self.process_web(web_id, &mut conn);
        }
        lock(&self.shared.web).insert(web_id, conn);
        (self.shared.wake)();
    }

    /// The relay says this guest's line is gone.
    pub fn guest_gone_web(&self, web_id: u32) {
        let conn = lock(&self.shared.web).remove(&web_id);
        if let Some(person) = conn.and_then(|c| c.person) {
            self.shared.remove(person, "the connection closed");
        }
        (self.shared.wake)();
    }

    /// What to send the relay now, in order: each guest's sealed bytes, a ping where a line has been
    /// quiet, and hang-ups. Also ends guests that fell silent or never finished joining.
    pub fn drain_web(&self) -> Vec<WebOut> {
        // Queued messages first, sealed per guest.
        {
            let peers = lock(&self.shared.peers);
            let mut web = lock(&self.shared.web);
            for p in peers.iter() {
                if let (Some(web_id), Some(rx)) = (p.web_id, &p.rx) {
                    if let Some(conn) = web.get_mut(&web_id) {
                        seal_queued(conn, rx, &p.latest);
                    }
                }
            }
        }
        let timing = self.shared.timing;
        let mut outs = Vec::new();
        let mut silent = Vec::new();
        {
            let mut web = lock(&self.shared.web);
            let mut done = Vec::new();
            for (web_id, conn) in web.iter_mut() {
                let joining = conn.stage != WebStage::In;
                if !conn.closing
                    && ((joining && conn.since.elapsed() > timing.handshake) || (!joining && conn.last_heard.elapsed() > timing.silence))
                {
                    conn.closing = true;
                    if let Some(person) = conn.person {
                        silent.push(person);
                    }
                }
                if conn.stage == WebStage::In && !conn.closing && conn.out.is_empty() && conn.last_sent.elapsed() > timing.ping {
                    if let Some(send) = &mut conn.send {
                        if let Ok(ping) = wire::seal_packed(send, br#"{"op":"ping"}"#, false, &mut conn.next_bg) {
                            conn.out.extend(ping);
                            conn.last_sent = Instant::now();
                        }
                    }
                }
                if !conn.out.is_empty() {
                    outs.push(WebOut::Data(*web_id, std::mem::take(&mut conn.out)));
                }
                if conn.closing {
                    outs.push(WebOut::Close(*web_id));
                    done.push(*web_id);
                }
            }
            for web_id in done {
                web.remove(&web_id);
            }
        }
        for person in silent {
            self.shared.remove(person, "sent nothing for a while: the line may have broken");
        }
        outs
    }

    /// What a closed web host still had to say, once.
    pub fn web_final(&self) -> Vec<WebOut> {
        std::mem::take(&mut *lock(&self.shared.web_final))
    }

    /// Ends a relay session, returning what to send the relay before hanging up.
    pub fn end_web(mut self, why: &str) -> Vec<WebOut> {
        self.shut(why);
        self.web_final()
    }

    /// One relay guest's bytes taken in as far as they go: handshake, hello, then frames.
    fn process_web(&self, web_id: u32, conn: &mut WebConn) {
        let shared = &self.shared;
        loop {
            match conn.stage {
                WebStage::Handshake => {
                    if conn.buf.len() < 2 {
                        return;
                    }
                    let len = usize::from(u16::from_be_bytes([conn.buf[0], conn.buf[1]]));
                    if len > 1024 {
                        conn.stage = WebStage::Done;
                        conn.closing = true;
                        return;
                    }
                    if conn.buf.len() < 2 + len {
                        return;
                    }
                    let msg1: Vec<u8> = conn.buf.drain(..2 + len).skip(2).collect();
                    // The code only: no knocks through the relay, the link already carries the code.
                    match noise::respond(&shared.code.psk(), PROLOGUE, &msg1, b"", &crate::rand::SysRand) {
                        Ok((_, msg2, t)) => {
                            match wire::raw_bytes(&msg2) {
                                Ok(bytes) => conn.out.extend(bytes),
                                Err(_) => {
                                    conn.stage = WebStage::Done;
                                    conn.closing = true;
                                    return;
                                }
                            }
                            conn.send = Some(t.send);
                            conn.recv = Some(t.recv);
                            conn.stage = WebStage::Hello;
                        }
                        Err(_) => {
                            conn.stage = WebStage::Done;
                            conn.closing = true;
                            return;
                        }
                    }
                }
                WebStage::Hello => {
                    let Some(hello) = take_frame(conn) else { return };
                    let hello = match hello {
                        Ok(h) => h,
                        Err(_) => {
                            conn.stage = WebStage::Done;
                            conn.closing = true;
                            return;
                        }
                    };
                    let version = hello["version"].as_str().unwrap_or("none");
                    let refused = if hello["op"] != "hello" {
                        Some("a guest says hello first".to_string())
                    } else if version != shared.version {
                        Some(format!(
                            "the host runs BIMCraft {} and you run {}: a session needs the same version on both",
                            shared.version,
                            version.chars().take(32).collect::<String>()
                        ))
                    } else if shared.stop.load(Ordering::SeqCst) {
                        Some(CLOSED.to_string())
                    } else {
                        None
                    };
                    let name = clean(hello["name"].as_str(), MAX_NAME, "Guest");
                    let mut peers = lock(&shared.peers);
                    if let Some(why) = refused
                        .or_else(|| (peers.len() >= MAX_GUESTS).then(|| format!("the session is full: it takes {MAX_GUESTS} guests")))
                    {
                        drop(peers);
                        if let Some(send) = &mut conn.send {
                            let msg = json!({"op": "ended", "why": why});
                            if let Ok(sealed) = wire::seal_packed(send, msg.to_string().as_bytes(), false, &mut conn.next_bg) {
                                conn.out.extend(sealed);
                            }
                        }
                        conn.stage = WebStage::Done;
                        conn.closing = true;
                        return;
                    }
                    let colour = (1..).find(|c| peers.iter().all(|p| p.person.colour != *c)).unwrap_or(0);
                    let person = Person { id: shared.next.fetch_add(1, Ordering::SeqCst), name: name.clone(), colour };
                    let (tx, rx) = sync_channel(QUEUE);
                    peers.push(Peer {
                        person: person.clone(),
                        // Through the relay there is no address to ban or hand over to: loopback stands for "the relay".
                        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        tx,
                        latest: Arc::new(Latest::default()),
                        stream: None,
                        writer: None,
                        rx: Some(rx),
                        web_id: Some(web_id),
                    });
                    drop(peers);
                    conn.person = Some(person.id);
                    conn.stage = WebStage::In;
                    shared.event(HostEvent::Joined { peer: person.id, name, colour, hello });
                }
                WebStage::In => {
                    let Some(msg) = take_frame(conn) else { return };
                    let msg = match msg {
                        Ok(m) => m,
                        Err(e) => {
                            if let Some(person) = conn.person.take() {
                                conn.stage = WebStage::Done;
                                conn.closing = true;
                                shared.remove(person, &format!("the connection broke: {e}"));
                            }
                            return;
                        }
                    };
                    if conn.rate_since.elapsed() >= Duration::from_secs(1) {
                        conn.rate_since = Instant::now();
                        conn.rate = 0;
                    }
                    conn.rate += 1;
                    let Some(id) = conn.person else { return };
                    if conn.rate > MAX_RATE {
                        if let Some(send) = &mut conn.send {
                            let m = json!({"op": "ended", "why": "you sent too many messages"});
                            if let Ok(sealed) = wire::seal_packed(send, m.to_string().as_bytes(), false, &mut conn.next_bg) {
                                conn.out.extend(sealed);
                            }
                        }
                        conn.person = None;
                        conn.stage = WebStage::Done;
                        conn.closing = true;
                        shared.remove(id, "sent too many messages");
                        return;
                    }
                    match msg["op"].as_str() {
                        Some("ping") => {}
                        Some("bye") => {
                            conn.person = None;
                            conn.stage = WebStage::Done;
                            conn.closing = true;
                            shared.remove(id, "left");
                            return;
                        }
                        Some("presence") => {
                            let mut relayed = msg.clone();
                            relayed["from"] = json!(id);
                            let bytes = wire::packed(&relayed);
                            for p in lock(&shared.peers).iter().filter(|p| p.person.id != id) {
                                p.latest.put(id, Arc::clone(&bytes), &p.tx);
                            }
                            shared.event(HostEvent::Message { peer: id, msg });
                        }
                        _ => shared.event(HostEvent::Message { peer: id, msg }),
                    }
                }
                WebStage::Done => return,
            }
        }
    }
}

/// The next whole frame from a relay guest's buffer, opened and read as a message; none while it is
/// still coming. A guest's frames are never in parts (what it sends is held well under one).
fn take_frame(conn: &mut WebConn) -> Option<io::Result<Value>> {
    if conn.buf.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([conn.buf[0], conn.buf[1], conn.buf[2], conn.buf[3]]) as usize;
    if len > crate::MAX_FRAME + 16 {
        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "a message longer than any may be")));
    }
    if conn.buf.len() < 4 + len {
        return None;
    }
    let sealed: Vec<u8> = conn.buf.drain(..4 + len).skip(4).collect();
    let recv = conn.recv.as_mut()?;
    Some(
        recv.open(&sealed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            .and_then(|plain| wire::decode(plain, crate::MAX_INFLATED as u64)),
    )
}
