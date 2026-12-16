import { useState } from "react";
import { KeyRound } from "lucide-react";

import { SegmentedControl } from "../ui/SegmentedControl";
import { SettingsHeading } from "./primitives";
import { VaultAuditSection } from "./vault/VaultAuditSection";
import { VaultDevicesSection } from "./vault/VaultDevicesSection";
import { VaultMcpSection } from "./vault/VaultMcpSection";
import { VaultPolicySection } from "./vault/VaultPolicySection";
import { VaultRemotePinsSection } from "./vault/VaultRemotePinsSection";
import { VaultSecretsSection } from "./vault/VaultSecretsSection";

type VaultTab = "secrets" | "remote" | "policy" | "audit" | "devices" | "mcp";

const TABS: readonly { value: VaultTab; label: string }[] = [
  { value: "secrets", label: "Secrets" },
  { value: "remote", label: "Remote pins" },
  { value: "policy", label: "Policy" },
  { value: "audit", label: "Audit" },
  { value: "devices", label: "Devices" },
  { value: "mcp", label: "Agent MCP" },
];

/** The agent vault: what agents may reach, under which policy, on which devices. */
export function VaultSection() {
  const [tab, setTab] = useState<VaultTab>("secrets");

  return (
    <section aria-labelledby="settings-vault-heading">
      <SettingsHeading
        icon={<KeyRound />}
        title="Vault"
        description="The agent vault: secrets agents may reach, the remote commands they may run, the policy that governs both, and the machines it syncs to."
      />
      <h2 id="settings-vault-heading" className="sr-only">Vault</h2>
      <SegmentedControl
        label="Vault sections"
        value={tab}
        onChange={setTab}
        options={TABS.map((option) => ({ value: option.value, label: option.label }))}
      />
      <div className="pt-4">
        {tab === "secrets" ? <VaultSecretsSection /> : null}
        {tab === "remote" ? <VaultRemotePinsSection /> : null}
        {tab === "policy" ? <VaultPolicySection /> : null}
        {tab === "audit" ? <VaultAuditSection /> : null}
        {tab === "devices" ? <VaultDevicesSection /> : null}
        {tab === "mcp" ? <VaultMcpSection /> : null}
      </div>
    </section>
  );
}
