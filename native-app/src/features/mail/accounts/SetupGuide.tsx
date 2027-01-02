import { View } from "react-native";

import { PROVIDER_SETUP_GUIDES, type ProviderId } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { space, Text } from "../../../ui";

const SERVERS: readonly (readonly [domain: string, provider: ProviderId])[] = [
  ["naver.com", "naver"],
  ["daum.net", "daum"],
  ["kakao.com", "kakao"],
  ["yahoo.com", "yahoo"],
  ["me.com", "icloud"],
];

/** The provider whose mail server this is, if it has a guide. */
export const providerOfServer = (server: string): ProviderId | undefined =>
  SERVERS.find(([domain]) => `.${server.toLowerCase()}`.endsWith(`.${domain}`))?.[1];

/** How to make an app password at the provider. Nothing for a provider that needs none. */
export function SetupGuide({ provider }: { provider: ProviderId | undefined }) {
  const guide = provider && PROVIDER_SETUP_GUIDES[provider];
  if (!guide) return null;
  return (
    <View style={{ paddingHorizontal: space.l, gap: space.xs }}>
      <Text variant="headline">{guide.titleFallback}</Text>
      {guide.steps.map(([key, text], at) => (
        <Text key={key} color="textSecondary">{`${at + 1}. ${text}`}</Text>
      ))}
    </View>
  );
}
