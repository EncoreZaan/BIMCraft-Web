/**
 * Blind WebSocket relay for BIMCraft Co-Work — Cloudflare Workers variant.
 *
 * Same wire protocol and limits as the Rust relay in ../ (see ../README.md):
 *
 *   guest -> relay : raw binary payload
 *   relay -> guest : raw binary payload
 *   relay -> host  : [0x01][guest_id u32 BE]           guest joined
 *                    [0x02][guest_id u32 BE]           guest left
 *                    [0x03][guest_id u32 BE][payload]  guest data
 *   host  -> relay : [0x03][guest_id u32 BE][payload]  routed to that guest
 *                    [0x04][guest_id u32 BE]           hang up on that guest
 *
 * One Durable Object per room (idFromName(roomId)). The relay never
 * decrypts, inspects, logs or stores payloads. It uses the WebSocket
 * Hibernation API, so idle rooms cost no duration while connected.
 * Nothing is written to DO storage except the alarm schedule.
 *
 * Differences from the Rust relay, imposed by the platform (see README.md):
 *  - global per-IP limits (rooms/IP, guests/IP across rooms) cannot be
 *    enforced from inside one room's object; use Cloudflare rate-limiting
 *    rules on /host and /join for that (see README.md);
 *  - the server cannot send WebSocket pings (no such API); liveness relies
 *    on the idle timeout plus client pings, which the runtime answers.
 */

// ---- Limits (mirror ../src/lib.rs Config::default) ------------------------

const MAX_GUESTS_PER_ROOM = 8;
const MAX_MESSAGE_BYTES = 1024 * 1024; // 1 MiB
const MAX_MSGS_PER_SEC = 200; // token bucket, burst = 1 s
const MAX_BYTES_PER_MIN = 64 * 1024 * 1024; // token bucket, burst = 1 min
const IDLE_TIMEOUT_MS = 10 * 60 * 1000;
const ROOM_LIFETIME_MS = 12 * 60 * 60 * 1000;

const TAG_JOINED = 0x01;
const TAG_LEFT = 0x02;
const TAG_DATA = 0x03;
const TAG_CLOSE_GUEST = 0x04;
const HOST_HEADER_LEN = 5;

const ROOM_ID_RE = /^[A-Za-z0-9_-]{16,64}$/;

interface Env {
  RELAY_ROOM: DurableObjectNamespace;
}

interface Attachment {
  role: "host" | "guest";
  guestId: number; // 0 for the host
  /** Room creation time, stamped on every socket so the 12 h cap stays
   *  exact across hibernation. */
  roomCreatedMs: number;
  /** Host only: next guest id to assign. Kept in the host's attachment so
   *  ids are never reused, even after hibernation. */
  nextGuestId: number;
  departed?: boolean;
  ip: string;
  lastSeenMs: number;
  msgTokens: number;
  byteTokens: number;
  rateUpdatedMs: number;
}

function hostFrame(tag: number, guestId: number, payload: Uint8Array): Uint8Array {
  const frame = new Uint8Array(HOST_HEADER_LEN + payload.byteLength);
  frame[0] = tag;
  new DataView(frame.buffer).setUint32(1, guestId, false); // big-endian
  frame.set(payload, HOST_HEADER_LEN);
  return frame;
}

function refusal(status: number, message: string): Response {
  return new Response(message + "\n", {
    status,
    headers: { "content-type": "text/plain" },
  });
}

// ---- Worker entry point ---------------------------------------------------

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);

    if (url.pathname === "/healthz") {
      if (request.method !== "GET" && request.method !== "HEAD") {
        return refusal(405, "method not allowed");
      }
      return new Response(request.method === "HEAD" ? null : "ok\n", {
        headers: { "content-type": "text/plain" },
      });
    }

    if (url.pathname !== "/host" && url.pathname !== "/join") {
      return refusal(404, "not found");
    }
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return refusal(426, "websocket upgrade required");
    }
    const rooms = url.searchParams.getAll("room");
    if (rooms.length !== 1 || !ROOM_ID_RE.test(rooms[0])) {
      return refusal(400, "invalid room id");
    }

    // One Durable Object per room. The room id is the only credential:
    // never log it, never put it in an error message.
    const stub = env.RELAY_ROOM.get(env.RELAY_ROOM.idFromName(rooms[0]));
    const headers = new Headers(request.headers);
    headers.set("x-relay-role", url.pathname === "/host" ? "host" : "guest");
    return stub.fetch(new Request(request, { headers }));
  },
};

// ---- One room -------------------------------------------------------------

export class RelayRoom {
  private state: DurableObjectState;
  /** Room creation time (host arrival); 0 = no live room. In memory only:
   *  after hibernation it is recovered from the host's attachment. */
  private createdMs = 0;

  constructor(state: DurableObjectState) {
    this.state = state;
  }

  async fetch(request: Request): Promise<Response> {
    const role = request.headers.get("x-relay-role");
    const ip = request.headers.get("cf-connecting-ip") ?? "unknown";
    const now = Date.now();
    this.recover();

    const sockets = this.state.getWebSockets();
    const host = sockets.find((ws) => this.attachment(ws)?.role === "host");
    const hostAtt = host ? this.attachment(host) : null;
    const guests = sockets.filter((ws) => this.attachment(ws)?.role === "guest");

    let guestId = 0;
    let roomCreatedMs = now;
    if (role === "host") {
      if (host) return refusal(409, "room already has a host");
      this.createdMs = now;
    } else {
      if (!host || !hostAtt) return refusal(404, "no such room");
      if (guests.length >= MAX_GUESTS_PER_ROOM) {
        return refusal(429, "room is full");
      }
      if (hostAtt.nextGuestId >= 0xffffffff) {
        return refusal(503, "room is exhausted");
      }
      guestId = hostAtt.nextGuestId++;
      host.serializeAttachment(hostAtt);
      roomCreatedMs = hostAtt.roomCreatedMs;
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    const attachment: Attachment = {
      role: role === "host" ? "host" : "guest",
      guestId,
      roomCreatedMs,
      nextGuestId: 1,
      ip,
      lastSeenMs: now,
      msgTokens: MAX_MSGS_PER_SEC,
      byteTokens: MAX_BYTES_PER_MIN,
      rateUpdatedMs: now,
    };
    // Hibernation API: the socket (and its attachment) survives the object
    // being evicted from memory while idle.
    this.state.acceptWebSocket(server, [attachment.role]);
    server.serializeAttachment(attachment);

    if (role === "guest" && host) {
      this.send(host, hostFrame(TAG_JOINED, guestId, new Uint8Array()));
    }
    await this.scheduleAlarm();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const att = this.attachment(ws);
    if (!att) {
      this.closeQuietly(ws, 1011, "lost state");
      return;
    }
    const now = Date.now();
    att.lastSeenMs = now;

    if (typeof message === "string") {
      this.closeQuietly(ws, 1003, "binary only");
      return;
    }
    const data = new Uint8Array(message);
    if (data.byteLength > MAX_MESSAGE_BYTES) {
      this.closeQuietly(ws, 1009, "message too big");
      return;
    }
    if (!this.allow(att, data.byteLength, now)) {
      ws.serializeAttachment(att);
      this.closeQuietly(ws, 1013, "rate limit");
      return;
    }
    ws.serializeAttachment(att);

    if (att.role === "guest") {
      const host = this.findSocket("host", 0);
      if (host) this.send(host, hostFrame(TAG_DATA, att.guestId, data));
      return;
    }

    // Host frame: [0x03][guest_id u32 BE][payload], or [0x04][guest_id] to hang up on a guest.
    if (data.byteLength < HOST_HEADER_LEN || (data[0] !== TAG_DATA && data[0] !== TAG_CLOSE_GUEST)) {
      this.closeQuietly(ws, 1008, "bad host frame");
      return;
    }
    const guestId = new DataView(data.buffer, data.byteOffset).getUint32(1, false);
    const guest = this.findSocket("guest", guestId);
    // Unknown guest id: drop silently (the guest may have just left).
    if (guest && data[0] === TAG_CLOSE_GUEST) {
      this.handleDeparture(guest);
      this.closeQuietly(guest, 1000, "host ended your session");
    } else if (guest) {
      this.send(guest, data.subarray(HOST_HEADER_LEN));
    }
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    this.handleDeparture(ws);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.handleDeparture(ws);
  }

  /** Room expiry and idle sweep. Fires at the earliest deadline; activity
   *  after scheduling just makes the sweep reschedule itself. */
  async alarm(): Promise<void> {
    this.recover();
    const now = Date.now();
    const sockets = this.state.getWebSockets();

    if (this.createdMs > 0 && now - this.createdMs >= ROOM_LIFETIME_MS) {
      for (const ws of sockets) this.closeQuietly(ws, 1001, "room expired");
      this.createdMs = 0;
      return;
    }
    for (const ws of sockets) {
      const att = this.attachment(ws);
      if (att && now - att.lastSeenMs >= IDLE_TIMEOUT_MS) {
        this.closeQuietly(ws, 1001, "idle timeout");
        this.handleDeparture(ws);
      }
    }
    await this.scheduleAlarm();
  }

  // ---- internals ----------------------------------------------------------

  private handleDeparture(ws: WebSocket): void {
    const att = this.attachment(ws);
    if (!att || att.departed) return;
    // webSocketError and webSocketClose can both fire for one socket, and
    // the alarm sweep also reports departures: handle each socket once.
    att.departed = true;
    try {
      ws.serializeAttachment(att);
    } catch {
      // Socket already gone; the in-memory fields below still apply.
    }
    if (att.role === "host") {
      // Room deleted: every guest is disconnected, the id is reusable.
      for (const guest of this.state.getWebSockets("guest")) {
        if (guest !== ws) this.closeQuietly(guest, 1001, "host left");
      }
      this.createdMs = 0;
    } else {
      const host = this.findSocket("host", 0);
      if (host && host !== ws) {
        this.send(host, hostFrame(TAG_LEFT, att.guestId, new Uint8Array()));
      }
    }
  }

  /** Token buckets, same shape as the Rust relay. State lives in the
   *  socket attachment so it survives hibernation. */
  private allow(att: Attachment, bytes: number, now: number): boolean {
    const elapsedSec = Math.max(0, now - att.rateUpdatedMs) / 1000;
    att.rateUpdatedMs = now;
    att.msgTokens = Math.min(
      MAX_MSGS_PER_SEC,
      att.msgTokens + elapsedSec * MAX_MSGS_PER_SEC,
    );
    att.byteTokens = Math.min(
      MAX_BYTES_PER_MIN,
      att.byteTokens + (elapsedSec * MAX_BYTES_PER_MIN) / 60,
    );
    if (att.msgTokens >= 1 && att.byteTokens >= bytes) {
      att.msgTokens -= 1;
      att.byteTokens -= bytes;
      return true;
    }
    return false;
  }

  private attachment(ws: WebSocket): Attachment | null {
    try {
      return (ws.deserializeAttachment() as Attachment) ?? null;
    } catch {
      return null;
    }
  }

  private findSocket(role: "host" | "guest", guestId: number): WebSocket | undefined {
    return this.state
      .getWebSockets(role)
      .find((ws) => role === "host" || this.attachment(ws)?.guestId === guestId);
  }

  private send(ws: WebSocket, data: Uint8Array): void {
    try {
      ws.send(data);
    } catch {
      // Peer already gone; its close handler does the bookkeeping.
    }
  }

  private closeQuietly(ws: WebSocket, code: number, reason: string): void {
    try {
      ws.close(code, reason);
    } catch {
      // Already closed.
    }
  }

  /** After hibernation the in-memory fields are reset; rebuild them from
   *  the surviving sockets' attachments (creation time is stamped there). */
  private recover(): void {
    if (this.createdMs > 0) return;
    for (const ws of this.state.getWebSockets()) {
      const att = this.attachment(ws);
      if (att) {
        this.createdMs = att.roomCreatedMs;
        return;
      }
    }
  }

  /** One alarm at the earliest of: room expiry, next idle deadline.
   *  setAlarm counts as one SQLite row written; this runs on join and on
   *  each sweep only, never per message. */
  private async scheduleAlarm(): Promise<void> {
    const sockets = this.state.getWebSockets();
    if (sockets.length === 0 || this.createdMs === 0) return;
    let when = this.createdMs + ROOM_LIFETIME_MS;
    for (const ws of sockets) {
      const att = this.attachment(ws);
      if (att) when = Math.min(when, att.lastSeenMs + IDLE_TIMEOUT_MS);
    }
    await this.state.storage.setAlarm(Math.max(when, Date.now() + 1000));
  }
}
