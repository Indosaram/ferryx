// The machines and what happens on them; run.mjs calls `scenario`.
//
//   phones ----+                 +-- relay and account server
//   machine a -+-- gate (port) --+
//   machine b -+                 each machine: daemon, desktop app, X server, D-Bus, directories
import { appendFileSync, closeSync, copyFileSync, cpSync, existsSync, mkdirSync, openSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';

import net from 'node:net';

import { reserveFreePort, waitUntil } from '../browser-vault-everywhere/cluster.mjs';
import { serveFront } from '../supervisor-f3/web-front.mjs';
import { Desktop, NATIVE_STAND_INS, PAGE_RECORD, Phone, takeOvers } from './clients.mjs';
import { desktopDifferences, documentTabs, lastPromptLine, leavesOf, lostWork, phoneDifferences, sessionsWithSeveralLeaves } from './compare.mjs';
import { outsideConnections, processesOf, serveGate } from './processes.mjs';

const EMAIL = 'all-device-sync@qa.invalid';
/** IS-1: how long a change may take to show on the owner's desktop and on every other device. */
const LOCAL_LIMIT_MS = 2_000;
const PAIRED_LIMIT_MS = 5_000;
/** How long a client may take to bring a session on screen and show what it printed. */
const CONTENT_LIMIT_MS = 15_000;
/** How long a prompt line has to stay as it is before two desktops are compared by it. */
const PROMPT_REST_MS = 1_500;
/** What a pane writes where output is missing (GAP_SEAM_TEXT). */
const MISSED_OUTPUT = '[Ferryx: output stream gap';
/** An empty pane is its background and a cursor; text has the shades of its letters as well. */
const CURSOR_COLORS = 2;
/**
 * IS-7: with a machine of an older build the others agree once their window regains focus and 60 s
 * passed since their last full pass; the rest is for the pass itself.
 */
const MIXED_LIMIT_MS = 90_000;
/** How often a window that still differs gets the focus anew while that time runs. */
const REFOCUS_MS = 5_000;
/** How long after its return a machine may still be called offline by the other. */
const RETURN_LIMIT_MS = 25_000;
/** An old machine waits out this much before it dials the relay again, whatever the others do. */
const OLD_REDIAL_MS = 30_000;
/** Sends whatever asks for the internet to a closed port; the run itself lives on 127.0.0.1. */
const OFFLINE_ENV = Object.fromEntries(['http_proxy', 'https_proxy', 'all_proxy'].flatMap((name) => [[name, 'http://127.0.0.1:9'], [name.toUpperCase(), 'http://127.0.0.1:9']])
  .concat([['no_proxy', '127.0.0.1,localhost'], ['NO_PROXY', '127.0.0.1,localhost']]));
const SLUGS = ['second', 'third', 'fourth', 'fifth'];

export async function scenario({ cluster, plan, options, report }) {
  const evidence = plan.evidence;
  const log = (text) => {
    const line = `${new Date().toISOString()} ${text}`;
    console.log(line);
    appendFileSync(path.join(evidence, 'logs', 'scenario.log'), `${line}\n`);
  };
  report.presets = [
    'localStorage ferryx.account.origin on each desktop: the account server of the run',
    'localStorage ferryx.settings.general on each desktop: no tips and no star prompt, which cover the workspace',
    'phone pages load the mobile bundle from the relay origin; a window stand-in for the native event subscription and a refusal of every other native command (nativeCalls)',
  ];
  const clients = [];
  const mixed = Boolean(options['old-machine']);
  const changeLimitMs = mixed ? MIXED_LIMIT_MS : PAIRED_LIMIT_MS;
  /**
   * Whether the plan promises anything about what a client shows: nothing for a desktop of the older
   * build, nor for a phone whose owner is one, as that owner tells it of no change.
   */
  const judged = (client) => !client.old && !(client instanceof Phone && options['old-machine'] === 'a');
  /** What those clients show or cannot do; it fails nothing. */
  const inform = (client, step, what) => {
    log(`old machine, ${step}: ${client.name}: ${what}`);
    (report.information ??= []).push({ client: client.name, step, what });
  };
  /** The tabs and sessions the documents ever held, and those the run closed itself. */
  const seen = { tab: new Set(), session: new Set() };
  const closed = new Set();
  let stopping = false;

  /** Starts a helper that must outlive every step. */
  const start = (name, argv, { env = process.env, cwd = plan.runDir, ready } = {}) => {
    const file = path.join(evidence, 'logs', `${name}.log`);
    writeFileSync(file, '');
    // Appending, because the programs these start write to the same file.
    const [out, error] = [file, ready === 'stdout' ? `${file}.err` : file].map((name) => openSync(name, 'a'));
    const child = Bun.spawn(argv, { cwd, env, stdin: 'ignore', stdout: out, stderr: error });
    closeSync(out);
    closeSync(error);
    child.exited.then((code) => { if (!stopping && !child.expected) log(`${name} ended with ${code}`); });
    cluster.registerCleanup(async () => { child.expected = true; child.kill('SIGTERM'); await child.exited; });
    return { child, text: () => readFileSync(file, 'utf8') };
  };
  const output = async (helper, pattern, label) => (await waitUntil(() => helper.text().match(pattern), { timeoutMs: 20_000, label })).value[0].trim();
  const command = async (argv, env = process.env) => {
    const child = Bun.spawn(argv, { env, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
    const [out, error, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
    if (code !== 0) throw new Error(`${argv.join(' ')} exited ${code}: ${error}`);
    return out;
  };

  /** A display of its own, so one window's focus never takes another's. */
  const display = async (name, env) => {
    env.ADS_SCREEN = path.join(plan.runDir, `screen-${name}`);
    mkdirSync(env.ADS_SCREEN, { recursive: true });
    const x = start(`xvfb-${name}`, ['Xvfb', '-displayfd', '1', '-screen', '0', '1440x900x24', '-fbdir', env.ADS_SCREEN, '-nolisten', 'tcp'], { env, ready: 'stdout' });
    env.DISPLAY = `:${await output(x, /^\d+$/m, `X server of ${name}`)}`;
    const bus = start(`dbus-${name}`, ['dbus-daemon', '--session', '--nofork', '--print-address=1'], { env });
    env.DBUS_SESSION_BUS_ADDRESS = await output(bus, /^unix:.*$/m, `session bus of ${name}`);
    start(`openbox-${name}`, ['openbox', '--sm-disable'], { env });
  };

  // ---- the shared server ------------------------------------------------------------------
  const frontPort = reserveFreePort();
  cluster.accountOrigin = `http://127.0.0.1:${frontPort}`;
  await cluster.startAccountService();
  const phoneDist = path.join(plan.runDir, 'phone');
  cpSync(plan.binaries.phoneDist, phoneDist, { recursive: true });
  writeFileSync(path.join(phoneDist, 'native-stand-ins.js'), `${PAGE_RECORD}\n${NATIVE_STAND_INS}`);
  const page = path.join(phoneDist, 'index.html');
  writeFileSync(page, readFileSync(page, 'utf8').replace('<script', '<script src="/native-stand-ins.js"></script><script'));
  const front = serveFront({ port: 0, relayPort: cluster.accountPort, uiDist: phoneDist });
  cluster.registerCleanup(() => front.stop(true));
  const gate = await serveGate({ port: frontPort, targetPort: front.port });
  cluster.registerCleanup(() => gate.close());

  /** Runs `send`, which asks for a sign-in mail, and opens the link that arrives. */
  const approve = async (send) => {
    const box = path.join(cluster.accountDataDir, 'mail');
    const mails = () => (existsSync(box) ? readdirSync(box).filter((name) => name.startsWith('magic-link-')) : []);
    const before = new Set(mails());
    await send();
    const { value: link } = await waitUntil(() => {
      const mail = mails().find((name) => !before.has(name));
      const text = mail && readFileSync(path.join(box, mail), 'utf8').trim();
      return text && URL.canParse(text) && (new URL(text).searchParams.get('token') ?? new URL(text).searchParams.get('code') ?? '').length >= 32 ? new URL(text) : null;
    }, { timeoutMs: 30_000, label: 'sign-in mail' });
    // The mail is written just before the code is stored.
    await waitUntil(async () => (await fetch(`${link.origin}${link.pathname}`, {
      method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded', accept: 'text/html' }, body: link.searchParams.toString(),
    })).ok, { timeoutMs: 10_000, label: 'sign-in link accepted' });
  };

  // ---- the machines -----------------------------------------------------------------------
  const repository = async (directory) => {
    mkdirSync(directory, { recursive: true });
    await command(['git', 'init', '--quiet', '--initial-branch=main', directory]);
    await command(['git', '-C', directory, '-c', 'user.name=QA', '-c', 'user.email=qa@invalid', '-c', 'commit.gpgsign=false', 'commit', '--quiet', '--allow-empty', '-m', 'QA']);
  };
  const machineOf = async (role) => {
    const extraEnv = { ...OFFLINE_ENV, ADS_BIN: path.dirname(plan.machines[role].ferryx), LANG: 'C.UTF-8', SHELL: '/bin/bash' };
    const machine = cluster.createMachine(role, { extraEnv });
    const { home, root } = machine.layout;
    for (const [key, directory] of Object.entries({ XDG_RUNTIME_DIR: path.join(root, 'xdg'), XDG_CONFIG_HOME: path.join(home, '.config'), XDG_CACHE_HOME: path.join(home, '.cache'), XDG_DATA_HOME: path.join(home, '.local/share') })) {
      mkdirSync(directory, { recursive: true, mode: 0o700 });
      machine.env[key] = directory;
    }
    writeFileSync(path.join(home, '.bashrc'), "PS1='$ '\n");
    delete machine.env.DBUS_SESSION_BUS_ADDRESS;
    machine.env.FERRYX_CEF_ENGINE_DIR = plan.tools.browserEngine;
    Object.assign(machine.env, { GDK_BACKEND: 'x11', LIBGL_ALWAYS_SOFTWARE: '1', NO_AT_BRIDGE: '1' });
    machine.project = path.join(home, role === 'a' ? 'project' : 'notes');
    await repository(machine.project);
    if (['handover', 'contention'].includes(options.until) && role === 'a') {
      // The successor is started by the service manager: this one starts the unit it is given.
      machine.env.FERRYX_DAEMON_SUPERVISOR_NAME = `ferryx-qa-${plan.runId}`.toLowerCase();
      machine.env.PATH = `${path.join(import.meta.dirname, 'service-manager')}:${machine.env.PATH}`;
      mkdirSync(path.join(machine.env.XDG_RUNTIME_DIR, 'systemd'), { recursive: true });
      writeFileSync(path.join(machine.env.XDG_RUNTIME_DIR, 'systemd/private'), '');
    }
    await display(role, machine.env);
    await cluster.startDaemon(role);
    await cluster.signInMachine(role, { email: EMAIL });
    await cluster.connectRelayGateway(role);
    return machine;
  };

  /** Starts the app's WebDriver and the app; `profile` overrides its environment. */
  const desktopOf = async (machine, name, { firstRun = false, profile = {}, generation = 1 } = {}) => {
    const env = { ...machine.env, ...profile };
    // It is the daemon's; an app that sees it wants the barriers of another harness as well.
    delete env.FERRYX_QA_RUN_ID;
    // The machine's daemon runs already, and the app is not to hand it over by itself.
    delete env.FERRYX_DAEMON_SUPERVISOR_NAME;
    if (options['new-app']) env.ADS_BIN = path.dirname(plan.binaries.ferryx);
    // The app writes which pane it attached and detached, and why, under its temporary directory only when asked.
    env.FERRYX_SWITCH_DEBUG = '1';
    env.TMPDIR = `/tmp/ads-sd-${plan.runId}-${name}`;
    mkdirSync(env.TMPDIR, { recursive: true });
    const port = reserveFreePort();
    const driver = start(`driver-${name}-${generation}`, [plan.tools.tauriDriver,
      '--port', String(port), '--native-port', String(reserveFreePort()), '--native-driver', plan.tools.webKitWebDriver], { env, cwd: machine.project });
    const desktop = await Desktop.launch(name, port, path.join(path.dirname(cluster.binaries.ferryx), 'ferryx'), evidence);
    Object.assign(desktop, { machine, driver, generation, firstRun, profile, env, sessionDir: env.FERRYX_SESSION_DIR, old: options['old-machine'] === machine.role && !options['new-app'] });
    clients.push(desktop);
    await desktop.settle({ firstRun }).catch(async (error) => {
      if (!desktop.old) throw error;
      // The old app can crash on an event of its daemon while it starts; a person starts it anew.
      inform(desktop, 'start', error.message);
      await desktop.dump(`${name}-start`);
      await desktop.refresh();
      await desktop.settle();
    });
    return desktop;
  };

  /** Presses the window's close button, and waits until the app is gone. A pressed alt+F4 can end up in the terminal. */
  const quit = async (desktop) => {
    const { env } = desktop;
    const running = () => processesOf(`FERRYX_SESSION_DIR=${desktop.sessionDir}`).find((pid) => {
      try {
        const [program, ...args] = readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0');
        return program === plan.machines[desktop.machine.role].ferryx && !args.includes('--daemon');
      } catch { return false; }
    });
    // Another desktop may share the X server.
    const windows = (await x11(env, 'search', '--all', '--onlyvisible', '--pid', String(running()), '--name', '.')).trim().split('\n');
    for (const window of windows) {
      const at = Object.fromEntries((await x11(env, 'getwindowgeometry', '--shell', window)).trim().split('\n').map((line) => line.split('=')));
      // The button ends the title bar, above the right corner of the page.
      await x11(env, 'windowactivate', '--sync', window, 'mousemove', '--window', window, '--', String(Number(at.WIDTH) - 10), '-11', 'click', '1');
    }
    await waitUntil(() => !running(), { timeoutMs: 20_000, label: `${desktop.name} gone after its window closed` }).catch((error) => {
      if (!desktop.old) throw error;
      inform(desktop, 'quit', error.message);
      process.kill(running(), 'SIGKILL');
    });
    clients.splice(clients.indexOf(desktop), 1);
    desktop.driver.child.expected = true;
    desktop.driver.child.kill('SIGKILL');
    await desktop.driver.child.exited;
  };
  const x11 = (env, ...args) => command(['xdotool', ...args], { DISPLAY: env.DISPLAY, PATH: env.PATH });
  const restart = async (desktop) => {
    const { shows } = desktop;
    const next = await desktopOf(desktop.machine, desktop.name, { profile: desktop.profile, generation: desktop.generation + 1 });
    next.shows = shows;
    return next;
  };

  const phones = { env: { PATH: process.env.PATH, ...OFFLINE_ENV, HOME: path.join(plan.runDir, 'phones'), XDG_RUNTIME_DIR: path.join(plan.runDir, 'phones/xdg'), LANG: 'C.UTF-8', GDK_BACKEND: 'x11', LIBGL_ALWAYS_SOFTWARE: '1', NO_AT_BRIDGE: '1' } };
  const phoneOf = async (name, signedIn = null) => {
    const port = reserveFreePort();
    start(`driver-${name}`, [plan.tools.webKitWebDriver, `--port=${port}`], { env: phones.env });
    const phone = await Phone.launch(name, port, plan.tools.miniBrowser, evidence);
    clients.push(phone);
    if (signedIn) await phone.resume(cluster.accountOrigin, signedIn);
    else await phone.signIn(cluster.accountOrigin, EMAIL, approve);
    return phone;
  };

  // ---- the owner's documents ----------------------------------------------------------------
  let workspaceId;
  const document = async (key) => {
    const answer = await cluster.machines.get('a').daemonRpc({ type: 'layoutGet', workspaceId, worktreeKey: key });
    if (answer.type !== 'layoutOk') throw new Error(`layoutGet ${key}: ${JSON.stringify(answer)}`);
    return answer.layout;
  };
  const keys = ['main', ...SLUGS.map((slug) => `wt:${slug}`)];
  const documents = async () => Object.fromEntries(await Promise.all(keys.map(async (key) => [key, await document(key)])));

  /** An old owner's document has no field for a name: a name a desktop gave is then its own alone, and has to stay there. */
  const namesOfB = new Map();
  const namesOfA = new Map();
  const tabsFor = async (client, key) => documentTabs(await document(key)).map((tab) => (options['old-machine'] === 'a' && client instanceof Desktop && !client.old
    ? { ...tab, givenName: tab.givenName ?? (client.machine.role === 'a' ? namesOfA : namesOfB).get(tab.id) ?? null } : tab));
  /** What a worktree that is not on screen will show: the app's own saved list. */
  const hiddenDifferences = async (client, key) => {
    const expected = await tabsFor(client, key);
    const saved = client.savedTabs(worktrees[key].path, key === 'main') ?? [];
    return desktopDifferences(expected, saved);
  };
  const differencesOf = async (client, key) => {
    if (client instanceof Desktop) return desktopDifferences(await tabsFor(client, key), await client.tabs());
    const shown = await client.sessions();
    const differences = phoneDifferences(documentTabs(await document(key)), shown);
    // A phone follows the worktree its machine's desktop moves to; then that one's list counts.
    const followed = clients.find((candidate) => candidate instanceof Desktop && candidate.machine?.role === 'a' && !candidate.offline)?.shows;
    if (differences.length > 0 && shown.length > 0 && followed && followed !== key && phoneDifferences(documentTabs(await document(followed)), shown).length === 0) {
      (report.followed ??= []).push({ client: client.name, from: key, to: followed, at: new Date().toISOString() });
      client.shows = followed;
      return [];
    }
    return differences;
  };

  /**
   * Every client's list of the worktree it shows against the owner's document, once `reached` says
   * the document holds the step's change. The delay counts from `since`, the moment of the input.
   */
  const compare = async (step, since, reached, { fromDocument = false } = {}) => {
    const row = { step, clients: {}, documents: null, screenshots: [] };
    report.steps.push(row);
    const failure = (text) => { log(`FAIL ${step}: ${text}`); report.failures.push(`${step}: ${text}`); };
    let refocusing = mixed;
    let refocused = Promise.resolve();
    if (mixed) {
      refocused = (async () => {
        while (refocusing) {
          await refocus().catch((error) => log(`focus: ${error.message}`));
          for (const end = Date.now() + REFOCUS_MS; refocusing && Date.now() < end;) await new Promise((resolve) => setTimeout(resolve, 50));
        }
      })();
    }
    try {
      await waitUntil(async () => reached(await documents()), { timeoutMs: changeLimitMs, label: 'the change in the owner documents' });
      row.documentMs = Date.now() - since;
      if (fromDocument || mixed) since = Date.now();
    } catch (error) {
      failure(error.message);
      since = Date.now(); // The step failed; whether the clients agree with the document as it is still counts.
    }
    const lists = clients.filter((client) => !client.offline).flatMap((client) => keys.flatMap((key) => {
      if (key === client.shows) return [{ client, key, name: `${client.name} ${key}`, read: () => differencesOf(client, key) }];
      // A phone lists only the worktree it shows; a machine of the old build updates on opening.
      return client instanceof Desktop && !client.old ? [{ client, key, name: `${client.name} ${key} (not on screen)`, read: () => hiddenDifferences(client, key) }] : [];
    }));
    await Promise.all(lists.filter(({ client }) => judged(client)).map(async ({ client, name, read }) => {
      const limitMs = mixed ? MIXED_LIMIT_MS : client.machine?.role === 'a' ? LOCAL_LIMIT_MS : PAIRED_LIMIT_MS;
      const result = { limitMs, delayMs: null, differences: [] };
      row.clients[name] = result;
      const deadline = since + limitMs;
      for (;;) {
        const started = Date.now();
        result.differences = await read().catch((error) => [error.message]);
        if (result.differences.length === 0) result.delayMs = started - since;
        if (result.differences.length === 0 && started > deadline) result.differences = [`agreed only after ${result.delayMs} ms`];
        if (result.delayMs !== null || Date.now() > deadline) break;
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      for (const difference of result.differences) failure(`${name} after ${limitMs} ms: ${difference}`);
    }));
    refocusing = false;
    await refocused;
    for (const { client, name, read } of lists.filter((list) => !judged(list.client))) {
      for (const difference of await read().catch((error) => [error.message])) inform(client, step, `${name}: ${difference}`);
    }
    row.documents = await documents();
    const outside = outsideConnections(plan.runDir);
    row.sessions = await cluster.machines.get('a').daemonRpc({ type: 'listSessions' });
    for (const text of lostWork(seen, closed, Object.values(row.documents), row.sessions.sessions)) failure(`lost: ${text}`);
    if (outside.length > 0) failure(`connections that leave this machine: ${outside.join(', ')}`);
    const twice = sessionsWithSeveralLeaves(Object.values(row.documents));
    if (twice.length > 0) failure(`sessions in several leaves: ${twice.join(', ')}`);
    for (const client of clients.filter((candidate) => !candidate.offline)) {
      if (client instanceof Desktop) {
        const blank = (row.blankPanes ??= {})[client.name] = {};
        const started = Date.now();
        await client.until('a picture in every pane', async () => (blank.panes = await client.blankPanes()).length === 0, CONTENT_LIMIT_MS)
          .catch(() => { const text = `shows nothing in ${blank.panes.join(', ')}`; if (judged(client)) failure(`${client.name} ${text}`); else inform(client, step, text); });
        blank.ms = Date.now() - started;
      }
      row.screenshots.push(await client.screenshot(step.replace(/[^a-z0-9]+/gi, '-').toLowerCase()));
    }
    log(`${step}: document ${row.documentMs} ms; ${Object.entries(row.clients).map(([name, { delayMs }]) => `${name} ${delayMs} ms`).join(', ')}`);
  };
  /**
   * Blank rows follow the word: bash erases one row above its prompt whenever the terminal gets
   * wide enough to show a wrapped prompt on one row, as each hand-over from a phone does; four of
   * them erased the word behind three rows.
   *
   * Prints a word in every session of a worktree and looks for it in each client that shows the
   * worktree: in the terminal the client itself attached, and for a desktop also in the pixels.
   */
  const compareContent = async (step, key) => {
    const rows = [];
    const read = async (client, leafId) => (client instanceof Phone ? { text: await client.screenText() } : await client.paneContent(leafId));
    (report.content ??= []).push({ step, key, rows });
    for (const tab of (await document(key)).tabs) {
      for (const { leafId, backendSessionId } of leavesOf(tab.paneTree).filter((leaf) => leaf.backendSessionId)) {
        const number = ++printed;
        const word = `shown-${number}-everywhere`;
        const answer = await cluster.machines.get('a').daemonRpc({ type: 'write', sessionId: backendSessionId, data: Buffer.from(`printf 'shown-%s-everywhere\\n\\n\\n\\n\\n\\n\\n\\n\\n' ${number}\r`).toString('base64') });
        if (answer.type !== 'writeOk') throw new Error(`write to ${backendSessionId}: ${JSON.stringify(answer)}`);
        record('a', backendSessionId);
        const showing = [];
        // One after the other: a machine gives a terminal to one other device at a time, and the
        // next one has to take it over, as the client tells its person.
        for (const client of clients.filter((candidate) => candidate.shows === key && !candidate.offline)) {
          const since = Date.now();
          let last = {};
          let tookOver = false;
          const taking = takeOvers(client, leafId);
          try {
            if (client instanceof Phone) await client.openSession(backendSessionId);
            else await client.selectTab(tab.id);
            if (client instanceof Desktop && client.machine.role === 'b') record('b', client.sessionOf(leafId));
            await client.until(`the word ${word}`, async () => {
              await taking.react();
              tookOver = taking.presses.length > 0;
              last = await read(client, leafId);
              return last.text.includes(word) && (last.colors === undefined || last.colors > CURSOR_COLORS);
            }, CONTENT_LIMIT_MS);
            rows.push({ client: client.name, session: backendSessionId, ms: Date.now() - since, tookOver, colors: last.colors });
            if (!client.old) showing.push(client);
            // Taking a terminal over empties it on no other client either.
            for (const other of tookOver ? showing : []) {
              let seen = {};
              const row = { client: other.name, session: backendSessionId, after: client.name };
              rows.push(row);
              await other.until(`the word ${word} after ${client.name} took the terminal over`, async () => {
                seen = await read(other, leafId);
                return seen.text.includes(word);
              }, CONTENT_LIMIT_MS).then(({ elapsedMs }) => { row.ms = elapsedMs; }, async (error) => {
                Object.assign(row, { ms: null, ...seen });
                const text = `${step}: ${other.name} lost what session ${backendSessionId} of ${key} printed: ${error.message}; it shows ${JSON.stringify(seen)}`;
                log(`FAIL ${text}`);
                report.failures.push(text);
                await other.dump(`content-${number}-after-${client.name}`);
              });
            }
          } catch (error) {
            const what = `does not show what session ${backendSessionId} of ${key} printed: ${error.message}; it shows ${JSON.stringify(last)}`;
            // What a phone lists it has to show, whatever build the owner is of.
            if (judged(client) || (client instanceof Phone && (await client.sessions()).some((row) => row.sessionId === backendSessionId))) {
              log(`FAIL ${step}: ${client.name} ${what}`);
              report.failures.push(`${step}: ${client.name} ${what}`);
            } else inform(client, step, what);
            const row = { client: client.name, session: backendSessionId, ms: null, tookOver, ...last };
            rows.push(row);
            row.owner = await cluster.machines.get('a').daemonRpc({ type: 'attach', sessionId: backendSessionId });
            if (client instanceof Desktop) {
              row.pane = await client.paneState(leafId);
              row.daemon = await client.machine.daemonRpc({ type: 'attach', sessionId: client.sessionOf(leafId) });
            }
            await client.dump(`content-${number}`);
          }
        }
      }
    }
    if (rows.length === 0) {
      const text = `${step}: no content was compared in ${key}: ${(await document(key)).tabs.length} tabs, shown by ${clients.filter((client) => client.shows === key && !client.offline).length} clients`;
      log(`FAIL ${text}`);
      report.failures.push(text);
    }
    for (const client of clients.filter((candidate) => candidate.shows === key && !candidate.offline)) await client.screenshot(`content-${step.replace(/[^a-z0-9]+/gi, '-').toLowerCase()}-${key.replace(':', '-')}`);
    for (const client of clients.filter((candidate) => candidate instanceof Phone)) await client.record();
    log(`${step}: content of ${key}: ${rows.filter((row) => !row.after || row.ms === null).map((row) => `${row.client} ${row.ms} ms${row.tookOver ? ' taken over' : ''}${row.colors === undefined ? '' : ` ${row.colors} colors`}`).join(', ')}`);
    await compareLastPromptLines(step, key);
  };
  /**
   * The whole last prompt line of each terminal of a worktree: a phone takes the terminal, which
   * wraps a long prompt, and desktop B, which takes it back, shows what desktop A does.
   */
  const compareLastPromptLines = async (step, key) => {
    const [owner, paired] = ['a', 'b'].map((role) => clients.find((client) => client instanceof Desktop
      && client.machine.role === role && client.shows === key && !client.offline && judged(client)));
    if (!owner || !paired) return;
    const phone = clients.find((client) => client instanceof Phone && client.shows === key && !client.offline);
    for (const tab of (await document(key)).tabs) {
      for (const { leafId, backendSessionId } of leavesOf(tab.paneTree).filter((leaf) => leaf.backendSessionId)) {
        const row = { step, session: backendSessionId };
        (report.promptLines ??= []).push(row);
        let lines = [];
        let since = Date.now();
        try {
          await owner.selectTab(tab.id);
          await paired.selectTab(tab.id);
          if (phone) {
            await phone.openSession(backendSessionId);
            // The phone holds it once desktop B says so; until then it may have to ask more than once.
            await paired.until('the terminal lent to the phone', async () => {
              await phone.takeOver();
              return paired.find(`[data-leaf-id="${leafId}"] [data-testid="terminal-pane-overlay"] button`, 'Use here');
            }, CONTENT_LIMIT_MS);
            await phone.until('the prompt on the phone', async () => (await phone.screenText()).includes('#'), CONTENT_LIMIT_MS);
          }
          // The shell draws its prompt again once the take-over changed the size, and nothing announces it.
          await paired.until('prompt lines at rest', async () => {
            await paired.takeOver(leafId);
            const now = await Promise.all([owner, paired].map(async (client) => lastPromptLine((await client.paneContent(leafId)).text)));
            if (JSON.stringify(now) !== JSON.stringify(lines)) [lines, since] = [now, Date.now()];
            return now.every(Boolean) && Date.now() - since >= PROMPT_REST_MS;
          }, CONTENT_LIMIT_MS);
          Object.assign(row, { owner: lines[0], paired: lines[1] });
          if (lines[0] === lines[1]) continue;
          throw new Error(`desktop-a shows ${JSON.stringify(lines[0])}, desktop-b ${JSON.stringify(lines[1])}`);
        } catch (error) {
          report.failures.push(`${step}: last prompt line of session ${backendSessionId} of ${key}: ${error.message}`);
          log(`FAIL ${report.failures.at(-1)}`);
          await paired.screenshot(`prompt-${backendSessionId}`);
          await owner.screenshot(`prompt-${backendSessionId}`);
          await phone?.screenshot(`prompt-${backendSessionId}`);
        }
      }
    }
  };
  /**
   * Every client that shows a worktree reaches the last of the numbered lines a session printed, and
   * says that output is missing exactly when lines are: a desktop is read with its whole scrollback,
   * from the last line of `since` on, a phone on its screen.
   */
  const compareLines = async (step, key, { tab, leafId, sessionId, label, count, since = null }) => {
    for (const client of clients.filter((candidate) => candidate.shows === key && !candidate.offline)) {
      const started = Date.now();
      let text = '';
      const row = { step, client: client.name };
      // A second refusal is kept as the person sees it: it says who took the terminal back.
      const taking = takeOvers(client, leafId, async (count) => {
        if (count === 0) return;
        (row.refusedAgain ??= []).push({ ms: Date.now() - started, shows: client instanceof Phone ? await client.terminalState() : null });
        await client.screenshot(`refused-again-${label}-${count}`);
      });
      (report.lines ??= []).push(row);
      const fail = (what) => (client.old ? inform(client, step, what) : report.failures.push(`${step}: ${client.name} ${what}`));
      const numbers = () => [...text.matchAll(new RegExp(`^${label}-(\\d+)-`, 'gm'))].map((match) => Number(match[1]));
      try {
        if (client instanceof Phone) await client.openSession(sessionId);
        else await client.selectTab(tab);
        await client.until(`line ${count} of ${label}`, async () => {
          await taking.react();
          text = client instanceof Phone ? await client.screenText() : (await client.paneContent(leafId)).text;
          return numbers().at(-1) === count;
        }, 60_000);
        row.ms = Date.now() - started;
        if (client instanceof Desktop) ({ text, rereads: row.rereads } = await client.paneHistory(leafId));
      } catch (error) {
        fail(`${error.message}; it ends with ${JSON.stringify(text.trimEnd().slice(-300))}`);
        if (client instanceof Phone) row.shows = await client.terminalState().catch(String);
        log(`FAIL ${step}: ${client.name}: ${error.message}`);
        await client.dump(`error-lines-${label}`);
      }
      writeFileSync(path.join(evidence, `lines-${label}-${client.name}.txt`), text);
      await client.screenshot(`lines-${label}`);
      if (since) text = text.slice(Math.max(0, text.lastIndexOf(since)));
      const shown = numbers();
      // A shell draws its last lines again when it is told another size.
      const printed = [...new Set(shown)];
      const holes = printed.flatMap((value, index) => (index > 0 && value !== printed[index - 1] + 1 ? [[printed[index - 1], value]] : []));
      if (client instanceof Desktop && printed[0] !== 1) holes.unshift([0, printed[0] ?? null]);
      const notices = text.split(MISSED_OUTPUT).length - 1;
      Object.assign(row, { tookOver: taking.presses.length > 0, first: printed[0] ?? null, last: printed.at(-1) ?? null, shown: printed.length, twice: shown.length - printed.length, holes: holes.slice(0, 5), notices });
      log(`${step}: ${JSON.stringify(row)}`);
      if (holes.length > 0 && notices === 0) fail(`lacks lines ${JSON.stringify(holes.slice(0, 5))} and does not say so`);
      if (client instanceof Desktop && holes.length === 0 && notices > 0) fail(`has every line and says that some are missing`);
      if (row.twice > 0) fail(`shows ${row.twice} lines twice`);
    }
  };
  /** Notes, with its time, what a machine's daemon sends whoever shows a session; changes nothing. */
  const recorded = new Set();
  const record = (role, sessionId) => {
    if (!sessionId || recorded.has(`${role} ${sessionId}`)) return;
    recorded.add(`${role} ${sessionId}`);
    const socket = net.createConnection({ path: path.join(cluster.machines.get(role).layout.runtimeDir, 'daemon.sock') });
    let rest = '';
    socket.setEncoding('utf8');
    socket.on('data', (chunk) => {
      const lines = (rest + chunk).split('\n');
      rest = lines.pop();
      for (const line of lines) appendFileSync(path.join(evidence, 'streams.jsonl'), `{"at":${Date.now()},"role":"${role}","session":"${sessionId}","message":${line}}\n`);
    });
    // A daemon that restarts or a session that ends closes it; the next check records again.
    socket.on('error', (error) => log(`recording ${role} ${sessionId}: ${error.message}`));
    socket.on('close', () => recorded.delete(`${role} ${sessionId}`));
    socket.write(`${JSON.stringify({ type: 'attach', sessionId })}\n`);
    recordings.push(socket);
  };
  const recordings = [];
  /** A mixed pair agrees once the window regains focus after its last full pass. */
  const refocus = async () => {
    for (const { env } of clients.filter((client) => client instanceof Desktop)) {
      const window = (await x11(env, 'search', '--onlyvisible', '--name', '.')).trim().split('\n')[0];
      await x11(env, 'windowminimize', '--sync', window);
      await x11(env, 'windowactivate', '--sync', window);
    }
  };
  /**
   * Every client takes the session over again after each refusal, until `isOver`, at the pace of a
   * person: pressing without a pause only meets the relay's limit of attachments. A phone that
   * shows neither a line nor a card for longer than `blankLimitMs` leaves its person without a word.
   */
  const READING_MS = Number(options.pace);
  const contend = async (step, { leafId, sessionId }, isOver, blankLimitMs = 15_000) => Promise.all(clients.filter((client) => client.name !== 'desktop-a').map(async (client) => {
    if (client instanceof Phone) await client.openSession(sessionId);
    const row = { step, client: client.name, presses: 0, longestBlankMs: 0, longestUnreadyMs: 0 };
    (report.contention ??= []).push(row);
    const taking = takeOvers(client, leafId);
    let refusedSince = null;
    let blankSince = null;
    let unreadySince = null;
    let isNoted = false;
    while (!isOver() || (unreadySince !== null && Date.now() - unreadySince < 60_000)) {
      try {
        refusedSince = await client.offersTakeOver(leafId) ? refusedSince ?? Date.now() : null;
        if (refusedSince === null || Date.now() - refusedSince >= READING_MS) await taking.react();
      } catch (error) { (row.errors ??= []).push(error.message.slice(0, 200)); }
      if (client instanceof Phone) {
        const shows = await client.terminalState();
        const now = Date.now();
        const isReady = shows.lines > 0 && shows.card === null;
        unreadySince = isReady ? null : unreadySince ?? now;
        blankSince = shows.lines > 0 || shows.card !== null ? null : blankSince ?? now;
        if (unreadySince !== null) row.longestUnreadyMs = Math.max(row.longestUnreadyMs, now - unreadySince);
        if (blankSince !== null && now - blankSince > row.longestBlankMs) Object.assign(row, { longestBlankMs: now - blankSince, blankShows: shows });
        if (!isNoted && blankSince !== null && now - blankSince > blankLimitMs) {
          isNoted = true;
          report.failures.push(`${step}: ${client.name} shows neither a line nor a card for ${now - blankSince} ms: ${JSON.stringify(shows)}`);
          log(`FAIL ${report.failures.at(-1)}`);
          log(`${client.name} holds ${JSON.stringify(await client.terminalInternals().catch(String))}`);
          if (shows.label === 'Live') {
            // New output and a press of Enter tell a silent connection from a page that drops what it gets.
            await cluster.machines.get('a').daemonRpc({ type: 'write', sessionId, data: Buffer.from('echo still-there\r').toString('base64') });
            await client.press('enter');
            await new Promise((resolve) => setTimeout(resolve, 5_000));
            log(`${client.name} holds after new output ${JSON.stringify(await client.terminalInternals().catch(String))}`);
            report.emptyLive = true;
          }
          await client.dump(`error-blank-${step.replaceAll(' ', '-')}`);
        }
      }
    }
    row.presses = taking.presses.length;
    log(`${step}: ${JSON.stringify(row)}`);
  }));
  const open = async (client, key) => {
    const since = Date.now();
    await client.openWorktree(worktrees[key]);
    client.shows = key;
    // A person acts on a desktop once its tabs are there, and it opens a terminal in an empty
    // worktree by itself; a list that stays different fails the step.
    if (client instanceof Desktop) await waitUntil(async () => (await client.tabs()).length > 0 && (await differencesOf(client, key)).length === 0, { timeoutMs: PAIRED_LIMIT_MS, label: 'list' }).catch(() => log(`${client.name} shows another list ${PAIRED_LIMIT_MS} ms after it opened ${key}`));
    (report.opened ??= []).push({ client: client.name, key, ms: Date.now() - since });
  };

  let worktrees = {};
  let printed = 0;
  /** Names the tabs or sessions `ids` belong to as closed by the run, with all that is in those tabs. */
  const closing = async (...ids) => {
    for (const tab of Object.values(await documents()).flatMap(documentTabs)) {
      if ([tab.id, ...tab.sessions].some((id) => ids.includes(id))) for (const id of [tab.id, ...tab.sessions]) closed.add(id);
    }
  };
  /** An older build keeps a given name to itself, and an old owner drops the name it is sent. */
  const isNamed = (by, key, id, name) => (docs) => by.old || options['old-machine'] === 'a' || documentTabs(docs[key]).some((tab) => tab.id === id && tab.givenName === name);
  /** Notes every revision of every document as it appears: evidence for whatever a step finds. */
  const watchDocuments = async () => {
    const last = {};
    while (!stopping) {
      for (const [key, layout] of Object.entries(await documents().catch(() => ({})))) {
        const text = JSON.stringify(layout);
        if (last[key] === text) continue;
        last[key] = text;
        appendFileSync(path.join(evidence, 'documents.jsonl'), `${JSON.stringify({ at: new Date().toISOString(), layout })}\n`);
      }
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
  };
  /**
   * A second profile on machine A whose saved state holds a browser tab in worktree 4 that no
   * document names, as after a crash before the app could share it.
   */
  const profileWithSavedTab = (machine, places) => {
    const root = path.join(machine.layout.root, 'profile-c');
    const env = { FERRYX_SESSION_DIR: path.join(root, 'sessions'), XDG_CONFIG_HOME: path.join(root, 'config'), XDG_CACHE_HOME: path.join(root, 'cache'), XDG_DATA_HOME: path.join(root, 'share') };
    for (const directory of Object.values(env)) mkdirSync(directory, { recursive: true, mode: 0o700 });
    const state = JSON.parse(readFileSync(path.join(machine.layout.sessionDir, 'session_state.json'), 'utf8'));
    const saved = Object.values(state.workspaces).find((workspace) => workspace.repoRoot === machine.project);
    const tabId = 'tab-saved-by-c';
    saved.worktreeLayouts = { ...saved.worktreeLayouts, [places['wt:fourth'].path]: {
      splitMode: 'none', primaryTabId: tabId, secondaryTabId: null, activeTabId: tabId, tabGroups: [], tabGroupLayout: null, focusedGroupId: null,
      tabs: [{ id: tabId, kind: 'browser', label: 'Saved page', pinned: false, browser: { browserId: 'browser-saved-by-c', url: `${cluster.accountOrigin}/icon-192.png` } }],
    } };
    writeFileSync(path.join(env.FERRYX_SESSION_DIR, 'session_state.json'), JSON.stringify(state));
    return { env, tabId };
  };
  try {
    // ---- stage: one desktop and one phone page read the same list ----------------------------
    const a = await machineOf('a');
    const desktopA = await desktopOf(a, 'desktop-a', { firstRun: true });
    await desktopA.signIn(cluster.accountOrigin, EMAIL, approve);
    const catalog = await a.daemonRpc({ type: 'listCatalogProjects' });
    const project = catalog.projects.find((candidate) => candidate.repoRoot === a.project);
    if (!project) throw new Error(`the desktop registered no project: ${JSON.stringify(catalog)}`);
    workspaceId = project.workspaceId;
    for (const slug of SLUGS) {
      const created = await a.daemonRpc({ type: 'createWorktree', workspaceId, worktree: { wsId: workspaceId, slug }, baseRef: 'main' });
      if (created.type === 'error') throw new Error(`createWorktree ${slug}: ${JSON.stringify(created)}`);
    }
    worktrees = { main: { path: a.project }, ...Object.fromEntries(SLUGS.map((slug) => [`wt:${slug}`, { path: path.join(a.project, '.ferryx-worktrees', workspaceId, slug) }])) };
    report.workspaceId = workspaceId;
    log(`rows of desktop A: ${JSON.stringify(await desktopA.worktrees())}`);
    desktopA.shows = 'main';

    mkdirSync(phones.env.HOME, { recursive: true });
    mkdirSync(phones.env.XDG_RUNTIME_DIR, { recursive: true, mode: 0o700 });
    await display('phones', phones.env);
    if (options.until === 'phones') {
      // The account server sends five sign-in mails an hour: later phones start with the sign-in of
      // the one before, in a browser that holds nothing else.
      let signedIn = null;
      for (let round = 1; round <= Number(options.rounds); round += 1) {
        const since = Date.now();
        const phone = await phoneOf(`phone-start-${round}`, signedIn);
        await phone.home();
        await phone.record();
        const record = readFileSync(path.join(evidence, `page-${phone.name}.log`), 'utf8');
        const row = { client: phone.name, ms: Date.now() - since, failedLoads: record.split('Account machine list failed').length - 1 };
        (report.starts ??= []).push(row);
        log(`${row.client} lists the worktrees after ${row.ms} ms`);
        if (round > 3) signedIn = await phone.signInState();
        await phone.call('DELETE', '');
        clients.splice(clients.indexOf(phone), 1);
      }
      return;
    }
    const phone1 = await phoneOf('phone-1');
    const listed = async (client) => { const rows = await client.worktrees(); return Object.values(worktrees).every(({ path: wanted }) => rows.some((row) => row.path === wanted)); };
    await phone1.until('the worktrees', () => listed(phone1));
    log(`rows of phone 1: ${JSON.stringify(await phone1.worktrees())}`);
    watchDocuments();
    // A phone that opens a worktree without a session starts one there.
    let since = Date.now();
    await open(phone1, 'main');
    // The daemon of 2026.1229.1 and before puts a session a phone starts in no document.
    const isShared = options['old-machine'] !== 'a' || !options['old-commit'] || await waitUntil(async () => (await document('main')).tabs.length === 1, { timeoutMs: 20_000, label: 'the tab of the phone' }).then(() => true, () => false);
    if (isShared) await compare('gate: phone 1 opens the project', since, (docs) => docs.main.tabs.length === 1);
    else inform(phone1, 'gate', 'started a session that the old owner puts in no document');
    const first = await desktopA.newTab('terminal');
    since = desktopA.tappedAt;
    await compare('gate: desktop A opens a tab', since, (docs) => docs.main.tabs.some((tab) => tab.id === first));
    await desktopA.renameTab(first, 'alpha');
    namesOfA.set(first, 'alpha');
    since = desktopA.tappedAt;
    await compare('gate: desktop A names a tab', Date.now(), isNamed(desktopA, 'main', first, 'alpha'));
    await compareContent('gate', 'main');
    report.nativeCalls = await phone1.nativeCalls();
    if (options.until === 'gate') return;

    // ---- stage: both desktops, paired -------------------------------------------------------
    const b = await machineOf('b');
    await cluster.pairMachines('b', 'a');
    await cluster.pairMachines('a', 'b');
    const desktopB = await desktopOf(b, 'desktop-b', { firstRun: true });
    await desktopB.signIn(cluster.accountOrigin, EMAIL, approve);
    log(`rows of desktop B: ${JSON.stringify(await desktopB.worktrees())}`);
    await desktopB.addPairedProject(a.project);
    await desktopB.until('the project of machine a', () => listed(desktopB), 60_000);
    await open(desktopB, 'main');
    const phone2 = await phoneOf('phone-2');
    await open(phone2, 'main');
    const second = await desktopB.newTab('terminal');
    since = desktopB.tappedAt;
    await compare('paired: desktop B opens a tab', since, (docs) => docs.main.tabs.some((tab) => tab.id === second));
    await compareContent('paired', 'main');
    if (options.lose) {
      // Behind everyone's back: the comparison has to call it lost.
      const layout = await document('main');
      const [session] = documentTabs(layout).find((tab) => tab.id === second).sessions;
      const answer = await a.daemonRpc(options.lose === 'session' ? { type: 'close', sessionId: session }
        : { type: 'layoutPut', workspaceId, worktreeKey: 'main', baseRevision: layout.revision, baseStartId: layout.startId, tabs: layout.tabs.filter((tab) => tab.id !== second) });
      if (!['closeOk', 'layoutOk'].includes(answer.type)) throw new Error(`lose ${options.lose}: ${JSON.stringify(answer)}`);
      await compare(`fault: ${options.lose} lost`, Date.now(), () => true);
      return;
    }
    if (options.until === 'paired') return;
    if (['outages', 'handover', 'contention'].includes(options.until)) {
      await Promise.all([desktopA, desktopB, phone1, phone2].map((client) => open(client, 'main')));
      const [tab] = (await document('main')).tabs;
      const [{ leafId, backendSessionId: sessionId }] = leavesOf(tab.paneTree);
      const print = async (script, id = sessionId) => {
        const answer = await a.daemonRpc({ type: 'write', sessionId: id, data: Buffer.from(`${script}\r`).toString('base64') });
        if (answer.type !== 'writeOk') throw new Error(`write to ${id}: ${JSON.stringify(answer)}`);
      };
      const lines = { tab: tab.id, leafId, sessionId };
      const ownerHas = async (word, id = sessionId) => waitUntil(async () => {
        const { data, history } = await a.daemonRpc({ type: 'attach', sessionId: id });
        return Buffer.from(history ?? data ?? '', 'base64').includes(word);
      }, { timeoutMs: 120_000, label: `${word} at the owner` });
      for (const [label, count] of options.until === 'outages' ? [['small', 400], ['large', 30_000]] : []) {
        await compareLines(`before the ${label} cut`, 'main', { ...lines, label: `start${label}`, count: (await print(`seq -f 'start${label}-%g-line' 50`), 50) });
        await desktopB.selectTab(tab.id);
        await desktopB.takeOver();
        gate.cut(b.layout.root);
        await waitUntil(async () => (await b.daemonRpc({ type: 'pairedHostList' })).hosts.every((host) => host.online !== true), { timeoutMs: 60_000, label: 'machine b offline' });
        await print(`seq -f '${label}-%g-line' ${count}`);
        await ownerHas(`${label}-${count}-`);
        gate.restore();
        await compareLines(`after the ${label} cut`, 'main', { ...lines, label, count, since: `start${label}-50-line` });
      }
      if (options.until === 'outages') return;
      // The daemon hands over while the session prints, each time to another successor.
      const sessionsOf = async () => (await a.daemonRpc({ type: 'listSessions' })).sessions.toSorted();
      const before = await sessionsOf();
      // An old daemon starts a shell of no project for the first phone that reads it. After the first
      // update its directory is moved into the project: that must not make it one of the project's.
      // (Moved before, the old daemon itself files it under the project and hands it over like that.)
      const described = await Promise.all(before.map((id) => a.daemonRpc({ type: 'describeSession', sessionId: id })));
      const ownerless = described.map(({ session }) => session).filter((session) => !session.workspaceId).map((session) => session.sessionId);
      if (options['old-machine'] === 'a' && ownerless.length === 0) report.failures.push('the old daemon started no shell of no project: this run does not cover one');
      const checkOwnerless = async (round) => {
        for (const id of ownerless) {
          // The word is not in the command, which the shell shows as well.
          await print(`cd '${a.project}' && echo "alive-$((${round} + 1000))-${'${PWD##*/}'}"`, id);
          await ownerHas(`alive-${round + 1000}-${path.basename(a.project)}`, id);
          const { session } = await a.daemonRpc({ type: 'describeSession', sessionId: id });
          if (session.workspaceId) report.failures.push(`handover ${round}: the shell ${id} of no project now belongs to ${session.workspaceId}`);
          for (const [key, { tabs }] of Object.entries(await documents())) {
            if (JSON.stringify(tabs).includes(id)) report.failures.push(`handover ${round}: the shell ${id} of no project got a tab in ${key}`);
          }
        }
        log(`handover ${round}: ${ownerless.length} shells of no project are alive`);
      };
      // A daemon refuses to hand over to the generation it runs, which is the hash of its program:
      // each round is an upgrade to a program that has one byte more, which no one reads.
      const programs = new Map(plan.successors.map(({ name, cli }) => {
        const directory = path.join(plan.runDir, 'successor', name);
        cpSync(path.dirname(cli), directory, { recursive: true, filter: (source) => !source.endsWith('/phone') });
        return [name, path.join(directory, path.basename(cli))];
      }));
      for (let round = 1; round <= Number(options.rounds); round += 1) {
        await print(`seq -f 'start${round}-%g-line' 50; for i in $(seq 600); do echo handover${round}-$i-line; sleep 0.02; done`);
        const { name: build } = plan.successors[(round - 1) % plan.successors.length];
        const successor = programs.get(build);
        appendFileSync(successor, '\n');
        const since = Date.now();
        const restart = Bun.spawn([successor, 'service', 'restart'], { env: a.env, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
        let contentionEnds = Infinity;
        // The clients go on for a while after the successor took over, when their connections return.
        void restart.exited.then(() => { contentionEnds = Date.now() + 8_000; });
        const contention = options.until === 'contention' ? contend(`contention ${round}`, lines, () => Date.now() > contentionEnds) : null;
        const [out, error, code] = await Promise.all([new Response(restart.stdout).text(), new Response(restart.stderr).text(), restart.exited, contention]);
        const row = { round, build, code, ms: Date.now() - since, out: out.trim(), error: error.trim() };
        (report.handovers ??= []).push(row);
        // What grows from round to round, if anything does.
        row.memory = (await command(['ps', '-eo', 'rss=,comm=', '--sort=-rss'])).split('\n').slice(0, 8).map((line) => line.trim());
        row.available = readFileSync('/proc/meminfo', 'utf8').match(/^MemAvailable:\s+(.*)$/m)[1];
        log(`handover ${round}: ${JSON.stringify(row)}`);
        const pid = Number(out.match(/pid (\d+) -> \d+/)?.[1]);
        if (report.emptyLive) throw new Error('a phone says Live and shows nothing');
        if (code !== 0 || !pid) throw new Error(`handover ${round} failed: ${row.out} ${row.error}`);
        if (/deferred/.test(error)) report.failures.push(`handover ${round} had to wait: ${row.error}`);
        await waitUntil(() => !processesOf(a.layout.root).includes(pid), { timeoutMs: 60_000, label: `the daemon before handover ${round} gone` });
        await compareLines(`after handover ${round}`, 'main', { ...lines, label: `handover${round}`, count: 600, since: `start${round}-50-line` });
        const after = await sessionsOf();
        if (JSON.stringify(after) !== JSON.stringify(before)) report.failures.push(`handover ${round}: sessions ${JSON.stringify(before)} became ${JSON.stringify(after)}`);
        await checkOwnerless(round);
      }
      await compareContent('after the handovers', 'main');
      await checkOwnerless(Number(options.rounds));
      return;
    }
    if (options.until === 'takeovers') {
      await open(desktopB, 'wt:third');
      const [{ id: split }] = await desktopB.tabs();
      await desktopB.splitTab(split);
      for (let round = 1; round <= Number(options.rounds); round += 1) {
        for (const key of ['wt:third', 'main']) {
          await Promise.all([desktopA, desktopB, phone1, phone2].map((client) => open(client, key)));
          await compareContent(`round ${round}`, key);
        }
      }
      return;
    }
    if (options.cut === 'b') gate.cut(b.layout.root);

    // ---- the seven steps --------------------------------------------------------------------
    const has = (key, id) => (docs) => docs[key].tabs.some((tab) => tab.id === id);
    const session = (docs, key) => documentTabs(docs[key]).flatMap((tab) => tab.sessions);

    await open(phone1, 'wt:second');
    since = phone1.tappedAt;
    await compare('step 1: phone 1 opens a session in worktree 2', since, (docs) => session(docs, 'wt:second').length === 1);
    if (options.cut) return;
    const [opened] = session(await documents(), 'wt:second');
    await compareContent('step 1', 'wt:second');

    await open(desktopB, 'wt:third');
    const [{ id: kept }] = await desktopB.tabs();
    await waitUntil(async () => has('wt:third', kept)(await documents()), { timeoutMs: changeLimitMs, label: 'the tab of desktop B in worktree 3' });
    await open(phone2, 'wt:third');
    await desktopB.splitTab(kept);
    since = desktopB.tappedAt;
    await compare('step 2: desktop B opens and splits a tab in worktree 3', since, (docs) => documentTabs(docs['wt:third']).find((tab) => tab.id === kept)?.sessions.length === 2);

    await compareContent('step 2', 'wt:third');

    await closing(opened);
    since = await desktopA.killSession(opened);
    await compare('step 3: desktop A closes the session of step 1 through System Resources', since, (docs) => docs['wt:second'].tabs.length === 0);

    // The emptied worktree has nothing to look at any more.
    await open(phone1, 'main');
    await compareContent('step 3', 'main');
    await compareContent('step 3', 'wt:third');

    // Step 4 needs a browser tab, a terminal, and two tabs to rename in the same worktree.
    const doomed = await desktopB.newTab('terminal');
    const renamedByA = await desktopB.newTab('terminal');
    const browser = await desktopB.newTab('browser');
    since = desktopB.tappedAt;
    await compare('step 4: desktop B prepares four tabs in worktree 3', since, has('wt:third', browser));
    await open(desktopA, 'wt:third');
    gate.cut(b.layout.root);
    await waitUntil(async () => (await b.daemonRpc({ type: 'pairedHostList' })).hosts.every((host) => host.online !== true), { timeoutMs: 60_000, label: 'machine b offline' });
    desktopB.offline = true;
    await closing(browser, doomed);
    await desktopB.closeTab(browser);
    await desktopB.closeTab(doomed);
    await desktopB.until('two tabs closed', async () => (await desktopB.tabs()).length === 2);
    // The window closes right after the rename: that edit has to survive as well.
    await desktopB.renameTab(kept, 'named by B');
    namesOfB.set(kept, 'named by B');
    await quit(desktopB);
    if (desktopA.old && !(await desktopA.tabs()).some((tab) => tab.id === renamedByA)) inform(desktopA, 'step 4', `does not list the tab ${renamedByA} it was to name`);
    else {
      await desktopA.renameTab(renamedByA, 'named by A');
      since = desktopA.tappedAt;
    }
    await compare('step 4: desktop A renames a tab while desktop B is away', since, isNamed(desktopA, 'wt:third', renamedByA, 'named by A'));
    let desktopB2 = await restart(desktopB);
    await desktopB2.dump('step-4-restarted-offline');
    // The limit is for a connected desktop: it counts once the project's worktrees are back.
    const restored = Date.now();
    gate.restore();
    const returnLimit = RETURN_LIMIT_MS + (options['old-machine'] === 'b' ? OLD_REDIAL_MS : 0);
    const online = desktopA.old ? null : desktopA.until('machine B no longer called offline', async () => !(await desktopA.callsOffline()), 2 * returnLimit)
      .then(() => { report.returnMs = Date.now() - restored; }, (error) => { report.returnMs = null; log(error.message); });
    const projectBack = () => waitUntil(async () => {
      const row = (await desktopB2.worktrees()).find((candidate) => candidate.path === worktrees['wt:third'].path);
      if (row) desktopB2.shows = keys.find((key) => row.open && key === 'wt:third') ?? null;
      return Boolean(row);
    }, { timeoutMs: 60_000, label: 'the project on desktop B after the connection returned' });
    await projectBack().catch(async (error) => {
      // The later steps still need the desktop, so it starts once more.
      if (desktopB2.old) inform(desktopB2, 'step 4', error.message);
      else {
        log(`FAIL step 4: ${error.message}`);
        report.failures.push(`step 4: ${error.message}`);
      }
      await desktopB2.dump('step-4-project-stays-away');
      await quit(desktopB2);
      desktopB2 = await restart(desktopB2);
      await projectBack();
    });
    since = Date.now();
    report.reconnectMs = since - restored;
    log(`desktop B lists the project again after ${report.reconnectMs} ms`);
    await compare('step 4: desktop B returns', since, (docs) => {
      const tabs = documentTabs(docs['wt:third']);
      return (desktopB2.old || tabs.length === 2) && tabs.some((tab) => tab.id === kept) && tabs.some((tab) => tab.id === renamedByA) && isNamed(desktopA, 'wt:third', renamedByA, 'named by A')(docs);
      // What B did offline arrives over its link first: each other client has its own limit after that.
    }, { fromDocument: true });
    const left = documentTabs(await document('wt:third')).filter((tab) => [browser, doomed].includes(tab.id));
    if (left.length > 0) inform(desktopB2, 'step 4', `did not pass on that it closed ${left.map((tab) => tab.id).join(', ')} while offline`);
    // Checked apart from the rest, so that losing it hides no other difference.
    if (documentTabs(await document('wt:third')).find((tab) => tab.id === kept)?.givenName !== 'named by B') {
      const text = 'the name desktop B gave right before its window closed is lost';
      if (desktopB2.old || desktopA.old) inform(desktopB2, 'step 4', desktopB2.old ? text : 'keeps the name it gave: the old owner has no field for it');
      else {
        log(`FAIL step 4: ${text}`);
        report.failures.push(`step 4: ${text}`);
      }
    }
    await online;
    if (!desktopA.old) log(`desktop A calls machine B online again after ${report.returnMs} ms`);
    if (!desktopA.old && !(report.returnMs <= returnLimit && report.returnMs !== null)) report.failures.push(`step 4: desktop A calls machine B offline ${report.returnMs ?? `more than ${2 * returnLimit}`} ms after it returned`);
    if (desktopA.old) {
      // The name the old desktop could not give.
      await desktopB2.renameTab(renamedByA, 'named by A');
      namesOfB.set(renamedByA, 'named by A');
      await compare('step 4: desktop B names the tab desktop A was to name', desktopB2.tappedAt, isNamed(desktopB2, 'wt:third', renamedByA, 'named by A'));
    }
    await compareContent('step 4', 'wt:third');

    await open(phone1, 'wt:fourth');
    await waitUntil(async () => session(await documents(), 'wt:fourth').length === 1, { timeoutMs: changeLimitMs, label: 'the session of the phone in worktree 4' });
    const [openedByPhone] = session(await documents(), 'wt:fourth');
    await phone1.openSession(openedByPhone);
    await phone1.until('prompt', async () => (await phone1.screenText()).includes('#'));
    await compareContent('step 5', 'wt:fourth');
    // Not by typing `exit`: a shell that ends by itself keeps its tab on every device, and a phone
    // has no control that closes one.
    await closing(openedByPhone);
    since = await desktopA.killSession(openedByPhone);
    await compare('step 5: the session phone 1 opened in worktree 4 is closed', since, (docs) => docs['wt:fourth'].tabs.length === 0 && docs['wt:fourth'].revision > 0);
    const profile = profileWithSavedTab(a, worktrees);
    since = Date.now();
    const desktopC = await desktopOf(a, 'desktop-c', { profile: profile.env });
    since = Date.now();
    await open(desktopC, 'main');
    await compare('step 5: a second desktop profile brings its saved tab', since, (docs) => desktopC.old || has('wt:fourth', profile.tabId)(docs));
    await quit(desktopC);

    await open(phone2, 'main');
    await open(desktopB2, 'main');
    const [typedTab] = documentTabs(await document('main')).filter((tab) => tab.id === second);
    const control = async (desktop) => {
      await desktop.selectTab(second);
      await desktop.until('control of the terminal', async () => !(await desktop.takeOver()) && (await desktop.paneContent(leavesOf((await document('main')).tabs.find((tab) => tab.id === second).paneTree)[0].leafId)).text.trim() !== '');
      await desktop.click(`[data-leaf-id][data-tab-id="${second}"]`);
      return desktop;
    };
    const typist = await control(desktopB2).catch(async (error) => {
      if (!desktopB2.old) throw error;
      inform(desktopB2, 'step 6', error.message);
      await open(desktopA, 'main');
      return control(desktopA);
    });
    // Short enough for one row of the phone.
    const words = 'typed-on-b';
    since = Date.now();
    await x11(typist.env, 'type', '--delay', '20', `echo ${words}\n`);
    // The phone takes the terminal from desktop B and reads what was typed there.
    await phone2.openSession(typedTab.sessions[0]);
    const { elapsedMs } = await phone2.until(`the text ${words}`, async () => !(await phone2.takeOver()) && (await phone2.screenText()).split(words).length > 2, 15_000);
    await compare('step 6: text typed on desktop B shows on phone 2', since, (docs) => session(docs, 'main').includes(typedTab.sessions[0]));
    report.steps.at(-1).textMs = elapsedMs;

    // Two devices open an empty worktree at the same moment.
    since = Date.now();
    await Promise.all([open(phone1, 'wt:fifth'), open(desktopA, 'wt:fifth')]);
    await compare('also: phone 1 and desktop A open an empty worktree at once', since, (docs) => session(docs, 'wt:fifth').length > 0);
    await compareContent('at once', 'wt:fifth');

    for (const key of keys) {
      if (mixed) {
        // What an old desktop opens in an empty worktree is in no document; a tab of the new one is.
        await open(desktopA.old ? desktopB2 : desktopA, key);
        await waitUntil(async () => documentTabs(await document(key)).length > 0, { timeoutMs: 30_000, label: `a tab of the new desktop in ${key}` });
      }
      await Promise.all([desktopA, desktopB2, phone1, phone2].map((client) => open(client, key)));
      await compare(`step 7: every client opens ${key}`, since = Date.now(), (docs) => session(docs, key).length > 0);
      await compareContent('step 7', key);
    }
    if (!desktopA.old && await desktopA.callsOffline()) report.failures.push(`step 7: desktop A calls machine B offline ${Date.now() - restored} ms after it returned`);

    // An older build is promised no more than that nothing is lost, which the steps above ask of it.
    if (mixed) return;
    // Moving a pane, reordering and pinning; a phone lists its sessions and offers none of the three.
    const key = 'wt:third';
    await Promise.all([desktopA, desktopB2, phone1, phone2].map((client) => open(client, key)));
    const tabsNow = async () => (await document(key)).tabs;
    const split = (await tabsNow()).find((tab) => leavesOf(tab.paneTree).length === 2);
    const [{ sessions: panes }] = documentTabs({ tabs: [split] });
    const sessionsIn = (docs, id) => documentTabs(docs[key]).find((tab) => tab.id === id)?.sessions ?? [];

    await desktopA.selectTab(split.id);
    const detached = await desktopA.detachPane();
    await compare('step 8: desktop A moves a pane into a tab of its own', desktopA.tappedAt, (docs) => sessionsIn(docs, split.id).length === 1 && sessionsIn(docs, detached).length === 1);
    await desktopB2.selectTab(split.id);
    const [staying] = leavesOf((await tabsNow()).find((tab) => tab.id === split.id).paneTree);
    // The tab goes with the move; its session does not.
    closed.add(detached);
    await desktopB2.dragTab(detached, `[data-testid="pane-leaf"][data-leaf-id="${staying.leafId}"]`, 0.93);
    await compare('step 8: desktop B moves that pane back beside the other', desktopB2.tappedAt, (docs) => !has(key, detached)(docs) && panes.every((id) => sessionsIn(docs, split.id).includes(id)));

    // The first tab to the end by desktop A, then the last one to the front by desktop B.
    for (const [desktop, name, from, to] of [[desktopA, 'A', 0, -1], [desktopB2, 'B', -1, 0]]) {
      const before = (await desktop.tabs()).map((tab) => tab.id);
      await desktop.dragTab(before.at(from), `[role="tab"][data-tab-dnd-id="${before.at(to)}"]`, 0.5);
      const { value: order } = await desktop.until('another order of the tabs', async () => {
        const now = JSON.stringify((await desktop.tabs()).map((tab) => tab.id));
        return now !== JSON.stringify(before) && now;
      });
      await compare(`step 9: desktop ${name} reorders the tabs`, desktop.tappedAt, (docs) => JSON.stringify(docs[key].tabs.map((tab) => tab.id)) === order);
    }

    for (const [desktop, name] of [[desktopA, 'A'], [desktopB2, 'B']]) {
      const { id } = (await tabsNow()).find((tab) => !tab.pinned);
      await desktop.pinTab(id);
      await compare(`step 10: desktop ${name} pins a tab`, desktop.tappedAt, (docs) => docs[key].tabs.some((tab) => tab.id === id && tab.pinned));
    }
    await compareContent('after steps 8 to 10', key);
  } catch (error) {
    for (const client of clients) await client.dump('error');
    // What each desktop had saved and which machines its daemon saw, to tell the app from the network.
    for (const { name, sessionDir, machine } of clients.filter((client) => client instanceof Desktop)) {
      const saved = path.join(sessionDir, 'session_state.json');
      if (existsSync(saved)) copyFileSync(saved, path.join(evidence, `error-${name}-saved.json`));
      writeFileSync(path.join(evidence, `error-${name}-machines.json`), JSON.stringify(await machine.daemonRpc({ type: 'pairedHostList' }).catch(String), null, 2));
    }
    throw error;
  } finally {
    stopping = true;
    for (const socket of recordings) socket.destroy();
    for (const client of clients) await client.close().catch(() => {});
    for (const { name, env } of clients.filter((client) => client instanceof Desktop)) {
      if (!existsSync(env.TMPDIR)) continue;
      for (const file of readdirSync(env.TMPDIR).filter((entry) => entry.startsWith('ferryx-switch-debug'))) {
        copyFileSync(path.join(env.TMPDIR, file), path.join(evidence, 'logs', `${name}-${file}`));
      }
      rmSync(env.TMPDIR, { recursive: true, force: true });
    }
    for (const [role, { layout }] of cluster.machines) {
      // Where the stand-in for the service manager keeps the output of each successor.
      const units = path.join(layout.root, 'xdg/systemd/units');
      const successors = existsSync(units) ? readdirSync(units).filter((name) => name.endsWith('.log')).map((name) => path.join(units, name)) : [];
      for (const file of [layout.daemonLog, path.join(layout.dataDir, 'logs', 'daemon.log'), ...successors]) {
        if (existsSync(file)) copyFileSync(file, path.join(evidence, 'logs', `${role}-${path.basename(file)}`));
      }
    }
  }
}
