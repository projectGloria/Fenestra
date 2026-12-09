// Fenestra web viewer: zero-build, zero-dependency WebRTC receiver.
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const meta = (name) => document.querySelector(`meta[name="${name}"]`)?.content ?? "";
  const LOCAL = ["localhost", "127.0.0.1", "[::1]"].includes(location.hostname);
  const params = new URLSearchParams(location.search);
  // `?signal=` override is honoured only when the page itself is served locally (dev/tests).
  const SIGNAL = (LOCAL && params.get("signal")) || meta("fenestra-signaling");
  let extraIce = [];
  try { extraIce = JSON.parse(meta("fenestra-ice-servers") || "[]"); } catch { /* ignore bad config */ }
  const ICE_SERVERS = [{ urls: "stun:stun.l.google.com:19302" }, { urls: "stun:stun.cloudflare.com:3478" }, ...extraIce];
  const CODE_RE = /^[a-z0-9]{6}$/;
  const NO_RETRY = new Set([4001, 4003, 4008, 4009]); // unauthorized, room_full, kicked, replaced

  const peerId = sessionStorage.getItem("fenestra-peer") || `v-${crypto.randomUUID()}`;
  sessionStorage.setItem("fenestra-peer", peerId);

  const video = $("video");
  let code = "", ws = null, pc = null, hostId = null, heartbeat = 0, statsTimer = 0, retryTimer = 0;
  let retries = 0, active = false, pendingIce = [], lastStats = null;

  // Read-only diagnostics (handy in devtools; used by the automated e2e test).
  const diag = { status: "idle", joined: false, offers: 0, answersSent: 0, localIce: 0, remoteIce: 0, codec: "", control: [] };
  window.fenestra = diag;

  // ------------------------------------------------------------------ UI
  function setStatus(text, cls = "") {
    diag.status = text;
    $("status").textContent = text;
    $("status").className = cls;
  }
  function banner(text, bad = false) {
    const b = $("banner");
    b.hidden = !text;
    b.textContent = text || "";
    b.className = bad ? "bad" : "";
  }
  function readCode() {
    const c = decodeURIComponent(location.hash.slice(1)).trim().toLowerCase();
    code = CODE_RE.test(c) ? c : "";
    $("room-label").textContent = code ? `Room ${code}` : "Enter the 6-character room code.";
    if (code) $("code-input").value = code;
    $("join").disabled = !code || !SIGNAL || SIGNAL.includes("example.com");
    if (code && $("join").disabled) $("room-label").textContent = "Viewer is not configured (signaling URL).";
  }
  $("code-input").addEventListener("input", (e) => {
    const c = e.target.value.trim().toLowerCase();
    if (CODE_RE.test(c)) location.hash = c;
    else $("join").disabled = true;
  });
  $("code-form").addEventListener("submit", (e) => { e.preventDefault(); if (code) join(); });
  window.addEventListener("hashchange", () => { if (!active) readCode(); });

  $("join").addEventListener("click", join);
  $("leave").addEventListener("click", () => leave("Left the stream"));
  $("volume").addEventListener("input", (e) => { video.volume = +e.target.value; video.muted = false; syncMute(); });
  $("mute").addEventListener("click", () => { video.muted = !video.muted; syncMute(); });
  $("stats-btn").addEventListener("click", () => { $("stats").hidden = !$("stats").hidden; });
  $("fullscreen").addEventListener("click", toggleFullscreen);
  video.addEventListener("dblclick", toggleFullscreen);
  function syncMute() { $("mute").textContent = video.muted ? "Unmute" : "Mute"; }
  function toggleFullscreen() {
    if (document.fullscreenElement) document.exitFullscreen();
    else $("stage").requestFullscreen?.().catch(() => {});
  }

  // ----------------------------------------------------------- signaling
  function join() {
    if (!code || active) return;
    active = true;
    $("lobby").hidden = true;
    $("controls").hidden = false;
    banner("");
    video.muted = false; // the click is the user gesture that permits audio
    connect();
  }

  function leave(reason, bad = false) {
    active = false;
    clearTimeout(retryTimer);
    closePc();
    if (ws) { ws.onclose = null; ws.close(1000); ws = null; }
    clearInterval(heartbeat);
    diag.joined = false;
    $("controls").hidden = true;
    $("stats").hidden = true;
    $("lobby").hidden = false;
    setStatus(reason, bad ? "bad" : "");
    readCode();
  }

  function send(msg) {
    if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  function connect() {
    setStatus("Connecting to room…");
    ws = new WebSocket(SIGNAL + code);
    ws.onopen = () => {
      send({ type: "join", v: 1, role: "viewer", peer_id: peerId });
      clearInterval(heartbeat);
      heartbeat = setInterval(() => ws?.readyState === WebSocket.OPEN && ws.send("ping"), 25000);
    };
    ws.onmessage = (e) => {
      if (e.data === "pong") return;
      let msg;
      try { msg = JSON.parse(e.data); } catch { return; }
      onSignal(msg).catch((err) => fail(`Negotiation failed: ${err.message || err}`));
    };
    ws.onclose = (e) => {
      clearInterval(heartbeat);
      ws = null;
      diag.joined = false;
      if (!active) return;
      if (e.code === 4010) return leave("This room has expired", true);
      // (error/kicked frames normally arrive first and have already called leave())
      if (NO_RETRY.has(e.code)) return leave(e.code === 4009 ? "Opened in another tab" : "Disconnected", true);
      const delay = e.code === 4004 ? 5000 : Math.min(1000 * 2 ** retries++, 15000);
      if (!pc || pc.connectionState !== "connected") setStatus(`Reconnecting in ${Math.round(delay / 1000)} s…`);
      retryTimer = setTimeout(() => active && connect(), delay);
    };
  }

  async function onSignal(msg) {
    switch (msg.type) {
      case "joined":
        retries = 0;
        diag.joined = true;
        if (!pc) setStatus("Waiting for the host…");
        break;
      case "offer":
      case "renegotiate":
        await onOffer(msg, msg.type === "renegotiate");
        break;
      case "ice":
        diag.remoteIce++;
        if (pc?.remoteDescription) await pc.addIceCandidate(msg.candidate);
        else pendingIce.push(msg.candidate);
        break;
      case "peer-left":
        if (msg.peer_id === hostId) { closePc(); setStatus("Host left — waiting for them to return…"); }
        break;
      case "kicked":
        kicked(msg.reason);
        break;
      case "error":
        if (msg.code === "host_not_present") setStatus("The host is not sharing right now — retrying…");
        else if (msg.code === "room_full") leave("This room is full", true);
        else if (msg.code === "unauthorized") leave(`Not allowed: ${msg.message}`, true);
        else console.warn("signaling error", msg);
        break;
    }
  }

  // --------------------------------------------------------------- WebRTC
  const videoSection = (sdp) => (sdp.split(/\r?\nm=/).find((s) => s.startsWith("video") || s.startsWith("m=video")) || "");
  const hasH264 = (sdp) => /a=rtpmap:\d+ H264\/90000/i.test(videoSection(sdp));

  async function onOffer(msg, isRenegotiation) {
    diag.offers++;
    if (!hasH264(msg.sdp)) return fail("The host did not offer H.264 video");
    if (!isRenegotiation || !pc || msg.from !== hostId) newPc();
    hostId = msg.from;
    if (pc.connectionState !== "connected") setStatus("Negotiating…");
    await pc.setRemoteDescription({ type: "offer", sdp: msg.sdp });
    preferH264();
    for (const c of pendingIce.splice(0)) await pc.addIceCandidate(c).catch(() => {});
    await pc.setLocalDescription(await pc.createAnswer());
    // The answer goes back even without H.264 so the host can mark this viewer
    // as refused; the room is never renegotiated down to a weaker profile.
    send({ type: "answer", target: hostId, sdp: pc.localDescription.sdp });
    diag.answersSent++;
    if (!hasH264(pc.localDescription.sdp)) {
      diag.refused = true;
      return fail("This stream requires Chrome or Edge");
    }
  }

  function preferH264() {
    const caps = RTCRtpReceiver.getCapabilities?.("video")?.codecs;
    if (!caps) return;
    const keep = caps.filter((c) => /h264|rtx/i.test(c.mimeType));
    if (!keep.some((c) => /h264/i.test(c.mimeType))) return;
    for (const t of pc.getTransceivers()) {
      if (t.receiver.track?.kind === "video" && t.setCodecPreferences) {
        try { t.setCodecPreferences(keep); } catch { /* fall back to the host's offer */ }
      }
    }
  }

  function newPc() {
    closePc();
    pc = new RTCPeerConnection({ iceServers: ICE_SERVERS });
    const stream = new MediaStream();
    pc.ontrack = (e) => {
      stream.addTrack(e.track);
      if (video.srcObject !== stream) video.srcObject = stream;
      video.play().catch(() => { video.muted = true; syncMute(); video.play().catch(() => {}); });
    };
    pc.onicecandidate = (e) => {
      if (!e.candidate || !hostId) return;
      const { candidate, sdpMid, sdpMLineIndex, usernameFragment } = e.candidate;
      send({ type: "ice", target: hostId, candidate: { candidate, sdpMid, sdpMLineIndex, usernameFragment } });
      diag.localIce++;
    };
    pc.ondatachannel = (e) => { if (e.channel.label === "control") wireControl(e.channel); };
    pc.onconnectionstatechange = () => {
      const s = pc?.connectionState;
      if (s === "connected") { setStatus("Live", "ok"); retries = 0; startStats(); }
      else if (s === "disconnected") setStatus("Connection interrupted — recovering…");
      else if (s === "failed") setStatus("Connection failed: a direct peer-to-peer path could not be found (strict NAT / CGNAT?)", "bad");
    };
  }

  function closePc() {
    clearInterval(statsTimer);
    lastStats = null;
    pendingIce = [];
    if (pc) { pc.onconnectionstatechange = null; pc.close(); pc = null; }
    video.srcObject = null;
    banner("");
  }

  function wireControl(ch) {
    ch.onmessage = (e) => {
      let m;
      try { m = JSON.parse(e.data); } catch { return; }
      diag.control.push(m.type);
      if (m.type === "kicked") kicked(m.reason);
      else if (m.type === "paused") banner("The host paused sharing");
      else if (m.type === "minimized") banner("The shared window is minimized");
      else if (m.type === "resumed") banner("");
    };
  }

  function kicked(reason) {
    const text = `Removed by the host${reason ? `: ${reason}` : ""}`;
    leave(text, true);
    banner(text, true);
  }

  function fail(text) {
    console.error(text);
    closePc();
    setStatus(text, "bad");
  }

  // ---------------------------------------------------------------- stats
  function startStats() {
    clearInterval(statsTimer);
    statsTimer = setInterval(async () => {
      if (!pc) return;
      const report = await pc.getStats();
      let inV, pair, codec = "";
      report.forEach((s) => {
        if (s.type === "inbound-rtp" && s.kind === "video") inV = s;
        if (s.type === "candidate-pair" && (s.nominated || s.selected) && s.state === "succeeded") pair = s;
      });
      if (!inV) return;
      if (inV.codecId) codec = report.get(inV.codecId)?.mimeType?.replace("video/", "") ?? "";
      diag.codec = codec;
      const now = inV.timestamp;
      const kbps = lastStats ? (8 * (inV.bytesReceived - lastStats.bytes)) / (now - lastStats.t) : 0;
      lastStats = { bytes: inV.bytesReceived, t: now };
      const lost = inV.packetsLost || 0, recv = inV.packetsReceived || 0;
      const lines = [
        `codec   ${codec || "?"}  ${inV.frameWidth || "?"}×${inV.frameHeight || "?"}`,
        `fps     ${inV.framesPerSecond ?? "?"}`,
        `bitrate ${(kbps / 1000).toFixed(2)} Mbps`,
        `rtt     ${pair?.currentRoundTripTime != null ? Math.round(pair.currentRoundTripTime * 1000) + " ms" : "?"}`,
        `loss    ${recv + lost ? ((100 * lost) / (recv + lost)).toFixed(2) : "0.00"} %`,
      ];
      $("stats").textContent = lines.join("\n");
    }, 1000);
  }

  readCode();
})();
