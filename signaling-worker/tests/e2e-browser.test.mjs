// Phase 1 end-to-end: mock host (Node) + the real web viewer in a headless
// Chromium tab (Edge or Chrome) via the DevTools protocol.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { spawn, execFileSync } from "node:child_process";
import { readFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { tmpdir } from "node:os";
import { join, dirname, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { startWorker, freePort, createRoom } from "./harness.mjs";

const viewerDir = join(dirname(fileURLToPath(import.meta.url)), "../../web-viewer");
const BROWSERS = [
  process.env.FENESTRA_BROWSER,
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "/usr/bin/google-chrome", "/usr/bin/chromium",
].filter(Boolean);
const browserExe = BROWSERS.find((p) => existsSync(p));

let w, site, pagePort, browser, profile;

before(async () => {
  if (!browserExe) return;
  pagePort = await freePort();
  site = createServer((req, res) => {
    const path = normalize(new URL(req.url, "http://x").pathname === "/" ? "/index.html" : new URL(req.url, "http://x").pathname);
    const file = join(viewerDir, path);
    if (!file.startsWith(viewerDir) || !existsSync(file)) return res.writeHead(404).end();
    const types = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
    res.writeHead(200, { "content-type": types[extname(file)] ?? "application/octet-stream" }).end(readFileSync(file));
  });
  await new Promise((r) => site.listen(pagePort, "127.0.0.1", r));
  w = await startWorker({ ALLOWED_ORIGINS: `http://127.0.0.1:${pagePort}`, CONNECT_LIMIT_PER_MIN: "1000" });
});

after(async () => {
  try {
    if (browser) execFileSync("taskkill", ["/pid", String(browser.pid), "/T", "/F"], { stdio: "ignore" });
  } catch {}
  await new Promise((r) => setTimeout(r, 500));
  try { if (profile) rmSync(profile, { recursive: true, force: true }); } catch {}
  site?.close();
  await w?.stop();
});

/** Minimal DevTools protocol client over the page target's WebSocket. */
async function devtools(port, urlPrefix) {
  let target;
  for (let i = 0; i < 100 && !target; i++) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
      target = list.find((t) => t.type === "page" && t.url.startsWith(urlPrefix));
    } catch {}
    if (!target) await new Promise((r) => setTimeout(r, 200));
  }
  assert.ok(target, "viewer page target not found");
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0;
  const pending = new Map();
  ws.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); }
  };
  const call = (method, params = {}) => new Promise((r) => { const i = ++id; pending.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  return {
    async eval(expression, userGesture = false) {
      const r = await call("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true, userGesture });
      if (r.result?.exceptionDetails) throw new Error(JSON.stringify(r.result.exceptionDetails));
      return r.result?.result?.value;
    },
    close: () => ws.close(),
  };
}

async function until(fn, what, timeout = 10000) {
  const end = Date.now() + timeout;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 150));
  }
}

/** A syntactically valid H.264 (CB 4.2) + control-DataChannel offer, as the Rust host will send. */
function hostOffer() {
  const ufrag = randomBytes(4).toString("hex");
  const pwd = randomBytes(12).toString("hex");
  const fp = [...randomBytes(32)].map((b) => b.toString(16).padStart(2, "0").toUpperCase()).join(":");
  const common = [`c=IN IP4 0.0.0.0`, `a=ice-ufrag:${ufrag}`, `a=ice-pwd:${pwd}`, `a=ice-options:trickle`, `a=fingerprint:sha-256 ${fp}`, `a=setup:actpass`];
  return [
    "v=0", "o=- 4611731400430051336 2 IN IP4 127.0.0.1", "s=-", "t=0 0", "a=group:BUNDLE 0 1", "a=msid-semantic: WMS fenestra",
    "m=video 9 UDP/TLS/RTP/SAVPF 102", ...common, "a=rtcp:9 IN IP4 0.0.0.0", "a=mid:0", "a=sendonly", "a=msid:fenestra video0", "a=rtcp-mux",
    "a=rtpmap:102 H264/90000", "a=rtcp-fb:102 nack", "a=rtcp-fb:102 nack pli", "a=rtcp-fb:102 ccm fir",
    "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e02a",
    "a=ssrc:1234567 cname:fenestra", "a=ssrc:1234567 msid:fenestra video0",
    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel", ...common, "a=mid:1", "a=sctp-port:5000", "a=max-message-size:262144",
    "",
  ].join("\r\n");
}

test("mock host + browser viewer: create, join, room-state, offer/answer/ice relay, kick", { skip: !browserExe && "no Chromium browser installed" }, async () => {
  const { host, code, hostId } = await createRoom(w);
  profile = mkdtempSync(join(tmpdir(), "fenestra-e2e-"));
  const cdpPort = await freePort();
  const pageUrl = `http://127.0.0.1:${pagePort}/`;
  const url = `${pageUrl}?signal=${encodeURIComponent(`${w.ws}/room/`)}#${code}`;
  browser = spawn(browserExe, [
    "--headless=new", "--no-first-run", "--no-default-browser-check", `--user-data-dir=${profile}`,
    `--remote-debugging-port=${cdpPort}`, "--autoplay-policy=no-user-gesture-required", url,
  ], { stdio: "ignore" });
  const page = await devtools(cdpPort, pageUrl);

  // Lobby shows the room code from the URL hash and an enabled Join button.
  await until(() => page.eval(`document.getElementById("join")?.disabled === false`).catch(() => false), "Join button")
    .catch(async (e) => { throw new Error(`${e.message}; page: ${await page.eval("location.href + ' ' + document.documentElement.outerHTML.slice(0, 400)")}`); });
  assert.equal(await page.eval(`document.getElementById("room-label").textContent`), `Room ${code}`);
  await host.none("room-state", 300); // nobody joins before the click

  // Click "Join Stream" (as a user gesture).
  await page.eval(`document.getElementById("join").click()`, true);

  // Host receives room-state containing the browser viewer.
  const rs = await host.next((m) => m.type === "room-state" && m.viewers.length === 1, 10000);
  const viewerId = rs.viewers[0].peer_id;
  assert.match(viewerId, /^v-/);
  await until(() => page.eval(`window.fenestra.joined`), "viewer joined");

  // Offer -> answer.
  host.send({ type: "offer", target: viewerId, sdp: hostOffer() });
  const answer = await host.next("answer", 10000);
  assert.equal(answer.from, viewerId);
  const video = answer.sdp.split("\r\nm=").find((s) => s.startsWith("video"));
  assert.match(video, /a=rtpmap:102 H264\/90000/, "viewer answered with H.264");
  assert.doesNotMatch(video, /VP8|VP9|AV1/, "answer is H.264-only");
  assert.match(answer.sdp, /m=application .* webrtc-datachannel/, "control DataChannel section accepted");
  assert.match(answer.sdp, /a=setup:active/);

  // ICE both ways.
  const cand = await host.next("ice", 10000);
  assert.equal(cand.from, viewerId);
  assert.match(cand.candidate.candidate, /^candidate:/);
  host.send({ type: "ice", target: viewerId, candidate: { candidate: "candidate:1 1 udp 2122260223 127.0.0.1 50000 typ host", sdpMid: "0", sdpMLineIndex: 0 } });
  await until(() => page.eval(`window.fenestra.remoteIce >= 1`), "remote ICE applied");
  const diag = await page.eval(`({ ...window.fenestra })`);
  assert.equal(diag.offers, 1);
  assert.equal(diag.answersSent, 1);
  assert.ok(diag.localIce >= 1);
  assert.doesNotMatch(diag.status, /failed|H\.264/i, `no negotiation error (status: ${diag.status})`);

  // Kick via signaling: the tab shows it and returns to the lobby without reconnecting.
  host.send({ type: "kick", target: viewerId, reason: "e2e" });
  await host.next("peer-left");
  await until(() => page.eval(`document.getElementById("status").textContent === "Removed by the host: e2e"`), "kicked status");
  assert.equal(await page.eval(`document.getElementById("lobby").hidden`), false);
  await new Promise((r) => setTimeout(r, 1500));
  await host.none((m) => m.type === "room-state" && m.viewers.length > 0, 300);

  page.close();
  await host.close();
});
