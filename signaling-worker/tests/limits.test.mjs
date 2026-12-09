// Rate limiting and TTL, on a separate worker instance with tight limits.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { startWorker, Peer, pid, createRoom, joinViewer } from "./harness.mjs";

let w;
before(async () => {
  w = await startWorker({ CONNECT_LIMIT_PER_MIN: "12", MSG_BURST: "5", MSG_PER_SEC: "1", ROOM_TTL_SECONDS: "2" });
});
after(async () => w?.stop());

test("rate_limited: message flood is dropped, then disconnected", async () => {
  const { host } = await createRoom(w); // connection 1
  // 'create' consumed one token; 4 more pass, the 6th is over budget.
  for (let i = 0; i < 4; i++) host.send({ type: "offer", target: "ghost", sdp: "v=0" });
  for (let i = 0; i < 4; i++) await host.next("peer-left");
  host.send({ type: "offer", target: "ghost", sdp: "v=0" });
  const e = await host.next("error");
  assert.equal(e.code, "rate_limited");
  for (let i = 0; i < 10; i++) host.send({ type: "offer", target: "ghost", sdp: "v=0" });
  assert.equal((await host.closed).code, 4029);
});

test("TTL: room expires after inactivity once the host is gone", async () => {
  const { host, code, token, hostId } = await createRoom(w); // connection 2
  await host.close();
  await new Promise((r) => setTimeout(r, 3500));
  const p = await Peer.connect(`${w.ws}/room/${code}`); // connection 3
  p.send({ type: "join", v: 1, role: "host", peer_id: hostId, host_token: token });
  assert.equal((await p.next("error")).code, "unauthorized");
});

test("TTL: a connected host keeps the room alive; idle viewers are closed on expiry", async () => {
  const { host, code, token, hostId } = await createRoom(w); // 4
  const { v } = await joinViewer(w, code); // 5
  await v.next("joined");
  await new Promise((r) => setTimeout(r, 3000));
  host.send("ping"); // room still alive with host present
  await host.next("pong");
  await host.close();
  assert.deepEqual(await v.next("peer-left"), { type: "peer-left", peer_id: hostId });
  assert.equal((await v.closed).code, 4010, "viewer closed when room expires");
  const p = await Peer.connect(`${w.ws}/room/${code}`); // 6
  p.send({ type: "join", v: 1, role: "host", peer_id: hostId, host_token: token });
  assert.equal((await p.next("error", 6000)).code, "unauthorized");
});

test("rate_limited: too many connections per minute from one address", async () => {
  // 6 connections so far; limit is 12 per minute.
  const results = [];
  for (let i = 0; i < 8; i++) {
    const p = await Peer.connect(`${w.ws}/room/abc123`);
    const first = await Promise.race([p.next("error", 1500).catch(() => null), p.closed.then(() => null)]);
    results.push(first?.code ?? "ok");
    try { p.close(); } catch {}
  }
  assert.deepEqual(results.slice(0, 6), Array(6).fill("ok"));
  assert.deepEqual(results.slice(6), ["rate_limited", "rate_limited"]);
});
