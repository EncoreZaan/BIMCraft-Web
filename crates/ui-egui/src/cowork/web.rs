//! Co-Work in a browser tab, through the blind relay: the window holds one WebSocket to the relay,
//! feeds the sealed bytes to the session (`bimcraft_cowork::live`, the same protocol as the desktop's
//! TCP) and sends what the session seals. The relay routes bytes by room and guest number; it never
//! sees the code or the model. Whoever has the session link (room and code) can join: that is what
//! sharing it means, and the dialog says so.

#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use bimcraft_cowork::live::{Hosting, JoiningWeb, VERSION};
use bimcraft_cowork::{Code, HostConfig, Timing, WebOut};
use egui::Context;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use super::{Dialog, GUEST, Live};
use crate::BimApp;
use crate::lang::{t, tf};

/// What the relay connection said, waiting for the window's next pass.
enum WsEvent {
    Open,
    Binary(Vec<u8>),
    Closed(String),
}

/// The window's relay connection and what it is for.
pub struct Transport {
    ws: web_sys::WebSocket,
    inbox: Rc<RefCell<VecDeque<WsEvent>>>,
    open: bool,
    /// Hosting: the room and the link to share. Joining/guest: neither.
    pub(crate) link: Option<String>,
    joining: Option<JoiningWeb>,
    host: bool,
    /// Frames sealed before the relay line opened, sent when it does.
    pending: Vec<Vec<u8>>,
}

impl Transport {
    fn send_frame(&mut self, frame: Vec<u8>) {
        if self.open {
            let _ = self.ws.send_with_u8_array(&frame);
        } else {
            self.pending.push(frame);
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        // The relay takes messages of at most 1 MiB; sealed streams chunk cleanly at any boundary.
        for chunk in bytes.chunks(256 << 10) {
            self.send_frame(chunk.to_vec());
        }
    }

    fn send_host(&mut self, outs: Vec<WebOut>) {
        for out in outs {
            match out {
                WebOut::Data(id, bytes) => {
                    for chunk in bytes.chunks(256 << 10) {
                        let mut frame = Vec::with_capacity(5 + chunk.len());
                        frame.push(0x03);
                        frame.extend(id.to_be_bytes());
                        frame.extend(chunk);
                        self.send_frame(frame);
                    }
                }
                WebOut::Close(id) => {
                    let mut frame = vec![0x04];
                    frame.extend(id.to_be_bytes());
                    self.send_frame(frame);
                }
            }
        }
    }
}

/// The room and code in a session link or a typed `room.code`.
pub(crate) fn parse_session(text: &str) -> Result<(String, Code), String> {
    let text = text.trim();
    let session = match text.split_once("session=") {
        Some((_, rest)) => rest.split('&').next().unwrap_or_default(),
        None => text,
    };
    let (room, code) = session.split_once('.').ok_or_else(|| t("That is no session link: it carries a room and a code").to_string())?;
    if !bimcraft_cowork::room_id_ok(room) {
        return Err(t("That is no session link: it carries a room and a code").to_string());
    }
    Ok((room.to_string(), Code::parse(code)?))
}

fn connect(ctx: &Context, url: &str) -> Result<(web_sys::WebSocket, Rc<RefCell<VecDeque<WsEvent>>>), String> {
    let ws = web_sys::WebSocket::new(url).map_err(|_| tf("Couldn't reach the relay at {}", &[url]))?;
    ws.set_binary_type(web_sys::BinaryType::Arraybuffer);
    let inbox: Rc<RefCell<VecDeque<WsEvent>>> = Rc::new(RefCell::new(VecDeque::new()));
    let wake = ctx.clone();
    let held = Rc::clone(&inbox);
    let onopen = Closure::wrap(Box::new(move || {
        held.borrow_mut().push_back(WsEvent::Open);
        wake.request_repaint();
    }) as Box<dyn FnMut()>);
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();
    let wake = ctx.clone();
    let held = Rc::clone(&inbox);
    let onmessage = Closure::wrap(Box::new(move |e: web_sys::MessageEvent| {
        if let Ok(buffer) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
            held.borrow_mut().push_back(WsEvent::Binary(js_sys::Uint8Array::new(&buffer).to_vec()));
            wake.request_repaint();
        }
    }) as Box<dyn FnMut(web_sys::MessageEvent)>);
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();
    let wake = ctx.clone();
    let held = Rc::clone(&inbox);
    let onclose = Closure::wrap(Box::new(move |e: web_sys::CloseEvent| {
        let why = if e.reason().is_empty() { t("the relay connection closed").to_string() } else { e.reason() };
        held.borrow_mut().push_back(WsEvent::Closed(why));
        wake.request_repaint();
    }) as Box<dyn FnMut(web_sys::CloseEvent)>);
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();
    let wake = ctx.clone();
    let held = Rc::clone(&inbox);
    let onerror = Closure::wrap(Box::new(move || {
        held.borrow_mut().push_back(WsEvent::Closed(t("the relay connection failed").to_string()));
        wake.request_repaint();
    }) as Box<dyn FnMut()>);
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
    onerror.forget();
    // A heartbeat of our own: pings and presence ride the frame clock, and a tab the browser
    // considers idle must still pump once a second or the other side hears silence and hangs up.
    let wake = ctx.clone();
    let tick = Closure::wrap(Box::new(move || wake.request_repaint()) as Box<dyn FnMut()>);
    if let Some(window) = web_sys::window() {
        let _ = window.set_interval_with_callback_and_timeout_and_arguments_0(tick.as_ref().unchecked_ref(), 1000);
    }
    tick.forget();
    Ok((ws, inbox))
}

impl BimApp {
    /// A session link the page was opened with: join it on the next pass.
    pub fn cowork_join_link(&mut self, session: &str, relay: &str) {
        self.cowork_web_pending = Some((session.to_string(), relay.to_string()));
    }

    fn relay_url(relay: &str, role: &str, room: &str) -> String {
        format!("{}/{role}?room={room}", relay.trim().trim_end_matches('/'))
    }

    /// Hosts this project through the relay, and makes the link to share.
    pub(crate) fn cowork_web_host(&mut self, ctx: &Context, relay: &str) -> Result<(), String> {
        if self.any_central() {
            return Err(t("Leave Central before starting a live session.").to_string());
        }
        let room = bimcraft_cowork::new_room_id()?;
        let name = {
            let n = self.cowork_prefs.name.trim();
            if n.is_empty() { t("Host").to_string() } else { n.to_string() }
        };
        let wake = ctx.clone();
        let config = HostConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            version: VERSION.into(),
            name,
            project: self.session.model.name.clone(),
            discovery: None,
            // A browser tab can be throttled or backgrounded: silence is given two minutes.
            timing: Timing { silence: std::time::Duration::from_secs(120), ..Timing::default() },
            wake: Arc::new(move || wake.request_repaint()),
        };
        let mut hosting = Hosting::start_web(config, &mut self.session).map_err(|e| e.to_string())?;
        hosting.edit = self.cowork_prefs.edit;
        let code = hosting.host().code().to_string().replace('-', "");
        let (ws, inbox) = connect(ctx, &Self::relay_url(relay, "host", &room))?;
        let link = web_sys::window()
            .and_then(|w| w.location().href().ok())
            .map(|href| {
                let base = href.split(['?', '#']).next().unwrap_or_default().to_string();
                let relay = relay.trim().replace(':', "%3A").replace('/', "%2F");
                format!("{base}?lang=fr&backend=gl&relay={relay}&session={room}.{code}")
            })
            .unwrap_or_else(|| format!("session={room}.{code}"));
        self.cowork = Some(Live::Host(hosting));
        self.cowork_web = Some(Transport { ws, inbox, open: false, link: Some(link), joining: None, host: true, pending: Vec::new() });
        self.status = crate::Status {
            text: t("Co-Work session started: share the link, whoever has it can join").to_string(),
            error: false,
            folders: Vec::new(),
        };
        Ok(())
    }

    /// Joins the session a link or `room.code` names, through the relay.
    pub(crate) fn cowork_web_join(&mut self, ctx: &Context, relay: &str, text: &str) -> Result<(), String> {
        if self.any_central() {
            return Err(t("Leave Central before starting a live session.").to_string());
        }
        let (room, code) = parse_session(text)?;
        let wake = ctx.clone();
        let joining = JoiningWeb::start(&code, self.cowork_prefs.name.trim(), Arc::new(move || wake.request_repaint()))?;
        let (ws, inbox) = connect(ctx, &Self::relay_url(relay, "join", &room))?;
        self.cowork_web = Some(Transport { ws, inbox, open: false, link: None, joining: Some(joining), host: false, pending: Vec::new() });
        self.status = crate::Status { text: t("Joining the Co-Work session…").to_string(), error: false, folders: Vec::new() };
        Ok(())
    }

    /// Once a pass, before the session's own pump: what the relay said, fed to the session; a joining
    /// guest whose welcome is in takes its place in the window.
    pub(crate) fn cowork_web_pump(&mut self, ctx: &Context) {
        if let Some((session, relay)) = self.cowork_web_pending.take() {
            if let Err(e) = self.cowork_web_join(ctx, &relay, &session) {
                self.status = crate::Status { text: e, error: true, folders: Vec::new() };
            }
        }
        let Some(transport) = &mut self.cowork_web else { return };
        let events: Vec<WsEvent> = transport.inbox.borrow_mut().drain(..).collect();
        let mut closed: Option<String> = None;
        for event in events {
            match event {
                WsEvent::Open => {
                    transport.open = true;
                    for frame in std::mem::take(&mut transport.pending) {
                        let _ = transport.ws.send_with_u8_array(&frame);
                    }
                }
                WsEvent::Closed(why) => closed = Some(why),
                WsEvent::Binary(bytes) => {
                    if transport.host {
                        // [kind][guest number][sealed bytes]: 1 arrived, 2 gone, 3 data.
                        if bytes.len() >= 5 {
                            let id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
                            match bytes[0] {
                                0x01 => {}
                                0x02 => {
                                    if let Some(Live::Host(h)) = &self.cowork {
                                        h.guest_gone_web(id);
                                    }
                                }
                                0x03 => {
                                    if let Some(Live::Host(h)) = &self.cowork {
                                        h.feed_web(id, &bytes[5..]);
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else if let Some(joining) = &mut transport.joining {
                        joining.feed_web(&bytes);
                    } else if let Some(Live::Guest(j)) = &mut self.cowork {
                        j.feed_web(&bytes);
                    }
                }
            }
        }
        if let Some(why) = closed {
            if transport.host {
                self.status = crate::Status {
                    text: tf("The relay connection closed ({}): the Co-Work session is over", &[&why]),
                    error: true,
                    folders: Vec::new(),
                };
                if let Some(Live::Host(h)) = self.cowork.take() {
                    h.end(&mut self.session, &why);
                }
            } else if let Some(joining) = &mut transport.joining {
                joining.gone_web(&why);
            } else if let Some(Live::Guest(j)) = &mut self.cowork {
                j.gone_web(&why);
            }
            transport.open = false;
            if transport.host {
                self.cowork_web = None;
                return;
            }
        }
        // The welcome in: the guest takes its place.
        let taken = self.cowork_web.as_mut().and_then(|tr| tr.joining.as_mut()).and_then(|j| j.take());
        if let Some(result) = taken {
            if let Some(tr) = &mut self.cowork_web {
                tr.joining = None;
            }
            match result {
                Ok((joined, model)) => {
                    let host = joined.host().to_string();
                    self.session.reset(model, None);
                    self.session.read_only = Some(GUEST);
                    self.cowork = Some(Live::Guest(joined));
                    self.status = crate::Status { text: tf("You joined {}'s session", &[&host]), error: false, folders: Vec::new() };
                    self.cowork_dialog = None;
                }
                Err(e) => {
                    self.cowork_web = None;
                    self.status = crate::Status { text: e, error: true, folders: Vec::new() };
                    if let Some(d) = &mut self.cowork_dialog {
                        d.error = Some(self.status.text.clone());
                    }
                }
            }
        }
        self.cowork_web_flush();
        if self.cowork_web.is_some() {
            // Presence and pings ride the frame clock.
            ctx.request_repaint_after(std::time::Duration::from_millis(66));
        }
    }

    /// What the session sealed since the last pass, to the relay.
    pub(crate) fn cowork_web_flush(&mut self) {
        let Some(transport) = &mut self.cowork_web else { return };
        if transport.host {
            if let Some(Live::Host(h)) = &self.cowork {
                let outs = h.drain_web();
                transport.send_host(outs);
            }
        } else if let Some(joining) = &mut transport.joining {
            let bytes = joining.drain_web();
            transport.send(&bytes);
        } else if let Some(Live::Guest(j)) = &mut self.cowork {
            let bytes = j.drain_web();
            transport.send(&bytes);
        }
    }

    /// Ends or leaves the relay session: the goodbye goes out, then the line hangs up.
    pub(crate) fn cowork_web_end(&mut self) {
        let Some(mut transport) = self.cowork_web.take() else { return };
        match self.cowork.take() {
            Some(Live::Host(h)) => {
                let why = tf("{} ended the session", &[h.name()]);
                let outs = h.end_web(&mut self.session, &why);
                transport.send_host(outs);
                self.status = crate::Status { text: t("The Co-Work session is over").to_string(), error: false, folders: Vec::new() };
            }
            Some(Live::Guest(mut j)) => {
                let bytes = j.leave_web();
                transport.send(&bytes);
                self.status = crate::Status {
                    text: t("You left the session. The project stays read-only here: save it as a file of your own to go on").to_string(),
                    error: false,
                    folders: Vec::new(),
                };
            }
            None => {}
        }
        let _ = transport.ws.close();
    }

    /// The link to share, while hosting through the relay.
    pub(crate) fn cowork_web_link(&self) -> Option<&str> {
        self.cowork_web.as_ref().and_then(|tr| tr.link.as_deref())
    }

    /// Whether a relay joining is under way.
    pub(crate) fn cowork_web_joining(&self) -> bool {
        self.cowork_web.as_ref().is_some_and(|tr| tr.joining.is_some())
    }
}

/// The dialog's relay field, as the page or the last session left it.
pub(crate) fn default_relay() -> String {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .and_then(|search| {
            search
                .trim_start_matches('?')
                .split('&')
                .find_map(|pair| pair.strip_prefix("relay="))
                .map(|v| v.replace("%3A", ":").replace("%2F", "/"))
        })
        .unwrap_or_else(|| "wss://bimcraft-cowork-relay.encorezaan.workers.dev".to_string())
}

impl Dialog {
    pub(crate) fn web_defaults(&mut self) {
        if self.relay.is_empty() {
            self.relay = default_relay();
        }
    }
}
