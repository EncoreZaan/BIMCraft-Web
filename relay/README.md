# Co-Work relay — blind WebSocket relay

A tiny standalone server that lets a BIMCraft Co-Work host and its guests
meet without port forwarding. The host and each guest open one WebSocket to
the relay; the relay routes opaque binary payloads between the host and
individual guests.

**Blind means blind.** The relay never decrypts, inspects, logs or stores
payloads, and keeps no state beyond the live connections. Confidentiality
against the relay itself must come from end-to-end encryption between the
clients (the Co-Work Noise handshake); the relay only ever sees ciphertext
plus metadata (who is connected, message sizes and timing, IP addresses).

Two interchangeable implementations, same protocol:

| | Rust (this directory) | Cloudflare (`cloudflare/`) |
|---|---|---|
| Runs on | any small VPS / home server | Workers + Durable Objects |
| TLS | your reverse proxy (mandatory) | included (`wss://`) |
| State | in memory, one process | one Durable Object per room, hibernating |
| Cost | the VPS you already have | free tier covers a lot (see its README) |

The Rust crate is deliberately **outside the BIMCraft workspace** (its own
`Cargo.toml` with an empty `[workspace]`), so it builds and deploys alone:
`tokio` + `tokio-tungstenite` only — no web framework, the HTTP front door
(`/healthz`, upgrade detection) is ~100 lines. Release binary ≈ 1.1 MB.

## Protocol

Endpoints (WebSocket upgrade, `GET`):

```
wss://relay.example.com/host?room=<room-id>    the host, creates the room
wss://relay.example.com/join?room=<room-id>    a guest, joins the room
GET  /healthz                                  -> 200 "ok\n" (plain HTTP)
```

- **Room id**: 16–64 chars of `[A-Za-z0-9_-]`. Generate it with a CSPRNG —
  e.g. 32 random bytes in base64url (43 chars). The id is the *only*
  credential (see Security). Exactly one `room` parameter; other query
  parameters are ignored.
- **One host per room.** A second `/host` for a live room is refused
  (`409`). A guest joining a room with no host is refused (`404`) — guests
  never create rooms, so a room cannot be squatted before the host arrives.
- **Guest ids**: assigned by the relay, `u32`, starting at 1, increasing
  within the room, never reused while the room lives. After the host leaves
  the room is deleted and the id can be hosted again (ids restart at 1).
- **Binary messages only.** A text message closes the connection (`1003`).

Frames (all integers big-endian):

| Direction | Bytes | Meaning |
|---|---|---|
| guest → relay | `<payload>` | raw payload, forwarded to the host |
| relay → guest | `<payload>` | raw payload from the host |
| relay → host | `01 <guest_id:u32>` | guest joined |
| relay → host | `02 <guest_id:u32>` | guest left |
| relay → host | `03 <guest_id:u32> <payload>` | guest data |
| host → relay | `03 <guest_id:u32> <payload>` | routed to that guest as raw payload |
| host → relay | `04 <guest_id:u32>` | hang up on that guest (kick/dismiss; goodbye data went before) |

Rules and edge cases:

- Payloads may be empty and may contain any bytes; they are forwarded
  untouched.
- Host frame with a tag other than `03`/`04`, or shorter than 5 bytes: protocol
  violation, host connection closed (`1008`), room deleted, guests
  disconnected (`1001`).
- Host frame addressed to an unknown guest id: dropped silently (the guest
  may have left while the host was sending). The host connection stays up.
- Host disconnects (for any reason): room deleted, every guest closed
  (`1001` "host left").
- Guest disconnects: host receives `02 <id>`.
- Handshake refusals are plain HTTP statuses with a short text body:
  `400` invalid/duplicate room id, `404` unknown path or no such room,
  `409` room already has a host, `426` missing WebSocket upgrade,
  `429` a per-IP or per-room cap, `503` relay-wide room cap.

## Limits

All limits are per the defaults in `src/lib.rs` (`Config::default()`).
Exceeding a limit closes the offending connection; nothing is queued or
retried by the relay.

| Limit | Value | On excess |
|---|---|---|
| Guests per room | 8 | join refused `429` |
| Rooms on the relay | 512 | host refused `503` |
| Rooms hosted per IP | 8 | host refused `429` |
| Guest connections per IP (all rooms) | 16 | join refused `429` |
| One WebSocket message | 1 MiB | close `1009` |
| Message rate per connection | 200 msg/s | close `1013` |
| Byte rate per connection | 64 MiB/min | close `1013` |
| Idle timeout (nothing received, pong counts) | 10 min | close `1001` |
| Relay ping interval | 30 s | — |
| Room lifetime (from host connect) | 12 h | all closed `1001` |
| Outbound queue per connection | 256 msgs / 16 MiB queued | slow consumer closed `1013` |
| Handshake deadline | 10 s | connection dropped |

Notes:

- Rates are token buckets: burst capacity equals one period (200 messages
  or 64 MiB at once), then refill at 200 msg/s resp. 64 MiB/min. Every
  incoming message counts, including ping/pong (payload bytes counted).
- The 1 MiB cap applies to the whole WebSocket message, so a host payload
  is at most 1 MiB − 5 bytes of header; a guest payload can be a full
  1 MiB (forwarded to the host as 1 MiB + 5). Clients that chunk their
  stream should chunk below 1 MiB − 5 to be safe in both directions.
- Per-IP limits use the TCP peer address. Behind a reverse proxy every
  client would share the proxy's IP, so set `TRUST_PROXY=1` (below) — but
  only when the proxy overwrites `X-Forwarded-For` / `CF-Connecting-IP`,
  otherwise clients can spoof their IP and dodge the caps. Note the caps
  are per IP, not per person: a classroom or office NAT shares one budget
  (8 rooms, 16 guests), which is the intended trade-off.
- The slow-consumer cap is what keeps one stuck guest (or a host that
  stops reading) from making the relay buffer without bound: 512 rooms ×
  9 connections × 16 MiB is the theoretical worst case, unreachable in
  practice because the byte-rate limit feeds queues at ≤ 64 MiB/min per
  sender.

## Security

- **The link is the access.** Anyone who knows the room id can join as a
  guest, and anyone who knows it *before the host connects* can host the
  room themselves. There is no other authentication, by design: use a
  long random id (≥ 128 bits of entropy), share it only with the intended
  guests, treat it like a password, and use a fresh id per session.
  End-to-end encryption with host authentication (the join code / Noise
  handshake) is what stops a relay-side or link-holding impostor from
  impersonating the host — the relay cannot provide that.
- **TLS is mandatory.** Run the relay behind a reverse proxy terminating
  TLS and only ever hand out `wss://` URLs. On plain `ws://` the room id
  and all metadata cross the network in clear, and an active attacker can
  hijack the room. The relay itself speaks plain HTTP/WebSocket and binds
  to localhost by default precisely so it is not exposed directly.
- **Nothing is logged or stored.** The binary logs only its listen
  address. Room ids (credentials), IP addresses and payloads are never
  written anywhere. Make sure your reverse proxy does not log query
  strings either (see the nginx/Caddy notes below) — a logged
  `?room=…` URL is a leaked credential for the room's lifetime.
- The relay is a denial-of-service surface like any public endpoint; the
  limits above bound memory and bandwidth per connection and per IP, but
  a determined flood still needs the usual edge protection (proxy rate
  limits, firewall, or the Cloudflare variant).

## Running (Rust)

```sh
cargo build --release        # in this directory; not part of the workspace
./target/release/cowork-relay
```

Environment:

| Variable | Default | Meaning |
|---|---|---|
| `BIND` | `127.0.0.1` | listen IP (or `IP:port`) |
| `PORT` | `8787` | listen port |
| `TRUST_PROXY` | off | `1` = take client IP from `CF-Connecting-IP`, else first `X-Forwarded-For` entry |

Ctrl-C stops accepting new connections and exits. There is no config file
and no state to back up: restarting the relay drops every live room, and
clients must reconnect (host first, then guests).

### Reverse proxy (TLS) examples

Caddy (automatic HTTPS; access logs off by default — keep them off, or
they would record room ids):

```caddyfile
relay.example.com {
	reverse_proxy 127.0.0.1:8787
}
```

Then run the relay with `TRUST_PROXY=1` (Caddy sets `X-Forwarded-For`).

nginx:

```nginx
server {
    listen 443 ssl;
    server_name relay.example.com;
    # ssl_certificate ...; ssl_certificate_key ...;
    access_log off;   # query strings carry the room id credential

    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header X-Forwarded-For $remote_addr;  # overwrite, never append client value
        proxy_read_timeout 13h;   # > 12 h room lifetime; relay pings every 30 s anyway
    }
}
```

Again with `TRUST_PROXY=1` on the relay. Health check: `GET /healthz`
through the proxy, or directly on `127.0.0.1:8787`.

A minimal systemd unit:

```ini
[Unit]
Description=BIMCraft Co-Work relay
After=network.target

[Service]
ExecStart=/usr/local/bin/cowork-relay
Environment=TRUST_PROXY=1
Restart=on-failure
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict

[Install]
WantedBy=multi-user.target
```

## Tests

```sh
cargo test    # this crate only; never builds BIMCraft itself
```

Unit tests cover the room-id rules, frame encoding, production defaults
and the rate limiter. Integration tests run a real relay on loopback with
real WebSocket clients (limits shrunk via `Config`) and cover: routing
with increasing, never-reused guest ids; handshake refusals
(400/404/409/429); room-full; host leaving (guests closed, room reusable);
text and bad-host-frame closes; oversized message; message and byte rate
limits; per-IP room cap; idle timeout vs. ponging client; room expiry;
`/healthz` and plain-HTTP errors.

## Cloudflare variant

`cloudflare/` implements the same protocol on Workers + Durable Objects
(one object per room, WebSocket hibernation, TLS included). It is ready to
deploy but **not deployed**; see `cloudflare/README.md` for exact steps,
costs, and the two platform-imposed differences (no global per-IP caps
inside a room object; no server-sent pings).
