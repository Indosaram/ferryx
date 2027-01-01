import { afterAll, describe, expect, test } from 'bun:test';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const root = mkdtempSync(path.join(tmpdir(), 'ads-setup-'));
afterAll(() => rmSync(root, { recursive: true, force: true }));
const run = async (argv, env) => {
  const child = Bun.spawn(argv, { env, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' });
  const [out, error, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
  return { out, error, code };
};

describe('before anything starts', () => {
  test('setup.sh names the missing tool and installs nothing without the right to', async () => {
    const bin = path.join(root, 'bin');
    const installs = path.join(root, 'installs');
    mkdirSync(bin);
    symlinkSync(Bun.which('mkdir'), path.join(bin, 'mkdir'));
    for (const [name, body] of Object.entries({ uname: 'echo Linux', id: 'echo 1000', sudo: 'exit 1', 'apt-get': `echo "$@" >> ${installs}` })) {
      writeFileSync(path.join(bin, name), `#!/bin/sh\n${body}\n`);
      chmodSync(path.join(bin, name), 0o755);
    }
    const { out, error, code } = await run([Bun.which('bash'), path.join(import.meta.dir, 'setup.sh'), path.join(root, 'tools')], { PATH: bin });
    expect(code).toBe(1);
    expect(error).toMatch(/^setup: missing tool: Xvfb .*no right to install$/m);
    expect(out).toBe('');
    expect(existsSync(installs)).toBe(false);
  });

  test.skipIf(process.platform !== 'linux')('run.mjs refuses a runtime directory under the default one', async () => {
    const evidence = path.join(root, 'evidence');
    mkdirSync(evidence);
    writeFileSync(path.join(evidence, 'kept'), 'kept');
    const { error, code } = await run([process.execPath, path.join(import.meta.dir, 'run.mjs'), '--evidence', evidence],
      { ...process.env, FERRYX_RUNTIME_DIR: `/tmp/ferryx-${process.getuid()}/qa` });
    expect(code).not.toBe(0);
    expect(error).toContain(`FERRYX_RUNTIME_DIR=/tmp/ferryx-${process.getuid()}/qa collides with the default directory`);
    expect(readFileSync(path.join(evidence, 'kept'), 'utf8')).toBe('kept');
  });
});
