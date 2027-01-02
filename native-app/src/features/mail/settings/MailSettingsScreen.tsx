import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { View } from "react-native";

import { type IconName, Row, RowGroup, Screen, space, SwitchRow } from "../../../ui";
import { useMailStore } from "../data";
import type { MailParams } from "../lists/params";
import { useBehavior } from "../reader/settings";
import { settingsWords as say } from "./words/home";

const PLACES = [
  ["edit", say.behavior, "MailBehavior"],
  ["document", say.signatures, "MailSignatures"],
  ["copy", say.templates, "MailTemplates"],
  ["filter", say.rules, "MailRules"],
  ["lock", say.security, "MailSecurity"],
  ["calendar", say.calendar, "MailCalendarSettings"],
] as const satisfies readonly (readonly [IconName, string, keyof MailParams])[];

/** Where every mail setting starts. */
export function MailSettingsScreen({ navigation }: NativeStackScreenProps<MailParams, "MailSettings">) {
  const { source } = useMailStore();
  const { prefs, set, state } = useBehavior();
  return (
    <Screen testID="mail-settings">
      <View style={{ gap: space.m }}>
        <RowGroup>
          <Row testID="settings-MailAccounts" icon="person" title={say.accounts} opens onPress={() => navigation.navigate("MailAccounts")} />
          {source.kind === "phone" ? <Row testID="settings-MailAlerts" icon="notifications" title={say.alerts} detail={say.alertsDetail} opens onPress={() => navigation.navigate("MailAlerts")} /> : null}
        </RowGroup>
        <RowGroup>
          {PLACES.map(([icon, title, screen]) => (
            <Row key={screen} testID={`settings-${screen}`} icon={icon} title={title} opens onPress={() => navigation.navigate(screen)} />
          ))}
        </RowGroup>
        <RowGroup title={say.newMail}>
          <Row
            testID="settings-check"
            title={say.check}
            value={say.every[prefs.sync_interval]}
            disabled={state !== "ready"}
            choices={Object.entries(say.every).map(([minutes, label]) => ({ label, selected: prefs.sync_interval === Number(minutes), onSelect: () => set("sync_interval", Number(minutes)) }))}
          />
          <SwitchRow testID="settings-sound" title={say.sound} detail={say.soundDetail} on={prefs.sound_enabled} disabled={state !== "ready"} onChange={(on) => set("sound_enabled", on)} />
        </RowGroup>
      </View>
    </Screen>
  );
}
