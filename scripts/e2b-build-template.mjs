import { Template, defaultBuildLogger } from 'e2b'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

// Builds the E2B template `ferryx-build` that `cloud ... e2b template=ferryx-build` roster lines boot.
// Run with E2B_API_KEY set from a directory where `bun add e2b` was run:
// `bun /path/to/ferryx/scripts/e2b-build-template.mjs`.
// CPU/MEM override the 8 vCPU / 8192 MB default; E2B's plan ceiling validates them.
// Toolchain-only part of scripts/lib/linux-build-provision.sh, baked in so a build box starts
// ready: apt deps, rustup 1.100.1 (+clippy/rustfmt), bun, zig 0.17.0.
const prov = readFileSync(fileURLToPath(new URL('./lib/linux-build-provision.sh', import.meta.url)), 'utf8')
const aptLine = prov.slice(prov.indexOf('apt-get install'), prov.indexOf('# The rustc rust-toolchain.toml pins'))
  .replace(/\\\n\s*/g, ' ').replace('apt-get install -y -qq', '').trim()

const template = Template()
  .fromImage('ubuntu:24.04')
  .setUser('root')
  .aptInstall(aptLine.split(/\s+/).concat(['sudo', 'python3', 'ca-certificates']))
  .runCmd([
    'zigarch=x86_64; curl -fsSL -o /tmp/zig.tar.xz https://ziglang.org/download/0.17.0/zig-${zigarch}-linux-0.17.0.tar.xz && tar xf /tmp/zig.tar.xz -C /opt && ln -sfn /opt/zig-x86_64-linux-0.17.0/zig /usr/local/bin/zig && rm /tmp/zig.tar.xz',
    'zig version',
  ])
  .setUser('user')
  .runCmd([
    'curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1 --component clippy --component rustfmt',
    'curl -fsSL https://bun.sh/install | bash',
    '. $HOME/.cargo/env && cargo --version && $HOME/.bun/bin/bun --version',
  ])

const info = await Template.build(template, 'ferryx-build', {
  cpuCount: Number(process.env.CPU || 8),
  memoryMB: Number(process.env.MEM || 8192),
  onBuildLogs: defaultBuildLogger(),
})
console.log('BUILD_INFO', JSON.stringify(info))
