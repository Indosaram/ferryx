import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { evaluateRatchet, measureCounts } from './lint-ratchet.mjs';

test('evaluateRatchet detects regressions and improvements', () => {
  const base = {
    rust_allow_clippy: 10,
    ts_eslint_disable: 5,
    ts_ignore: 0,
    ts_expect_error: 2,
  };

  assert.deepEqual(evaluateRatchet({ ...base }, base), {
    regressions: [],
    improvements: [],
  });

  const reg = evaluateRatchet({ ...base, rust_allow_clippy: 11, ts_ignore: 1 }, base);
  assert.equal(reg.regressions.length, 2);
  assert.equal(reg.improvements.length, 0);

  const imp = evaluateRatchet({ ...base, ts_eslint_disable: 3 }, base);
  assert.equal(imp.regressions.length, 0);
  assert.equal(imp.improvements.length, 1);
});

test('measureCounts scans Rust and TypeScript suppression directives accurately', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'ferryx-ratchet-'));
  try {
    fs.mkdirSync(path.join(tmp, 'crates/demo/src'), { recursive: true });
    fs.mkdirSync(path.join(tmp, 'ui/src'), { recursive: true });

    fs.writeFileSync(
      path.join(tmp, 'crates/demo/src/lib.rs'),
      '#[allow(clippy::too_many_arguments)]\n#![allow(clippy::module_inception)]\nfn ok() {}\n',
    );
    fs.writeFileSync(
      path.join(tmp, 'ui/src/app.ts'),
      '// eslint-disable-next-line no-console\n// @ts-ignore\n// @ts-expect-error test\nexport const x = 1;\n',
    );

    const counts = measureCounts(tmp);
    assert.deepEqual(counts, {
      rust_allow_clippy: 2,
      ts_eslint_disable: 1,
      ts_ignore: 1,
      ts_expect_error: 1,
    });
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
