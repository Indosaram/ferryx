// Temporary: screenshots of supervisor-bots-qa.html on a farm runner. Deleted after use.
import puppeteer from "/tmp/shoot/node_modules/puppeteer-core";

const base = "http://127.0.0.1:5191/supervisor-bots-qa.html";
const desktop = { width: 1280, height: 800 };
const phone = { width: 390, height: 844, isMobile: true, hasTouch: true };
const shots: { name: string; query: string; size: typeof desktop; open?: boolean }[] = [
  { name: "desktop-light", query: "theme=light", size: desktop },
  { name: "desktop-dark-elsewhere", query: "theme=dark&shown=work", size: desktop },
  { name: "desktop-light-list", query: "theme=light", size: desktop, open: true },
  { name: "desktop-dark-list", query: "theme=dark", size: desktop, open: true },
  { name: "phone-light", query: "surface=phone&theme=light", size: phone },
  { name: "phone-dark-long-name", query: "surface=phone&theme=dark&shown=release", size: phone },
  { name: "phone-light-list", query: "surface=phone&theme=light&shown=work", size: phone, open: true },
  { name: "phone-dark-list", query: "surface=phone&theme=dark", size: phone, open: true },
  { name: "phone-light-only-default", query: "surface=phone&theme=light&bots=one", size: phone },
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
    await page.waitForSelector('[data-testid="bot-running-count"]');
  }
  await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => setTimeout(done, 600))));
  const png = await page.screenshot({ type: "webp", quality: 80 });
  console.log(`SHOT ${shot.name} ${Buffer.from(png).toString("base64")}`);
  await page.close();
}
await browser.close();
