//! The assistant's network: HTTPS to the four providers' API hosts, through ureq with rustls (Mozilla's root certificates
//! built in), and nowhere else. A request goes only to an address [`allowed`] says yes to, a redirect is never followed (so no
//! reply can send the key anywhere else), and a reply is read up to [`MAX_REPLY`]. The key travels in a header, never in an
//! address, and no message made here has it in it.

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use ureq::Agent;

#[cfg(not(target_arch = "wasm32"))]
use crate::MAX_REPLY;

/// A request as the providers take it: where, with which headers (the key is one), and the JSON body.
#[derive(Clone, PartialEq)]
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Not the headers: the key is in one.
impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Request {{ url: {:?}, body: {} bytes }}", self.url, self.body.len())
    }
}

/// The network as the assistant needs it: one POST (a message to a model) and one GET (a router's catalogue of models), answered
/// with the status and the body whatever the status is. The desktop's is [`Ureq`]; the tests' is `testing::Fake`.
pub trait Net: Send + Sync {
    fn post(&self, request: &Request) -> Result<(u16, String), String>;
    fn get(&self, request: &Request) -> Result<(u16, String), String>;
}

/// The hosts the assistant talks to, and no others.
pub const HOSTS: [&str; 4] = ["api.anthropic.com", "api.openai.com", "generativelanguage.googleapis.com", "openrouter.ai"];

/// Whether a request to `url` is one the assistant makes: HTTPS, to one of [`HOSTS`] as named (no port, no credentials in front of it).
pub fn allowed(url: &str) -> bool {
    let Some((scheme, authority, host, _)) = parse_url(url) else { return false };
    scheme == "https" && authority.eq_ignore_ascii_case(host) && HOSTS.iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// `url` for a message: its host, never the path or the query.
fn host_of(url: &str) -> String {
    parse_url(url).map(|(_, _, host, _)| host.to_string()).filter(|h| !h.is_empty()).unwrap_or_else(|| "the address".into())
}

/// An address taken apart as the rules below need it: scheme, authority (host, port and any login, as
/// written), host alone (no port, no login, an IPv6 address without its brackets) and path. This is the
/// little of `ureq::http::Uri` the rules used, written out so they hold in a browser too, where ureq
/// itself is not built.
fn parse_url(url: &str) -> Option<(&str, &str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || !scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() {
        return None;
    }
    let path = if tail.starts_with('/') { tail.split(['?', '#']).next().unwrap_or("") } else { "" };
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = hostport.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    Some((scheme, authority, host, path))
}


/// A reply to a message of a few kilobytes comes in seconds; one that thinks first can take minutes.
const WAIT: Duration = Duration::from_secs(5 * 60);

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct Ureq {
    /// The HTTP client; in a browser there is none, and every request answers with an error.
    #[cfg(not(target_arch = "wasm32"))]
    agent: Agent,
    /// In a test, the one address a request may go to (a server on this machine); none: what [`allowed`] allows.
    only: Option<String>,
}

impl Default for Ureq {
    fn default() -> Self {
        Ureq::new()
    }
}

/// An agent that follows no redirect, gives up on a stalled connection and hands a 4xx or 5xx back as a reply to be read: the
/// provider's error says what is wrong with the key or the request.
#[cfg(not(target_arch = "wasm32"))]
fn agent(https_only: bool) -> Agent {
    Agent::config_builder()
        .https_only(https_only)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(WAIT))
        .user_agent(format!("BIMCraft/{} (+https://github.com/IPedrax/BIMCraft)", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

impl Ureq {
    pub fn new() -> Ureq {
        Ureq {
            #[cfg(not(target_arch = "wasm32"))]
            agent: agent(true),
            only: None,
        }
    }

    /// For tests: talks plain HTTP to the server at `base` on this machine, and to nothing else.
    #[cfg(test)]
    pub(crate) fn loopback(base: &str) -> Ureq {
        Ureq {
            #[cfg(not(target_arch = "wasm32"))]
            agent: agent(false),
            only: Some(format!("{base}/")),
        }
    }

    fn allowed(&self, url: &str) -> bool {
        self.only.as_ref().map_or_else(|| allowed(url), |only| url.starts_with(only))
    }
}

impl Net for Ureq {
    fn post(&self, request: &Request) -> Result<(u16, String), String> {
        self.send(request, Some(request.body.as_bytes()))
    }

    fn get(&self, request: &Request) -> Result<(u16, String), String> {
        self.send(request, None)
    }
}

impl Ureq {
    /// One round trip: a POST carrying `body` (a message to a model), or a GET when it is none (a router's catalogue of models).
    fn send(&self, request: &Request, body: Option<&[u8]>) -> Result<(u16, String), String> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = body;
            if !self.allowed(&request.url) {
                return Err(format!("won't send to {}", host_of(&request.url)));
            }
            return Err(format!("{}: the assistant does not reach the network from a browser", host_of(&request.url)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {

        if !self.allowed(&request.url) {
            return Err(format!("won't send to {}", host_of(&request.url)));
        }
        let host = host_of(&request.url);
        let response = match body {
            Some(bytes) => {
                let mut call = self.agent.post(&request.url).header("Content-Type", "application/json");
                for (name, value) in &request.headers {
                    call = call.header(name, value);
                }
                call.send(bytes)
            }
            None => {
                let mut call = self.agent.get(&request.url);
                for (name, value) in &request.headers {
                    call = call.header(name, value);
                }
                call.call()
            }
        }
        .map_err(|e| format!("{host}: {e}"))?;
        let status = response.status().as_u16();
        // ureq's limit fails the read after the last byte it allows, so one more than the cap: the cap itself is checked below.
        let mut body = Vec::new();
        response.into_body().into_with_config().limit(MAX_REPLY + 1).reader().read_to_end(&mut body).map_err(|e| format!("{host}: {e}"))?;
        if body.len() as u64 > MAX_REPLY {
            return Err(format!("{host} sent a reply larger than {} MB: not read", MAX_REPLY >> 20));
        }
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
        }
        #[cfg(target_arch = "wasm32")]
        unreachable!()
    }
}
