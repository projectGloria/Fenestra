// Minimal signaling-only viewer for launcher/child tests.
// usage: node viewer.mjs <ws-base e.g. ws://127.0.0.1:8787/room/> <room_code> [seconds=5]
// Prints one JSON line per server message; exits after `seconds` or on close.
const [base, code, secs = "5"] = process.argv.slice(2);
const ws = new WebSocket(base.replace(/\/?$/, "/") + code);
const peer = "v-test-" + Math.random().toString(16).slice(2, 10);
ws.onopen = () => ws.send(JSON.stringify({ type: "join", v: 1, role: "viewer", peer_id: peer }));
ws.onmessage = (e) => console.log(JSON.stringify({ peer, msg: e.data }));
ws.onclose = (e) => { console.log(JSON.stringify({ peer, close: e.code })); process.exit(0); };
setTimeout(() => { ws.close(); process.exit(0); }, Number(secs) * 1000);
