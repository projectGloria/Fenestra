// Serves page.html on localhost, launches each installed browser headless,
// and collects the posted JSON report. Usage: node run.mjs
import { createServer } from "node:http";
import { readFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { spawn } from "node:child_process";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const page = readFileSync(join(here, "page.html"));
const browsers = [
  { name: "Edge", exe: "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
    args: (url, prof) => ["--headless=new", "--no-first-run", `--user-data-dir=${prof}`, url] },
  { name: "Chrome", exe: "C:/Program Files/Google/Chrome/Application/chrome.exe",
    args: (url, prof) => ["--headless=new", "--no-first-run", `--user-data-dir=${prof}`, url] },
  { name: "Firefox", exe: "C:/Program Files/Mozilla Firefox/firefox.exe",
    args: (url, prof) => ["--headless", "--no-remote", "--profile", prof, url] },
];

let pending = null;
const server = createServer((req, res) => {
  if (req.method === "POST" && req.url === "/result") {
    let body = "";
    req.on("data", d => (body += d));
    req.on("end", () => { res.end("ok"); pending?.(JSON.parse(body)); });
    return;
  }
  res.setHeader("content-type", "text/html");
  res.end(page);
});
await new Promise(r => server.listen(0, "127.0.0.1", r));
const url = `http://127.0.0.1:${server.address().port}/`;

const all = {};
for (const b of browsers) {
  if (!existsSync(b.exe)) { all[b.name] = "not installed"; continue; }
  const prof = mkdtempSync(join(tmpdir(), "fenestra-sdp-"));
  const proc = spawn(b.exe, b.args(url, prof), { stdio: "ignore" });
  const result = await Promise.race([
    new Promise(r => (pending = r)),
    new Promise(r => setTimeout(() => r("timeout"), 45000)),
  ]);
  pending = null;
  proc.kill();
  await new Promise(r => setTimeout(r, 1500));
  try { rmSync(prof, { recursive: true, force: true }); } catch {}
  all[b.name] = result;
  console.log(`== ${b.name}`);
  console.log(JSON.stringify(result, null, 2));
}
server.close();
