import { describe, expect, it } from "vitest";
import { machineRowName, matchesQuery, mergePairedHosts } from "./remoteModel";
import { groupMachines } from "../../../lib/machineGroups";
import type { RemoteHostState } from "../../../state/remoteHostStore";
import type { AccountMachineView } from "../../../remote/accountSession";
import type { SshHost } from "../../../lib/sshHosts";

function accountMachine(machineId: string, displayName: string): AccountMachineView {
  return {
    machineRecordId: `rec-${machineId}`,
    machineId,
    displayName,
    publicKey: "",
    attachPublicKey: "",
    relayOrigin: "https://relay.ferryx.dev",
    platform: "linux",
    online: true,
    enrollmentEpoch: 1,
    lastSeenAt: 0,
  };
}

describe("machineRowName", () => {
  it("prefers the local label, then a real hostname, then a short machine id", () => {
    expect(machineRowName("noye-box", "grok-bot-vm-405629251", "4fa4ca2f-c9d9")).toBe("noye-box");
    expect(machineRowName(undefined, "grok-bot-vm-405629251", "4fa4ca2f-c9d9")).toBe("grok-bot-vm-405629251");
    expect(machineRowName(undefined, "(none)", "547d1fd2-d39b")).toBe("Machine 547d1fd2");
    expect(machineRowName("Machine", "(none)", null)).toBe("Machine");
  });
});

describe("mergePairedHosts", () => {
  it("names a placeholder-hostname machine by id, so a search for 'no' does not match it", () => {
    const state = { hosts: {} } as unknown as RemoteHostState;
    const [row] = mergePairedHosts([accountMachine("547d1fd2-d39b", "(none)")], state, "https://relay.ferryx.dev");
    expect(row.name).toBe("Machine 547d1fd2");
    expect(matchesQuery({ kind: "paired", id: row.hostId, name: row.name, host: row }, "no")).toBe(false);
  });
});

describe("mergePairedHosts route fields", () => {
  it("keeps the local ssh link and published origins so SSH aliases group under the account machine", () => {
    const hostId = "https://relay.ferryx.dev/host/box";
    const publishedOrigins = [{ kind: "lan", origin: "http://10.0.0.7:7777", observedAt: 1 }];
    const state = {
      hosts: { [hostId]: { hostId, name: "box", address: "", transport: "relay", authStatus: "paired", online: true, machineId: "box", grantScope: "machine", sshHostId: "ssh-box", publishedOrigins } },
    } as unknown as RemoteHostState;
    const paired = mergePairedHosts([accountMachine("box", "box-hostname")], state, "https://relay.ferryx.dev");
    expect(paired[0].sshHostId).toBe("ssh-box");
    expect(paired[0].publishedOrigins).toEqual(publishedOrigins);

    const ssh = [
      { id: "ssh-box", label: "linked", hostname: "10.0.0.5" },
      { id: "ssh-ip", label: "by-ip", hostname: "10.0.0.7" },
      { id: "ssh-other", label: "other", hostname: "10.0.0.6" },
    ] as SshHost[];
    const groups = groupMachines(paired, ssh, { nowMs: 0 });
    const boxGroup = groups.find((group) => group.paired?.hostId === hostId);
    expect(boxGroup?.sshAliases.map((host) => host.id).sort()).toEqual(["ssh-box", "ssh-ip"]);
    expect(groups.filter((group) => !group.paired).map((group) => group.sshAliases[0].id)).toEqual(["ssh-other"]);
  });
});
