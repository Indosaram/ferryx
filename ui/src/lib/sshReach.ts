/** Whether the saved SSH host `sshHostId` reaches the paired machine of `host`. */
export function reachesBySsh(
  host: { sshHostId?: string | null; sshAliasHostIds?: string[] },
  sshHostId: string,
): boolean {
  return host.sshHostId === sshHostId || (host.sshAliasHostIds?.includes(sshHostId) ?? false);
}
