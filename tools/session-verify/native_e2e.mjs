// Phase 5 end-to-end verification: simultaneous .exe -> .exe (Native Viewer)
// and .exe -> Browser (Edge) multi-peer fan-out, H.264 + Opus.
import { createServer } from "node:http";
import { spawn, execFileSync } from "node:child_process";
import { readFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";
import { startWorker, freePort } from "../../signaling-worker/tests/harness.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "../..");
const EDGE = "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe";
const SESSION = join(root, "target/release/fenestra-session.exe");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const cleanups = [];

const viewerDir = join(root, "web-viewer");
const pagePort = await freePort();
const site = createServer((req, res) => {
  const p = new URL(req.url, "http://x").pathname;
  const file = join(viewerDir, normalize(p === "/" ? "/index.html" : p));
  if (!file.startsWith(viewerDir) || !existsSync(file)) return res.writeHead(404).end();
  const types = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
  res.writeHead(200, { "content-type": types[extname(file)] ?? "application/octet-stream", "cache-control": "no-store" }).end(readFileSync(file));
});
await new Promise((r) => site.listen(pagePort, "127.0.0.1", r));
cleanups.push(() => site.close());
const origin = `http://127.0.0.1:${pagePort}`;

async function until(fn, what, timeout = 20000) {
  const end = Date.now() + timeout;
  for (;;) {
    let v; try { v = await fn(); } catch {}
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

function privateMb(pid) {
  try {
    const out = execFileSync("powershell", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).PrivateMemorySize64 / 1MB`], { encoding: "utf8" }).trim();
    return +parseFloat(out).toFixed(2);
  } catch { return null; }
}

let host, nativeViewer;
try {
  const w = await startWorker({ ALLOWED_ORIGINS: origin, CONNECT_LIMIT_PER_MIN: "1000" });
  cleanups.push(() => w.stop());

  // 1. Host child
  host = spawn(SESSION, [], { stdio: ["pipe", "pipe", "pipe"] });
  host.stdin.on("error", () => {});
  const hostOut = [];
  createInterface({ input: host.stdout }).on("line", (l) => { try { hostOut.push(JSON.parse(l)); } catch {} });
  host.stdin.write(JSON.stringify({
    type: "start", v: 1, mode: "share",
    signaling_url: `${w.ws}/room/`, viewer_url: `${origin}/#`,
    peer_id: `h-${process.pid}`, preset: "lan",
    room_code: null, host_token: null,
    target: { kind: "monitor", index: 0 },
  }) + "\n");
  const room = await until(() => hostOut.find((m) => m.type === "room"), "host room");

  // 2. Native Viewer child (headless decode + Opus)
  nativeViewer = spawn(SESSION, [], {
    stdio: ["pipe", "pipe", "pipe"],
    env: { ...process.env, FENESTRA_HEADLESS_VIEWER: "1" },
  });
  nativeViewer.stdin.on("error", () => {});
  const nvLogs = [];
  createInterface({ input: nativeViewer.stderr }).on("line", (l) => nvLogs.push(l));
  nativeViewer.stdin.write(JSON.stringify({
    type: "start", v: 1, mode: "watch",
    signaling_url: `${w.ws}/room/`, viewer_url: `${origin}/#`,
    peer_id: `nv-${process.pid}`, preset: "lan",
    room_code: room.room_code, host_token: null, target: null,
  }) + "\n");

  // 3. Browser Viewer (Edge)
  const profile = mkdtempSync(join(tmpdir(), "fenestra-p5-edge-"));
  const cdpPort = await freePort();
  const edge = spawn(EDGE, [
    "--headless=new", "--no-first-run", "--no-default-browser-check",
    `--user-data-dir=${profile}`, `--remote-debugging-port=${cdpPort}`,
    "--autoplay-policy=no-user-gesture-required", "about:blank",
  ], { stdio: "ignore" });
  cleanups.push(
    () => { try { execFileSync("taskkill", ["/pid", String(edge.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} },
    () => { try { rmSync(profile, { recursive: true, force: true }); } catch {} }
  );
  const target = await until(async () => (await (await fetch(`http://127.0.0.1:${cdpPort}/json/list`)).json()).find((t) => t.type === "page"), "CDP page");
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let cid = 0; const pending = new Map();
  ws.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); } };
  const call = (method, params = {}) => new Promise((r) => { const i = ++cid; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const evalEdge = async (expression, userGesture = false) => {
    const r = await call("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true, userGesture });
    return r.result?.result?.value;
  };
  await call("Page.enable");
  await call("Page.navigate", { url: `${origin}/?signal=${encodeURIComponent(`${w.ws}/room/`)}#${room.room_code}` });
  await until(() => evalEdge(`document.getElementById("join")?.disabled === false`), "Edge join button");
  await evalEdge(`document.getElementById("join").click()`, true);

  // Wait for both viewers to receive media for ~7 seconds
  await until(() => nvLogs.some((l) => /viewer frames=[1-9]\d*/.test(l)), "native viewer decoded frames", 20000);
  await sleep(6000);

  const edgeStats = JSON.parse(await evalEdge(`(async () => {
    const r = await (window.__pc || [...(window.RTCPeerConnection ? [] : [])]).getStats?.().catch?.(() => null);
    return "{}";
  })()`) || "{}");
  // Query via RTCPeerConnection stats directly from fenestra/DOM video element:
  const edgeVideo = JSON.parse(await evalEdge(`(() => {
    const v = document.getElementById("video");
    return JSON.stringify({ w: v?.videoWidth || 0, h: v?.videoHeight || 0, status: window.fenestra?.status, codec: window.fenestra?.codec });
  })()`));

  const lastNv = [...nvLogs].reverse().find((l) => l.includes("viewer frames=")) || "";
  const m = lastNv.match(/frames=(\d+)\s+audio=(\d+)\s+res=(\d+x\d+)/);
  const nvStats = m ? { frames: +m[1], audio: +m[2], res: m[3] } : { raw: lastNv };
  const hostViewers = [...hostOut].reverse().find((x) => x.type === "viewers")?.count ?? 0;
  const hostMemMb = privateMb(host.pid);
  const viewerMemMb = privateMb(nativeViewer.pid);

  try { ws.close(); } catch {}
  host.stdin.write(JSON.stringify({ type: "stop" }) + "\n");
  nativeViewer.stdin.write(JSON.stringify({ type: "stop" }) + "\n");
  await sleep(1000);

  const ok = hostViewers === 2 && nvStats.frames > 0 && nvStats.audio > 0 && edgeVideo.w > 0 && edgeVideo.status === "Live";
  console.log(JSON.stringify({ ok, room: room.room_code, hostViewers, hostMemMb, viewerMemMb, nativeViewer: nvStats, edgeViewer: edgeVideo }, null, 2));
  process.exit(ok ? 0 : 1);
} finally {
  try { host?.kill(); } catch {}
  try { nativeViewer?.kill(); } catch {}
  for (const c of cleanups.reverse()) { try { await c(); } catch {} }
}
