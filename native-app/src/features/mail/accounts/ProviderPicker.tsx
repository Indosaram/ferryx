import type { NavigationProp } from "@react-navigation/native";
import { useState } from "react";

import { isOAuthProvider, isPrimaryProviderId, PROVIDERS } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { strings } from "../../../strings";
import { Button, Row, RowGroup } from "../../../ui";
import type { MailAccountParams } from "./screens";

export type ProviderChoice = Pick<NavigationProp<MailAccountParams>, "navigate">;

/** The common providers first; the others are one press away. */
export function ProviderPicker({ navigation }: { navigation: ProviderChoice }) {
  const [all, setAll] = useState(false);
  const say = strings.mail.setup;
  return (
    <>
      <RowGroup title={say.choose}>
        {PROVIDERS.filter(({ id }) => all || isPrimaryProviderId(id)).map(({ id, nameFallback, descriptionFallback }) => (
          <Row
            key={id}
            testID={`provider-${id}`}
            icon="mail"
            title={nameFallback}
            detail={descriptionFallback}
            opens
            onPress={() => (isOAuthProvider(id) ? navigation.navigate("MailSignIn", { provider: id }) : navigation.navigate("MailCredentials", { provider: id }))}
          />
        ))}
        <Row testID="provider-exchange" icon="mail" title={say.exchange} detail={say.exchangeDetail} opens onPress={() => navigation.navigate("MailExchange")} />
      </RowGroup>
      <Button testID="providers-more" kind="plain" label={all ? say.fewer : say.more} onPress={() => setAll(!all)} />
    </>
  );
}
