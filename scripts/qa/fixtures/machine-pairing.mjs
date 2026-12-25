// How the QA rigs register a machine: a machine grant for a client that talks to a daemon's own
// gateway (what `ferryx-cli remote ssh-grant` issues), or the account for two daemons that meet at
// a loopback `ferryx-relay` with its embedded account service and file mailer.

import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdirSync, readdirSync, readFileSync, watch } from 'node:fs';
import { dirname, join } from 'node:path';

/** Daemon request for a machine grant bound to a throwaway attach key. The reply's
 * `grant.pairingToken` is the `code` that `POST /api/v1/pair/exchange` takes. */
export const machineGrantRequest = () => ({ type: 'remoteIssueSshGrant', attachPublicKey: randomBytes(32).toString('base64') });

/** Environment a loopback relay needs to serve accounts at `origin`. */
export const accountRelayEnv = (origin, accountDataDir) => ({
  FERRYX_ACCOUNT_DATA_DIR: accountDataDir, FERRYX_ACCOUNT_ORIGIN: origin, FERRYX_ACCOUNT_RELAY_ORIGIN: origin,
});

const mailDirOf = (accountDataDir) => join(accountDataDir, 'mail');
const mailsIn = (dir) => readdirSync(dir).filter((name) => name.startsWith('magic-link-'));

/** Resolves with the link of the first mail that is not in `seen`; subscribed before it returns. */
function nextMail(dir, seen, timeoutMs) {
  let cancel;
  const link = new Promise((resolve, reject) => {
    const settle = (fn, value) => { clearTimeout(timer); watcher.close(); fn(value); };
    const check = () => {
      const fresh = mailsIn(dir).find((name) => !seen.has(name));
      // The file appears before its link is written.
      const url = fresh ? readFileSync(join(dir, fresh), 'utf8').trim() : '';
      if (url) settle(resolve, url);
    };
    const watcher = watch(dir, check);
    const timer = setTimeout(() => settle(reject, new Error(`no sign-in mail in ${dir} within ${timeoutMs}ms`)), timeoutMs);
    cancel = (error) => settle(reject, error);
    check();
  });
  return { link, cancel };
}

/** Resolves once `file` contains `needle`; the directory must exist. */
export function waitForLogText(file, needle, timeoutMs) {
  return new Promise((resolve, reject) => {
    const settle = (fn, value) => { clearTimeout(timer); watcher.close(); fn(value); };
    const check = () => { if (existsSync(file) && readFileSync(file, 'utf8').includes(needle)) settle(resolve); };
    const watcher = watch(dirname(file), check);
    const timer = setTimeout(() => settle(reject, new Error(`no "${needle}" in ${file} within ${timeoutMs}ms`)), timeoutMs);
    check();
  });
}

/** Runs `ferryx-cli account login` for a machine and resolves with its exit code. */
export function runAccountLogin({ cli, env, cwd, email, origin }) {
  return new Promise((resolve, reject) => {
    const child = spawn(cli, ['account', 'login', '--email', email, '--origin', origin], { cwd, env, stdio: 'ignore', windowsHide: true });
    child.once('error', reject);
    child.once('exit', (code) => resolve(code));
  });
}

/** Approves a mailed sign-in link. Opening it only shows a confirmation page; the form's POST approves. */
export function confirmLink(link, signal = AbortSignal.timeout(30_000)) {
  const { origin, pathname, searchParams } = new URL(link);
  return fetch(origin + pathname, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded', accept: 'text/html' },
    body: searchParams.toString(),
    signal,
  });
}

/** Signs one machine in: `login` starts the CLI there and resolves with its exit code, the mailed
 * link is approved here as its owner would. */
export async function enrollMachine({ accountDataDir, login, timeoutMs = 120_000 }) {
  const dir = mailDirOf(accountDataDir);
  if (!existsSync(dir)) mkdirSync(dir, { recursive: true, mode: 0o700 });
  const mail = nextMail(dir, new Set(mailsIn(dir)), timeoutMs);
  mail.link.catch(() => {});
  const exited = login();
  exited.then((code) => mail.cancel(new Error(`account login exited ${code} before a mail was sent`)), (error) => mail.cancel(error));
  const approved = await confirmLink(await mail.link);
  const code = await exited;
  if (approved.status !== 200 || code !== 0) throw new Error(`account login failed: approval HTTP ${approved.status}, exit ${code}`);
}

/** Has the client daemon behind `call` add its account's machines and returns the inventory row of
 * `machineId`. The machine's relay control channel must be connected. */
export async function addAccountMachine(call, machineId) {
  const reconciled = await call({ type: 'pairedHostReconcile' });
  const listed = await call({ type: 'pairedHostList' });
  const host = listed?.hosts?.find((row) => row.machineId === machineId);
  if (!host) throw new Error(`machine ${machineId} was not added from the account: ${JSON.stringify(reconciled)}`);
  return host;
}
