// iPhone lane of the F3 acceptance run: Safari on the owner's real iPhone, driven through an
// Appium XCUITest session by the existing producer's seam (herdr-reference-device.mjs
// bindIosDevice: driver status, session and device provenance are read, never invented). Every
// action is a real touch from the accessibility tree or the page rect; page state is only READ.
//
// Page reads need a page-script route, which raw WebDriverAgent does not have (no
// `execute/sync`). They go through Safari's WEBVIEW context of the Appium session
// (seams.webPageChannel); touches, source and screenshots run in NATIVE_APP. A driver without a
// web context blocks the lane (WEB_CONTEXT_UNSUPPORTED), never a fabricated read.
//
// Phone alerts are not part of this lane: they reach only the installed app, through APNs, and
// Safari has none.
import { join } from 'node:path';
import { bindIosDevice } from '../herdr-reference-device.mjs';
import { LaneBlocked, StepFailed, markNotRun, runStep, until, within } from './steps.mjs';
import { scenariosForLane } from './contract.mjs';
import { decisionOption, dragInto, namesNonce, pageToScreen, webPageChannel, webViewFrame } from './seams.mjs';

// Read-only page probe: the decision cards, their buttons and rects, the Stop buttons and the
// visual viewport. `pane` is the area an element can show in (its scrolling ancestors within the
// visual viewport), `visible` the part of its rect inside that area. The gesture area is
// that viewport minus a fixed 44 pt top (status bar) and 34 pt bottom (home indicator); no CSS
// safe-area variable is read.
const PANEL_EXPR = `(() => {
  const rect = (el) => { const r = el.getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height, bottom: r.bottom, right: r.right }; };
  const vv = window.visualViewport;
  const box = (l, t, r, b) => ({ x: l, y: t, w: Math.max(0, r - l), h: Math.max(0, b - t), bottom: b, right: r });
  const clip = (a, b) => box(Math.max(a.x, b.x), Math.max(a.y, b.y), Math.min(a.right, b.right), Math.min(a.bottom, b.bottom));
  const place = (el) => {
    const top = vv ? vv.offsetTop : 0; const left = vv ? vv.offsetLeft : 0;
    let pane = box(left, top, left + (vv ? vv.width : innerWidth), top + (vv ? vv.height : innerHeight));
    for (let p = el.parentElement; p; p = p.parentElement) if (getComputedStyle(p).overflowY !== 'visible') pane = clip(pane, rect(p));
    return { rect: rect(el), pane, visible: clip(rect(el), pane) };
  };
  const cards = [...document.querySelectorAll('[data-testid="decision-card"]')].map((card) => ({
    label: card.getAttribute('aria-label'), ...place(card), text: (card.innerText || '').slice(0, 2000),
    buttons: [...card.querySelectorAll('button[data-primary]')].map((b) => ({ text: b.innerText.trim(), disabled: b.disabled, ...place(b) })),
  }));
  const stops = [...document.querySelectorAll('[data-testid="handling-row"] button[aria-label^="Stop "]')].map((b) => ({ label: b.getAttribute('aria-label'), ...place(b) }));
  return { url: location.href, home: !!document.querySelector('[data-testid="phone-supervisor-home"]'), cards, stops,
    viewport: { w: innerWidth, h: innerHeight, vvTop: vv ? vv.offsetTop : 0, vvLeft: vv ? vv.offsetLeft : 0, vvH: vv ? vv.height : innerHeight, scale: vv ? vv.scale : 1 }, at: Date.now() };
})()`;
const RECT_EXPR = (selector) => `(() => { const el = document.querySelector('${selector}'); if (!el) return null;
  const r = el.getBoundingClientRect(); const vv = window.visualViewport;
  return { rect: { x: r.x, y: r.y, w: r.width, h: r.height }, viewport: { vvTop: vv ? vv.offsetTop : 0, vvLeft: vv ? vv.offsetLeft : 0, scale: vv ? vv.scale : 1 } }; })()`;
const TOP_PT = 44;
const BOTTOM_PT = 34;
const MIN_TARGET_PT = 44;

/** Inside the gesture area: fully within the visual viewport, clear of the top bar and home indicator. */
const inGestureArea = (r, page) => r.w > 0 && r.h > 0 && r.y >= page.viewport.vvTop + TOP_PT && r.bottom <= page.viewport.vvTop + page.viewport.vvH - BOTTOM_PT && r.x >= 0 && r.right <= page.viewport.w;
// The fixture pane classifies each received chunk; only these are answers (D4 report writes and
// typed text are `report:*` and `input`).
const isAnswer = (entry) => entry.kind === 'received' && (entry.classified === 'approve' || entry.classified === 'reject' || /^option\d$/.test(entry.classified ?? ''));

export async function runIphoneLane(lane, { device, run, shared }) {
  const ids = scenariosForLane('iphone');
  let ios;
  try {
    try {
      // Appium lists Safari's pages as WEBVIEW contexts of a native session only on request.
      ios = await bindIosDevice({ serial: device.serial, driverEndpoint: device.driverEndpoint, model: device.model, osVersion: device.osVersion, evidenceDir: join(lane.dir, 'wda'),
        capabilities: { 'appium:includeSafariInWebviews': true, 'appium:webviewConnectTimeout': 10_000 } });
    } catch (error) {
      // bindIosDevice deletes a WDA session the probe opened before rethrowing; keep that proof.
      lane.receipt.cleanup.push(...(error.cleanup ?? []).map((r) => ({ ...r, action: r.action === 'deleted' ? 'session-deleted' : r.action })));
      throw new LaneBlocked(error.reason === 'device-owner-acknowledgment-needed' ? 'DEVICE_CONSENT_NEEDED' : 'DEVICE_UNAVAILABLE', `${device.serial} via ${device.driverEndpoint}: ${error.message}`);
    }
    lane.receipt.machine = { id: device.serial, model: ios.device.model, osVersion: ios.device.osVersion, driverEndpoint: device.driverEndpoint, session: ios.session };
    // The phone runs no checkout: it loads the UI the session host serves from the candidate
    // build, so its candidate is the session host's, checked by the served build stamp.
    lane.receipt.candidate = await shared.servedCandidate();
    lane.write('identity', 'identity.json', { machine: lane.receipt.machine, candidate: lane.receipt.candidate });

    await ios.wda.navigate(shared.phoneUrl);
    // The page channel: Safari's web context of the Appium session. A driver without one (raw
    // WebDriverAgent) blocks the lane here, before any step could read a page.
    const page = webPageChannel({ request: (method, suffix, body) => ios.wda.request(method, suffix, body), sessionPath: (suffix) => ios.wda.sessionPath(suffix) });
    try {
      lane.write('identity', 'web-context.json', { context: await page.open() });
    } catch (error) {
      throw new LaneBlocked(error.code ?? 'WEB_CONTEXT_UNSUPPORTED', `${device.driverEndpoint}: ${error.detail ?? error.message}; the phone lane needs an Appium XCUITest server with Safari's web inspector on`);
    }
    const evaluate = (expression) => page.evaluate(expression);
    const read = async () => evaluate(PANEL_EXPR);
    // Native calls (touch, accessibility source, screenshot, keys) run in NATIVE_APP.
    const hierarchy = async () => { await page.native(); return ios.hierarchy(); };
    const touch = async (label, x, y) => { await page.native(); await ios.tap(label, x, y); };
    const shoot = async (png) => { await page.native(); await ios.screenshot(png); };
    // A page element -> one real touch: its rect read in the web context, mapped onto the
    // Safari web area the accessibility tree reports, both in points.
    const tapPage = async (label, rect, viewport) => {
      const tree = await hierarchy();
      const point = pageToScreen(rect, webViewFrame(tree.nodes), viewport);
      await touch(label, point.x, point.y);
      return point;
    };
    const tapSelector = async (label, selector) => {
      const found = await evaluate(RECT_EXPR(selector));
      if (!found) throw new StepFailed('PAGE_ELEMENT_ABSENT', `${label}: ${selector}`);
      return tapPage(label, found.rect, found.viewport);
    };
    // Sign in the way a person does: email typed through native key events, the emailed link
    // (read from the run-owned relay's file mailer) confirmed while this tab waits for its session.
    const signedIn = await evaluate(`!!document.querySelector('[data-testid="phone-supervisor-home"]')`);
    if (!signedIn) {
      await tapSelector('email', '[data-testid="account-email-input"]');
      await page.native();
      await ios.wda.keys([...shared.ownerEmail]);
      // One mail section (shared with desktop enrolment): snapshot, tap send, wait for the one new link.
      await shared.signInPhone(async () => {
        await tapSelector('request-link', '[data-testid="request-magic-link-btn"]');
      });
    }
    const capture = async (step, name) => {
      const png = join(lane.dir, 'tmp', `${name}.png`);
      await shoot(png);
      step.artifact('screenshot', `${name}.png`, (await import('node:fs')).readFileSync(png));
      const tree = await hierarchy();
      step.artifact('accessibility-source', `${name}.xml`, tree.xml);
      const state = await read();
      step.artifact('panel-read', `${name}.page.json`, state);
      return { tree, page: state };
    };
    const tapRect = (label, r, viewport) => tapPage(label, r, viewport);
    // Scrolls the element `pick` finds into its pane with real drags, as a finger would: the
    // decision shelf and the chat feed scroll on their own and can hide a control.
    const reveal = async (label, pick) => {
      for (let drags = 0; ; drags += 1) {
        const state = await read();
        const target = pick(state);
        if (!target) throw new StepFailed('PAGE_ELEMENT_ABSENT', label);
        const dy = dragInto(target.rect, target.pane);
        if (dy === 0) return;
        if (drags === 6) throw new StepFailed('NOT_REVEALED', `${label}: ${JSON.stringify({ rect: target.rect, pane: target.pane })}`);
        const start = pageToScreen(target.pane, webViewFrame((await hierarchy()).nodes), state.viewport);
        await ios.drag(label, start.x, start.y - dy / 2, start.y + dy / 2, 600);
      }
    };
    await until('phone supervisor home with a decision card', read, (p) => p?.home && p.cards.length > 0, { deadlineMs: 120_000 });
    // Answering changes the decision card (next nonce); hold until F3-D2 ended on both
    // desktops, so same-card-both-desktops compares one card.
    await within('F3-D2 ended on both desktops', shared.desktopsSawCard, { signal: run.signal });

    // One tap per action, the card inside the gesture area, the fixture pane receives exactly
    // the answer and the card for that prompt leaves (the next prompt is a new card).
    const answer = async (step, kind) => {
      // The card's command line carries the fixture title (prod.example.com/<title><nonce>).
      const cardIn = (p) => p.cards.find((c) => c.text.includes(`prod.example.com/${shared.decisionTitle}`));
      // The option is found by its label: the recommended one is the supervisor's choice, and for
      // a production migration that is "No".
      const optionIn = (p) => decisionOption(cardIn(p)?.buttons ?? [], kind);
      await until(`a decision card offering ${kind}`, read, (p) => optionIn(p)?.disabled === false, { deadlineMs: 120_000 });
      await reveal(`${kind} option`, optionIn);
      const before = await capture(step, `${kind}-before`);
      const card = cardIn(before.page);
      if (!card) throw new StepFailed('CARD_NOT_SHOWN', `no decision card for ${shared.decisionTitle}`);
      step.assert('card-in-gesture-area', inGestureArea(card.visible, before.page), { card: card.rect, visible: card.visible, viewport: before.page.viewport });
      const button = optionIn(before.page);
      if (!button) throw new StepFailed('OPTION_NOT_SHOWN', `${kind} option missing: ${JSON.stringify(card.buttons)}`);
      step.assert('button-in-gesture-area', dragInto(button.rect, button.pane) === 0 && inGestureArea(button.rect, before.page), { button: button.rect, pane: button.pane });
      step.assert('touch-target-44pt', button.rect.h >= MIN_TARGET_PT && button.rect.w >= MIN_TARGET_PT, { w: button.rect.w, h: button.rect.h });
      const mark = await shared.agentLogCursor('decision');
      const point = await tapRect(`${kind}:${button.text}`, button.rect, before.page.viewport);
      const answered = await until(`fixture pane receives ${kind}`, () => shared.agentLog('decision', mark), (entries) => entries.some((e) => e.kind === 'answered'), { deadlineMs: 60_000 });
      step.artifact('fixture-log', `${kind}.agent.jsonl`, answered.map((e) => JSON.stringify(e)).join('\n'));
      const received = answered.filter(isAnswer);
      step.assert('one-tap-one-answer', received.length === 1 && received[0].classified === kind, { received, point });
      // The desktops prove this exact card (the nonce the pane answered) left their panels (F3-D5).
      const { nonce } = received[0];
      shared.recordPhoneAnswer({ kind, nonce });
      const left = (p) => !p.cards.some((c) => namesNonce(c.text, shared.decisionTitle, nonce));
      const after = await until('answered card leaves', read, left, { deadlineMs: 60_000 });
      step.assert('answered-card-left', left(after), { nonce, cards: after.cards.map((c) => c.text.slice(0, 200)) });
      await capture(step, `${kind}-after`);
    };
    try {
      await runStep(lane, 'F3-P1', (step) => answer(step, 'approve'));
      await runStep(lane, 'F3-P2', (step) => answer(step, 'reject'));
    } finally {
      // The desktops' F3-D5 waits for the phone; it judges whatever was answered (none: fail).
      shared.phoneAnswersSettled();
    }

    await runStep(lane, 'F3-P3', async (step) => {
      const stopIn = (p) => p.stops.find((s) => s.label.includes(shared.upstreamTitle));
      await until('Stop on the upstream session with a card visible', read, (p) => stopIn(p) !== undefined && p.cards.length > 0, { deadlineMs: 180_000 });
      await reveal('Stop', stopIn);
      const shot = await capture(step, 'stop-before');
      const stop = stopIn(shot.page);
      if (!stop || dragInto(stop.rect, stop.pane) !== 0) throw new StepFailed('STOP_NOT_SHOWN', `no Stop on screen for ${shared.upstreamTitle}: ${JSON.stringify(shot.page.stops)}`);
      step.assert('card-visible-while-stopping', shot.page.cards.some((c) => inGestureArea(c.visible, shot.page)), { cards: shot.page.cards.map((c) => c.visible) });
      step.assert('stop-touch-target-44pt', stop.rect.h >= MIN_TARGET_PT && stop.rect.w >= MIN_TARGET_PT, stop.rect);
      const mark = await shared.agentLogCursor('upstream');
      await tapRect(stop.label, stop.rect, shot.page.viewport);
      const log = await until('upstream session stopped', () => shared.agentLog('upstream', mark), (entries) => entries.some((e) => e.kind === 'stopped'), { deadlineMs: 60_000 });
      step.artifact('fixture-log', 'stop.agent.jsonl', log.map((e) => JSON.stringify(e)).join('\n'));
      step.assert('one-tap-stopped-session', log.filter((e) => e.kind === 'received' && e.classified === 'stop').length === 1, { log });
      await capture(step, 'stop-after');
    });
  } catch (error) {
    if (error instanceof LaneBlocked) lane.receipt.blocked = { code: error.code, detail: error.detail, at: new Date().toISOString() };
    else lane.receipt.failure = { code: error.code ?? 'LANE_ERROR', detail: String(error.stack ?? error).slice(0, 4000) };
  } finally {
    shared.phoneAnswersSettled();
    markNotRun(lane, ids, lane.receipt.blocked?.code ?? 'lane stopped before this step');
    if (ios) lane.receipt.cleanup.push(...(await ios.cleanup()).map((r) => ({ ...r, action: r.action === 'deleted' ? 'session-deleted' : r.action })));
  }
}
