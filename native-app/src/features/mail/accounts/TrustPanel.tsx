import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, ErrorNote, Loading, space, Text } from "../../../ui";
import type { ServerTrust } from "./useServerTrust";

/** The servers that were looked up, and the certificate of a server on this device. */
export function TrustPanel({ trust }: { trust: ServerTrust }) {
  const say = strings.mail.credentials;
  const { discovery, certificate } = trust;
  const settings = discovery && "settings" in discovery ? discovery.settings : null;
  return (
    <View style={{ gap: space.m }}>
      {discovery?.status === "searching" ? <Loading inline label={say.searching} /> : null}
      {discovery?.status === "manual" ? <ErrorNote message={discovery.refused ? say.refused : say.notFound} /> : null}
      {settings ? (
        <View testID="servers-found" style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="headline">{say.found}</Text>
          <Text color="textSecondary">{`IMAP ${settings.imap_host}:${settings.imap_port} (${say.encryptions[settings.imap_encryption]})`}</Text>
          <Text color="textSecondary">{`SMTP ${settings.smtp_host}:${settings.smtp_port} (${say.encryptions[settings.smtp_encryption]})`}</Text>
        </View>
      ) : null}
      {settings?.redirected_to ? <ErrorNote message={say.redirected(settings.redirected_to)} /> : null}
      {discovery?.status === "found" ? (
        <View style={{ paddingHorizontal: space.l }}>
          <Button testID="use-servers" label={say.useServers} onPress={trust.confirmServers} />
        </View>
      ) : null}
      {certificate ? (
        <View testID="certificate" style={{ gap: space.m }}>
          <View style={{ paddingHorizontal: space.l, gap: space.s }}>
            <Text variant="headline">{say.certificate}</Text>
            <Text color="textSecondary">{certificate.status === "confirmed" ? say.certificateConfirmed : say.certificateHint}</Text>
            {certificate.fingerprint ? (
              <Text selectable variant="mono">
                {certificate.fingerprint}
              </Text>
            ) : null}
          </View>
          {certificate.status === "changed" ? <ErrorNote message={say.certificateChanged} /> : null}
          {certificate.status === "failed" ? <ErrorNote message={say.certificateFailed} /> : null}
          <View style={{ paddingHorizontal: space.l }}>
            {certificate.status === "shown" ? (
              <Button testID="confirm-certificate" label={say.confirmCertificate} onPress={trust.confirmCertificate} />
            ) : certificate.status === "confirmed" ? null : (
              <Button testID="show-certificate" label={say.showCertificate} busy={certificate.status === "reading"} onPress={() => void trust.readCertificate()} />
            )}
          </View>
        </View>
      ) : null}
    </View>
  );
}
