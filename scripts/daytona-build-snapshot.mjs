// Builds the Daytona snapshot `ferryx-build` that `cloud ... daytona template=ferryx-build` roster
// lines boot: 4 vCPU / 8 GB / 10 GB (the account ceiling measured 2026-12-13) with the toolchain
// preinstalled, and ghostty's Zig packages already in the Zig cache. Daytona boxes reach only an
// egress allowlist, and deps.files.ghostty.org is not on it, so a box cannot fetch them itself;
// the snapshot build runs on Daytona's builder, which can.
// Run with DAYTONA_API_KEY set: `bun scripts/daytona-build-snapshot.mjs`. Rerun it after the
// ghostty submodule moves to a commit with new Zig dependencies. CPU/MEM/DISK override the size;
// NAME the snapshot name.
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const API = 'https://app.daytona.io/api'
const key = process.env.DAYTONA_API_KEY
if (!key) throw new Error('set DAYTONA_API_KEY')
const name = process.env.NAME || 'ferryx-build'
const repo = fileURLToPath(new URL('..', import.meta.url))

const prov = readFileSync(`${repo}/scripts/lib/linux-build-provision.sh`, 'utf8')
const aptPackages = prov.slice(prov.indexOf('apt-get install'), prov.indexOf('# The rustc rust-toolchain.toml pins'))
  .replace(/\\\n\s*/g, ' ').replace('apt-get install -y -qq', '').trim()
const ghosttySha = Bun.spawnSync(['git', '-C', repo, 'ls-tree', 'HEAD', 'src-tauri/vendor/ghostty'])
  .stdout.toString().split(/\s+/)[2]
if (!/^[0-9a-f]{40}$/.test(ghosttySha ?? '')) throw new Error('cannot read the ghostty submodule commit')

const dockerfile = `FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && apt-get install -y -qq ${aptPackages} sudo python3 ca-certificates curl git xz-utils unzip && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/zig.tar.xz https://ziglang.org/download/0.17.0/zig-x86_64-linux-0.17.0.tar.xz \\
 && tar xf /tmp/zig.tar.xz -C /opt && ln -sfn /opt/zig-x86_64-linux-0.17.0/zig /usr/local/bin/zig && rm /tmp/zig.tar.xz
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1 --component clippy --component rustfmt \\
 && curl -fsSL https://bun.sh/install | bash
ENV PATH=/root/.cargo/bin:/root/.bun/bin:$PATH
RUN git clone -q https://github.com/Indosaram/ghostty.git /tmp/ghostty && cd /tmp/ghostty && git checkout -q ${ghosttySha} \\
 && (zig build --fetch=all || zig build --fetch) && cd / && rm -rf /tmp/ghostty && ls /root/.cache/zig/p | wc -l
`

async function call(method, path, body) {
  const response = await fetch(`${API}${path}`, {
    method,
    headers: { Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' },
    body: body && JSON.stringify(body),
  })
  const text = await response.text()
  if (!response.ok && response.status !== 404) throw new Error(`${method} ${path}: HTTP ${response.status}: ${text}`)
  return response.status === 404 ? null : JSON.parse(text || 'null')
}

const existing = await call('GET', `/snapshots/${name}`)
if (existing) {
  console.log(`removing the previous ${name} (${existing.id})`)
  await call('DELETE', `/snapshots/${existing.id}`)
}
const created = await call('POST', '/snapshots', {
  name,
  buildInfo: { dockerfileContent: dockerfile },
  cpu: Number(process.env.CPU || 4),
  memory: Number(process.env.MEM || 8),
  disk: Number(process.env.DISK || 10),
})
console.log(`building ${name} (${created.id}) with ghostty ${ghosttySha.slice(0, 12)}`)
for (;;) {
  await Bun.sleep(15_000)
  const snapshot = await call('GET', `/snapshots/${created.id}`)
  if (snapshot.state === 'active') {
    console.log('SNAPSHOT', JSON.stringify({ name, id: snapshot.id, state: snapshot.state }))
    break
  }
  if (/error|fail/i.test(snapshot.state)) {
    throw new Error(`${name} ended ${snapshot.state}: ${snapshot.errorReason ?? ''}`)
  }
}
