// Fenestra signaling protocol v1 — strict schema validation.
// Every client message must match exactly one shape below; unknown keys are rejected.

export type ErrorCode = "room_full" | "host_not_present" | "unauthorized" | "bad_schema" | "rate_limited";

export interface IceCandidate {
  candidate: string;
  sdpMid?: string | null;
  sdpMLineIndex?: number | null;
  usernameFragment?: string | null;
}

export type ClientMessage =
  | { type: "create"; v: 1; peer_id: string }
  | { type: "join"; v: 1; role: "host"; peer_id: string; host_token: string }
  | { type: "join"; v: 1; role: "viewer"; peer_id: string }
  | { type: "offer" | "answer" | "renegotiate"; target: string; sdp: string }
  | { type: "ice"; target: string; candidate: IceCandidate }
  | { type: "kick"; target: string; reason?: string };

export const MAX_MESSAGE_BYTES = 64 * 1024;
const PEER_ID = /^[A-Za-z0-9_-]{1,64}$/;
const TOKEN = /^[A-Za-z0-9_-]{16,128}$/;
const MAX_SDP = 48 * 1024;

type Obj = Record<string, unknown>;

function isObj(x: unknown): x is Obj {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

/** Exactly the required keys, plus any of the optional ones; nothing else. */
function keysOk(o: Obj, required: string[], optional: string[] = []): boolean {
  for (const k of required) if (!(k in o)) return false;
  for (const k of Object.keys(o)) if (!required.includes(k) && !optional.includes(k)) return false;
  return true;
}

const optStr = (x: unknown, max: number) => x === undefined || x === null || (typeof x === "string" && x.length <= max);

function validCandidate(c: unknown): c is IceCandidate {
  if (!isObj(c) || !keysOk(c, ["candidate"], ["sdpMid", "sdpMLineIndex", "usernameFragment"])) return false;
  if (typeof c.candidate !== "string" || c.candidate.length > 2048) return false;
  if (!optStr(c.sdpMid, 64) || !optStr(c.usernameFragment, 256)) return false;
  const i = c.sdpMLineIndex;
  return i === undefined || i === null || (Number.isInteger(i) && (i as number) >= 0 && (i as number) < 64);
}

/** Returns the parsed message, or a human-readable reason for bad_schema. */
export function parseClientMessage(raw: string): ClientMessage | string {
  let m: unknown;
  try {
    m = JSON.parse(raw);
  } catch {
    return "message is not valid JSON";
  }
  if (!isObj(m) || typeof m.type !== "string") return "message must be an object with a string 'type'";
  switch (m.type) {
    case "create":
      if (!keysOk(m, ["type", "v", "peer_id"])) return "create: expected exactly {type, v, peer_id}";
      if (m.v !== 1) return "unsupported protocol version";
      if (typeof m.peer_id !== "string" || !PEER_ID.test(m.peer_id)) return "invalid peer_id";
      return m as ClientMessage;
    case "join":
      if (m.v !== 1) return "unsupported protocol version";
      if (typeof m.peer_id !== "string" || !PEER_ID.test(m.peer_id)) return "invalid peer_id";
      if (m.role === "host") {
        if (!keysOk(m, ["type", "v", "role", "peer_id", "host_token"])) return "join(host): expected exactly {type, v, role, peer_id, host_token}";
        if (typeof m.host_token !== "string" || !TOKEN.test(m.host_token)) return "invalid host_token";
        return m as ClientMessage;
      }
      if (m.role === "viewer") {
        if (!keysOk(m, ["type", "v", "role", "peer_id"])) return "join(viewer): expected exactly {type, v, role, peer_id}";
        return m as ClientMessage;
      }
      return "join: role must be 'host' or 'viewer'";
    case "offer":
    case "answer":
    case "renegotiate":
      if (!keysOk(m, ["type", "target", "sdp"])) return `${m.type}: expected exactly {type, target, sdp}`;
      if (typeof m.target !== "string" || !PEER_ID.test(m.target)) return "invalid target";
      if (typeof m.sdp !== "string" || m.sdp.length === 0 || m.sdp.length > MAX_SDP) return "invalid sdp";
      return m as ClientMessage;
    case "ice":
      if (!keysOk(m, ["type", "target", "candidate"])) return "ice: expected exactly {type, target, candidate}";
      if (typeof m.target !== "string" || !PEER_ID.test(m.target)) return "invalid target";
      if (!validCandidate(m.candidate)) return "invalid candidate";
      return m as ClientMessage;
    case "kick":
      if (!keysOk(m, ["type", "target"], ["reason"])) return "kick: expected {type, target, reason?}";
      if (typeof m.target !== "string" || !PEER_ID.test(m.target)) return "invalid target";
      if (!optStr(m.reason, 200)) return "invalid reason";
      return m as ClientMessage;
    default:
      return `unknown message type '${String(m.type).slice(0, 32)}'`;
  }
}

/** WebSocket close codes used by the server (4000-4999 is the application range). */
export const Close = {
  unauthorized: 4001,
  room_full: 4003,
  host_not_present: 4004,
  kicked: 4008,
  replaced: 4009,
  expired: 4010,
  rate_limited: 4029,
} as const;

export function errorFrame(code: ErrorCode, message: string): string {
  return JSON.stringify({ type: "error", code, message });
}
