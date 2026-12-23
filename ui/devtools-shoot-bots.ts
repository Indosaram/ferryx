// Temporary: screenshots of supervisor-bots-qa.html on a farm runner. Deleted after use.
import puppeteer from "/tmp/shoot/node_modules/puppeteer-core";

const base = "http://127.0.0.1:5191/supervisor-bots-qa.html";
const desktop = { width: 1280, height: 800 };
const phone = { width: 390, height: 844, isMobile: true, hasTouch: true };
const shots: { name: string; query: string; size: typeof desktop; open?: boolean; click?: string; then?: string }[] = [
  { name: "r2-desktop-relay-silent", query: "theme=dark&shown=work&registry=1", size: desktop },
  { name: "r2-desktop-action-outcome", query: "theme=light", size: desktop, open: true, click: 'button[aria-label="Host Work on this computer"]', then: "Continue" },
  { name: "r2-phone-unreachable", query: "surface=phone&theme=dark&shown=work&unreachable=1", size: phone },
  { name: "r2-phone-confirm", query: "surface=phone&theme=light", size: phone, open: true, click: 'button[aria-label="Host Work on this computer"]' },
];
const browser = await puppeteer.launch({ executablePath: process.env.CHROME!, args: ["--no-sandbox"] });
for (const shot of shots) {
  const page = await browser.newPage();
  await page.setViewport(shot.size);
  page.on("pageerror", (error) => console.log("PAGEERROR", shot.name, String(error)));
  await page.goto(`${base}?${shot.query}`, { waitUntil: "networkidle0", timeout: 120_000 });
  await page.waitForSelector('[data-testid="supervisor-bot-switcher"]', { timeout: 60_000 });
  if (shot.open) {
    await page.click('[data-testid="supervisor-bot-switcher"]');
    await page.waitForSelector('[data-testid="bot-row"]');
  }
  if (shot.click) await page.click(shot.click);
  if (shot.then) {
    await page.evaluate((label) => [...document.querySelectorAll("button")].find((b) => b.textContent?.trim() === label)?.click(), shot.then);
    await page.waitForSelector('[data-testid="bot-report"]');
  }
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => setTimeout(done, 600))));
  const png = await page.screenshot({ type: "webp", quality: 80 });
  console.log(`SHOT ${shot.name} ${Buffer.from(png).toString("base64")}`);
  await page.close();
}
await browser.close();