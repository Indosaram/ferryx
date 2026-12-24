#!/usr/bin/env bun
// Runs the whole src-tauri library suite on GitHub-hosted runners and our own build hosts at
// once and gives one verdict. Each environment compiles once (the shared sccache serves the
// dependencies) and executes only its shards; a shard whose machine was lost is run again.
//   bun scripts/test-fleet/fleet.mjs [--ref REV] [--os linux|darwin|windows] [--shards 24]
//       [--gha 6] [--hosts 1] [--host-shards 8] [--workflow-ref main]
// --gha: hosted runners; --hosts: builds started through build-remote.sh, which picks and claims
// each host; --host-shards: shards per host. REV has to be pushed. Exit 0 only on a full PASS.
// A host job compiles ferryx_lib, so it only takes a host with 16 GB of free RAM.
// FERRYX_BUILD_ONLY_HOST=<roster name> pins the host job to one host, for tests.
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";
import { merge } from "./shard.mjs";

const REPO = process.env.FERRYX_FARM_REPO ?? "Indosaram/ferryx";
const RUNNER = { linux: "ubuntu-latest", darwin: "macos-15", windows: "windows-latest" };
// What the picker must see free on a host before it compiles ferryx_lib there.
const HOST_RAM_FLOOR_GB = "16";

export const hostEnv = env => ({ ...env, FERRYX_BUILD_NO_CLOUD: "1", FERRYX_BUILD_RAM_FLOOR_GB: HOST_RAM_FLOOR_GB });

// Hosts take the last shards, runners share the rest evenly.
export function plan({ shards, gha, hosts, hostShards }) {
  const left = Array.from({ length: shards }, (_, i) => i);
  const host = [];
  for (let h = 0; h < hosts; h++) host.push(left.splice(gha ? -hostShards : -Math.ceil(left.length / (hosts - h))));
  if (!gha && left.length) throw new Error("no machine for the remaining shards");
  const runners = Array.from({ length: Math.min(gha, left.length) }, (_, r) => left.filter((_, i) => i % gha === r));
  return { host: host.filter(h => h.length), runners };
}

async function sh(cmd, ok = true) {
  const p = Bun.spawn(cmd, { stdout: "pipe", stderr: "pipe" });
  const [out, err] = await Promise.all([new Response(p.stdout).text(), new Response(p.stderr).text()]);
  const code = await p.exited;
  if (ok && code) throw new Error(`${cmd.slice(0, 4).join(" ")} exited ${code}: ${err.trim()}`);
  return out.trim();
}

function readResults(dir) {
  return readdirSync(dir, { recursive: true }).filter(f => /shard-\d+\.json$/.test(f)).map(f => JSON.parse(readFileSync(join(dir, f), "utf8")));
}

async function onGha(groups, { sha, os, shards, dir, workflowRef, tag }) {
  const cmd = "export FERRYX_NO_PREFLIGHT=1; bun scripts/test-fleet/shard.mjs build --out fleet-out --bundle fleet.tgz";
  await sh(["gh", "workflow", "run", "farm-test.yml", "-R", REPO, "--ref", workflowRef, "-f", `ref=${sha}`, "-f", `cmd=${cmd}`, "-f", `runner=${RUNNER[os]}`,
    "-f", `tag=${tag}`, "-f", "no_preflight=true", "-f", "artifact_name=fleet-bundle", "-f", "artifact_path=fleet.tgz", "-f", `shards=${shards}`, "-f", `shard_groups=${JSON.stringify(groups.map(g => g.join(",")))}`]);
  let id = "";
  for (let i = 0; i < 30 && !id; i++) {
    await Bun.sleep(3000);
    id = await sh(["gh", "run", "list", "-R", REPO, "-w", "farm-test.yml", "-L", "40", "--json", "databaseId,displayTitle", "-q", `[.[]|select(.displayTitle|contains("${tag}"))][0].databaseId // ""`]);
  }
  if (!id) throw new Error(`GitHub never showed run ${tag}`);
  console.log(`fleet: gha https://github.com/${REPO}/actions/runs/${id}`);
  while (await sh(["gh", "run", "view", id, "-R", REPO, "--json", "status", "-q", ".status"], false) !== "completed") await Bun.sleep(60_000);
  const out = join(dir, `gha-${id}`);
  mkdirSync(out, { recursive: true });
  await sh(["gh", "run", "download", id, "-R", REPO, "-p", "fleet-results-*", "-D", out], false);
  return readResults(out);
}

export function hostScript({ sha, shards, index, slug }) {
  return `set -e
c=""
for cand in "\${FERRYX_CANONICAL_ROOT:-}" "$HOME/code/ferryx" "$HOME/code/project/ferryx" "$HOME/ferryx"; do
  [ -n "$cand" ] && [ -d "$cand/.git" ] && { c="$cand"; break; }
done
[ -n "$c" ] || { echo "fleet: no canonical ferryx clone found on $(uname -n)" >&2; exit 1; }
w="$(dirname "$c")/ferryx-wt/${slug}"; export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:$PATH"
git -C "$c" cat-file -e "${sha}^{commit}" 2>/dev/null || git -C "$c" fetch -q origin ${sha}
trap 'cd "$HOME" || true; git -C "$c" worktree remove --force "$w" >/dev/null 2>&1 || rm -rf -- "$w"; git -C "$c" worktree prune >/dev/null 2>&1 || true' EXIT
git -C "$c" worktree add -q --detach "$w" ${sha}
cd "$w"
if [ -f .gitmodules ]; then
  submods="$(git config -f .gitmodules --get-regexp '^submodule\\..*\\.path$' 2>/dev/null || true)"
  while read -r key p; do
    [ -n "$p" ] || continue
    key="\${key%.path}"
    cfg_url="$(git config --get "$key.url" 2>/dev/null || true)"
    mod_url="$(git config -f .gitmodules --get "$key.url" 2>/dev/null || true)"
    url="\${cfg_url:-$mod_url}"
    [ -n "$url" ] || { echo "fleet: missing submodule URL for $p" >&2; exit 1; }
    case "$url" in
      /*|file://*)
        src="\${url#file://}"
        if [ ! -d "$src" ] || { [ ! -e "$src/.git" ] && { [ ! -f "$src/HEAD" ] || [ ! -d "$src/objects" ]; }; }; then
          echo "fleet: missing submodule source for $p at $url" >&2
          exit 1
        fi
        if ! git -c protocol.file.allow=always submodule update -q --init --recursive "$p"; then
          if [ -n "$mod_url" ] && [ "$mod_url" != "$url" ]; then
            gitdir="$(git rev-parse --absolute-git-dir)"
            rm -rf "$gitdir/modules/$p" "$w/$p" && mkdir -p "$w/$p"
            git -c protocol.file.allow=always -c "$key.url=$mod_url" \\
              submodule update -q --init --recursive --depth 1 "$p" || {
              echo "fleet: failed to check out submodule $p from $url or $mod_url" >&2
              exit 1
            }
          else
            echo "fleet: failed to check out submodule $p from $url" >&2
            exit 1
          fi
        fi
        ;;
      *)
        ref=""
        [ ! -e "$c/$p/.git" ] || ref="--reference=$c/$p"
        git -c protocol.file.allow=always submodule update -q --init --recursive --depth 1 \${ref:+"$ref"} "$p" || {
          echo "fleet: failed to check out submodule $p from $url" >&2
          exit 1
        }
        ;;
    esac
    [ -e "$w/$p/.git" ] || {
      echo "fleet: submodule $p was not checked out from $url" >&2
      exit 1
    }
  done <<EOF_SUBMOD
$submods
EOF_SUBMOD
fi
bun install --frozen-lockfile >/dev/null; bun install --cwd ui --frozen-lockfile >/dev/null; bun run --cwd ui build >/dev/null
sdk="$w/src-tauri/resources/ffmpeg/sdk"
if [ -z "\${FFMPEG_DIR:-}" ] && [ -f "$w/scripts/fetch-ffmpeg.mjs" ]; then
  if [ -d "$c/src-tauri/resources/ffmpeg/sdk" ] && cmp -s "$c/src-tauri/resources/ffmpeg/pin.json" "$w/src-tauri/resources/ffmpeg/pin.json"; then
    mkdir -p "$sdk" && cp -R "$c/src-tauri/resources/ffmpeg/sdk/." "$sdk/"
  fi
  bun scripts/fetch-ffmpeg.mjs >/dev/null
fi
export PATH="\${FFMPEG_DIR:-$sdk}/bin:$PATH" LD_LIBRARY_PATH="\${FFMPEG_DIR:-$sdk}/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}" DYLD_FALLBACK_LIBRARY_PATH="\${FFMPEG_DIR:-$sdk}/lib" CARGO_INCREMENTAL=0
bun scripts/test-fleet/shard.mjs build --out fleet-out
rc=0; FLEET_MACHINE="$(uname -n)" bun scripts/test-fleet/shard.mjs run --from fleet-out --shards ${shards} --index ${index.join(",")} --out fleet-results || rc=$?
for f in fleet-results/shard-*.json; do [ -e "$f" ] || continue; echo "FLEET_RESULT $(gzip -c "$f" | base64 | tr -d '\\r\\n')"; done
exit $rc`;
}

export async function onHost(index, { sha, os, shards, dir, tag }, n) {
  const slug = `${tag}-h${n}`;
  const script = hostScript({ sha, shards, index, slug });
  // Written as it runs, so a stuck host can be looked at.
  mkdirSync(dir, { recursive: true });
  const log = join(dir, `host-${slug}.log`);
  const p = Bun.spawn(["bash", "-c", 'exec "$@" >"$0" 2>&1', log, "bash", join(import.meta.dir, "../build-remote.sh"), "--os", os, "--no-preflight", slug, "--", "bash", "-c", script], { env: hostEnv(process.env) });
  const code = await p.exited, text = readFileSync(log, "utf8");
  const got = [...text.matchAll(/^FLEET_RESULT (\S+)/gm)].map(m => JSON.parse(gunzipSync(Buffer.from(m[1], "base64")).toString()));
  console.log(`fleet: host run ${slug} exit ${code}, ${got.length}/${index.length} shards, log ${log}`);
  if (code !== 0 && got.length === 0) {
    const errLine = text.split(/\r?\n/).findLast(l => /^fleet: |^fatal: /.test(l));
    if (errLine) console.error(errLine);
  }
  return got;
}

async function main() {
  const o = { ref: "HEAD", os: "linux", shards: 24, gha: 6, hosts: 1, "host-shards": 8, "workflow-ref": "main" };
  const a = process.argv.slice(2);
  for (let i = 0; i < a.length; i += 2) {
    const k = a[i].replace(/^--/, "");
    if (!(k in o) || a[i + 1] === undefined) { console.error(`fleet: bad option ${a[i]}`); process.exit(2); }
    o[k] = typeof o[k] === "number" ? Number(a[i + 1]) : a[i + 1];
  }
  const sha = await sh(["git", "rev-parse", "--verify", `${o.ref}^{commit}`]);
  if (!(await sh(["git", "branch", "-r", "--contains", sha]))) throw new Error(`${sha} is not pushed`);
  const tag = `fleet-${Date.now().toString(36)}`, dir = join(homedir(), ".cache/test-fleet", tag);
  mkdirSync(dir, { recursive: true });
  const ctx = { sha, os: o.os, shards: o.shards, dir, workflowRef: o["workflow-ref"], tag };
  const { host, runners } = plan({ shards: o.shards, gha: o.gha, hosts: o.hosts, hostShards: o["host-shards"] });
  console.log(`fleet: ${sha.slice(0, 9)} ${o.os}, gha ${JSON.stringify(runners)}, hosts ${JSON.stringify(host)}, results ${dir}`);
  const lost = e => { console.log(`fleet: ${e.message}`); return []; };
  const jobs = host.map((h, n) => onHost(h, ctx, n).catch(lost));
  if (runners.length) jobs.push(onGha(runners, ctx).catch(lost));
  let results = (await Promise.all(jobs)).flat();
  const missing = Array.from({ length: o.shards }, (_, i) => i).filter(i => !results.some(r => r.index === i));
  // Only shards that never reported move; a failed or crashed test is a result, not a lost machine.
  // No result anywhere means the revision does not build, which another machine will not change.
  if (missing.length && results.length) {
    console.log(`fleet: shards ${missing.join(",")} were lost, running them again`);
    const again = { ...ctx, tag: `${tag}-r` };
    const n = Math.min(o.gha, missing.length);
    results = results.concat(await (n ? onGha(Array.from({ length: n }, (_, r) => missing.filter((_, i) => i % n === r)), again) : onHost(missing, again, 0)).catch(lost));
  }
  const v = merge(results, o.shards);
  for (const r of results.sort((x, z) => x.index - z.index)) console.log(`fleet: shard ${r.index} ${r.machine} ${r.seconds}s`);
  for (const p of v.problems) console.log(`fleet: ${p}`);
  console.log(`fleet: ${v.total} tests, ${v.passed} passed, ${v.failed.length} failed, ${v.ignored} ignored: ${v.problems.length ? "FAIL" : "PASS"}`);
  process.exit(v.problems.length ? 1 : 0);
}

if (import.meta.main) await main();
