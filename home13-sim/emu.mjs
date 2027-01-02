import { $ } from "bun";
import { existsSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
const E = process.env.EMU, S = E + "/shots", PORT = 18970, D = ["-s", "emulator-5588"], BUS = process.env.BUS;
const adb = (...a) => $`${E}/platform-tools/adb ${D} ${a}`.quiet().nothrow();
const sh = (c) => adb("shell", c);
const shot = async (name) => { await Bun.sleep(700); const r = await adb("exec-out", "screencap", "-p"); await Bun.write(S + "/" + name + ".png", r.stdout); console.log("SHOT", name); };
async function nodes() {
  await sh("rm -f /sdcard/u.xml; uiautomator dump /sdcard/u.xml"); const x = (await adb("exec-out", "cat", "/sdcard/u.xml")).stdout.toString();
  return [...x.matchAll(/<node [^>]*>/g)].map(([n]) => { const a = (k) => (n.match(new RegExp(" " + k + '="([^"]*)"')) ?? [])[1] ?? ""; const b = a("bounds").match(/\d+/g)?.map(Number) ?? [0, 0, 0, 0]; return { id: a("resource-id"), text: a("text"), desc: a("content-desc"), x: (b[0] + b[2]) >> 1, y: (b[1] + b[3]) >> 1 }; });
}
async function find(what, seconds = 40, must = true) {
  const end = Date.now() + seconds * 1000;
  for (;;) {
    const all = await nodes(); const hit = all.find((n) => [n.id, n.text, n.desc].some((v) => v === what || (what.length > 11 && v.startsWith(what))));
    if (hit) return hit;
    if (Date.now() > end) { if (!must) return null; await shot("missing-" + what.replace(/\W+/g, "-")); console.log(JSON.stringify(all.filter((n) => n.id || n.text || n.desc).map((n) => [n.id, n.text, n.desc])).slice(0, 1800)); throw new Error("no " + what); }
  }
}
const tap = async (what, s) => { const n = await find(what, s); await sh("input tap " + n.x + " " + n.y); };
const back = () => sh("input keyevent 4");
const app = "com.ferryx.mobile.next", start = () => sh("monkey -p " + app + " -c android.intent.category.LAUNCHER 1");

const put = (name, text = "1") => writeFileSync(BUS + "/" + name, text);
async function take(name, seconds = 90) { const p = BUS + "/" + name, end = Date.now() + seconds * 1000; while (!existsSync(p)) { if (Date.now() > end) throw new Error("no " + name); await Bun.sleep(200); } await Bun.sleep(100); const t = readFileSync(p, "utf8").trim(); unlinkSync(p); return t; }
const hold = async (what, s) => { const n = await find(what, s); await sh("input swipe " + n.x + " " + n.y + " " + n.x + " " + n.y + " 900"); };
const drag = async (what, dx) => { const n = await find(what); await sh("input swipe " + n.x + " " + n.y + " " + (n.x + dx) + " " + n.y + " 300"); };
const type = (text) => sh("input text " + text.replaceAll(" ", "%s"));
const report = async (title) => { put("report", title); await take("reported"); };
const wait = async (what, s) => { try { return await find(what, s); } catch (error) { throw error; } };
async function gone(what, seconds = 30) { const end = Date.now() + seconds * 1000; while (await find(what, 0, false)) { if (Date.now() > end) throw new Error(what + " stays"); } }
async function join(number) {
  await tap("Add a computer"); await find("join-code"); put("join" + number); const code = await take("code"); await tap("join-code"); await type(code.replace("-", "")); await tap("find-computer"); await find("approve"); await tap("approve"); await find("machines"); await take("joined" + number, 120);
}
async function newSheet() { await tap("New"); if (!(await find("worktree-name", 4, false))) await tap("New worktree"); await find("worktree-name"); }
async function tour(p) {
  await hold("worktree:checkout-flow"); await find("Pin"); await shot(p + "10-worktree-menu"); await back();
  await drag("worktree:checkout-flow", -420); await shot(p + "11-swipe-trailing"); await sh("input keyevent 4"); if (!(await find("home", 4, false))) { await start(); await find("home"); }
  await tap("Filter and sort"); await find("show:current"); await shot(p + "14-filter"); await back(); await find("home");
}
async function look(p) {
  await sh("am force-stop " + app); await start(); await find("worktree:notes", 90); await Bun.sleep(1500); await shot(p + "02-home");
  await newSheet(); await shot(p + "03-new-worktree"); await back(); if (await find("worktree-name", 2, false)) await back(); await find("home");
  await tap("worktree:fix-search"); await find("session"); await shot(p + "05-session"); await tap("session-switcher"); await find("sessions"); await shot(p + "06-sessions"); await back(); await find("session"); await back(); await find("home"); await tour(p);
}
await adb("reverse", "tcp:" + PORT, "tcp:" + PORT);
await adb("uninstall", app); const made = await adb("install", "-r", E + "/qa.apk"); if (made.exitCode) { console.log(made.stderr.toString().slice(0, 400)); process.exit(2); }
await sh("settings put system font_scale 1.0"); await sh("cmd uimode night no");
await start(); await tap("email", 90); await type("me@example.com"); await tap("send-link"); await Bun.sleep(1500);
put("mail"); const code = new URL(await take("link")).searchParams.get("code");
console.log("confirmed", (await fetch("http://127.0.0.1:" + PORT + "/login", { method: "POST", body: new URLSearchParams({ code }) })).status);
await sh("input keyevent 3"); await Bun.sleep(1500); await start(); await find("Computers", 90); await shot("light-01-no-computer"); await tap("Computers"); await find("machines"); await join(1); await join(2); await back(); await find("worktree:checkout-flow", 120); await find("worktree:notes", 30); await Bun.sleep(1500); await shot("light-02-home");
await newSheet(); await shot("light-03-new-worktree"); await tap("worktree-name"); await type("Fix Search"); await shot("light-04-new-worktree-name"); await sh("input keyevent 111"); if (await find("site:shop", 2, false)) await tap("site:shop");
await tap("create-worktree"); await find("session", 60); await Bun.sleep(1000); await shot("light-05-session"); await report("after creating fix-search and its terminal");
await tap("session-switcher"); await find("sessions"); await shot("light-06-sessions"); await tap("new-terminal"); await find("2 / 2", 30); await report("after a second terminal");
await tap("Actions"); await find("Close session"); await shot("light-07-session-menu"); await tap("Close session"); await Bun.sleep(800); await shot("light-08-close-question"); await tap("CLOSE SESSION"); await find("home", 40); await report("after closing the second terminal"); await find("worktree:fix-search"); await shot("light-09-home-after");
await tour("light-");
await hold("worktree:fix-search"); await tap("Pin"); await shot("light-20-pinned"); await hold("worktree:checkout-flow"); await tap("Archive"); await Bun.sleep(600); await shot("light-21-archived");
await hold("worktree:fix-search"); await tap("Delete worktree"); await find("delete-worktree"); await Bun.sleep(1500); await shot("light-22-delete-blocked"); await back(); await Bun.sleep(7000); await report("after pinning and archiving");
await hold("worktree:checkout-flow", 2).catch(() => {}); 
await sh("cmd uimode night yes"); await look("dark-"); await sh("cmd uimode night no"); await sh("settings put system font_scale 1.6"); await look("large-"); await sh("settings put system font_scale 1.0");
await sh("am force-stop " + app); await start(); await find("project:site", 90); put("stop"); await take("stopped"); await find("Laptop is offline", 150); await shot("fail-31-laptop-offline"); await find("project:site"); await tap("worktree:fix-search"); await find("session"); await shot("fail-32-studio-still-opens"); await back(); await find("home"); put("start"); await take("started"); await gone("Laptop is offline", 150); await shot("fail-33-back"); await report("after it came back");
put("big"); await take("big-ready", 300); await sh("am force-stop " + app); const t0 = Date.now(); await start(); await find("project:big", 120); console.log("500 worktrees listed after", Date.now() - t0, "ms with polling"); await shot("many-41"); await sh("dumpsys gfxinfo " + app + " reset"); for (let i = 0; i < 12; i++) await sh("input swipe 540 1800 540 500 120"); await Bun.sleep(1500); console.log((await sh("dumpsys gfxinfo " + app)).stdout.toString().split("\n").filter((l) => /Total frames|Janky frames|percentile/.test(l)).slice(0, 7).join(" | ")); await shot("many-42-scrolled");
console.log("DONE");
