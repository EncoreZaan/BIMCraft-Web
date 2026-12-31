# Co-Work relay — Cloudflare Workers variant

The same blind WebSocket relay as `../` (Rust), implemented as a
Cloudflare Worker with one Durable Object per room. Same protocol, same
limits wherever the platform allows (differences listed below). TLS is
included: clients connect to `wss://…/host?room=<id>` and
`wss://…/join?room=<id>`, `GET /healthz` answers `ok`.

Nothing here is deployed, and no account, secret or route is baked into
the files. Deploying is a deliberate, manual step (below).

## How it works

- The Worker validates the path and room id (16–64 chars of
  `[A-Za-z0-9_-]`), then forwards the upgrade to the Durable Object named
  by the room id (`idFromName(roomId)`). Room ids are never logged.
- The object holds the host socket plus up to 8 guest sockets, assigns
  increasing guest ids (never reused within the room, including across
  hibernation — the counter lives in the host socket's attachment), and
  routes `[0x01]/[0x02]/[0x03]` host frames exactly like the Rust relay.
- It uses the **WebSocket Hibernation API** (`acceptWebSocket`): an idle
  room is evicted from memory and costs no duration while clients stay
  connected. Per-socket state (role, guest id, rate buckets, last-seen)
  lives in socket attachments, which survive hibernation.
- **No storage.** Payloads are never written anywhere. The only storage
  operation is `setAlarm` (room expiry + idle sweep), which counts as one
  SQLite row written each time it is (re)scheduled — on join and on each
  sweep, never per message.
- Observability/logging is disabled in `wrangler.toml`: platform logs
  could otherwise capture request URLs, and the `?room=` id is a
  credential (the link is the access — see `../README.md`, Security).

## Limits: same as Rust, two platform differences

Identical: 8 guests/room, one host (`409`), guest without host (`404`),
invalid room id (`400`), 1 MiB max message (close `1009`), binary only
(`1003`), bad host frame (`1008`), 200 msg/s and 64 MiB/min token buckets
per connection (close `1013`), 10 min idle timeout, 12 h room lifetime,
host leaving disconnects guests (`1001`) and frees the room id.

Different, imposed by the platform:

1. **No global per-IP caps.** The Rust relay caps rooms/IP (8) and
   guests/IP (16) across all rooms; a room's Durable Object cannot see
   other rooms, so those two caps do not exist here. Compensate at the
   edge if abuse becomes real: a Cloudflare **rate-limiting rule** on
   `/host` and `/join` (e.g. block an IP after N upgrade requests per
   minute — dashboard: your zone → Security → WAF → Rate limiting rules;
   note rate limiting needs a zone on your own domain, not `workers.dev`),
   and/or put the worker behind your domain with Bot Fight Mode. The
   per-connection and per-room limits still bound what one connection or
   one room can consume.
2. **No server-sent pings.** Workers cannot send WebSocket ping frames.
   Liveness relies on the 10-minute idle timeout (any received message
   resets it) and on client pings, which the runtime answers with pongs
   automatically. Clients should send a ping or a keepalive message well
   inside 10 minutes — the Co-Work heartbeat already does. Dead
   connections are reaped by the idle sweep (an alarm at the earliest
   idle/room deadline) instead of by missed pongs.

Also note the outbound slow-consumer queue cap of the Rust relay has no
equivalent API here; Cloudflare buffers per socket internally. The
per-connection byte-rate limit still bounds how fast a sender can make
the relay buffer for a stuck peer.

## Deploy (exact steps)

Prerequisites: a Cloudflare account (free plan is enough) and Node.js ≥ 18.

```sh
cd relay/cloudflare
npm install                 # wrangler + typescript, dev only
npx wrangler login          # opens the browser; pick the account
npm run typecheck           # optional sanity check
npm run deploy              # = wrangler deploy
```

`wrangler deploy` creates the Worker `bimcraft-cowork-relay`, the
`RelayRoom` Durable Object class (SQLite-backed, per the migration in
`wrangler.toml`) and publishes on
`https://bimcraft-cowork-relay.<your-subdomain>.workers.dev`.
Verify:

```sh
curl https://bimcraft-cowork-relay.<your-subdomain>.workers.dev/healthz
# ok
```

Then clients use:

```
wss://bimcraft-cowork-relay.<your-subdomain>.workers.dev/host?room=<id>
wss://bimcraft-cowork-relay.<your-subdomain>.workers.dev/join?room=<id>
```

Recommended before real use:

1. **Custom domain** (needed for rate-limiting rules, nicer URL):
   dashboard → Workers & Pages → `bimcraft-cowork-relay` → Settings →
   Domains & Routes → Add custom domain, e.g. `relay.example.com`
   (the zone must be on the same Cloudflare account; DNS + certificate
   are automatic). Then set `workers_dev = false` in `wrangler.toml` and
   redeploy so only the domain serves the relay.
2. **Rate-limiting rule** on `/host` and `/join` (see above).
3. Keep observability/logs off, or scrub query strings: room ids in logs
   are leaked credentials.

Local development without deploying: `npm run dev` (`wrangler dev`)
serves the worker locally with a local Durable Object simulation.

Updating: edit `worker.ts`, `npm run deploy` again. Changing the Durable
Object class name or storage backend needs a new `[[migrations]]` entry;
ordinary code changes do not. Deleting: `npx wrangler delete` removes the
worker (live rooms drop; there is no stored data to lose).

## Costs

Figures from Cloudflare's Durable Objects pricing page (checked
2026-12-31; re-check before relying on them —
<https://developers.cloudflare.com/durable-objects/platform/pricing/>).
This relay writes no storage rows except alarm scheduling, and idle
(hibernating) rooms are not billed for duration, so the binding quotas
are requests and active duration.

**Workers Free plan — $0:**

- 100,000 Durable Object requests/day and 100,000 Worker requests/day
  (reset 00:00 UTC; over the limit, requests fail until reset).
  Incoming WebSocket messages count at 20:1 (100 messages = 5 requests);
  outgoing messages are free. Alarm invocations count as requests.
- 13,000 GB-s/day of duration (billed at 128 MB per active object;
  hibernating objects are not billed). 13,000 GB-s ≈ 28 hours of one
  continuously *active* room per day — and a room is only active while
  messages flow.
- SQLite storage: 5M rows read/day, 100k rows written/day, 5 GB total.
  This relay reads/writes essentially nothing (one row written per alarm
  (re)schedule: a handful per room).

Rough feel: a Co-Work session with presence at 15 msg/s from the host
plus guest traffic might move ~50 messages/s through the object, i.e.
~2.5 billable requests/s while actively collaborating — the free daily
request budget is then on the order of **10 hours of active session per
day across all rooms**, less if many rooms run at once. Fine for
development and small-scale use; watch the dashboard counters.

**Workers Paid plan — $5/month base**, then usage beyond the included
amounts: Durable Objects 1M requests/month included, then $0.15/million;
400,000 GB-s/month included, then $12.50/million GB-s; SQLite rows
written 50M/month included (this relay will not approach it). At the
session rate above, the included 1M requests ≈ 110 active session-hours
per month before overage, and overage is cents. There is no per-byte
egress charge for Workers/Durable Objects traffic.

Either way: set a billing alert / spend limit in the dashboard
(Billing → Spend limits) so a flood or a bug cannot turn into a surprise
bill, and remember the free plan's failure mode is benign (requests fail
until midnight UTC) while the paid plan's is a meter running.
