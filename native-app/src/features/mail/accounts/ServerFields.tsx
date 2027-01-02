import { View } from "react-native";

import { strings } from "../../../strings";
import { Menu, Row, RowGroup, space, Text, TextField } from "../../../ui";
import type { Wire } from "../data";
import type { ServerForm } from "./servers";

const ENCRYPTIONS = ["Tls", "StartTls", "None"] as const satisfies readonly Wire.Encryption[];
const POP3_ENCRYPTIONS = ["Tls", "StartTls"] as const satisfies readonly Wire.Encryption[];

export type ServerFieldsProps = { servers: ServerForm; protocol: string; disabled: boolean; onChange: (change: Partial<ServerForm>) => void };

/** Both mail servers of an account. */
export function ServerFields({ servers, protocol, disabled, onChange }: ServerFieldsProps) {
  const say = strings.mail.credentials;
  const field = { disabled, autoCapitalize: "none", autoCorrect: false } as const;
  const incomingEncryptions = protocol.toUpperCase() === "POP3" ? POP3_ENCRYPTIONS : ENCRYPTIONS;
  return (
    <View style={{ gap: space.l }}>
      <Heading>{say.incoming(protocol)}</Heading>
      <TextField {...field} testID="imap-host" label={say.server} placeholder="imap.example.com" inputMode="url" value={servers.imapHost} onChangeText={(imapHost) => onChange({ imapHost })} />
      <TextField {...field} testID="imap-port" label={say.port} inputMode="numeric" value={servers.imapPort} onChangeText={(imapPort) => onChange({ imapPort })} />
      <EncryptionRow name="imap-encryption" value={servers.imapEncryption} options={incomingEncryptions} disabled={disabled} onChange={(imapEncryption) => onChange({ imapEncryption })} />
      <Heading>{say.outgoing}</Heading>
      <TextField {...field} testID="smtp-host" label={say.server} placeholder="smtp.example.com" inputMode="url" value={servers.smtpHost} onChangeText={(smtpHost) => onChange({ smtpHost })} />
      <TextField {...field} testID="smtp-port" label={say.port} inputMode="numeric" value={servers.smtpPort} onChangeText={(smtpPort) => onChange({ smtpPort })} />
      <EncryptionRow name="smtp-encryption" value={servers.smtpEncryption} options={ENCRYPTIONS} disabled={disabled} onChange={(smtpEncryption) => onChange({ smtpEncryption })} />
    </View>
  );
}

function Heading({ children }: { children: string }) {
  return (
    <Text variant="headline" accessibilityRole="header" style={{ paddingHorizontal: space.l }}>
      {children}
    </Text>
  );
}

function EncryptionRow({ name, value, options, disabled, onChange }: { name: string; value: Wire.Encryption; options: readonly Wire.Encryption[]; disabled: boolean; onChange: (value: Wire.Encryption) => void }) {
  const say = strings.mail.credentials;
  return (
    <RowGroup>
      <Menu actions={options.map((encryption) => ({ label: say.encryptions[encryption], selected: encryption === value, disabled, onSelect: () => onChange(encryption) }))}>
        {(open) => <Row testID={name} title={say.encryption} value={say.encryptions[value]} disabled={disabled} onPress={open ?? undefined} />}
      </Menu>
    </RowGroup>
  );
}
