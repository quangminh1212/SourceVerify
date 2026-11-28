// Tiny keep-alive HTTP load generator (no dependencies).
// Usage: node loadtest.mjs <url> [connections=64] [seconds=10]
import http from "node:http";

const url = new URL(process.argv[2] ?? "http://127.0.0.1:3000/healthz");
const conns = Number(process.argv[3] ?? 64);
const secs = Number(process.argv[4] ?? 10);
const agent = new http.Agent({ keepAlive: true, maxSockets: conns });
const lat = [];
let ok = 0, bad = 0, stop = false;

function one() {
  return new Promise((resolve) => {
    const t = process.hrtime.bigint();
    const req = http.get(url, { agent }, (res) => {
      res.resume();
      res.on("end", () => {
        lat.push(Number(process.hrtime.bigint() - t) / 1e6);
        res.statusCode === 200 ? ok++ : bad++;
        resolve();
      });
    });
    req.on("error", () => { bad++; resolve(); });
  });
}

async function worker() {
  while (!stop) await one();
}

const start = Date.now();
setTimeout(() => (stop = true), secs * 1000);
await Promise.all(Array.from({ length: conns }, worker));
const el = (Date.now() - start) / 1000;
lat.sort((a, b) => a - b);
const p = (q) => lat[Math.min(lat.length - 1, Math.floor(lat.length * q))]?.toFixed(2);
console.log(JSON.stringify({ url: url.href, conns, seconds: el, ok, bad, rps: Math.round(ok / el), p50_ms: p(0.5), p99_ms: p(0.99) }));
agent.destroy();
