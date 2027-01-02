import { View } from "react-native";

import { ErrorNote, Loading, type MenuAction, Row, RowGroup, Screen, space, SwitchRow } from "../../../ui";
import { useMailStore } from "../data";
import { useBehavior, useSetting } from "../reader/settings";
import { SyncSection } from "./SyncSection";
import { behaviorWords as say } from "./words/behavior";

const UNDO_SECONDS = [0, 5, 10, 30];
const ASSISTANT_SECONDS = [10, 20, 30, 60];
const FONTS = { "system-ui": say.composition.fonts.system, Georgia: say.composition.fonts.georgia, "Courier New": say.composition.fonts.courier };

/** The engine takes one of these, and 30 seconds for anything else. */
export const assistantDelayOf = (stored: unknown): number => (ASSISTANT_SECONDS.includes(Number(stored)) ? Number(stored) : 30);

const seconds = (count: number) => (count === 0 ? say.composition.immediately : say.composition.seconds(count));
const choicesOf = <T,>(options: readonly T[], now: T, label: (option: T) => string, choose: (option: T) => void): MenuAction[] =>
  options.map((option) => ({ label: label(option), selected: option === now, onSelect: () => choose(option) }));

/** How mail is written and sent, and the sync of what was decided about it. */
export function BehaviorScreen() {
  const { source } = useMailStore();
  const { prefs, set, state, retry } = useBehavior();
  const [assistant, setAssistant] = useSetting("agent.mail_send_delay_seconds", assistantDelayOf);
  const font = prefs.email_body_font_family in FONTS ? (prefs.email_body_font_family as keyof typeof FONTS) : "system-ui";
  return (
    <Screen testID="mail-behavior-screen">
      <View style={{ gap: space.m }}>
        {state === "reading" ? (
          <Loading label={say.loading} inline />
        ) : state === "failed" ? (
          <ErrorNote message={say.errors.loadFailed} action={{ label: say.retry, onPress: retry }} />
        ) : (
          <RowGroup title={say.composition.title}>
            <Row
              testID="behavior-undo-send"
              title={say.composition.undoSendDelay}
              detail={say.composition.undoSendDelayDetail}
              value={seconds(prefs.undo_send_delay)}
              choices={choicesOf(UNDO_SECONDS, prefs.undo_send_delay, seconds, (next) => set("undo_send_delay", next))}
            />
            <Row
              testID="behavior-agent-send-delay"
              title={say.composition.agentSendDelay}
              detail={say.composition.agentSendDelayDetail}
              value={seconds(assistant)}
              choices={choicesOf(ASSISTANT_SECONDS, assistant, seconds, (next) => setAssistant(() => next))}
            />
            <SwitchRow
              testID="behavior-auto-save"
              title={say.composition.autoSaveDrafts}
              detail={say.composition.autoSaveDraftsDetail}
              on={prefs.auto_save_drafts}
              onChange={(on) => set("auto_save_drafts", on)}
            />
            <Row
              testID="behavior-font"
              title={say.composition.fontFamily}
              detail={say.composition.fontFamilyDetail}
              value={FONTS[font]}
              choices={choicesOf(Object.keys(FONTS) as (keyof typeof FONTS)[], font, (one) => FONTS[one], (next) => set("email_body_font_family", next))}
            />
          </RowGroup>
        )}
        {source.kind === "phone" ? <SyncSection /> : null}
      </View>
    </Screen>
  );
}
