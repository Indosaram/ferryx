import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, ErrorNote, Loading, Row, RowGroup, Screen, space, Text } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useMailStore } from "../data";
import { FastAlertsOffer } from "../settings/FastAlerts";
import { GraphOffer } from "./GraphOffer";
import type { MailAccountParams } from "./screens";
import { SetupStep } from "./SetupStep";

const LANGUAGES = ["en", "ko", "ja", "zh", "es", "fr", "de", "pt", "ru", "it", "ar", "hi"];

function phoneLanguage(): string {
  const language = Intl.DateTimeFormat().resolvedOptions().locale.split("-")[0] ?? "";
  return LANGUAGES.includes(language) ? language : "en";
}

/** After the account exists: how to translate, then what mail can do. */
export function AddedScreen({ navigation, route }: NativeStackScreenProps<MailAccountParams, "MailAdded">) {
  const { account, folders } = route.params;
  const { source } = useMailStore();
  const { data } = useAccount();
  const [translated, setTranslated] = useState(false);
  /** Undefined while it is being looked up. */
  const [hasKey, setHasKey] = useState<boolean>();
  const say = strings.mail;
  useEffect(() => {
    let over = false;
    source.call("GetAiConfig", "").then((config) => config !== null, () => false).then((has) => void (over || setHasKey(has)));
    return () => {
      over = true;
    };
  }, [source]);

  const choose = (provider: "byok" | "skip") => {
    data.setPreference("mailTranslation", { provider, defaultTargetLang: phoneLanguage(), alwaysTranslateFrom: [] }).catch((error: unknown) => console.warn("[mail] the translation setting was not saved", error));
    setTranslated(true);
  };
  const extras = (
    <>
      {folders ? null : <ErrorNote message={say.credentials.foldersFailed} />}
      <GraphOffer account={account} />
    </>
  );
  if (!translated) {
    const chosen = data.preference("mailTranslation")?.provider;
    return (
      <Screen testID="mail-translation">
        <View style={{ gap: space.l }}>
          <SetupStep step={3} />
          {extras}
          <View style={{ paddingHorizontal: space.l, gap: space.s }}>
            <Text variant="title" accessibilityRole="header">{say.translation.title}</Text>
            <Text color="textSecondary">{say.translation.intro}</Text>
          </View>
          {hasKey === undefined ? (
            <Loading inline label={say.preparing} />
          ) : (
            <RowGroup>
              <Row testID="translate-byok" title={say.translation.cloud} detail={hasKey ? say.translation.cloudDetail : say.translation.cloudNeedsKey} value={hasKey ? say.translation.recommended : undefined} selected={chosen === "byok"} onPress={() => choose("byok")} />
              <Row testID="translate-later" title={say.translation.later} detail={say.translation.laterDetail} selected={chosen === "skip"} onPress={() => choose("skip")} />
            </RowGroup>
          )}
        </View>
      </Screen>
    );
  }
  const features = [
    ["folder", say.added.smart, say.added.smartDetail],
    ["chat", say.added.assistant, say.added.assistantDetail],
    ["search", say.added.search, say.added.searchDetail],
    ["lock", say.added.privacy, say.added.privacyDetail],
  ] as const;
  return (
    <Screen testID="mail-added">
      <View style={{ gap: space.l }}>
        <SetupStep step={4} />
        {extras}
        <FastAlertsOffer account={account} />
        <View style={{ paddingHorizontal: space.l, gap: space.s }}>
          <Text variant="title" accessibilityRole="header">{say.added.title}</Text>
          <Text color="textSecondary">{say.added.body}</Text>
        </View>
        <RowGroup>
          {features.map(([icon, title, detail]) => (
            <Row key={title} icon={icon} title={title} detail={detail} />
          ))}
        </RowGroup>
        <View style={{ paddingHorizontal: space.l }}>
          <Button testID="mail-done" kind="primary" wide label={say.added.done} onPress={() => navigation.popTo("Mail")} />
        </View>
      </View>
    </Screen>
  );
}
