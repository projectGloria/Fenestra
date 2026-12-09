// Integration tests against the real Worker + Durable Objects (local workerd).
import { test, before, after, describe } from "node:test";
import assert from "node:assert/strict";
import { request } from "node:http";
import { startWorker, Peer, pid, createRoom, joinViewer } from "./harness.mjs";

const ALLOWED = "https://viewer.example.test";
let w;
before(async () => {
  w = await startWorker({ ALLOWED_ORIGINS: ALLOWED, MAX_VIEWERS: "5", CONNECT_LIMIT_PER_MIN: "100000" });
});
after(async () => w?.stop());

const SDP = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";

describe("room creation & host_token bootstrap", () => {
  test("create -> room-created with 6-char code and high-entropy token", async () => {
    const { host, code, token } = await createRoom(w);
    assert.match(code, /^[a-z0-9]{6}$/);
    assert.match(token, /^[A-Za-z0-9_-]{43}$/); // 256-bit base64url
    await host.close();
  });

  test("codes are unique across rooms", async () => {
    const rooms = await Promise.all(Array.from({ length: 8 }, () => createRoom(w)));
    assert.equal(new Set(rooms.map((r) => r.code)).size, 8);
    await Promise.all(rooms.map((r) => r.host.close()));
  });

  test("create on a join URL is unauthorized", async () => {
    const { host, code } = await createRoom(w);
    const p = await Peer.connect(`${w.ws}/room/${code}`);
    p.send({ type: "create", v: 1, peer_id: pid() });
    assert.equal((await p.next("error")).code, "unauthorized");
    assert.equal((await p.closed).code, 4001);
    await host.close();
  });

  test("host reconnect with host_token receives room-state (incl. existing viewers)", async () => {
    const { host, code, token, hostId } = await createRoom(w);
    const { v, id } = await joinViewer(w, code);
    await v.next("joined");
    await host.close();
    assert.deepEqual(await v.next("peer-left"), { type: "peer-left", peer_id: hostId });
    const host2 = await Peer.connect(`${w.ws}/room/${code}`);
    host2.send({ type: "join", v: 1, role: "host", peer_id: hostId, host_token: token });
    const rs = await host2.next("room-state");
    assert.deepEqual(rs.viewers.map((x) => x.peer_id), [id]);
    assert.ok(Number.isInteger(rs.viewers[0].joined_at) && rs.viewers[0].joined_at > 1.7e9);
    await v.close();
    await host2.close();
  });

  test("a second host connection replaces the first (close 4009)", async () => {
    const { host, code, token, hostId } = await createRoom(w);
    const host2 = await Peer.connect(`${w.ws}/room/${code}`);
    host2.send({ type: "join", v: 1, role: "host", peer_id: hostId, host_token: token });
    await host2.next("room-state");
    assert.equal((await host.closed).code, 4009);
    await host2.close();
  });
});

describe("error codes", () => {
  test("unauthorized: wrong host_token", async () => {
    const { host, code, hostId } = await createRoom(w);
    const p = await Peer.connect(`${w.ws}/room/${code}`);
    p.send({ type: "join", v: 1, role: "host", peer_id: hostId, host_token: "A".repeat(43) });
    assert.equal((await p.next("error")).code, "unauthorized");
    assert.equal((await p.closed).code, 4001);
    await host.close();
  });

  test("unauthorized: host join on a room that does not exist", async () => {
    const p = await Peer.connect(`${w.ws}/room/zz99zz`);
    p.send({ type: "join", v: 1, role: "host", peer_id: pid(), host_token: "A".repeat(43) });
    assert.equal((await p.next("error")).code, "unauthorized");
  });

  test("unauthorized: signaling before join", async () => {
    const { host, code, hostId } = await createRoom(w);
    const p = await Peer.connect(`${w.ws}/room/${code}`);
    p.send({ type: "offer", target: hostId, sdp: SDP });
    assert.equal((await p.next("error")).code, "unauthorized");
    await host.close();
  });

  test("unauthorized: viewer cannot target another viewer or kick", async () => {
    const { host, code } = await createRoom(w);
    const a = await joinViewer(w, code);
    const b = await joinViewer(w, code);
    await a.v.next("joined");
    await b.v.next("joined");
    a.v.send({ type: "offer", target: b.id, sdp: SDP });
    assert.equal((await a.v.next("error")).code, "unauthorized");
    a.v.send({ type: "kick", target: b.id });
    assert.equal((await a.v.next("error")).code, "unauthorized");
    await b.v.none("offer");
    await Promise.all([a.v.close(), b.v.close(), host.close()]);
  });

  test("host_not_present: unknown room", async () => {
    const { v } = await joinViewer(w, "abc123");
    const e = await v.next("error");
    assert.equal(e.code, "host_not_present");
    assert.equal((await v.closed).code, 4004);
  });

  test("host_not_present: room exists but host disconnected", async () => {
    const { host, code } = await createRoom(w);
    await host.close();
    const { v } = await joinViewer(w, code);
    assert.equal((await v.next("error")).code, "host_not_present");
  });

  test("room_full: 6th viewer rejected with default cap of 5", async () => {
    const { host, code } = await createRoom(w);
    const vs = [];
    for (let i = 0; i < 5; i++) {
      const j = await joinViewer(w, code);
      await j.v.next("joined");
      vs.push(j);
    }
    const sixth = await joinViewer(w, code);
    assert.equal((await sixth.v.next("error")).code, "room_full");
    assert.equal((await sixth.v.closed).code, 4003);
    // a reconnect with an existing peer_id is a replacement, not a 6th viewer
    const again = await joinViewer(w, code, vs[0].id);
    await again.v.next("joined");
    assert.equal((await vs[0].v.closed).code, 4009);
    await Promise.all([again.v.close(), ...vs.slice(1).map((x) => x.v.close()), host.close()]);
  });

  for (const [name, payload] of [
    ["invalid JSON", "{not json"],
    ["non-object", "[1,2]"],
    ["unknown type", { type: "hello" }],
    ["wrong version", { type: "create", v: 2, peer_id: "a" }],
    ["unexpected key", { type: "create", v: 1, peer_id: "a", admin: true }],
    ["bad peer_id", { type: "create", v: 1, peer_id: "a b<script>" }],
    ["missing peer_id", { type: "join", v: 1, role: "viewer" }],
    ["bad role", { type: "join", v: 1, role: "admin", peer_id: "a" }],
    ["host_token on viewer join", { type: "join", v: 1, role: "viewer", peer_id: "a", host_token: "x".repeat(43) }],
    ["oversized frame", "x".repeat(70 * 1024)],
  ]) {
    test(`bad_schema: ${name}`, async () => {
      const p = await Peer.connect(`${w.ws}/room/`);
      p.send(payload);
      const e = await p.next("error");
      assert.equal(e.code, "bad_schema");
      assert.equal(typeof e.message, "string");
      // the socket stays usable after a schema error
      p.send({ type: "create", v: 1, peer_id: pid() });
      await p.next("room-created");
      await p.close();
    });
  }

  test("bad_schema: malformed ice / sdp after join", async () => {
    const { host, code } = await createRoom(w);
    const { v, id } = await joinViewer(w, code);
    await v.next("joined");
    host.send({ type: "ice", target: id, candidate: { candidate: 5 } });
    assert.equal((await host.next("error")).code, "bad_schema");
    host.send({ type: "offer", target: id, sdp: "" });
    assert.equal((await host.next("error")).code, "bad_schema");
    host.send({ type: "offer", target: id, sdp: SDP, extra: 1 });
    assert.equal((await host.next("error")).code, "bad_schema");
    await Promise.all([v.close(), host.close()]);
  });
});

describe("relay & room-state", () => {
  test("viewer join: viewer gets joined, host gets room-state; viewers never see peer lists", async () => {
    const { host, code } = await createRoom(w);
    const a = await joinViewer(w, code);
    assert.equal((await a.v.next("joined")).room_code, code);
    assert.deepEqual((await host.next("room-state")).viewers.map((x) => x.peer_id), [a.id]);
    const b = await joinViewer(w, code);
    await b.v.next("joined");
    assert.deepEqual((await host.next("room-state")).viewers.map((x) => x.peer_id).sort(), [a.id, b.id].sort());
    await a.v.none("room-state");
    await b.v.none("room-state");
    await a.v.close();
    assert.deepEqual(await host.next("peer-left"), { type: "peer-left", peer_id: a.id });
    assert.deepEqual((await host.next("room-state")).viewers.map((x) => x.peer_id), [b.id]);
    await Promise.all([b.v.close(), host.close()]);
  });

  test("offer / answer / renegotiate / ice are relayed with `from`, without `target`", async () => {
    const { host, code, hostId } = await createRoom(w);
    const { v, id } = await joinViewer(w, code);
    await v.next("joined");
    const cand = { candidate: "candidate:1 1 udp 2122260223 192.168.1.2 50000 typ host", sdpMid: "0", sdpMLineIndex: 0 };

    host.send({ type: "offer", target: id, sdp: SDP });
    assert.deepEqual(await v.next("offer"), { type: "offer", sdp: SDP, from: hostId });
    v.send({ type: "answer", target: hostId, sdp: SDP });
    assert.deepEqual(await host.next("answer"), { type: "answer", sdp: SDP, from: id });
    host.send({ type: "ice", target: id, candidate: cand });
    assert.deepEqual(await v.next("ice"), { type: "ice", candidate: cand, from: hostId });
    v.send({ type: "ice", target: hostId, candidate: { ...cand, sdpMid: null, usernameFragment: "abcd" } });
    assert.equal((await host.next("ice")).from, id);
    host.send({ type: "renegotiate", target: id, sdp: SDP });
    assert.deepEqual(await v.next("renegotiate"), { type: "renegotiate", sdp: SDP, from: hostId });
    v.send({ type: "renegotiate", target: hostId, sdp: SDP });
    assert.equal((await host.next("renegotiate")).from, id);
    await Promise.all([v.close(), host.close()]);
  });

  test("host signaling an absent target gets peer-left back", async () => {
    const { host } = await createRoom(w);
    host.send({ type: "offer", target: "ghost", sdp: SDP });
    assert.deepEqual(await host.next("peer-left"), { type: "peer-left", peer_id: "ghost" });
    await host.close();
  });

  test("kick: viewer is told, closed with 4008, and cannot rejoin with the same peer_id", async () => {
    const { host, code } = await createRoom(w);
    const { v, id } = await joinViewer(w, code);
    await v.next("joined");
    await host.next("room-state");
    host.send({ type: "kick", target: id, reason: "bye" });
    assert.deepEqual(await v.next("kicked"), { type: "kicked", reason: "bye" });
    assert.equal((await v.closed).code, 4008);
    assert.deepEqual(await host.next("peer-left"), { type: "peer-left", peer_id: id });
    assert.deepEqual((await host.next("room-state")).viewers, []);
    const again = await joinViewer(w, code, id);
    assert.equal((await again.v.next("error")).code, "unauthorized");
    await host.close();
  });

  test("heartbeat: 'ping' is answered with 'pong'", async () => {
    const { host } = await createRoom(w);
    host.send("ping");
    await host.next("pong");
    await host.close();
  });
});

describe("origin policy", () => {
  const upgrade = (path, origin) =>
    new Promise((res, rej) => {
      const u = new URL(w.http + path);
      const headers = {
        Connection: "Upgrade", Upgrade: "websocket", "Sec-WebSocket-Version": "13",
        "Sec-WebSocket-Key": Buffer.from("fenestra-test-key").toString("base64"),
      };
      if (origin) headers.Origin = origin;
      const r = request({ host: u.hostname, port: u.port, path: u.pathname, headers });
      r.on("upgrade", (resp, sock) => { sock.destroy(); res(resp.statusCode); });
      r.on("response", (resp) => { resp.resume(); res(resp.statusCode); });
      r.on("error", rej);
      r.end();
    });

  test("disallowed Origin is refused with 403", async () => {
    assert.equal(await upgrade("/room/", "https://evil.example"), 403);
    assert.equal(await upgrade("/room/abc123", "http://viewer.example.test"), 403); // scheme must match
  });
  test("allow-listed Origin is accepted", async () => {
    assert.equal(await upgrade("/room/abc123", ALLOWED), 101);
  });
  test("absent Origin (native client) is accepted", async () => {
    assert.equal(await upgrade("/room/abc123", null), 101);
  });
  test("allow-listed Origin works end to end through Peer", async () => {
    const { host, code } = await createRoom(w);
    const { v } = await joinViewer(w, code, undefined, { headers: { Origin: ALLOWED } });
    await v.next("joined");
    await Promise.all([v.close(), host.close()]);
  });
  test("non-upgrade and unknown paths", async () => {
    assert.equal((await fetch(`${w.http}/room/abc123`)).status, 426);
    assert.equal((await fetch(`${w.http}/nope`)).status, 404);
  });
});
