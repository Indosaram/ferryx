import { ScrollView, StyleSheet } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { Row, RowGroup, SwitchRow, space } from "../../../ui";
import { useAccount, usePhoneData } from "../../account/AccountProvider";
import { Overlay } from "./Overlay";

const say = strings.chat.menu;
const MODES = ["all", "hide-successful", "hide-all", "zen"] as const;
const LEVELS = ["status-only", "status-and-messages", "everything"] as const;

export type OptionsSheetProps = { onFind: () => void; /** Null where the computer cannot search. */ onHistory: (() => void) | null; onClose: () => void };

export function OptionsSheet({ onFind, onHistory, onClose }: OptionsSheetProps) {
  const { data } = useAccount();
  const { bottom } = useSafeAreaInsets();
  const mode = usePhoneData((phone) => phone.preference("toolCallVisibility"));
  const level = usePhoneData((phone) => phone.preference("announceLevel"));
  const math = usePhoneData((phone) => phone.preference("renderMath"));
  return (
    <Overlay testID="chat-options" title={say.title} onClose={onClose}>
      <ScrollView contentContainerStyle={[styles.body, { paddingBottom: bottom + space.l }]}>
        <RowGroup footer={onHistory ? undefined : strings.chat.history.unavailable}>
          <Row testID="option-find" icon="search" title={say.find} onPress={onFind} />
          <Row testID="option-history" icon="sessions" title={say.history} disabled={!onHistory} onPress={onHistory ?? undefined} />
        </RowGroup>
        <RowGroup title={say.calls}>
          {MODES.map((value) => <Row key={value} testID={`calls-${value}`} title={say.modes[value]} selected={mode === value} onPress={() => void data.setPreference("toolCallVisibility", value)} />)}
        </RowGroup>
        <RowGroup>
          <SwitchRow testID="option-math" title={say.math} on={math} onChange={(on) => void data.setPreference("renderMath", on)} />
        </RowGroup>
        <RowGroup title={say.announce}>
          {LEVELS.map((value) => <Row key={value} testID={`announce-${value}`} title={say.levels[value]} selected={level === value} onPress={() => void data.setPreference("announceLevel", value)} />)}
        </RowGroup>
      </ScrollView>
    </Overlay>
  );
}

const styles = StyleSheet.create({ body: { gap: space.l } });
