// The windows of the run: a W3C WebDriver session, a real desktop app and a phone page. Everything
// is read from and done with the page's own elements.
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';

import { waitUntil } from '../browser-vault-everywhere/cluster.mjs';
import { readScreen } from './screen.mjs';

const ELEMENT = 'element-6066-11e4-a52e-4f735466cecf';
const KEY = { control: '\uE009', alt: '\uE00A', shift: '\uE008', down: '\uE015', enter: '\uE007', escape: '\uE00C', a: 'a' };

const FOLDED_WORKTREES = '[data-testid="sidebar-worktrees-toggle"][aria-expanded="false"]';

class Session {
  constructor(name, id, call, evidence) {
    Object.assign(this, { name, id, call, evidence });
  }

  /** `port` is the driver's. */
  static async open(name, port, capabilities, evidence) {
    const call = async (method, route, body) => {
      const answer = await fetch(`http://127.0.0.1:${port}${route}`, {
        method,
        ...(body === undefined ? {} : { body: JSON.stringify(body), headers: { 'content-type': 'application/json' } }),
        signal: AbortSignal.timeout(60_000),
      });
      const { value } = await answer.json();
      if (!answer.ok) throw Object.assign(new Error(`${name} ${method} ${route}: ${value?.error}: ${value?.message}`), { code: value?.error });
      return value;
    };
    await waitUntil(() => call('GET', '/status').then(() => true, () => false), { timeoutMs: 20_000, label: `WebDriver of ${name}` });
    const { sessionId } = await call('POST', '/session', { capabilities: { alwaysMatch: capabilities } });
    return new this(name, sessionId, (method, route, body) => call(method, `/session/${sessionId}${route}`, body), evidence);
  }

  close() { return this.call('DELETE', ''); }
  navigate(url) { return this.call('POST', '/url', { url }); }
  refresh() { return this.call('POST', '/refresh', {}); }
  resize(width, height) { return this.call('POST', '/window/rect', { x: 0, y: 0, width, height }); }

  /** Runs `body` (a function body) in the page. */
  run(body, ...args) { return this.call('POST', '/execute/sync', { script: body, args }); }

  /** Waits until `read` answers something truthy; a page between two documents only delays it. */
  async until(label, read, timeoutMs = 30_000) {
    let last;
    try {
      return await waitUntil(() => Promise.resolve().then(read).catch((error) => { last = error; return null; }), { timeoutMs, intervalMs: 50, label: `${this.name}: ${label}` });
    } catch (error) {
      throw last ? new Error(`${error.message} (last: ${last.message})`) : error;
    }
  }

  count(selector) { return this.run('return document.querySelectorAll(arguments[0]).length', selector); }

  /** The first shown element for a selector, optionally the one with this text or accessible name. */
  async find(selector, text = null) {
    const element = await this.run(`
      const [selector, text] = arguments;
      return [...document.querySelectorAll(selector)].find((node) => node.getClientRects().length > 0 && !node.disabled
        && (text === null || node.textContent.trim() === text || node.getAttribute("aria-label") === text)) ?? null;`, selector, text);
    return element ? element[ELEMENT] : null;
  }

  /** Brings an element into view; false while it or what holds it still slides, when a press would hit its neighbour. */
  rests(element) {
    return this.run(`
      const [node] = arguments;
      node.scrollIntoView({ block: "nearest", behavior: "instant" });
      return !document.getAnimations().some(({ playState, effect }) => playState === "running" && effect.getComputedTiming().iterations !== Infinity
        && effect.target?.contains(node) && effect.getKeyframes().some((frame) => ["transform", "translate", "top", "bottom", "height"].some((name) => name in frame)));`, { [ELEMENT]: element });
  }

  async tapElement(element) {
    try {
      await this.call('POST', `/element/${element}/click`, {});
    } catch (error) {
      // A notice lies over the button: put it away, as a person would, and try again.
      const notices = error.message.includes('intercepted') && await this.find('[data-testid="toast-clear-all"]');
      if (notices) await this.call('POST', `/element/${notices}/click`, {});
      throw error;
    }
  }

  async click(selector, text = null, timeoutMs = 30_000) {
    await this.until(`click ${selector} ${text ?? ''}`, async () => {
      const element = await this.find(selector, text);
      if (!element || !(await this.rests(element))) return false;
      await this.tapElement(element);
      return true;
    }, timeoutMs);
  }

  async fill(selector, text) {
    // A field that takes the focus late can lose a letter; a person would see that and type again.
    await this.until(`field ${selector} holds ${text}`, async () => {
      const element = await this.find(selector);
      if (!element) return false;
      await this.call('POST', `/element/${element}/clear`, {});
      await this.call('POST', `/element/${element}/value`, { text });
      return (await this.run('return document.querySelector(arguments[0])?.value', selector)) === text;
    });
  }

  /** Presses a chord such as `['control', 'k']`, or types plain text with `type`. */
  async press(...keys) {
    const values = keys.map((key) => KEY[key] ?? key);
    await this.call('POST', '/actions', { actions: [{ type: 'key', id: 'keys', actions: [
      ...values.map((value) => ({ type: 'keyDown', value })),
      ...values.toReversed().map((value) => ({ type: 'keyUp', value })),
    ] }] });
  }

  async type(text) {
    await this.call('POST', '/actions', { actions: [{ type: 'key', id: 'keys', actions:
      [...text].flatMap((value) => [{ type: 'keyDown', value }, { type: 'keyUp', value }]) }] });
  }

  async screenshot(label) {
    const file = path.join(this.evidence, `${label}-${this.name}.png`);
    writeFileSync(file, Buffer.from(await this.call('GET', '/screenshot'), 'base64'));
    return path.basename(file);
  }

  /** What the page looked like when something went wrong. */
  async dump(label) {
    mkdirSync(this.evidence, { recursive: true });
    await this.screenshot(label).catch(() => {});
    const page = await this.run(`
      const nodes = [...document.querySelectorAll("[data-testid],[aria-label],[role],button,input")].filter((node) => node.getClientRects().length > 0);
      return location.href + "\\n" + nodes.map((node) => "<" + node.tagName.toLowerCase() + [...node.attributes]
        .filter(({ name }) => name === "role" || name.startsWith("data-") || name.startsWith("aria-") || name === "id")
        .map(({ name, value }) => " " + name + "=" + JSON.stringify(value.slice(0, 120))).join("") + "> " + node.textContent.trim().slice(0, 100)).join("\\n");`).catch(String);
    // Loading a script again tells why a page stayed empty.
    const scripts = await this.run(`
      return Promise.all([...document.scripts].filter((node) => node.src).map((node) => import(node.src).then(() => node.src + " loads", (error) => node.src + " " + error + " " + error.stack)))
        .then((lines) => lines.join("\\n"));`).catch(String);
    // Names and sizes only, but for the lists of projects: the rest holds the sign-in of the run.
    const stored = await this.run(`return Object.entries(localStorage).map(([key, value]) => key + " " + (/project|sidebar/i.test(key) ? value.slice(0, 1500) : value.length)).sort().join("\\n");`).catch(String);
    const titles = await this.run(`return [...document.querySelectorAll('[data-testid="project-worktrees-unavailable"]')].map((node) => (node.closest("[title]") ?? node).title).join("\\n");`).catch(String);
    const errors = await this.run('return (window.qaErrors ?? []).join("\\n\\n");').catch(String);
    writeFileSync(path.join(this.evidence, `${label}-${this.name}.txt`), `${page}\n${scripts}\n== storage\n${stored}\n== unavailable\n${titles}\n== errors\n${errors}\n`);
  }
}

export class Desktop extends Session {
  static launch(name, port, application, evidence) {
    return this.open(name, port, { 'tauri:options': { application } }, evidence);
  }

  /** Terminals on screen that show nothing yet. */
  blankPanes() {
    return this.run(`return [...document.querySelectorAll('[data-testid="native-terminal-pane"][data-native-terminal-visible="true"][data-native-terminal-presented="false"]')]
      .filter((pane) => !pane.closest("[data-leaf-id]")?.querySelector('[data-testid="terminal-pane-overlay"]'))
      .map((pane) => pane.closest("[data-leaf-id]")?.dataset.leafId ?? "unknown");`);
  }

  /**
   * What the pane of leaf `leafId` holds: the lines of the terminal this app itself attached, and
   * how many colors its part of the X screen shows. A WebDriver picture has the page only; the
   * terminal is a window of its own above it.
   */
  async paneContent(leafId) {
    const sessionId = this.savedSession(leafId);
    if (!sessionId) return { text: '', colors: 0 };
    const pane = await this.run(`
      const [leafId, sessionId] = arguments;
      const pane = document.querySelector(\`[data-leaf-id="\${leafId}"] [data-testid="native-terminal-pane"][data-native-terminal-visible="true"]\`);
      if (!pane) return null;
      const { left, top, width, height } = pane.getBoundingClientRect();
      const invoke = window.__TAURI_INTERNALS__.invoke;
      return invoke("cmd_native_terminal_scrollbar", { sessionId })
        .then(({ len }) => Promise.all(Array.from({ length: len }, (_, row) => invoke("cmd_native_terminal_line_at", { sessionId, col: 0, row }))))
        .then((lines) => ({ text: lines.map((line) => line.text).join("\\n"), at: { x: window.screenX + left, y: window.screenY + window.outerHeight - window.innerHeight + top, width, height } }));`, leafId, sessionId);
    return pane ? { text: pane.text, colors: this.screen().colorsIn(pane.at) } : { text: '', colors: 0 };
  }

  /**
   * Every row the pane of a leaf can scroll to, its last one last; the pane ends where it was. The
   * pane gets another height while it is read when a notice above it goes: then it is read anew.
   */
  async paneHistory(leafId) {
    const sessionId = this.savedSession(leafId);
    if (!sessionId) return { text: '', rereads: 0 };
    let rows = [];
    let shape = null;
    let rereads = 0;
    await this.until('a pane that keeps its height', async () => {
      const part = await this.run(`
        const [sessionId, from, shape] = arguments;
        const invoke = window.__TAURI_INTERNALS__.invoke;
        const scroll = (behavior) => invoke("cmd_native_terminal_scroll", { sessionId, behavior });
        const bar = () => invoke("cmd_native_terminal_scrollbar", { sessionId });
        return (async () => {
          const { total, len } = shape ?? await bar();
          const keeps = (now) => now.total === total && now.len === len;
          const rows = [];
          for (let next = from; next < total && rows.length < 2000; next += len) {
            await scroll({ type: "row", offset: next });
            const before = await bar();
            if (!keeps(before)) return null;
            const page = await Promise.all(Array.from({ length: len }, (_, row) => invoke("cmd_native_terminal_line_at", { sessionId, col: 0, row })))
              .catch(async (error) => { if (keeps(await bar())) throw error; return null; });
            const after = await bar();
            if (!page || !keeps(after) || after.offset !== before.offset) return null;
            // The last page starts where it is full.
            rows.push(...page.slice(next - before.offset).map((line) => line.text));
          }
          await scroll({ type: "bottom" });
          return { rows, shape: { total, len } };
        })();`, sessionId, rows.length, shape);
      if (part) rows.push(...part.rows);
      else { rows = []; rereads += 1; }
      shape = part?.shape ?? null;
      return part !== null && (part.rows.length === 0 || rows.length >= part.shape.total);
    }, 60_000);
    return { text: rows.join('\n'), rereads };
  }

  /** What this desktop saved and what its daemon says about the session of a leaf. */
  async paneState(leafId) {
    const sessionId = this.savedSession(leafId);
    const file = path.join(this.sessionDir, 'session_state.json');
    const saved = sessionId && Object.values(JSON.parse(readFileSync(file, 'utf8')).workspaces)
      .flatMap((workspace) => Object.values(workspace.terminalSessions ?? {})).find((session) => session.backendSessionId === sessionId);
    return { saved, status: sessionId && await this.run('return window.__TAURI_INTERNALS__.invoke("cmd_terminal_remote_status", { sessionId: arguments[0] }).catch((error) => ({ error }))', sessionId), told: await this.run('return window.qaPanes ?? [];') };
  }

  /**
   * Keeps what the app was told about its paired panes and each change of what the panes on screen
   * hold, with the time: React keeps the properties of an element beside it.
   */
  recordPanes() {
    return this.run(`
      if (window.qaPanes) return null;
      const told = window.qaPanes = [];
      const note = (entry) => told.push({ at: Date.now(), ...entry });
      const { invoke, transformCallback } = window.__TAURI_INTERNALS__;
      // The app's own questions to its daemon about a pane, with the answers.
      const request = window.fetch.bind(window);
      window.fetch = (input, init) => {
        const answer = request(input, init);
        const asked = /cmd_(terminal_remote_(status|retry)|paired_terminal_reattach)/.exec(String(input?.url ?? input))?.[0];
        if (!asked) return answer;
        const since = Date.now();
        return answer.then(async (reply) => { note({ asked, since, answer: (await reply.clone().text()).slice(0, 1500) }); return reply; });
      };
      const seen = new Map();
      setInterval(() => {
        for (const pane of document.querySelectorAll('[data-testid="native-terminal-viewport"]')) {
          let fiber = pane[Object.keys(pane).find((key) => key.startsWith("__reactFiber"))];
          while (fiber && !fiber.memoizedProps?.session) fiber = fiber.return ?? null;
          const session = fiber?.memoizedProps.session;
          if (!session) continue;
          const text = JSON.stringify(Object.fromEntries(["id", "backendSessionId", "daemonEpoch", "incarnation", "lifecycle", "remoteConnectionState", "remoteGeneration", "remoteFailure", "recoveryState", "backendUnavailableReason", "reconnectLifecycle"].map((key) => [key, session[key]])));
          const card = pane.closest('[data-leaf-id]')?.querySelector('[data-testid="terminal-pane-overlay"]')?.textContent ?? null;
          if (seen.get(session.id) === text + card) continue;
          seen.set(session.id, text + card);
          note({ holds: JSON.parse(text), card });
        }
      }, 20);
      return invoke("plugin:event|listen", { event: "terminal_remote_status", target: { kind: "Any" }, handler: transformCallback(({ payload }) => note({ status: payload })) }).then(() => null);`);
  }

  /** The name this desktop's own daemon has for the session of a leaf. */
  sessionOf(leafId) { return this.savedSession(leafId); }

  /** Presses "Use here" when the shown pane says another device controls it, and tells whether it did. */
  /** The other pane of a split can be held by another device too: only the one that is read counts. */
  async offersTakeOver(leafId) { return Boolean(await this.find(`[data-leaf-id="${leafId}"] [data-testid="terminal-pane-overlay"] button`, 'Use here')); }

  async takeOver(leafId = null) {
    const button = await this.find(`${leafId ? `[data-leaf-id="${leafId}"] ` : ''}[data-testid="terminal-pane-overlay"] button`, 'Use here');
    if (button) await this.call('POST', `/element/${button}/click`, {});
    return Boolean(button);
  }

  /** Keeps the errors of the page, which a release build shows nowhere. */
  recordErrors() {
    return this.run(`
      if (window.qaErrors) return;
      const errors = window.qaErrors = [];
      const text = (value) => value?.stack ? \`\${value.message}\\n\${value.stack}\` : typeof value === "object" ? JSON.stringify(value) : String(value);
      addEventListener("error", (event) => errors.push(text(event.error ?? event.message)));
      addEventListener("unhandledrejection", (event) => errors.push(text(event.reason)));
      const report = console.error;
      console.error = (...values) => { errors.push(values.map(text).join(" ")); report.apply(console, values); };`);
  }

  /** The id this app's own daemon knows the session of a leaf by; a paired one has an id of its own. */
  savedSession(leafId) {
    const file = path.join(this.sessionDir, 'session_state.json');
    if (!existsSync(file)) return null;
    for (const workspace of Object.values(JSON.parse(readFileSync(file, 'utf8')).workspaces)) {
      for (const layout of [workspace.layout, ...Object.values(workspace.worktreeLayouts ?? {})]) {
        const local = layout?.tabs.map((tab) => tab.terminal?.sessionIdsByLeafId?.[leafId]).find(Boolean);
        const saved = local && workspace.terminalSessions?.[local]?.backendSessionId;
        if (saved) return saved;
      }
    }
    return null;
  }

  /** The whole X screen of this desktop, which its server keeps in a file. */
  screen() { return readScreen(readFileSync(path.join(this.env.ADS_SCREEN, 'Xvfb_screen0'))); }

  async screenshot(label) {
    writeFileSync(path.join(this.evidence, `${label}-${this.name}-screen.png`), this.screen().png());
    return super.screenshot(label);
  }

  /** Leaves the first-run wizard and a tip over the workspace, and unfolds every project. */
  async settle({ firstRun = false } = {}) {
    await this.recordErrors();
    await this.recordPanes();
    let wizard = !firstRun;
    await this.until('workspace', async () => {
      for (const [selector, text] of [['button', 'Maybe Later'], ['[data-testid="onboarding-skip"]', null], ['[data-testid="worktree-region"] [aria-label^="Expand "]', null], [FOLDED_WORKTREES, null]]) {
        const element = await this.find(selector, text);
        if (!element) continue;
        await this.call('POST', `/element/${element}/click`, {});
        wizard ||= text === null && selector.includes('onboarding');
        return false;
      }
      return wizard && (await this.count('[data-shortcut-worktree-path]')) > 0 && (await this.count('[aria-modal="true"]')) === 0;
    }, 90_000);
  }

  /** Adds the project of the paired machine, found in its home directory. */
  async addPairedProject(directory) {
    await this.click('button[data-shortcut="project.add"]');
    await this.click('[data-testid="project-type-paired-daemon"]');
    // The list moves while the folders below it load, so a click can miss the button.
    await this.until('project added', async () => {
      // An app of an older build has the dialog's former name.
      if ((await this.count('[aria-label="Add Project from Computer"], [aria-label="Add Paired Daemon Project"]')) === 0) return true;
      const button = await this.find(`[data-testid="discovered-repo"]:has(span[title="${directory}"]) button`);
      if (button) await this.call('POST', `/element/${button}/click`, {});
      return false;
    }, 60_000);
  }

  /** Unfolds the project's further worktrees, which appear as they are created. */
  async unfold() {
    if (await this.find(FOLDED_WORKTREES)) await this.click(FOLDED_WORKTREES);
  }

  /** Points the app at the account server of the run and signs in through Settings. */
  async signIn(origin, email, approve) {
    await this.run(`localStorage.setItem("ferryx.account.origin", arguments[0]);
      const general = JSON.parse(localStorage.getItem("ferryx.settings.general") ?? "{}");
      localStorage.setItem("ferryx.settings.general", JSON.stringify({ ...general, featureTipsEnabled: false, starNagEnabled: false }));`, origin);
    await this.refresh();
    await this.settle();
    await this.press('control', 'alt', 'shift', 'a');
    await this.click('[data-testid="settings-nav"] nav button', 'Account');
    await this.fill('#account-email', email);
    await approve(() => this.click('[data-testid="account-sign-in"] button[type="submit"]'));
    await this.until('signed in', () => this.count('[data-testid="account-status-bar"]'));
    // An Escape goes nowhere when the form that had the focus has just been replaced.
    await this.click('button', 'Back to app');
    await this.until('settings closed', async () => (await this.count('[data-testid="settings-nav"]')) === 0);
  }

  async worktrees() {
    await this.unfold();
    return this.run(`return [...document.querySelectorAll("[data-shortcut-worktree-path]")].map((row) => ({
      path: row.dataset.shortcutWorktreePath, workspaceId: row.dataset.shortcutWorkspaceId, open: row.getAttribute("aria-current") === "true" }));`);
  }

  /** Whether the sidebar calls a machine of a project offline. */
  callsOffline() { return this.run('return document.querySelector(\'[data-testid="worktree-region"]\').textContent.includes("Offline");'); }

  async openWorktree(worktree) {
    await this.unfold();
    await this.click(`[data-shortcut-worktree-path="${worktree.path}"]`);
    await this.until(`worktree ${worktree.path} open`, async () => (await this.worktrees()).some((row) => row.path === worktree.path && row.open));
  }

  /** The tabs of the worktree on screen. */
  tabs() {
    return this.run(`return [...document.querySelectorAll('[role="tab"][data-tab-dnd-id]')].map((tab) => ({
      id: tab.dataset.tabDndId, label: (tab.querySelector("span.truncate") ?? tab).textContent.trim(), selected: tab.getAttribute("aria-selected") === "true",
      pinned: Boolean(tab.querySelector('[aria-label="Pinned tab"]')) }));`);
  }

  async selectTab(id) {
    await this.click(`[role="tab"][data-tab-dnd-id="${id}"]`);
    await this.until(`tab ${id} selected`, async () => (await this.tabs()).some((tab) => tab.id === id && tab.selected));
  }

  /** Runs a command of the palette by a click; a focused terminal takes Control chords for itself. */
  async command(id, title) {
    await this.click('[data-testid="tabbar-command-palette-button"]');
    await this.fill('[aria-label="Command palette"] input', title);
    await this.click(`[aria-label="Command palette"] [data-command-id="${id}"]`);
    this.tappedAt = Date.now();
  }

  /** Opens a terminal or browser tab and answers its id. */
  async newTab(kind) {
    const before = new Set((await this.tabs()).map((tab) => tab.id));
    // A worktree without a tab has no tab bar, but a button for the first terminal.
    const first = kind === 'terminal' && before.size === 0 ? await this.find('button[data-shortcut="tab.newTerminal"]', 'New Terminal') : null;
    if (first) {
      await this.call('POST', `/element/${first}/click`, {});
      this.tappedAt = Date.now();
    } else await this.command(...{ terminal: ['tab.newTerminal', 'New terminal tab'], browser: ['tab.newBrowser', 'New browser tab'] }[kind]);
    return (await this.until(`new ${kind} tab`, async () => (await this.tabs()).find((tab) => !before.has(tab.id)))).value.id;
  }

  /** The tab list the app saved for a worktree that is not on screen; null where it has none. */
  savedTabs(worktreePath, isMain) {
    const file = path.join(this.sessionDir, 'session_state.json');
    if (!existsSync(file)) return null;
    for (const workspace of Object.values(JSON.parse(readFileSync(file, 'utf8')).workspaces)) {
      const layouts = { ...workspace.worktreeLayouts, [workspace.activeWorktreePath]: workspace.layout };
      const key = Object.keys(layouts).find((saved) => saved === worktreePath || (isMain && saved === '.' && workspace.repoRoot === worktreePath));
      if (key) return layouts[key].tabs.map((tab) => ({ id: tab.id, label: tab.customTitle ?? tab.label, pinned: tab.pinned === true }));
    }
    return null;
  }

  async splitTab(id) {
    await this.selectTab(id);
    await this.command('terminal.splitRight', 'Split terminal right');
  }

  closeTab(id) { return this.click(`[data-shortcut-close-tab="${id}"]`); }

  /** Moves the focused pane of the shown tab into a tab of its own and answers that tab's id. */
  async detachPane() {
    const before = new Set((await this.tabs()).map((tab) => tab.id));
    await this.command('pane.detachToTab', 'Detach focused pane to new tab');
    return (await this.until('a tab for the detached pane', async () => (await this.tabs()).find((tab) => !before.has(tab.id)))).value.id;
  }

  /** Drags a tab with the mouse and lets it go at `fraction` of the width of `target`, half way down. */
  async dragTab(id, target, fraction) {
    const { from, to } = await this.run(`
      const [source, target, fraction] = arguments;
      const point = (selector, across) => {
        const box = document.querySelector(selector).getBoundingClientRect();
        return { x: Math.round(box.left + box.width * across), y: Math.round(box.top + box.height / 2) };
      };
      // Left of the middle, where no close button is.
      return { from: point(source, 0.3), to: point(target, fraction) };`, `[role="tab"][data-tab-dnd-id="${id}"]`, target, fraction);
    const move = (point, duration) => ({ type: 'pointerMove', origin: 'viewport', duration, ...point });
    await this.call('POST', '/actions', { actions: [{ type: 'pointer', id: 'mouse', parameters: { pointerType: 'mouse' }, actions: [
      move(from, 0), { type: 'pointerDown', button: 0 },
      // A drag starts only after some way, and the drop places appear with it.
      move({ x: from.x + 24, y: from.y }, 100), move(to, 300), move({ x: to.x + 1, y: to.y }, 100),
      { type: 'pointerUp', button: 0 },
    ] }] });
    this.tappedAt = Date.now();
  }

  /** Pins through the command palette, as `renameTab` renames. */
  async pinTab(id) {
    await this.revealTabAction(id, 'tab-pin');
    this.tappedAt = Date.now();
    await this.click(`[data-action-id="tab-pin:${id}"]`);
    await this.until(`tab ${id} pinned`, async () => {
      // The button of the tab bar has the palette's name too; only the palette holds a field.
      if (await this.count('[aria-label="Command palette"] input')) return this.press('escape').then(() => false);
      return (await this.tabs()).some((tab) => tab.id === id && tab.pinned);
    });
  }

  /** Opens the command palette on the row of a tab, with its action `action` in sight. */
  async revealTabAction(id, action) {
    // The strip numbers tabs of one name; the palette does not.
    const label = (await this.tabs()).find((tab) => tab.id === id).label.replace(/ \(\d+\)$/, '');
    await this.selectTab(id);
    await this.click('[data-testid="tabbar-command-palette-button"]');
    await this.fill('[aria-label="Command palette"] input', `#${label}`);
    const wanted = `[data-action-id="${action}:${id}"]`;
    const more = '[aria-label="Command palette"] [aria-label="More actions"]';
    let row = 0;
    await this.until(`${action} of ${label}`, async () => {
      if (await this.count(wanted)) return true;
      if (await this.count('[aria-label="Back to commands"]')) return this.click('[aria-label="Back to commands"]').then(() => false);
      // Only the marked row offers its actions: look at one row further down each time.
      if (!(await this.count(more))) return false;
      for (let down = 0; down < row; down++) await this.press('down');
      row = row === 12 ? 0 : row + 1;
      if (await this.count(more)) await this.click(more);
      return false;
    });
  }

  /** Renames through the command palette; the tab's context menu is a system menu. */
  async renameTab(id, name) {
    await this.revealTabAction(id, 'tab-rename');
    await this.click(`[data-action-id="tab-rename:${id}"]`);
    await this.fill('[aria-label="Command palette"] input[role="textbox"]', name);
    this.tappedAt = Date.now();
    await this.click('[aria-label="Command palette"] button', 'Rename');
    await this.until(`tab named ${name}`, async () => (await this.tabs()).some((tab) => tab.id === id && tab.label === name));
  }

  /** Ends a session through the System Resources window and answers when it was confirmed. */
  async killSession(sessionId) {
    await this.click('button', 'System resources');
    await this.click(`[aria-label="Kill session ${sessionId}"]`);
    const confirmed = Date.now();
    await this.click('[role="alertdialog"][aria-label="Kill session"] button', 'Kill session');
    await this.until('confirmation gone', async () => (await this.count('[role="alertdialog"]')) === 0);
    await this.click('[aria-label="Close system resources"]');
    await this.until('window gone', async () => (await this.count('[data-testid="system-resources-dialog"]')) === 0);
    return confirmed;
  }
}

/**
 * The mobile bundle is made for its native shell and does not render without one: its mail client
 * subscribes to native events. These stand-ins take the subscription, refuse every other native
 * command, as a shell without it does, and note what was asked.
 */
export const NATIVE_STAND_INS = `{
  let next = 1;
  window.nativeCalls = [];
  window.__TAURI_INTERNALS__ = {
    transformCallback: () => next++,
    unregisterCallback: () => {},
    invoke: (command) => {
      if (!window.nativeCalls.includes(command)) window.nativeCalls.push(command);
      if (command === "plugin:event|listen") return Promise.resolve(next++);
      if (command === "plugin:event|unlisten") return Promise.resolve();
      return Promise.reject(command + " needs the native shell");
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
}`;

/**
 * Notes what a phone page was told, from its first script on and across the sign-in's page change:
 * warnings, errors, and how each request and socket ended. No body, query or header is kept.
 */
export const PAGE_RECORD = `{
  const KEY = "qa.record";
  const text = (value) => value instanceof Error || value instanceof DOMException ? value.name + ": " + value.message + " " + (value.code ?? "") + " " + String(value.stack).slice(0, 400)
    : typeof value === "string" ? value : (() => { try { return JSON.stringify(value); } catch { return String(value); } })();
  const note = (...parts) => {
    const line = new Date().toISOString() + " " + parts.map(text).join(" ").slice(0, 1000);
    try { sessionStorage.setItem(KEY, ((sessionStorage.getItem(KEY) ?? "") + line + "\\n").slice(-400000)); } catch (error) { window.qaRecordError = String(error); }
  };
  const route = (input) => { const url = new URL(input?.url ?? input, location.href); return url.origin === location.origin ? url.pathname : url.origin + url.pathname; };
  note("page", location.pathname);
  for (const level of ["warn", "error"]) {
    const original = console[level].bind(console);
    console[level] = (...args) => { note("console." + level, ...args); original(...args); };
  }
  addEventListener("error", (event) => note("error", event.error ?? event.message));
  addEventListener("unhandledrejection", (event) => note("unhandled", event.reason));
  const request = window.fetch.bind(window);
  window.fetch = (input, init) => {
    const since = performance.now();
    const ended = (how) => note("fetch", init?.method ?? "GET", route(input), how, Math.round(performance.now() - since) + "ms");
    return request(input, init).then((answer) => { ended(answer.status); return answer; }, (error) => { ended(text(error)); throw error; });
  };
  const Socket = window.WebSocket;
  window.WebSocket = class extends Socket {
    constructor(url, protocols) {
      super(url, protocols);
      const name = route(url);
      this.addEventListener("open", () => note("socket", name, "open"));
      this.addEventListener("close", ({ code, reason }) => note("socket", name, "closed", code, reason));
    }
  };
  const openStore = indexedDB.open.bind(indexedDB);
  indexedDB.open = (...args) => {
    const opening = openStore(...args);
    opening.addEventListener("error", () => note("store", args[0], opening.error));
    opening.addEventListener("blocked", () => note("store", args[0], "blocked"));
    return opening;
  };
}`;

/** Takes a terminal over each time the client is refused anew; a card that still stands after a press is the same refusal. */
export function takeOvers(client, leafId, onPress = () => {}) {
  let isAnswered = false;
  const presses = [];
  return { presses, react: async () => {
    const isOffered = await client.offersTakeOver(leafId);
    if (!isOffered) isAnswered = false;
    if (isAnswered) return;
    // Without the button it still asks again for a phone that was cut off while it came back.
    if (isOffered) await onPress(presses.length);
    if (await client.takeOver(leafId)) {
      isAnswered = true;
      presses.push(Date.now());
    }
  } };
}

export class Phone extends Session {
  async offersTakeOver() { return Boolean(await this.find('[data-testid="remote-terminal-takeover"]')); }

  /** What a person sees of the terminal: its state, the card over it and how many of its lines hold text. */
  terminalState() {
    return this.run(`return { lines: [...document.querySelectorAll("[data-grid-line]")].filter((line) => line.textContent.trim()).length,
      card: document.querySelector('[data-testid^="remote-terminal-outcome"]')?.textContent ?? null,
      label: [...document.querySelectorAll("span")].map((node) => node.textContent.trim()).find((text) => /^(Live|Blocked|Exited|Connecting.*)$/.test(text)) ?? null };`);
  }

  async record() { writeFileSync(path.join(this.evidence, `page-${this.name}.log`), await this.run('return sessionStorage.getItem("qa.record") ?? "nothing recorded: " + window.qaRecordError;')); }

  async dump(label) {
    await super.dump(label);
    await this.record();
  }

  static launch(name, port, browser, evidence) {
    return this.open(name, port, { 'webkitgtk:browserOptions': { binary: browser, args: ['--automation', '--enable-write-console-messages-to-stdout=true'] } }, evidence);
  }

  async signIn(origin, email, approve) {
    await this.resize(400, 860);
    await this.navigate(origin);
    await this.fill('[data-testid="account-email-input"]', email);
    await approve(() => this.click('[data-testid="request-magic-link-btn"]'));
    await this.until('home', () => this.count('[data-testid="mobile-home"]'), 60_000);
    await this.click('[data-testid="phone-panel-start-session"]');
  }

  signInState() { return this.run('return Object.entries(localStorage);'); }

  /** Starts the app in a browser that holds only another page's sign-in. */
  async resume(origin, entries) {
    await this.resize(400, 860);
    await this.navigate(`${origin}/native-stand-ins.js`);
    await this.run(`for (const [key, value] of ${JSON.stringify(entries)}) localStorage.setItem(key, value);`);
    await this.navigate(origin);
    await this.until('home', () => this.count('[data-testid="mobile-home"]'), 60_000);
  }

  nativeCalls() { return this.run('return window.nativeCalls'); }

  /** The worktrees the home lists, every group unfolded. */
  async worktrees() {
    for (const selector of ['[data-testid="remote-sidebar-group-toggle"][aria-expanded="false"]', FOLDED_WORKTREES]) {
      if (await this.find(selector)) await this.click(selector);
    }
    return this.run(`return [...document.querySelectorAll('[data-testid="remote-sidebar-row"]')].map((row) => ({
      workspaceId: row.dataset.workspaceId, slug: row.dataset.worktreeSlug, path: row.querySelector("[data-shortcut-worktree-path]")?.dataset.shortcutWorktreePath }));`);
  }

  async home(timeoutMs = 30_000) {
    let backs = 0;
    await this.until('home', async () => {
      if (await this.count('[data-testid="mobile-session-switcher-sheet"]')) {
        await this.press('escape');
        return false;
      }
      const back = await this.find('[data-testid="mobile-session-back"]');
      if (back) {
        if (await this.rests(back)) {
          await this.tapElement(back);
          backs += 1;
        }
        return false;
      }
      return (await this.worktrees()).length > 0;
    }, timeoutMs);
    if (backs > 1) console.log(`${this.name}: home needed ${backs} presses of Back`);
  }

  async openWorktree(worktree) {
    await this.home();
    await this.click(`[data-testid="remote-sidebar-row"] [data-shortcut-worktree-path="${worktree.path}"]`);
    this.tappedAt = Date.now();
    await this.until('session screen', () => this.count('[data-testid="phone-session-screen"]'));
  }

  /** Opens the Sessions sheet when the worktree has a session; without one there is no sheet. */
  async openSheet() {
    if (await this.count('[data-testid="mobile-session-switcher-sheet"]')) return true;
    if (!(await this.find('[data-testid="mobile-topbar-session-switcher"]'))) return false;
    await this.click('[data-testid="mobile-topbar-session-switcher"]');
    await this.until('Sessions sheet', () => this.count('[data-testid="mobile-session-switcher-sheet"]'));
    return true;
  }

  async closeSheet() {
    if (!(await this.count('[data-testid="mobile-session-switcher-sheet"]'))) return;
    await this.press('escape');
    await this.until('sheet closed', async () => (await this.count('[data-testid="mobile-session-switcher-sheet"]')) === 0);
  }

  /** The rows of the Sessions sheet; none without a sheet. */
  async sessions() {
    if (!(await this.openSheet())) return [];
    return this.run(`return [...document.querySelectorAll('[data-testid^="session-switcher-tab-"]')].map((row) => ({
      id: row.dataset.testid.slice("session-switcher-tab-".length), sessionId: row.dataset.testid.slice("session-switcher-tab-".length).replace(/^session:/, ""),
      label: (row.querySelector(".truncate") ?? row).textContent.trim() }));`);
  }

  /** Starts a terminal in the open worktree, as a thumb would: the empty screen's button, or the sheet's. */
  async newSession() {
    await this.until('new terminal', async () => {
      const empty = await this.find('[data-testid="phone-session-screen"] button', 'New terminal');
      if (empty) return this.click('[data-testid="phone-session-screen"] button', 'New terminal').then(() => true);
      if (!(await this.openSheet())) return false;
      return this.click('[data-testid="session-switcher-new-terminal"]').then(() => true);
    });
  }

  /** Shows one session of the open worktree as a terminal. */
  /** What the terminal's component holds, for a page that says "Live" and draws nothing: its refs and states by position. */
  terminalInternals() {
    return this.run(`
      const node = document.querySelector('[data-testid="remote-terminal-grid"]');
      let fiber = node && node[Object.keys(node).find((key) => key.startsWith("__reactFiber"))];
      const brief = (value) => {
        if (value === null || typeof value !== "object") return typeof value === "function" ? "function" : typeof value === "string" ? value.slice(0, 60) : value;
        if (value instanceof Node) return value.nodeName;
        if ("sessionId" in value && "token" in value) return { sessionId: value.sessionId, geometry: value.geometry };
        if ("readyState" in value && !window.qaFrames) {
          const frames = window.qaFrames = [];
          const handle = value.onmessage;
          value.onmessage = (event) => {
            frames.push(Date.now() + " " + (typeof event.data === "string" ? event.data.replace(/"token":"[^"]*"/g, "").slice(0, 160) : "binary " + event.data.byteLength));
            try { handle(event); } catch (error) { frames.push("threw " + error); throw error; }
          };
        }
        if ("readyState" in value) return { readyState: value.readyState, onmessage: Boolean(value.onmessage), onclose: Boolean(value.onclose), onopen: Boolean(value.onopen) };
        if (Array.isArray(value.lines)) return { grid: value.lines.length, cols: value.cols, rows: value.rows, text: value.lines.filter((line) => line.runs?.some((run) => run.text?.trim())).length };
        return Object.keys(value).slice(0, 8).join();
      };
      for (; fiber; fiber = fiber.return) {
        const held = [];
        for (let hook = fiber.memoizedState, at = 0; hook && typeof hook === "object" && "next" in hook; hook = hook.next, at += 1) {
          const value = hook.memoizedState;
          if (hook.queue) held.push([at, "state", brief(value)]);
          else if (value && typeof value === "object" && !Array.isArray(value) && "current" in value) held.push([at, "ref", brief(value.current)]);
        }
        if (held.length > 20) return { held: held.filter(([, , value]) => value !== null && value !== false && value !== 0 && value !== "function" && value !== undefined), frames: window.qaFrames, hidden: document.hidden };
      }
      return null;`);
  }

  async openSession(sessionId) {
    const { value: row } = await this.until(`session ${sessionId} listed`, async () => (await this.sessions()).find((candidate) => candidate.sessionId === sessionId));
    await this.click(`[data-testid="session-switcher-tab-${row.id}"]`);
    await this.showTerminal();
  }

  async showTerminal() {
    await this.closeSheet();
    await this.until('terminal view', async () => {
      if (await this.count('[data-testid="remote-terminal-input-sink"]')) {
        // The view can open between the look for it and the press on the menu, which then covers it.
        const menu = await this.find('[data-testid="mobile-overflow-sheet"] [aria-label="Close Actions"]');
        return menu ? this.call('POST', `/element/${menu}/click`, {}).then(() => false) : true;
      }
      // The phone opens a session as a chat: an empty one offers the terminal itself, any other in its menu.
      for (const button of ['[data-testid="chat-start-terminal"]', '[data-testid="overflow-action-open-terminal"]', '[data-testid="phone-session-screen"] [aria-label="More actions"]']) {
        const element = await this.find(button);
        if (!element) continue;
        await this.call('POST', `/element/${element}/click`, {});
        // The chosen menu slides away: a second press would hit the row that moves under it.
        if (button.includes('overflow-action')) await this.until('menu gone', async () => (await this.count('[data-testid="mobile-overflow-sheet"]')) === 0);
        return false;
      }
      return false;
    });
  }

  /** Takes the shown terminal over when the phone says another device holds it, and tells whether it did. */
  async takeOver() {
    const button = await this.find('[data-testid="remote-terminal-takeover"]');
    if (button) await this.call('POST', `/element/${button}/click`, {});
    // One taken away while the phone was coming back says so first, and offers to ask again.
    else if (await this.count('[data-testid="remote-terminal-outcome"]')) {
      const retry = await this.find('[data-testid="remote-terminal-outcome"] button', 'Retry');
      if (retry) await this.call('POST', `/element/${retry}/click`, {});
    }
    return Boolean(button);
  }

  async typeLine(text) {
    await this.run('document.querySelector(arguments[0]).focus()', '[data-testid="remote-terminal-input-sink"]');
    await this.type(text);
    await this.press('enter');
  }

  /** What the open terminal shows. */
  screenText() {
    return this.run('return [...document.querySelectorAll("[data-grid-line]")].map((line) => line.textContent).join("\\n")');
  }
}
