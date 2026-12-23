// Temporary: screenshots of supervisor-bots-qa.html on a farm runner. Deleted after use.
import puppeteer from "/tmp/shoot/node_modules/puppeteer-core";

const base = "http://127.0.0.1:5191/supervisor-bots-qa.html";
const desktop = { width: 1280, height: 800 };
const phone = { width: 390, height: 844, isMobile: true, hasTouch: true };
const shots: { name: string; query: string; size: typeof desktop; open?: boolean; click?: string }[] = [
  { name: "desktop-light-default", query: "theme=light", size: desktop },
  { name: "desktop-dark-list", query: "theme=dark", size: desktop, open: true },
  { name: "desktop-light-confirm", query: "theme=light", size: desktop, open: true, click: 'button[aria-label="Host Work on this computer"]' },
  { name: "desktop-dark-elsewhere", query: "theme=dark&shown=work", size: desktop },
  { name: "desktop-light-unreachable", query: "theme=light&shown=work&unreachable=1", size: desktop },
  { name: "desktop-light-idle", query: "theme=light&shown=release", size: desktop },
  { name: "desktop-dark-only-default", query: "theme=dark&bots=one", size: desktop },
  { name: "phone-light-long-name", query: "surface=phone&theme=light&shown=release", size: phone },
  { name: "phone-dark-list", query: "surface=phone&theme=dark&shown=work", size: phone, open: true },
  { name: "phone-dark-only-default", query: "surface=phone&theme=dark&bots=one", size: phone },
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
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => setTimeout(done, 600))));
  const png = await page.screenshot({ type: "webp", quality: 80 });
  console.log(`SHOT ${shot.name} ${Buffer.from(png).toString("base64")}`);
  await page.close();
}
await browser.close();
