import assert from 'node:assert/strict';
import test from 'node:test';
import vm from 'node:vm';
import { readFile } from 'node:fs/promises';

const drivers = ['verify-ferryx-resume-cwd'];
// Link real driver source to denied boundary modules. Evaluation must not reach
// any host operation; unlike importing the old drivers this cannot launch QA.
for (const name of drivers) test(`import ${name} has no host effects`, async () => {
  const source = await readFile(new URL(`./${name}.mjs`, import.meta.url), 'utf8');
  const calls = [];
  const denied = (...args) => { calls.push(args); throw new Error('HOST_OPERATION'); };
  const context = vm.createContext({ console, Buffer, process: { platform: 'darwin', env: {}, argv: [] }, setTimeout: denied, clearTimeout() {} });
  const module = new vm.SourceTextModule(source, { context, identifier: new URL(`./${name}.mjs`, import.meta.url).href, initializeImportMeta(meta) { meta.url = new URL(`./${name}.mjs`, import.meta.url).href; meta.main = false; } });
  await module.link(async specifier => {
    const actual = await import(specifier);
    const keys = Object.keys(actual);
    const stub = new vm.SyntheticModule(keys, function () {
      for (const key of keys) this.setExport(key, specifier === 'node:assert/strict' ? actual[key] : typeof actual[key] === 'function' ? denied : actual[key]);
    }, { context });
    return stub;
  });
  let error;
  try { await module.evaluate(); } catch (e) { error = e; }
  assert.equal(calls.length, 0, `import invoked ${calls.length} host operations: ${error}`);
  assert.equal(error, undefined);
});

test('resume driver rejects mismatched handshake before registering or closing sessions', async () => {
  const source = await readFile(new URL('./verify-ferryx-resume-cwd.mjs', import.meta.url), 'utf8');
  const start = source.indexOf('  assert.equal((await call({ type: "handshake"');
  const newStart = source.indexOf('  const identity = await call({ type: "handshake"');
  const end = source.indexOf('  const results = [];');
  const sent = [];
  const context = vm.createContext({ assert, repo:'/owned/project', binary:'/owned/daemon', daemon:{pid:42}, identityVerified:false, realpath:async p=>p, call:async r=> { sent.push(r.type); return {type:r.type==='handshake'?'handshakeOk':'registerWorkspaceOk',version:3,pid:99,epoch:7,binaryPath:'/owned/daemon'}; } });
  await assert.rejects(vm.runInContext(`(async()=>{ ${source.slice(start>=0?start:newStart,end)} })()`, context));
  assert.deepEqual(sent, ['handshake']);
});
