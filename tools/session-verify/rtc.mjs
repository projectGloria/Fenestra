// Phase 3 end-to-end harness: real fenestra-session.exe host -> str0m -> real
// browsers (Edge via CDP, Firefox via WebDriver BiDi).
//
//   node tools/session-verify/rtc.mjs [--gpu nvidia|intel] [--viewer edge|firefox]
//        [--late edge|firefox|none] [--profile high] [--seconds 20] [--motion full]
//        [--no-restart] [--no-kick] [--json out.json]
//
// Steps: local signaling worker; clock source window (web/clock.html) on the
// chosen GPU's display; session child shares that window (title target);
// viewer A joins and is measured (connect -> first frame, fps, latency from
// the decoded barcode); viewer B joins late; ICE restart over the live WS
// (IPC `ice-restart`), A must keep decoding; kick B over the DataChannel
// (IPC `kick`). Prints one JSON report.
import { createServer } from "node:http";
import { spawn, execFileSync } from "node:child_process";
import { readFileSync, existsSync, mkdtempSync, rmSync, writeFileSync, cpSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";
import { startWorker, freePort } from "../../signaling-worker/tests/harness.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "../..");
const args = process.argv.slice(2);
const opt = (k, d) => { const i = args.indexOf(`--${k}`); return i >= 0 && args[i + 1] && !args[i + 1].startsWith("--") ? args[i + 1] : d; };
const flag = (k) => args.includes(`--${k}`);
const GPU = opt("gpu", "nvidia");
const SOURCE = opt("source", "title");
const VIEWER = opt("viewer", "edge");
const LATE = opt("late", "edge");
const SECONDS = +opt("seconds", "20");
const EDGE = "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe";
const FIREFOX = "C:/Program Files/Mozilla Firefox/firefox.exe";
const SESSION = join(root, "target/release/fenestra-session.exe");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const log = (...a) => console.error(`[${(performance.now() / 1000).toFixed(1)}s]`, ...a);
const cleanups = [];

// ------------------------------------------------------------ page server
const viewerDir = join(root, "web-viewer");
const webDir = join(here, "web");
const pagePort = await freePort();
const site = createServer((req, res) => {
  const p = new URL(req.url, "http://x").pathname;
  const [dir, rel] = p.startsWith("/src/") ? [webDir, p.slice(4)] : [viewerDir, p === "/" ? "/index.html" : p];
  const file = join(dir, normalize(rel));
  if (!file.startsWith(dir) || !existsSync(file)) return res.writeHead(404).end();
  const types = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
  res.writeHead(200, { "content-type": types[extname(file)] ?? "application/octet-stream", "cache-control": "no-store" }).end(readFileSync(file));
});
await new Promise((r) => site.listen(pagePort, "127.0.0.1", r));
cleanups.push(() => site.close());
const origin = `http://127.0.0.1:${pagePort}`;

// Viewer instrumentation, injected before app.js runs.
const PROBE = String.raw`(() => {
  if (window.__m) return;
  const M = window.__m = { pcs: 0, connectedAt: null, firstFrameAt: null, frames: 0, lat: [], undecoded: 0, w: 0, h: 0, renegotiated: 0, framesAt: [] };
  const O = window.RTCPeerConnection;
  window.RTCPeerConnection = function (...a) {
    const pc = new O(...a);
    M.pcs++; window.__pc = pc;
    pc.addEventListener("connectionstatechange", () => {
      if (pc.connectionState === "connected" && M.connectedAt == null) M.connectedAt = performance.now();
    });
    return pc;
  };
  window.RTCPeerConnection.prototype = O.prototype;
  const cv = document.createElement("canvas"); cv.width = 680; cv.height = 4;
  const g = cv.getContext("2d", { willReadFrequently: true });
  const CELLS = 34;
  function decode(v) {
    const W = v.videoWidth, H = v.videoHeight;
    if (!W || !H) return null;
    g.drawImage(v, 0, H * 0.5 - 2, W, 4, 0, 0, 680, 4);
    const px = g.getImageData(0, 2, 680, 1).data;
    const lum = (i) => { const x = Math.round((0.02 + (i + 0.5) * 0.96 / CELLS) * 680); return (px[x * 4] + px[x * 4 + 1] + px[x * 4 + 2]) / 3; };
    if (lum(0) < 160 || lum(CELLS - 1) > 96) return null;
    let t = 0;
    for (let i = 1; i <= 32; i++) t = (t * 2) + (lum(i) > 128 ? 1 : 0);
    return t;
  }
  function hook(v) {
    const cb = (now, md) => {
      const wall = Date.now();
      M.frames++;
      if (M.firstFrameAt == null) M.firstFrameAt = now;
      M.w = md.width; M.h = md.height;
      const t = decode(v);
      if (t == null) M.undecoded++;
      else {
        const d = ((wall % 4294967296) - t + 4294967296) % 4294967296;
        if (d < 5000) M.lat.push(d); else M.undecoded++;
      }
      v.requestVideoFrameCallback(cb);
    };
    v.requestVideoFrameCallback(cb);
  }
  const start = () => hook(document.getElementById("video"));
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start); else start();
})();`;

// ------------------------------------------------------------- browsers
async function cdpViewer(name, url, { headless = true } = {}) {
  const profile = mkdtempSync(join(tmpdir(), "fenestra-p3-edge-"));
  const port = await freePort();
  const proc = spawn(EDGE, [
    ...(headless ? ["--headless=new"] : []), "--no-first-run", "--no-default-browser-check", `--user-data-dir=${profile}`,
    `--remote-debugging-port=${port}`, "--autoplay-policy=no-user-gesture-required", "--window-size=1280,800", "about:blank",
  ], { stdio: "ignore" });
  cleanups.push(() => { try { execFileSync("taskkill", ["/pid", String(proc.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} }, () => { try { rmSync(profile, { recursive: true, force: true }); } catch {} });
  let target;
  for (let i = 0; i < 100 && !target; i++) {
    try { target = (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).find((t) => t.type === "page"); } catch {}
    if (!target) await sleep(200);
  }
  if (!target) throw new Error(`${name}: no CDP page target`);
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0; const pending = new Map();
  ws.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); } };
  const call = (method, params = {}) => new Promise((r) => { const i = ++id; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  await call("Page.enable");
  await call("Page.addScriptToEvaluateOnNewDocument", { source: PROBE });
  await call("Page.navigate", { url });
  return {
    name,
    async eval(expression, userGesture = false) {
      const r = await call("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true, userGesture });
      if (r.result?.exceptionDetails) throw new Error(JSON.stringify(r.result.exceptionDetails).slice(0, 400));
      return r.result?.result?.value;
    },
    close() { try { ws.close(); } catch {} try { execFileSync("taskkill", ["/pid", String(proc.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} },
  };
}

async function bidiViewer(name, url) {
  const profile = mkdtempSync(join(tmpdir(), "fenestra-p3-ff-"));
  writeFileSync(join(profile, "user.js"), [
    `user_pref("media.autoplay.default", 0);`,
    `user_pref("media.autoplay.blocking_policy", 0);`,
    `user_pref("media.peerconnection.ice.obfuscate_host_addresses", false);`,
    `user_pref("media.gmp-gmpopenh264.enabled", true);`,
    `user_pref("media.gmp-gmpopenh264.autoupdate", false);`,
    `user_pref("media.gmp-manager.updateEnabled", false);`,
    `user_pref("browser.shell.checkDefaultBrowser", false);`,
    `user_pref("datareporting.policy.dataSubmissionEnabled", false);`,
    `user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);`,
  ].join("\n"));
  // Reuse the installed OpenH264 plugin so the fresh profile need not download it.
  const profs = join(process.env.APPDATA, "Mozilla/Firefox/Profiles");
  for (const p of existsSync(profs) ? readdirSync(profs) : []) {
    const gmp = join(profs, p, "gmp-gmpopenh264");
    if (existsSync(gmp)) {
      cpSync(gmp, join(profile, "gmp-gmpopenh264"), { recursive: true });
      const ver = readdirSync(gmp)[0];
      if (ver) writeFileSync(join(profile, "user.js"), `\nuser_pref("media.gmp-gmpopenh264.version", "${ver}");\nuser_pref("media.gmp-gmpopenh264.lastInstallStart", 0);\n`, { flag: "a" });
      break;
    }
  }
  const port = await freePort();
  const proc = spawn(FIREFOX, ["-headless", "-no-remote", "-profile", profile, `--remote-debugging-port=${port}`, "about:blank"], { stdio: "ignore" });
  cleanups.push(() => { try { execFileSync("taskkill", ["/pid", String(proc.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} }, () => { try { rmSync(profile, { recursive: true, force: true }); } catch {} });
  let ws;
  for (let i = 0; i < 100 && !ws; i++) {
    try {
      const s = new WebSocket(`ws://127.0.0.1:${port}/session`);
      await new Promise((r, j) => { s.onopen = r; s.onerror = j; });
      ws = s;
    } catch { await sleep(250); }
  }
  if (!ws) throw new Error(`${name}: no BiDi endpoint`);
  let id = 0; const pending = new Map();
  ws.onmessage = (e) => { const m = JSON.parse(e.data); if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); } };
  const call = (method, params = {}) => new Promise((r) => { const i = ++id; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const s = await call("session.new", { capabilities: {} });
  if (s.type === "error") throw new Error(`${name}: session.new ${s.message}`);
  const tree = await call("browsingContext.getTree", {});
  const context = tree.result.contexts[0].context;
  await call("script.addPreloadScript", { functionDeclaration: `() => { ${PROBE} }` });
  await call("browsingContext.navigate", { context, url, wait: "complete" });
  return {
    name,
    async eval(expression, userGesture = false) {
      const r = await call("script.evaluate", { expression, target: { context }, awaitPromise: true, userActivation: userGesture, resultOwnership: "none", serializationOptions: { maxObjectDepth: 4 } });
      if (r.type === "error" || r.result?.type === "exception") throw new Error(JSON.stringify(r).slice(0, 400));
      return fromBidi(r.result.result);
    },
    close() { try { ws.close(); } catch {} try { execFileSync("taskkill", ["/pid", String(proc.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} },
  };
}

function fromBidi(v) {
  if (!v) return undefined;
  switch (v.type) {
    case "undefined": case "null": return null;
    case "string": case "boolean": return v.value;
    case "number": return typeof v.value === "number" ? v.value : Number(v.value);
    case "array": return (v.value || []).map(fromBidi);
    case "object": return Object.fromEntries((v.value || []).map(([k, x]) => [typeof k === "string" ? k : fromBidi(k), fromBidi(x)]));
    default: return v.value;
  }
}

const openViewer = (kind, name, url) => (kind === "firefox" ? bidiViewer(name, url) : cdpViewer(name, url));

async function until(fn, what, timeout = 15000) {
  const end = Date.now() + timeout;
  for (;;) {
    let v; try { v = await fn(); } catch (e) { if (e?.fatal) throw e; }
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await sleep(100);
  }
}

// Read the probe as JSON (identical across CDP and BiDi).
const probe = (v) => v.eval(`JSON.stringify({ ...window.__m, now: performance.now(), status: window.fenestra?.status, control: window.fenestra?.control, offers: window.fenestra?.offers, codec: window.fenestra?.codec, refused: !!window.fenestra?.refused, joined: window.fenestra?.joined })`).then(JSON.parse);

function summarize(m, from = 0) {
  const lat = m.lat.slice(from).sort((a, b) => a - b);
  const q = (p) => lat.length ? lat[Math.min(lat.length - 1, Math.floor(p * (lat.length - 1)))] : null;
  return { samples: lat.length, p50: q(0.5), p95: q(0.95), max: lat.at(-1) ?? null };
}

async function stats(v) {
  return v.eval(`(async () => { const pc = window.__pc; if (!pc) return "{}"; const r = await pc.getStats(); let o = {}; let a = {};
    r.forEach((s) => {
      if (s.type === "inbound-rtp" && s.kind === "video") o = { framesDecoded: s.framesDecoded, keyFramesDecoded: s.keyFramesDecoded, framesDropped: s.framesDropped, fps: s.framesPerSecond, w: s.frameWidth, h: s.frameHeight, bytes: s.bytesReceived, lost: s.packetsLost, nack: s.nackCount, pli: s.pliCount, fir: s.firCount, jitterBufferDelay: s.jitterBufferDelay, jitterBufferEmittedCount: s.jitterBufferEmittedCount, decoder: s.decoderImplementation, codecId: s.codecId };
      if (s.type === "inbound-rtp" && s.kind === "audio") a = { audioPackets: s.packetsReceived, audioBytes: s.bytesReceived, audioLost: s.packetsLost, audioCodecId: s.codecId, audioJitterBufferMs: s.jitterBufferEmittedCount ? +(1000 * s.jitterBufferDelay / s.jitterBufferEmittedCount).toFixed(1) : null };
    });
    if (o.codecId) { const c = r.get(o.codecId); o.codec = c && (c.mimeType + " " + (c.sdpFmtpLine || "")); }
    if (a.audioCodecId) { const c = r.get(a.audioCodecId); a.audioCodec = c && (c.mimeType + " " + (c.sdpFmtpLine || "")); }
    return JSON.stringify({ ...o, ...a }); })()`).then(JSON.parse);
}

// ----------------------------------------------------------------- main
const report = { gpu: GPU, viewer: VIEWER, late: LATE, profile: opt("profile", "cb"), started: new Date().toISOString() };
let child;
try {
  const w = await startWorker({ ALLOWED_ORIGINS: origin, CONNECT_LIMIT_PER_MIN: "1000" });
  cleanups.push(() => w.stop());
  log("worker", w.ws);

  // Clock source in its own app window on the chosen GPU's display (skipped for --source monitor).
  if (SOURCE !== "monitor") {
    const srcProfile = mkdtempSync(join(tmpdir(), "fenestra-p3-src-"));
    const pos = GPU === "intel" ? "-1920,0" : "0,0";
    const srcUrl = `${origin}/src/clock.html${opt("motion") === "full" ? "?motion=full" : ""}`;
    const src = spawn(EDGE, ["--no-first-run", "--no-default-browser-check", `--user-data-dir=${srcProfile}`, `--app=${srcUrl}`, `--window-position=${pos}`, "--window-size=1920,1080", "--disable-backgrounding-occluded-windows", "--disable-renderer-backgrounding"], { stdio: "ignore" });
    cleanups.push(() => { try { execFileSync("taskkill", ["/pid", String(src.pid), "/T", "/F"], { stdio: "ignore" }); } catch {} }, () => { try { rmSync(srcProfile, { recursive: true, force: true }); } catch {} });
    await sleep(2500);
  }

  // Host child, driven over its IPC pipes exactly like the launcher does.
  const env = { ...process.env };
  if (opt("profile")) env.FENESTRA_TEST_PROFILE = opt("profile");
  child = spawn(SESSION, [], { stdio: ["pipe", "pipe", "pipe"], env });
  child.stdin.on("error", () => {});
  const childLog = [];
  createInterface({ input: child.stderr }).on("line", (l) => { childLog.push(`${(performance.now() / 1000).toFixed(2)} ${l}`); if (flag("verbose")) log("child:", l); });
  const fromChild = [];
  const waiters = [];
  createInterface({ input: child.stdout }).on("line", (l) => { if (flag("verbose")) log("child out:", l); let m; try { m = JSON.parse(l); } catch { return; } fromChild.push(m); waiters.splice(0).forEach((f) => f()); });
  const next = async (type, timeout = 20000) => until(() => {
    const ended = fromChild.find((m) => m.type === "ended");
    if (ended && type !== "ended") throw Object.assign(new Error(`child ended early: ${ended.reason}: ${ended.message}`), { fatal: true });
    return fromChild.find((m) => m.type === type);
  }, `child ${type}`, timeout);
  const toChild = (m) => child.stdin.write(JSON.stringify(m) + "\n");
  const target = SOURCE === "monitor"
    ? { kind: "monitor", index: +opt("monitor", "0") }
    : { kind: "title", contains: "Fenestra clock source" };
  toChild({ type: "start", v: 1, mode: "share", signaling_url: `${w.ws}/room/`, viewer_url: `${origin}/#`, peer_id: `h-${process.pid}`, preset: "lan", room_code: null, host_token: null, target });
  const room = await next("room");
  log("room", room.room_code);
  report.room = room.room_code;
  const viewerUrl = `${origin}/?signal=${encodeURIComponent(`${w.ws}/room/`)}#${room.room_code}`;

  // ---- viewer A
  const a = await openViewer(VIEWER, "A", viewerUrl);
  await until(() => a.eval(`document.getElementById("join")?.disabled === false`), "A join button");
  const tJoinA = Date.now();
  await a.eval(`document.getElementById("join").click()`, true);
  const firstA = await until(async () => { const m = await probe(a); return (m.firstFrameAt != null || m.refused || /requires|cannot/.test(m.status || "")) && m; }, "A first frame or refusal", 30000);
  if (firstA.refused || firstA.firstFrameAt == null) {
    report.A = { refused: true, status: firstA.status, offers: firstA.offers };
    await sleep(1500);
    report.hostLog = childLog.filter((l) => /refused|keyframe|connected|ICE|closed/.test(l)).slice(-20);
    throw Object.assign(new Error("viewer A refused"), { expected: true });
  }
  report.A = { join_to_first_frame_ms: Date.now() - tJoinA, connect_to_first_frame_ms: +(firstA.firstFrameAt - firstA.connectedAt).toFixed(1) };
  log("A first frame", report.A);

  // Steady state: fps + latency.
  await sleep(2000);
  const s0 = await probe(a), st0 = await stats(a);
  await sleep(SECONDS * 1000);
  const s1 = await probe(a), st1 = await stats(a);
  const secs = (s1.now - s0.now) / 1000;
  Object.assign(report.A, {
    resolution: `${s1.w}x${s1.h}`, codec: st1.codec, decoder: st1.decoder,
    fps_rvfc: +((s1.frames - s0.frames) / secs).toFixed(1),
    fps_decoded: +((st1.framesDecoded - st0.framesDecoded) / secs).toFixed(1),
    mbps: +(((st1.bytes - st0.bytes) * 8) / secs / 1e6).toFixed(2),
    lost: st1.lost - st0.lost, nack: st1.nack, pli: st1.pli, keyframes: st1.keyFramesDecoded,
    jitter_buffer_ms: st1.jitterBufferEmittedCount ? +((1000 * (st1.jitterBufferDelay - st0.jitterBufferDelay)) / (st1.jitterBufferEmittedCount - st0.jitterBufferEmittedCount)).toFixed(1) : null,
    audio_packets: (st1.audioPackets ?? 0) - (st0.audioPackets ?? 0),
    audio_kbps: +((((st1.audioBytes ?? 0) - (st0.audioBytes ?? 0)) * 8) / secs / 1e3).toFixed(1),
    audio_codec: st1.audioCodec,
    audio_jitter_ms: st1.audioJitterBufferMs,
    latency_ms: summarize(s1, s0.lat.length), undecoded: s1.undecoded - s0.undecoded,
  });
  log("A steady", report.A);

  // ---- viewer B (late joiner)
  let b;
  if (LATE !== "none") {
    b = await openViewer(LATE, "B", viewerUrl);
    await until(() => b.eval(`document.getElementById("join")?.disabled === false`), "B join button");
    const tJoinB = Date.now();
    await b.eval(`document.getElementById("join").click()`, true);
    const firstB = await until(async () => { const m = await probe(b); return (m.firstFrameAt != null || m.refused) && m; }, "B first frame", 30000);
    report.B = firstB.refused
      ? { refused: true, status: firstB.status }
      : { join_to_first_frame_ms: Date.now() - tJoinB, connect_to_first_frame_ms: +(firstB.firstFrameAt - firstB.connectedAt).toFixed(1) };
    if (!firstB.refused) { await sleep(3000); const m = await probe(b); report.B.latency_ms = summarize(m); report.B.status = m.status; }
    log("B", report.B);
  }

  // ---- ICE restart over the live WS
  if (!flag("no-restart")) {
    const before = await probe(a);
    toChild({ type: "ice-restart" });
    const t0 = Date.now();
    await until(async () => (await a.eval(`window.fenestra.offers`)) > before.offers, "A renegotiate offer", 10000);
    const tOffer = Date.now() - t0;
    await sleep(3000);
    const after = await probe(a);
    const stA = await stats(a);
    report.ice_restart = {
      offer_ms: tOffer, offers: after.offers, pcs: after.pcs, pc_state: await a.eval(`window.__pc.connectionState`),
      ice_ufrag_changed: await a.eval(`(() => { const d = window.__pc.remoteDescription.sdp.match(/a=ice-ufrag:(\\S+)/); return d ? d[1] : null; })()`) !== null,
      frames_in_3s_after: after.frames - before.frames, status: after.status, keyframes: stA.keyFramesDecoded,
    };
    log("ICE restart", report.ice_restart);
  }

  // ---- kick over the DataChannel
  if (b && !flag("no-kick") && !report.B?.refused) {
    const bid = await b.eval(`sessionStorage.getItem("fenestra-peer")`);
    toChild({ type: "kick", peer_id: bid });
    const m = await until(async () => { const x = await probe(b); return x.control?.includes("kicked") && x; }, "B kicked over DC", 5000).catch(() => null);
    await sleep(1000);
    const x = await probe(b);
    report.kick = { via_datachannel: !!m, status: x.status, control: x.control };
    log("kick", report.kick);
  }

  // Close-out: host stats from the child log.
  toChild({ type: "stop" });
  const ended = await next("ended", 10000);
  report.ended = ended;
  report.hostLog = childLog.filter((l) => /keyframe|connected|refused|ICE restart|srflx|kick/i.test(l)).slice(0, 40);
} catch (e) {
  if (!e.expected) { report.error = String(e.stack || e); }
} finally {
  if (child && child.exitCode === null) { try { if (!child.stdin.destroyed) child.stdin.write(JSON.stringify({ type: "stop" }) + "\n"); } catch {} await sleep(1500); try { child.kill(); } catch {} }
  for (const c of cleanups.reverse()) { try { await c(); } catch {} }
  const out = JSON.stringify(report, null, 2);
  console.log(out);
  if (opt("json")) writeFileSync(opt("json"), out);
  process.exit(report.error ? 1 : 0);
}
