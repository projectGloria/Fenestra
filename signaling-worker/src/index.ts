import { Close, errorFrame } from "./protocol";
import type { Room, RateLimiter } from "./room";
export { Room, RateLimiter } from "./room";

export interface Env {
  ROOMS: DurableObjectNamespace<Room>;
  LIMITER: DurableObjectNamespace<RateLimiter>;
  ALLOWED_ORIGINS: string;
  MAX_VIEWERS: string;
  ROOM_TTL_SECONDS: string;
  CONNECT_LIMIT_PER_MIN: string;
  MSG_BURST: string;
  MSG_PER_SEC: string;
}

const CODE_ALPHABET = "abcdefghijklmnopqrstuvwxyz0123456789";

function newCode(): string {
  // Rejection sampling keeps the distribution uniform over 36 symbols.
  let out = "";
  while (out.length < 6) {
    for (const b of crypto.getRandomValues(new Uint8Array(12))) {
      if (b < 252 && out.length < 6) out += CODE_ALPHABET[b % 36];
    }
  }
  return out;
}

/** Accept the socket only to deliver a protocol error the client can read, then close. */
function rejectWs(code: "rate_limited" | "bad_schema", message: string, closeCode: number): Response {
  const [client, server] = Object.values(new WebSocketPair());
  server.accept();
  server.send(errorFrame(code, message));
  server.close(closeCode, code);
  return new Response(null, { status: 101, webSocket: client });
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/health") return new Response("ok");

    // /room/            -> create a new room
    // /room/<6 chars>   -> join an existing room
    const m = url.pathname.match(/^\/room\/?([A-Za-z0-9]{6})?\/?$/);
    if (!m) return new Response("not found", { status: 404 });
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket")
      return new Response("expected a WebSocket upgrade", { status: 426 });

    // Origin policy: browsers always send Origin; the native client sends none.
    const origin = request.headers.get("Origin");
    if (origin !== null) {
      const allowed = (env.ALLOWED_ORIGINS || "").split(",").map((s) => s.trim()).filter(Boolean);
      if (!allowed.includes(origin)) return new Response("origin not allowed", { status: 403 });
    }

    const ip = request.headers.get("CF-Connecting-IP") ?? "unknown";
    const limiter = env.LIMITER.get(env.LIMITER.idFromName(ip));
    if (!(await limiter.hit(Number(env.CONNECT_LIMIT_PER_MIN || 30))))
      return rejectWs("rate_limited", "too many connections from this address", Close.rate_limited);

    let code: string | undefined = m[1]?.toLowerCase();
    let mode: "create" | "join" = "join";
    if (!code) {
      mode = "create";
      for (let i = 0; i < 8 && !code; i++) {
        const candidate = newCode();
        if (await env.ROOMS.get(env.ROOMS.idFromName(candidate)).reserve()) code = candidate;
      }
      if (!code) return new Response("could not allocate a room code", { status: 503 });
    }

    const headers = new Headers(request.headers);
    headers.set("x-fenestra-mode", mode);
    headers.set("x-fenestra-ip", ip);
    headers.set("x-fenestra-code", code);
    const stub = env.ROOMS.get(env.ROOMS.idFromName(code));
    return stub.fetch(new Request(request.url, { headers }));
  },
} satisfies ExportedHandler<Env>;
