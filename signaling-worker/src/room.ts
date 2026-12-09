import { DurableObject } from "cloudflare:workers";
import { Close, ErrorCode, MAX_MESSAGE_BYTES, errorFrame, parseClientMessage } from "./protocol";
import type { Env } from "./index";

/** Per-socket state, persisted with serializeAttachment so it survives hibernation. */
interface Attachment {
  mode: "create" | "join";
  ip: string;
  code: string;
  role?: "host" | "viewer";
  peer_id?: string;
  joined_at?: number; // unix seconds
}

interface RoomRecord {
  code: string;
  token_hash: string;
  created_at: number;
  kicked: string[];
}

const RESERVE_MS = 60_000; // a reserved code must receive `create` within this window

/**
 * One Durable Object per room code. All signaling sockets for the room are
 * accepted with the Hibernation API; the object holds no other in-memory
 * state that matters (rate buckets are best-effort and reset on eviction).
 */
export class Room extends DurableObject<Env> {
  private buckets = new Map<WebSocket, { tokens: number; at: number }>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Heartbeats are answered by the runtime without waking the object.
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  private get ttlMs() {
    return Number(this.env.ROOM_TTL_SECONDS || 86400) * 1000;
  }
  private get maxViewers() {
    return Number(this.env.MAX_VIEWERS || 5);
  }

  /** RPC from the Worker: claim this (fresh) code for a new room. */
  async reserve(): Promise<boolean> {
    if (await this.ctx.storage.get("room")) return false;
    const at = await this.ctx.storage.get<number>("reserved_at");
    if (at !== undefined && Date.now() - at < RESERVE_MS) return false;
    await this.ctx.storage.put("reserved_at", Date.now());
    await this.ctx.storage.setAlarm(Date.now() + RESERVE_MS);
    return true;
  }

  async fetch(request: Request): Promise<Response> {
    const mode = request.headers.get("x-fenestra-mode") === "create" ? "create" : "join";
    const ip = request.headers.get("x-fenestra-ip") ?? "unknown";
    const code = request.headers.get("x-fenestra-code") ?? "";
    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    this.ctx.acceptWebSocket(server);
    server.serializeAttachment({ mode, ip, code } satisfies Attachment);
    return new Response(null, { status: 101, webSocket: client });
  }

  // ---------------------------------------------------------------- helpers

  private att(ws: WebSocket): Attachment {
    return ws.deserializeAttachment() as Attachment;
  }

  private open(except?: WebSocket): WebSocket[] {
    return this.ctx.getWebSockets().filter((w) => w !== except && w.readyState === 1);
  }

  private host(except?: WebSocket): WebSocket | undefined {
    return this.open(except).find((w) => this.att(w).role === "host");
  }

  private viewers(except?: WebSocket): WebSocket[] {
    return this.open(except).filter((w) => this.att(w).role === "viewer");
  }

  private send(ws: WebSocket, msg: unknown) {
    try {
      ws.send(JSON.stringify(msg));
    } catch {
      /* socket already gone */
    }
  }

  private fail(ws: WebSocket, code: ErrorCode, message: string, close?: number) {
    try {
      ws.send(errorFrame(code, message));
      if (close) ws.close(close, code);
    } catch {
      /* ignore */
    }
  }

  private sendRoomState(except?: WebSocket) {
    const h = this.host(except);
    if (!h) return;
    const viewers = this.viewers(except).map((w) => {
      const a = this.att(w);
      return { peer_id: a.peer_id!, joined_at: a.joined_at! };
    });
    this.send(h, { type: "room-state", viewers });
  }

  /** Token bucket per socket; returns false when the message must be dropped. */
  private allow(ws: WebSocket): boolean {
    const burst = Number(this.env.MSG_BURST || 120);
    const rate = Number(this.env.MSG_PER_SEC || 40);
    const now = Date.now();
    const b = this.buckets.get(ws) ?? { tokens: burst, at: now };
    b.tokens = Math.min(burst, b.tokens + ((now - b.at) / 1000) * rate);
    b.at = now;
    b.tokens -= 1;
    this.buckets.set(ws, b);
    if (b.tokens >= 0) return true;
    // Sustained flooding (a full extra burst over budget) gets disconnected.
    if (b.tokens < -burst) this.fail(ws, "rate_limited", "too many messages", Close.rate_limited);
    else this.fail(ws, "rate_limited", "message dropped: slow down");
    return false;
  }

  private async touch() {
    const now = Date.now();
    await this.ctx.storage.put("last_activity", now);
    await this.ctx.storage.setAlarm(now + this.ttlMs);
  }

  // ------------------------------------------------------------- handlers

  async webSocketMessage(ws: WebSocket, raw: string | ArrayBuffer) {
    if (typeof raw !== "string") return this.fail(ws, "bad_schema", "binary frames are not supported");
    if (raw.length > MAX_MESSAGE_BYTES) return this.fail(ws, "bad_schema", "message too large");
    if (!this.allow(ws)) return;

    const msg = parseClientMessage(raw);
    if (typeof msg === "string") return this.fail(ws, "bad_schema", msg);
    const me = this.att(ws);

    // --- not yet joined: only create/join are acceptable
    if (!me.role) {
      if (msg.type === "create") {
        if (me.mode !== "create") return this.fail(ws, "unauthorized", "create is only valid on /room/", Close.unauthorized);
        if (await this.ctx.storage.get("room")) return this.fail(ws, "unauthorized", "room already created", Close.unauthorized);
        const token = randomToken();
        const code = me.code;
        const room: RoomRecord = { code, token_hash: await sha256(token), created_at: Date.now(), kicked: [] };
        await this.ctx.storage.put("room", room);
        await this.ctx.storage.delete("reserved_at");
        await this.touch();
        ws.serializeAttachment({ ...me, role: "host", peer_id: msg.peer_id, joined_at: nowSec() } satisfies Attachment);
        return this.send(ws, { type: "room-created", room_code: code, host_token: token });
      }
      if (msg.type !== "join") return this.fail(ws, "unauthorized", "send join (or create) first", Close.unauthorized);
      const room = await this.ctx.storage.get<RoomRecord>("room");

      if (msg.role === "host") {
        if (!room || !timingSafeEqual(await sha256(msg.host_token), room.token_hash))
          return this.fail(ws, "unauthorized", "invalid room or host_token", Close.unauthorized);
        for (const old of this.open(ws).filter((w) => this.att(w).role === "host")) {
          old.serializeAttachment({ ...this.att(old), role: undefined });
          try { old.close(Close.replaced, "replaced by a newer host connection"); } catch { /* ignore */ }
        }
        ws.serializeAttachment({ ...me, role: "host", peer_id: msg.peer_id, joined_at: nowSec() } satisfies Attachment);
        await this.touch();
        return this.sendRoomState();
      }

      // viewer
      if (!room || !this.host(ws)) return this.fail(ws, "host_not_present", "the host is not connected to this room", Close.host_not_present);
      if (room.kicked.includes(msg.peer_id)) return this.fail(ws, "unauthorized", "removed by the host", Close.unauthorized);
      const hostAtt = this.att(this.host(ws)!);
      if (msg.peer_id === hostAtt.peer_id) return this.fail(ws, "unauthorized", "peer_id in use", Close.unauthorized);
      // A reconnecting viewer (same peer_id) replaces its stale socket.
      const others = this.viewers(ws);
      for (const old of others.filter((w) => this.att(w).peer_id === msg.peer_id)) {
        old.serializeAttachment({ ...this.att(old), role: undefined });
        try { old.close(Close.replaced, "replaced by a newer connection"); } catch { /* ignore */ }
      }
      if (others.filter((w) => this.att(w).peer_id !== msg.peer_id).length >= this.maxViewers)
        return this.fail(ws, "room_full", `room is full (max ${this.maxViewers} viewers)`, Close.room_full);
      ws.serializeAttachment({ ...me, role: "viewer", peer_id: msg.peer_id, joined_at: nowSec() } satisfies Attachment);
      this.send(ws, { type: "joined", room_code: me.code });
      return this.sendRoomState();
    }

    // --- joined
    if (msg.type === "create" || msg.type === "join") return this.fail(ws, "bad_schema", "already joined");

    if (me.role === "host") {
      const target = this.viewers().find((w) => this.att(w).peer_id === msg.target);
      if (!target) return this.send(ws, { type: "peer-left", peer_id: msg.target });
      if (msg.type === "kick") {
        const room = (await this.ctx.storage.get<RoomRecord>("room"))!;
        if (!room.kicked.includes(msg.target)) room.kicked.push(msg.target);
        await this.ctx.storage.put("room", room);
        target.serializeAttachment({ ...this.att(target), role: undefined });
        this.send(target, { type: "kicked", reason: msg.reason ?? "" });
        try { target.close(Close.kicked, "kicked"); } catch { /* ignore */ }
        this.send(ws, { type: "peer-left", peer_id: msg.target });
        return this.sendRoomState();
      }
      const { target: _t, ...body } = msg;
      return this.send(target, { ...body, from: me.peer_id });
    }

    // viewer -> host only
    if (msg.type === "kick") return this.fail(ws, "unauthorized", "only the host can kick");
    const host = this.host();
    if (!host) return this.fail(ws, "host_not_present", "the host is not connected");
    if (msg.target !== this.att(host).peer_id) return this.fail(ws, "unauthorized", "viewers may only signal the host");
    const { target: _t, ...body } = msg;
    this.send(host, { ...body, from: me.peer_id });
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string) {
    await this.departed(ws);
    try { ws.close(code === 1005 ? 1000 : code, reason); } catch { /* already closed */ }
  }

  async webSocketError(ws: WebSocket) {
    await this.departed(ws);
  }

  private async departed(ws: WebSocket) {
    this.buckets.delete(ws);
    const me = this.att(ws);
    if (!me?.role) return;
    ws.serializeAttachment({ ...me, role: undefined });
    if (me.role === "viewer") {
      const h = this.host(ws);
      if (h) this.send(h, { type: "peer-left", peer_id: me.peer_id });
      this.sendRoomState(ws);
    } else if (!this.host(ws)) {
      for (const v of this.viewers(ws)) this.send(v, { type: "peer-left", peer_id: me.peer_id });
      await this.touch(); // inactivity TTL starts when the host is gone
    }
  }

  /** Fires for reservation expiry and for the 24 h inactivity TTL. */
  async alarm() {
    const now = Date.now();
    const room = await this.ctx.storage.get<RoomRecord>("room");
    if (!room) {
      const at = await this.ctx.storage.get<number>("reserved_at");
      if (at !== undefined && now - at < RESERVE_MS) return void (await this.ctx.storage.setAlarm(at + RESERVE_MS));
      return this.destroy();
    }
    if (this.host()) return void (await this.ctx.storage.setAlarm(now + this.ttlMs)); // still live
    const last = (await this.ctx.storage.get<number>("last_activity")) ?? room.created_at;
    if (now - last >= this.ttlMs) return this.destroy();
    await this.ctx.storage.setAlarm(last + this.ttlMs);
  }

  private async destroy() {
    for (const w of this.open()) {
      try { w.close(Close.expired, "room expired"); } catch { /* ignore */ }
    }
    await this.ctx.storage.deleteAlarm();
    await this.ctx.storage.deleteAll();
  }
}

/** Sliding-window (60 s) connection counter, one object per client IP. */
export class RateLimiter extends DurableObject<Env> {
  private hits: number[] = [];

  hit(limitPerMinute: number): boolean {
    const now = Date.now();
    while (this.hits.length && now - this.hits[0] >= 60_000) this.hits.shift();
    if (this.hits.length >= limitPerMinute) return false;
    this.hits.push(now);
    return true;
  }
}

function nowSec() {
  return Math.floor(Date.now() / 1000);
}

function randomToken(): string {
  const b = crypto.getRandomValues(new Uint8Array(32));
  return btoa(String.fromCharCode(...b)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

async function sha256(s: string): Promise<string> {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(s));
  return [...new Uint8Array(d)].map((x) => x.toString(16).padStart(2, "0")).join("");
}

function timingSafeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let r = 0;
  for (let i = 0; i < a.length; i++) r |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return r === 0;
}
