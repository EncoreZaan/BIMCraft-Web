//! The guest's side: one connection to the host, a thread that reads it and a writer thread. [`Guest::join`] returns once the
//! host's window has said its welcome, or with why it didn't.

use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use crate::noise::{self, Cipher, PROLOGUE};
use crate::wire::{self, Latest, Out, QUEUE};
use crate::{Code, Timing, Wake};

/// How long a guest waits for the window's welcome once it is in: the window builds it, the whole model with it. Once a
/// welcome in parts is coming, as long as it takes while the line lives (the reader's `silence` ends a dead one).
const WELCOME: Duration = Duration::from_secs(30);
/// What the reader thread says when a message in parts begins: never one of the host's ops, which are read before it.
use crate::wire::COMING;
/// The longest reason for an ending kept, in characters.
const MAX_WHY: usize = 300;

/// What happened, for the guest's window.
#[derive(Debug)]
pub enum GuestEvent {
    /// The host said something.
    Message(Value),
    /// The host ended the session, closed, or sent this guest away, and why.
    Ended(String),
    /// The host went without a word: the line broke, or it stopped.
    Lost(String),
}

pub struct Guest {
    tx: SyncSender<Out>,
    /// This window's presence waiting for the writer, the latest only.
    latest: Arc<Latest>,
    events: Receiver<GuestEvent>,
    /// What came after the welcome began in the background and before it was in: the host sent it after the welcome, so it
    /// comes first after it.
    early: std::sync::Mutex<std::collections::VecDeque<GuestEvent>>,
    stream: Option<TcpStream>,
    writer: Option<JoinHandle<()>>,
    /// Through the relay instead of a socket: the state machine the window pumps.
    web: Option<Box<WebGuest>>,
}

/// A guest through the relay: the same handshake, hello, welcome and frames as a TCP guest's, fed sealed
/// bytes by the window's pump instead of reader and writer threads.
struct WebGuest {
    buf: Vec<u8>,
    initiator: Option<noise::Initiator>,
    send: Option<Cipher>,
    recv: Option<Cipher>,
    hello: Value,
    out: Vec<u8>,
    next_bg: u32,
    /// Who this guest is, as the host said before the welcome.
    you: Value,
    welcome: Option<Result<Value, String>>,
    /// Messages in the background being gathered, by number: what has come and how long each is.
    gathering: std::collections::BTreeMap<u32, (Vec<u8>, usize)>,
    timing: Timing,
    events: Sender<GuestEvent>,
    welcome_coming: bool,
    /// The welcome is in (and may already have been taken by the window).
    welcomed: bool,
    since: web_time::Instant,
    last_heard: web_time::Instant,
    last_sent: web_time::Instant,
    dead: bool,
    queue: Option<Receiver<Out>>,
}

impl Guest {
    /// Joins the host at `addr` with `code`, says `hello` (the window's: its version, the person's name and the rest), and waits
    /// for the welcome. The error says why not, in words for the person joining.
    pub fn join(addr: SocketAddr, code: &Code, hello: Value, timing: Timing, wake: Wake) -> Result<(Guest, Value), String> {
        let mut s = TcpStream::connect_timeout(&addr, timing.handshake).map_err(|e| format!("couldn't reach {addr}: {e}"))?;
        let (guest, first) = Guest::on(&mut s, code, &hello, timing, wake).map_err(|e| format!("lost {addr} while joining: {e}"))?;
        let first = first.map_err(|why| why.to_string())?;
        match first {
            GuestEvent::Message(welcome) => Ok((guest, welcome)),
            GuestEvent::Ended(why) | GuestEvent::Lost(why) => Err(why),
        }
    }

    /// The handshake, the hello and the threads on a connection; then the first thing the host said.
    #[allow(clippy::type_complexity)]
    fn on(
        s: &mut TcpStream,
        code: &Code,
        hello: &Value,
        timing: Timing,
        wake: Wake,
    ) -> io::Result<(Guest, Result<GuestEvent, &'static str>)> {
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(timing.handshake))?;
        s.set_write_timeout(Some(timing.handshake))?;
        let (initiator, msg1) = noise::initiate(&code.psk(), PROLOGUE, b"", &crate::rand::SysRand).map_err(io::Error::other)?;
        // The host hangs up on a wrong code, a kicked guest or a locked-out address before or after the first message is out.
        let Ok(msg2) = wire::write_raw(s, &msg1).and_then(|()| wire::read_raw(s)) else {
            return Err(io::Error::other(
                "the host closed the connection during the handshake: check the code (after five wrong ones, wait a moment)",
            ));
        };
        let (_, t) = initiator.finish(&msg2).map_err(|e| io::Error::other(format!("{e}: check the code")))?;
        let (mut send, recv) = (t.send, t.recv);
        wire::write_frame(s, &mut send, hello)?;
        s.set_read_timeout(Some(timing.silence))?;
        s.set_write_timeout(Some(timing.silence))?;
        let (tx, rx) = sync_channel(QUEUE);
        let w = s.try_clone()?;
        let latest = Arc::new(Latest::default());
        let held = Arc::clone(&latest);
        let writer = std::thread::Builder::new()
            .name("cowork-writer".into())
            .spawn(move || wire::writer(w, send, rx, &held, timing.ping, crate::MAX_FRAME, false))?;
        let (etx, events) = channel();
        let r = s.try_clone()?;
        std::thread::Builder::new().name("cowork-host".into()).spawn(move || {
            // A reader that fails says how, rather than leaving the window with a line that closed for no reason.
            let said = etx.clone();
            let woken = Arc::clone(&wake);
            if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(r, recv, &etx, &wake))) {
                let what = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
                let why = format!("reading the host failed: {}", what.as_deref().unwrap_or("no reason given"));
                let _ = said.send(GuestEvent::Lost(why.chars().take(MAX_WHY).collect()));
                woken();
            }
        })?;
        let guest = Guest { tx, latest, events, early: Default::default(), stream: Some(s.try_clone()?), writer: Some(writer), web: None };
        // What the host sent before its welcome (a change being made as this guest came in) is in the welcome.
        let mut until = Some(web_time::Instant::now() + WELCOME);
        // Who this guest is comes before the welcome, which is the same for everyone who comes in on it.
        let mut you = Value::Null;
        let first = loop {
            let next = match until {
                Some(t) => guest.events.recv_timeout(t.saturating_duration_since(web_time::Instant::now())),
                None => guest.events.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match next {
                Ok(GuestEvent::Message(m)) if m["op"] == COMING && until.is_some() => until = None,
                Ok(GuestEvent::Message(m)) if m["op"] == "you" && you.is_null() => you = m["you"].clone(),
                // Once the welcome is on its way in the background, what comes is after it.
                Ok(GuestEvent::Message(m)) if m["op"] != "welcome" && until.is_none() => guest.later(GuestEvent::Message(m)),
                Ok(GuestEvent::Message(m)) if m["op"] != "welcome" => {}
                Ok(GuestEvent::Message(mut m)) => {
                    if let Some(o) = m.as_object_mut() {
                        o.entry("you").or_insert_with(|| std::mem::take(&mut you));
                    }
                    break Ok(GuestEvent::Message(m));
                }
                Ok(e) => break Ok(e),
                Err(RecvTimeoutError::Timeout) => break Err("the host's window didn't answer"),
                Err(RecvTimeoutError::Disconnected) => break Err("the connection to the host closed: this window stopped reading it"),
            }
        };
        Ok((guest, first))
    }

    /// Sends `msg` to the host; false once the connection is gone.
    pub fn send(&self, msg: &Value) -> bool {
        self.tx.try_send(Out::of(msg)).is_ok()
    }

    /// Sends this window's presence (`msg`) as its latest: it waits for the writer in place of the one before, so a big message
    /// going out ahead (an import) never has pointers pile up behind it. False once the connection is gone.
    pub fn present(&self, msg: &Value) -> bool {
        self.latest.put(0, wire::packed(msg), &self.tx)
    }

    /// The next thing that happened, if any.
    /// The line broken, as a network would break it.
    #[cfg(test)]
    pub(crate) fn cut(&self) {
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn try_event(&self) -> Option<GuestEvent> {
        self.first().or_else(|| self.events.try_recv().ok())
    }

    /// The next thing that happens within `wait`: a window waiting for the host's answer to a command.
    pub fn wait_event(&self, wait: Duration) -> Option<GuestEvent> {
        if self.web.is_some() {
            // A browser cannot wait: the answer comes on a later pass, through `try_event`.
            return self.try_event();
        }
        self.first().or_else(|| self.events.recv_timeout(wait).ok())
    }

    /// Whether this guest is through the relay.
    pub fn is_web(&self) -> bool {
        self.web.is_some()
    }

    fn later(&self, e: GuestEvent) {
        self.early.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(e);
    }

    fn first(&self) -> Option<GuestEvent> {
        self.early.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop_front()
    }
}

impl Drop for Guest {
    /// Says it leaves, and hangs up once that is out.
    fn drop(&mut self) {
        let _ = self.tx.try_send(Out::of(&json!({"op": "bye"})));
        let _ = self.tx.try_send(Out::End);
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// What the host says, until it ends or goes.
fn read(mut s: TcpStream, mut recv: Cipher, events: &Sender<GuestEvent>, wake: &Wake) {
    let mut gathering = wire::Gathering::default();
    let last = loop {
        let mut note = |m: Value| {
            let _ = events.send(GuestEvent::Message(m));
            wake();
        };
        match wire::read_host(&mut s, &mut recv, &mut gathering, &mut note) {
            Ok((msg, behind)) => match msg["op"].as_str() {
                Some("ping") => {}
                Some("ended") => {
                    let why = msg["why"].as_str().unwrap_or("the host ended the session");
                    break GuestEvent::Ended(why.chars().filter(|c| !c.is_control()).take(MAX_WHY).collect());
                }
                _ => {
                    if events.send(GuestEvent::Message(msg)).is_err() {
                        return;
                    }
                    if behind {
                        let _ = events.send(GuestEvent::Message(json!({"op": wire::DONE})));
                    }
                    wake();
                }
            },
            Err(e) if wire::timed_out(&e) => break GuestEvent::Lost("no word from the host for a while: the line may have broken".into()),
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => break GuestEvent::Lost(e.to_string()),
            // Why, too: a line that closed and a message this side can't read look alike to the person joining.
            Err(e) => break GuestEvent::Lost(format!("the connection to the host closed: {e}").chars().take(MAX_WHY).collect()),
        }
    };
    let _ = events.send(last);
    wake();
}

impl Guest {
    /// Joins through the relay: the handshake's first message is ready in [`Guest::drain_web`]; the
    /// window feeds the host's sealed bytes with [`Guest::feed_web`] and takes the welcome with
    /// [`Guest::take_welcome`] once it is in. Nothing waits: a browser has no thread to wait on.
    pub fn join_web(code: &Code, hello: Value, timing: Timing) -> Result<Guest, String> {
        let (initiator, msg1) = noise::initiate(&code.psk(), PROLOGUE, b"", &crate::rand::SysRand).map_err(|e| e.to_string())?;
        let out = wire::raw_bytes(&msg1).map_err(|e| e.to_string())?;
        // The queue the window drains itself: kept beside the guest, not in a writer thread.
        let (queue_tx, queue_rx) = sync_channel(QUEUE);
        let (etx, events) = channel();
        let now = web_time::Instant::now();
        Ok(Guest {
            tx: queue_tx,
            latest: Arc::new(Latest::default()),
            events,
            early: Default::default(),
            stream: None,
            writer: None,
            web: Some(Box::new(WebGuest {
                buf: Vec::new(),
                initiator: Some(initiator),
                send: None,
                recv: None,
                hello,
                out,
                next_bg: 0,
                you: Value::Null,
                welcome: None,
                gathering: Default::default(),
                timing,
                events: etx,
                welcome_coming: false,
                welcomed: false,
                since: now,
                last_heard: now,
                last_sent: now,
                dead: false,
                queue: None,
            })),
        }
        .with_queue(queue_rx))
    }

    fn with_queue(mut self, rx: Receiver<Out>) -> Guest {
        if let Some(web) = &mut self.web {
            web.queue = Some(rx);
        }
        self
    }

    /// Sealed bytes from the host, through the relay.
    pub fn feed_web(&mut self, bytes: &[u8]) {
        let Some(web) = &mut self.web else { return };
        if web.dead {
            return;
        }
        web.buf.extend_from_slice(bytes);
        web.last_heard = web_time::Instant::now();
        // The handshake's answer first: a 2-byte length and the message.
        if web.initiator.is_some() {
            if web.buf.len() < 2 {
                return;
            }
            let len = usize::from(u16::from_be_bytes([web.buf[0], web.buf[1]]));
            if len > 1024 {
                return web.fail("the host closed the connection during the handshake: check the code");
            }
            if web.buf.len() < 2 + len {
                return;
            }
            let msg2: Vec<u8> = web.buf.drain(..2 + len).skip(2).collect();
            let Some(initiator) = web.initiator.take() else { return };
            match initiator.finish(&msg2) {
                Ok((_, t)) => {
                    web.send = Some(t.send);
                    web.recv = Some(t.recv);
                    let hello = web.hello.clone();
                    if let Some(send) = &mut web.send {
                        match wire::seal_packed(send, hello.to_string().as_bytes(), false, &mut web.next_bg) {
                            Ok(sealed) => web.out.extend(sealed),
                            Err(e) => return web.fail(&format!("lost the host while joining: {e}")),
                        }
                    }
                }
                Err(e) => return web.fail(&format!("{e}: check the code")),
            }
        }
        // Then frames, as many as are whole.
        loop {
            if web.buf.len() < 4 {
                return;
            }
            let len = u32::from_be_bytes([web.buf[0], web.buf[1], web.buf[2], web.buf[3]]) as usize;
            if len > crate::MAX_FRAME + 16 {
                return web.fail("the connection to the host closed: a message longer than any may be");
            }
            if web.buf.len() < 4 + len {
                return;
            }
            let sealed: Vec<u8> = web.buf.drain(..4 + len).skip(4).collect();
            let Some(recv) = &mut web.recv else { return };
            let plain = match recv.open(&sealed) {
                Ok(p) => p,
                Err(e) => return web.fail(&format!("the connection to the host closed: {e}")),
            };
            web.take_plain(plain, &self.early);
            if web.dead {
                return;
            }
        }
    }

    /// The relay line is gone.
    pub fn gone_web(&mut self, why: &str) {
        if let Some(web) = &mut self.web {
            web.fail(why);
        }
    }

    /// The welcome, once it is in (or why there is none). Taken once.
    pub fn take_welcome(&mut self) -> Option<Result<Value, String>> {
        self.web.as_mut().and_then(|web| web.welcome.take())
    }

    /// What to send the relay now: queued messages sealed, and a ping on a quiet line. Also says so
    /// when the host has been silent too long, or never welcomed this guest.
    pub fn drain_web(&mut self) -> Vec<u8> {
        let Some(web) = &mut self.web else { return Vec::new() };
        if !web.dead {
            if let (Some(send), Some(queue)) = (&mut web.send, &web.queue) {
                loop {
                    let bytes = match queue.try_recv() {
                        Ok(Out::Frame(bytes)) => bytes,
                        Ok(Out::Latest(from)) => match self.latest.take(from) {
                            Some(bytes) => bytes,
                            None => continue,
                        },
                        Ok(Out::End) | Err(_) => break,
                    };
                    match wire::seal_packed(send, &bytes, false, &mut web.next_bg) {
                        Ok(sealed) => web.out.extend(sealed),
                        Err(_) => break,
                    }
                }
            }
            let now = web_time::Instant::now();
            if !web.welcomed && web.welcome.is_none() && !web.welcome_coming && web.since.elapsed() > WELCOME {
                web.welcome = Some(Err("the host's window didn't answer".into()));
                web.dead = true;
            } else if web.last_heard.elapsed() > web.timing.silence {
                web.fail("no word from the host for a while: the line may have broken");
            } else if web.out.is_empty() && web.send.is_some() && web.last_sent.elapsed() > web.timing.ping {
                if let Some(send) = &mut web.send {
                    if let Ok(ping) = wire::seal_packed(send, br#"{"op":"ping"}"#, false, &mut web.next_bg) {
                        web.out.extend(ping);
                    }
                }
            }
            if !web.out.is_empty() {
                web.last_sent = now;
            }
        }
        std::mem::take(&mut web.out)
    }

    /// Says it leaves, sealed and ready to send before the window hangs up the relay line.
    pub fn leave_web(&mut self) -> Vec<u8> {
        let _ = self.tx.try_send(Out::of(&json!({"op": "bye"})));
        self.drain_web()
    }
}

impl WebGuest {
    /// The line is over, with why: the welcome fails if it never came, else the window hears it lost.
    fn fail(&mut self, why: &str) {
        if self.dead {
            return;
        }
        self.dead = true;
        let why: String = why.chars().filter(|c| !c.is_control()).take(MAX_WHY).collect();
        if !self.welcomed && self.welcome.is_none() {
            self.welcome = Some(Err(why));
        } else {
            let _ = self.events.send(GuestEvent::Lost(why));
        }
    }

    fn ended(&mut self, why: &str) {
        if self.dead {
            return;
        }
        self.dead = true;
        let why: String = why.chars().filter(|c| !c.is_control()).take(MAX_WHY).collect();
        if !self.welcomed && self.welcome.is_none() {
            self.welcome = Some(Err(why));
        } else {
            let _ = self.events.send(GuestEvent::Ended(why));
        }
    }

    /// One opened frame from the host: a message, or a part of one in the background.
    fn take_plain(&mut self, plain: Vec<u8>, early: &std::sync::Mutex<std::collections::VecDeque<GuestEvent>>) {
        match plain.first() {
            Some(&wire::BG_START) => {
                let id = plain.get(1..5).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
                let total = plain.get(5..13).and_then(|b| b.try_into().ok()).map(u64::from_be_bytes);
                let (Some(id), Some(total)) = (id, total) else {
                    return self.fail("the connection to the host closed: a message in the background of no length");
                };
                if total > crate::MAX_INFLATED as u64 || self.gathering.len() >= 4 || self.gathering.contains_key(&id) {
                    return self.fail("the host's project is too big for this browser to receive");
                }
                if self.welcome.is_none() {
                    self.welcome_coming = true;
                }
                self.gathering.insert(id, (Vec::new(), total as usize));
                let _ = self.events.send(GuestEvent::Message(json!({"op": wire::COMING, "id": id, "total": total})));
            }
            Some(&wire::BG_PART) => {
                let id = plain.get(1..5).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
                let (Some(id), Some(part)) = (id, plain.get(5..)) else {
                    return self.fail("the connection to the host closed: a part of no message");
                };
                let Some((whole, size)) = self.gathering.get_mut(&id) else {
                    return self.fail("the connection to the host closed: a part of no message in the background");
                };
                if whole.len() + part.len() > *size {
                    return self.fail("the connection to the host closed: a message's parts that don't add up");
                }
                whole.extend_from_slice(part);
                let (done, total) = (whole.len(), *size);
                if done < total {
                    if done % (1 << 20) < part.len() {
                        let _ =
                            self.events.send(GuestEvent::Message(json!({"op": wire::PROGRESS, "id": id, "done": done, "total": total})));
                    }
                    return;
                }
                let Some((whole, _)) = self.gathering.remove(&id) else { return };
                match wire::decode(whole, crate::MAX_INFLATED as u64) {
                    Ok(msg) => {
                        self.take_message(msg, early, true);
                        let _ = self.events.send(GuestEvent::Message(json!({"op": wire::DONE})));
                    }
                    Err(e) => self.fail(&format!("the connection to the host closed: {e}")),
                }
            }
            _ => match wire::decode(plain, crate::MAX_INFLATED as u64) {
                Ok(msg) => self.take_message(msg, early, false),
                Err(e) => self.fail(&format!("the connection to the host closed: {e}")),
            },
        }
    }

    fn take_message(&mut self, msg: Value, early: &std::sync::Mutex<std::collections::VecDeque<GuestEvent>>, behind: bool) {
        match msg["op"].as_str() {
            Some("ping") => {}
            Some("ended") => self.ended(msg["why"].as_str().unwrap_or("the host ended the session")),
            Some("you") if self.welcome.is_none() && self.you.is_null() => self.you = msg["you"].clone(),
            Some("welcome") if !self.welcomed => {
                self.welcomed = true;
                let mut msg = msg;
                if let Some(o) = msg.as_object_mut() {
                    o.entry("you").or_insert_with(|| std::mem::take(&mut self.you));
                }
                self.welcome = Some(Ok(msg));
                self.welcome_coming = false;
            }
            _ if self.welcome.is_none() && !behind => {
                // Before the welcome, and not after it in the background: it is in the welcome.
                if self.welcome_coming {
                    early.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(GuestEvent::Message(msg));
                }
            }
            _ => {
                let _ = self.events.send(GuestEvent::Message(msg));
            }
        }
    }
}
