import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

/**
 * Writes the single-binary ferryx-cli a host publishes for SSH targets on platforms without a
 * desktop build: Intel macOS from the macbook, aarch64 Linux from omaki, x64 Windows from maho-win.
 */
export function writeSshTargetCliArtifact(dir, platform) {
  const [kind, name] = {
    darwin: ['cli-darwin-amd64', 'ferryx-cli-darwin-amd64'],
    linux: ['cli-linux-arm64', 'ferryx-cli-linux-arm64'],
    windows: ['cli-windows-amd64', 'ferryx-cli-windows-amd64.exe'],
  }[platform];
  const bytes = Buffer.from(`fixture: ${kind}\n`);
  writeFileSync(join(dir, name), bytes);
  return {
    kind, name, relPath: `${platform}/${name}`, bytes: bytes.length,
    sha256: createHash('sha256').update(bytes).digest('hex'), signatureRelPath: null, targets: [],
  };
}
