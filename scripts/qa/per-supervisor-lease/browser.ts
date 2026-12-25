// The bot switcher against the real daemons, in a headless browser at desktop and phone width.
// run.py runs it on the relay host: bun browser.ts '<json>', one JSON line per width on stdout.
//   playwright  the playwright-core folder        chromium  the browser to run
//   client      the built web client (ui/dist)    origin    the relay it talks to
//   email       who signs in                      mail      where the relay writes its mails
//   out         where the screenshots go
//   chat        a chat to keep open at desktop width: writes the file `opened`, waits for the file `back`
//   tag         their prefix                      bots      by bot id, what its row must say
import { createRequire } from "node:module";
import { existsSync, readdirSync, readFileSync, watch, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import type { BrowserContext, BrowserContextOptions, Page } from "playwright-core";

type Input = { playwright: string; chromium: string; client: string; email: string; mail: string; origin: string; out: string; tag: string; bots: Record<string, string>; chat?: { thread: string; says: string; opened: string; back: string } };
const input: Input = JSON.parse(process.argv[2]);
const { chromium } = createRequire(import.meta.url)(input.playwright) as typeof import("playwright-core");
const WAIT = 60_000;

const widths = [
  { name: "desktop", viewport: { width: 1440, height: 900 }, isMobile: false, hasTouch: false },
  { name: "phone", viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true },
];

async function openSupervisor(page: Page, phone: boolean) {
  if (phone) {
    await page.getByTestId("phone-home-nav-supervisor").click({ timeout: WAIT });
    return;
  }
  await page.getByRole("tab", { name: /^Supervisor/ }).first().click({ timeout: WAIT });
}

/** What the desktop side bar is made of: its machines in order, and which of them holds the tabs. */
async function sidebar(page: Page) {
  return page.evaluate(() => ({
    sections: [...document.querySelectorAll('[data-testid="remote-sidebar-section"]')].map((node) => ({
      machine: node.getAttribute("data-machine-id"),
      label: node.getAttribute("aria-label"),
      tabs: [...node.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent),
      says: (node.textContent ?? "").slice(0, 160),
    })),
    tabs: [...document.querySelectorAll('[role="tab"]')].map((tab) => tab.textContent),
  }));
}

/** What a person without the tabs can still open: whether either picker offers another computer or a bot. */
async function otherWaysIn(page: Page, shot: (what: string) => Promise<unknown>) {
  const found: object[] = [];
  for (const [what, button] of [
    ["header", page.getByRole("button", { name: "Change workspace context" })],
    ["choose", page.getByRole("button", { name: "Choose a worktree" })],
  ] as const) {
    if ((await button.count()) === 0) {
      found.push({ what, present: false });
      continue;
    }
    const before = await page.locator("body").innerText();
    await button.first().click({ timeout: WAIT });
    await stillness(page);
    await shot(`${what}-clicked`);
    const after = await page.locator("body").innerText();
    found.push({
      what,
      expanded: await page.getByRole("button", { name: "Change workspace context" }).getAttribute("aria-expanded"),
      changed: before !== after,
      dialogs: await page.getByRole("dialog").allInnerTexts(),
      menus: await page.getByRole("menu").allInnerTexts(),
      machines: await page.locator("[data-machine-id]").evaluateAll((nodes) => [...new Set(nodes.map((node) => node.getAttribute("data-machine-id")))]),
      bots: await page.getByTestId("supervisor-bot-switcher").count(),
    });
  }
  return found;
}

/** When `path` is there, or after `limit` ms with an error. */
function appears(path: string, limit: number) {
  return new Promise<void>((resolve, reject) => {
    const end = (error?: Error) => {
      clearTimeout(timer);
      watcher.close();
      error ? reject(error) : resolve();
    };
    const timer = setTimeout(() => end(new Error(`${path} never came`)), limit);
    const watcher = watch(dirname(path), (_, name) => name === basename(path) && existsSync(path) && end());
    if (existsSync(path)) end();
  });
}

/** Whether the switcher comes with more patience, or with Retry. */
async function laterOrRetry(page: Page, shot: (what: string) => Promise<unknown>) {
  const switcher = page.getByTestId("supervisor-bot-switcher").first();
  const comes = (limit: number) => switcher.waitFor({ state: "visible", timeout: limit }).then(() => true, () => false);
  const waited = await comes(120_000);
  const retry = page.getByRole("button", { name: /retry|try again/i });
  const retries = await retry.count();
  let afterRetry: boolean | null = null;
  if (!waited && retries > 0) {
    await retry.first().click();
    afterRetry = await comes(30_000);
  }
  await shot("later");
  return { switcherAfter120sMore: waited, retryButtons: retries, switcherAfterRetry: afterRetry };
}

/** Opens one chat while a computer is off and stays in it while that computer comes back. */
async function chatStaysOpen(page: Page, chat: NonNullable<Input["chat"]>, refused: string[], granted: Set<string>, shot: (what: string) => Promise<unknown>) {
  const surface = page.getByTestId("supervisor-chat-surface");
  const row = surface.locator(`[data-testid="chat-thread-row"][data-thread-id="${chat.thread}"]`);
  if (!(await row.isVisible())) await surface.getByRole("button", { name: /back|chats/i }).first().click({ timeout: WAIT });
  await row.click({ timeout: WAIT });
  const reply = surface.getByText(chat.says).first();
  await reply.waitFor({ state: "visible", timeout: WAIT });
  const draft = surface.locator("textarea").first();
  await draft.fill("PSL draft");
  await surface.evaluate((node) => node.setAttribute("data-psl-mark", "1"));
  await reply.scrollIntoViewIfNeeded();
  await shot("chat-while-off");
  const grant = refused.map((line) => line.split(" ")[2]).find((path) => path.endsWith("/grants"));
  // The relay lists a stopped computer as offline after some minutes, and no grant is asked for it then: its first grant shows the return.
  const already = new Set(granted);
  const returns = (path: string) => (grant ? path === grant : path.endsWith("/grants") && !already.has(path));
  const noticed = page.waitForResponse((response) => response.status() < 400 && returns(new URL(response.url()).pathname), { timeout: 300_000 }).then(() => true, () => false);
  writeFileSync(chat.opened, "");
  await appears(chat.back, 300_000);
  const seen = await noticed;
  await page.waitForLoadState("networkidle").catch(() => undefined);
  await shot("chat-after-return");
  const result = {
    browserNoticedTheReturn: seen,
    sameSurface: (await surface.getAttribute("data-psl-mark")) === "1",
    replyVisible: await reply.isVisible(),
    draft: await draft.inputValue().catch(() => null),
  };
  if (!seen) throw new Error(`the browser never got ${grant ?? "a new grant"} after the computer came back: ${JSON.stringify(result)}`);
  if (!result.sameSurface || !result.replyVisible || result.draft !== "PSL draft") throw new Error(`the chat did not stay open: ${JSON.stringify(result)}`);
  return result;
}

/** Until no animation that ends is still running. */
async function stillness(page: Page) {
  await page.waitForFunction(() => document.getAnimations().every((one) => one.playState !== "running" || one.effect?.getTiming().iterations === Infinity), undefined, { timeout: WAIT });
}

/** The files of the built client by path. The relay serves no client, so the browser gets them from here and everything else from the relay. */
const files = new Map(readdirSync(input.client, { recursive: true, withFileTypes: true })
  .filter((entry) => entry.isFile())
  .map((entry) => join(entry.parentPath, entry.name))
  .map((path) => [path.slice(join(input.client, "/").length - 1), path]));
files.set("/", join(input.client, "index.html"));

async function clientContext(options: BrowserContextOptions = {}): Promise<BrowserContext> {
  const context = await browser.newContext(options);
  const fileOf = (url: URL) => (url.origin === input.origin ? files.get(url.pathname) : undefined);
  await context.route((url) => fileOf(url) !== undefined, (route) => route.fulfill({ path: fileOf(new URL(route.request().url())) }));
  return context;
}

/** Signs in as a person does: asks on the login page, opens the mailed link, confirms it there. */
async function signIn(context: BrowserContext) {
  const page = await context.newPage();
  await page.goto(input.origin + "/", { waitUntil: "domcontentloaded" });
  await page.getByTestId("account-email-input").fill(input.email, { timeout: WAIT });
  const mails = () => readdirSync(input.mail).filter((name) => name.startsWith("magic-link-"));
  const before = new Set(mails());
  const mailed = mailedLink(() => mails().find((name) => !before.has(name)));
  await Promise.all([mailed, page.getByTestId("request-magic-link-btn").click({ timeout: WAIT })]);
  const confirm = await context.newPage();
  await confirm.goto(await mailed, { waitUntil: "domcontentloaded" });
  const [answer] = await Promise.all([
    confirm.waitForResponse((response) => response.request().method() === "POST", { timeout: WAIT }),
    confirm.getByRole("button", { name: "Sign in to the app" }).click({ timeout: WAIT }),
  ]);
  if (!answer.ok()) throw new Error(`the mailed link answered ${answer.status()}`);
  await page.waitForFunction(() => localStorage.getItem("ferryx.account.identity") !== null, undefined, { timeout: WAIT });
}

/** The link in the mail that `fresh` names, once it is written. */
function mailedLink(fresh: () => string | undefined) {
  return new Promise<string>((resolve, reject) => {
    const look = () => {
      const name = fresh();
      const link = name ? readFileSync(join(input.mail, name), "utf8").trim() : "";
      if (link) end(() => resolve(link));
    };
    const end = (settle: () => void) => {
      clearTimeout(timer);
      watcher.close();
      settle();
    };
    const timer = setTimeout(() => end(() => reject(new Error("no sign-in link was mailed"))), WAIT);
    const watcher = watch(input.mail, look);
    look();
  });
}

const browser = await chromium.launch({ headless: true, executablePath: input.chromium });
let failed = false;
try {
  const first = await clientContext();
  await signIn(first);
  const storageState = await first.storageState();
  await first.close();

  // Desktop keeps the chat open until the computer is back, so phone goes first while it is still off.
  for (const { name, ...options } of input.chat ? [...widths].reverse() : widths) {
    const context = await clientContext({ ...options, storageState });
    const page = await context.newPage();
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(String(error).slice(0, 300)));
    const refused: string[] = [];
    const grants: string[] = [];
    const granted = new Set<string>();
    let computersOf: unknown = null;
    page.on("response", async (response) => {
      const path = new URL(response.url()).pathname;
      if (path.endsWith("/grants") && response.ok()) granted.add(path);
      if (path.endsWith("/grants")) grants.push(`${response.status()} ${path.split("/").at(-2)}`);
      if (path === "/api/account/v1/machines" && response.ok()) computersOf = JSON.stringify(await response.json().catch(() => null)).match(/"(id|machineId|machineRecordId|label|displayName|name)":"[^"]*"/g);
    });
    page.on("response", (response) => {
      if (response.status() >= 400) refused.push(`${response.status()} ${response.request().method()} ${new URL(response.url()).pathname}`);
    });
    const shot = (what: string) => page.screenshot({ path: `${input.out}/${input.tag}-${name}-${what}.png` });
    try {
      await page.goto(input.origin + "/", { waitUntil: "domcontentloaded" });
      await openSupervisor(page, options.isMobile);
      const switcher = page.getByTestId("supervisor-bot-switcher").first();
      const opened: object[] = [];
      for (const [bot, says] of Object.entries(input.bots)) {
        await switcher.waitFor({ state: "visible", timeout: WAIT });
        await switcher.click();
        const row = page.locator(`[data-testid="bot-row"][data-bot="${bot}"]`);
        await row.getByTestId("bot-place").filter({ hasText: says }).waitFor({ state: "visible", timeout: WAIT });
        const dialog = page.getByRole("dialog");
        await stillness(page);
        const box = await dialog.boundingBox();
        const width = options.viewport.width;
        const rows = await page.getByTestId("bot-row").evaluateAll((nodes) => nodes.map((node) => ({
          bot: node.getAttribute("data-bot"),
          place: node.querySelector('[data-testid="bot-place"]')?.textContent ?? "",
          warning: node.querySelector('[data-testid="bot-warning"]')?.textContent ?? null,
        })));
        await shot(`${bot}-list`);
        const target = await row.locator("button").first().boundingBox();
        await row.locator("button").first().click();
        await dialog.waitFor({ state: "hidden", timeout: WAIT });
        await page.locator(`[data-testid="supervisor-bot-switcher"][data-bot="${bot}"]`).first().waitFor({ state: "visible", timeout: WAIT });
        await page.waitForLoadState("networkidle").catch(() => undefined);
        const broken = page.getByText("Couldn't read the supervisor panel");
        await page.getByText("Checking your computers").first().waitFor({ state: "hidden", timeout: WAIT });
        const readable = says.startsWith("Runs on");
        if (readable) await broken.first().waitFor({ state: "hidden", timeout: WAIT }).catch(() => undefined);
        await shot(`${bot}-opened`);
        if (readable && (await broken.count()) > 0) throw new Error(`${bot} is held, and its panel cannot be read for ${WAIT / 1000} s`);
        const text = (await page.locator("body").innerText()).replace(/\s+/g, " ").slice(0, 500);
        opened.push({ bot, rows, rowHeight: target?.height ?? null, unreadable: await page.getByTestId("supervisor-bot-unreadable").allTextContents(), text });
        if (!box || box.x < 0 || box.x + box.width > width) throw new Error(`the bot dialog is outside of the page: ${JSON.stringify(box)}`);
        if (options.isMobile && (target?.height ?? 0) < 44) throw new Error(`a bot row is ${target?.height} px high`);
      }
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      if (overflow > 0) throw new Error(`the page is ${overflow} px too wide`);
      if (errors.length > 0) throw new Error("the page threw");
      // The Supervisor view hides the computers; the Worktrees view lists them.
      const computers = page.getByRole("tab", { name: /^Worktrees/ }).first();
      const hidden = !options.isMobile && (await page.getByTestId("remote-sidebar-section").count()) === 0;
      if (hidden) {
        await computers.click({ timeout: WAIT });
        await page.getByTestId("remote-sidebar-section").first().waitFor({ state: "visible", timeout: WAIT });
      }
      const bar = await sidebar(page);
      if (hidden) await openSupervisor(page, false);
      const chat = input.chat && !options.isMobile ? await chatStaysOpen(page, input.chat, refused, granted, shot) : undefined;
      console.log(JSON.stringify({ width: name, chat, sidebar: bar, opened }));
    } catch (error) {
      failed = true;
      await shot("failed").catch(() => undefined);
      const text = (await page.locator("body").innerText().catch(() => "")).slice(0, 600);
      const seen = await sidebar(page).catch(() => null);
      const later = options.isMobile ? null : await laterOrRetry(page, shot).catch((problem) => ({ problem: String(problem).slice(0, 300) }));
      const others = options.isMobile ? [] : await otherWaysIn(page, shot).catch((problem) => [{ problem: String(problem).slice(0, 300) }]);
      console.log(JSON.stringify({ width: name, error: String(error).slice(0, 400), sidebar: seen, later, grants: grants.slice(0, 20), computers: computersOf, otherWaysIn: others, refused: [...new Set(refused)].slice(0, 12), text, errors }));
    }
    await context.close();
  }
} finally {
  await browser.close();
}
process.exit(failed ? 1 : 0);
