// Browser colour check for Phase 2: serves a colour-bar .h264 (from
// `phase2-verify colorbars`) and colorcheck.html, decodes it in each installed
// Chromium browser with WebCodecs and checks the bars come back as the source
// sRGB values: black stays 0 (not washed-out 16), 16 stays 16 (not crushed),
// white stays 255, and primaries match BT.709 (a 601 mismatch shifts hues).
// Usage: node colorcheck.mjs <stream.h264> [tolerance=8]
import { createServer } from "node:http";
import { readFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { spawn } from "node:child_process";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const stream = process.argv[2];
const tol = Number(process.argv[3] ?? 8);
const files = {
  "/": ["text/html", readFileSync(join(here, "colorcheck.html"))],
  "/stream.h264": ["application/octet-stream", readFileSync(stream)],
  "/index.json": ["application/json", readFileSync(stream + ".json")],
};
const browsers = [
  { name: "Edge", exe: "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe" },
  { name: "Chrome", exe: "C:/Program Files/Google/Chrome/Application/chrome.exe" },
];
let pending = null;
const server = createServer((req, res) => {
  if (req.method === "POST" && req.url === "/result") {
    let body = "";
    req.on("data", d => (body += d));
    req.on("end", () => { res.end("ok"); pending?.(JSON.parse(body)); });
    return;
  }
  const f = files[req.url];
  if (!f) { res.statusCode = 404; return res.end(); }
  res.setHeader("content-type", f[0]);
  res.end(f[1]);
});
await new Promise(r => server.listen(0, "127.0.0.1", r));
const url = `http://127.0.0.1:${server.address().port}/`;
let failed = false;
for (const b of browsers) {
  if (!existsSync(b.exe)) { console.log(`== ${b.name}: not installed`); continue; }
  const prof = mkdtempSync(join(tmpdir(), "fenestra-color-"));
  const proc = spawn(b.exe, ["--headless=new", "--no-first-run", `--user-data-dir=${prof}`, url], { stdio: "ignore" });
  const r = await Promise.race([new Promise(res => (pending = res)), new Promise(res => setTimeout(() => res({ error: "timeout" }), 45000))]);
  pending = null;
  proc.kill();
  await new Promise(res => setTimeout(res, 1500));
  try { rmSync(prof, { recursive: true, force: true }); } catch {}
  console.log(`== ${b.name}`);
  if (r.error) { console.log("  ERROR", r.error); failed = true; continue; }
  console.log(`  decoded ${r.decoded} frames; frame colorSpace ${JSON.stringify(r.colorSpace)}`);
  for (const bar of r.bars) {
    const ok = bar.maxErr <= tol;
    if (!ok) failed = true;
    console.log(`  ${ok ? "ok  " : "FAIL"} ${bar.name.padEnd(15)} expected ${JSON.stringify(bar.expected).padEnd(14)} got ${JSON.stringify(bar.got).padEnd(14)} max err ${bar.maxErr}`);
  }
  const blk = r.bars.find(x => x.name === "black").got[0], nb = r.bars.find(x => x.name === "near-black-16").got[0], wh = r.bars.find(x => x.name === "white").got[0];
  console.log(`  levels: black ${blk} (washed-out would be ~16), near-black ${nb} (crushed would be ~0), white ${wh} (washed-out would be ~235)`);
}
server.close();
console.log(failed ? "RESULT: FAIL" : `RESULT: PASS (all bars within ${tol}/255 in every browser)`);
process.exit(failed ? 1 : 0);
