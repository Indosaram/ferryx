import { existsSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
const BUS = process.env.BUS, O = "http://127.0.0.1:18970/api/account/v1";
const put = (name, text = "1") => writeFileSync(BUS + "/" + name, text);
async function take(name, seconds = 120) { const p = BUS + "/" + name, end = Date.now() + seconds * 1000; while (!existsSync(p)) { if (Date.now() > end) throw new Error("no " + name); await Bun.sleep(200); } await Bun.sleep(100); const t = readFileSync(p, "utf8").trim(); unlinkSync(p); return t; }
let token;
async function call(path, body) { const r = await fetch(O + path, { method: body ? "POST" : "GET", headers: { "Content-Type": "application/json", ...(token ? { Authorization: "Bearer " + token } : {}) }, body: body && JSON.stringify(body) }); const t = await r.text(); if (!r.ok) throw new Error(path.slice(0, 20) + " " + r.status + " " + t.slice(0, 120)); return t ? JSON.parse(t) : {}; }
const { loginHandle } = await call("/login/request", { email: "me@example.com" });
await Bun.sleep(1000); put("mail"); const code = new URL(await take("link")).searchParams.get("code");
await fetch("http://127.0.0.1:18970/login", { method: "POST", body: new URLSearchParams({ code }) });
token = (await call("/login/poll", { loginHandle })).token; console.log("signed in", typeof token === "string");
for (const n of [1, 2]) { put("join" + n); const userCode = await take("code"); const { requestId } = await call("/machine-requests/lookup", { userCode }); await call("/machine-requests/" + requestId + "/approve", { userCode }); await take("joined" + n); console.log("joined", n); }
const end = Date.now() + 60000; let list;
do { await Bun.sleep(500); const rows = await call("/machines"); list = Array.isArray(rows) ? rows : rows.machines ?? []; } while (list.filter((m) => m.online).length < 2 && Date.now() < end);
console.log(JSON.stringify(list.map((m) => [m.displayName ?? m.name, m.online])));
put("report", "dry"); await take("reported"); process.exit(list.length === 2 && list.every((m) => m.online) ? 0 : 1);
