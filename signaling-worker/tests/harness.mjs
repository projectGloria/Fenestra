// Test harness: runs the real Worker + Durable Objects locally (wrangler dev /
// workerd) with overridable vars, and a small promise-based WebSocket client.
import { spawn, execFileSync } from "node:child_process";
import { createServer } from "node:net";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

export async function freePort() {
  return new Promise((res) => {
    const s = createServer();
    s.listen(0, "127.0.0.1", () => {
      const p = s.address().port;
      s.close(() => res(p));
    });
  });
}

export async function startWorker(vars = {}) {
  const port = await freePort();
  const inspector = await freePort();
  const persist = mkdtempSync(join(tmpdir(), "fenestra-wrangler-"));
  const args = [
    join(root, "node_modules/wrangler/bin/wrangler.js"), "dev",
    "--ip", "127.0.0.1", "--port", String(port), "--inspector-port", String(inspector),
    "--persist-to", persist, "--show-interactive-dev-session=false", "--log-level", "warn",
  ];
  for (const [k, v] of Object.entries(vars)) args.push("--var", `${k}:${v}`);
  const proc = spawn(process.execPath, args, { cwd: root, stdio: ["ignore", "pipe", "pipe"] });
  let log = "";
  proc.stdout.on("data", (d) => (log += d));
  proc.stderr.on("data", (d) => (log += d));
  const base = `127.0.0.1:${port}`;
  const deadline = Date.now() + 60_000;
  for (;;) {
    if (proc.exitCode !== null) throw new Error(`wrangler exited early:\n${log}`);
    try {
      const r = await fetch(`http://${base}/health`);
      if (r.ok) break;
    } catch {}
    if (Date.now() > deadline) throw new Error(`wrangler did not become ready:\n${log}`);
    await new Promise((r) => setTimeout(r, 250));
  }
  return {
    http: `http://${base}`,
    ws: `ws://${base}`,
    log: () => log,
    async stop() {
      try {
        if (process.platform === "win32") execFileSync("taskkill", ["/pid", String(proc.pid), "/T", "/F"], { stdio: "ignore" });
        else proc.kill("SIGTERM");
      } catch {}
      await new Promise((r) => setTimeout(r, 300));
      try { rmSync(persist, { recursive: true, force: true }); } catch {}
    },
  };
}

/** WebSocket client with an awaitable inbox. */
export class Peer {
  constructor(url, opts) {
    this.inbox = [];
    this.waiters = [];
    this.ws = new WebSocket(url, opts);
    this.opened = new Promise((res, rej) => {
      this.ws.addEventListener("open", () => res());
      this.ws.addEventListener("error", (e) => rej(new Error(`ws error: ${e.message ?? "connect failed"}`)));
    });
    this.closed = new Promise((res) => this.ws.addEventListener("close", (e) => res({ code: e.code, reason: e.reason })));
    this.ws.addEventListener("message", (e) => {
      const msg = e.data === "pong" ? { type: "pong" } : JSON.parse(e.data);
      this.inbox.push(msg);
      this._pump();
    });
  }
  static async connect(url, opts) {
    const p = new Peer(url, opts);
    await p.opened;
    return p;
  }
  _pump() {
    for (const w of [...this.waiters]) {
      const i = this.inbox.findIndex(w.match);
      if (i >= 0) {
        this.waiters.splice(this.waiters.indexOf(w), 1);
        clearTimeout(w.timer);
        w.res(this.inbox.splice(i, 1)[0]);
      }
    }
  }
  /** Wait for the next message matching `type` (string) or predicate. */
  next(match, timeout = 5000) {
    const pred = typeof match === "string" ? (m) => m.type === match : match ?? (() => true);
    return new Promise((res, rej) => {
      const w = { match: pred, res };
      w.timer = setTimeout(() => {
        this.waiters.splice(this.waiters.indexOf(w), 1);
        rej(new Error(`timeout waiting for ${typeof match === "string" ? match : "message"}; inbox=${JSON.stringify(this.inbox)}`));
      }, timeout);
      this.waiters.push(w);
      this._pump();
    });
  }
  /** Assert that nothing matching arrives within `ms`. */
  async none(match, ms = 400) {
    try {
      const m = await this.next(match, ms);
      throw new Error(`unexpected message ${JSON.stringify(m)}`);
    } catch (e) {
      if (!String(e.message).startsWith("timeout")) throw e;
    }
  }
  send(obj) {
    this.ws.send(typeof obj === "string" ? obj : JSON.stringify(obj));
  }
  close() {
    this.ws.close();
    return this.closed;
  }
}

let n = 0;
export const pid = (p = "peer") => `${p}-${process.pid}-${++n}`;

/** Create a room as host; resolves {host, code, token, hostId}. */
export async function createRoom(w) {
  const hostId = pid("host");
  const host = await Peer.connect(`${w.ws}/room/`);
  host.send({ type: "create", v: 1, peer_id: hostId });
  const rc = await host.next("room-created");
  return { host, code: rc.room_code, token: rc.host_token, hostId };
}

export async function joinViewer(w, code, id = pid("viewer"), opts) {
  const v = await Peer.connect(`${w.ws}/room/${code}`, opts);
  v.send({ type: "join", v: 1, role: "viewer", peer_id: id });
  return { v, id };
}
