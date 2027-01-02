import { useNavigation } from "@react-navigation/native";
import { useEffect, useRef, useState } from "react";
import { type NativeSyntheticEvent, StyleSheet, TextInput, type TextInputContentSizeChangeEventData, View } from "react-native";
import { useKeyboardState } from "react-native-keyboard-controller";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { strings } from "../../../strings";
import { Button, CONTENT_WIDTH, haptic, Icon, IconButton, Loading, Menu, type MenuAction, radius, space, Text, TOUCH, Touch, type, useTheme } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { Continuation } from "../controls/Continuation";
import { PromptCard, type PromptCardHandle } from "../controls/PromptCard";
import { rememberModels } from "../controls/nextChat";
import type { ChatSheetNavigation } from "../controls/screens";
import { agentDisplayNameForType } from "../controls/shared";
import type { ComposerProps } from "../transcript/contract";
import { ContextRing } from "./ContextRing";
import { type Desk, deskKey, removeDesk, setDesk } from "./desk";
import { NoticeLine, Suggestions, Tiles } from "./Parts";
import { type Decision, Shelf, type ShelfHandle } from "./Shelf";
import { Held, Queue, Unconfirmed } from "./Tray";
import { type Composing, useComposer, type When } from "./useComposer";
import { useKeys } from "./useKeys";

const TALLEST = 220;

/** Where a chat is written and controlled. Sits below the transcript. */
export function Composer(props: ComposerProps) {
  const { lane, facts } = props;
  const box = useComposer(props);
  const { colors } = useTheme();
  const { bottom } = useSafeAreaInsets();
  /** The chat as a whole makes room for the keyboard. */
  const typing = useKeyboardState((keyboard) => keyboard.isVisible);
  const { data } = useAccount();
  const input = useRef<TextInput>(null);
  const shelf = useRef<ShelfHandle>(null);
  const card = useRef<PromptCardHandle>(null);
  const [writing, setWriting] = useState(false);
  const [height, setHeight] = useState(0);
  const say = strings.chatWriting;
  const navigation = useNavigation<ChatSheetNavigation>();
  const { prompting: { asked }, draft, control, suggestions } = box;
  const key = deskKey(lane);

  // The sheets above the chat work with this message box.
  const desk = useRef<Desk | null>(null);
  useEffect(() => {
    const next: Desk = {
      lane, facts, controls: control.controls, change: control.change,
      insert: (text) => draft.insert(text),
      draft: draft.draft,
      clear: () => box.stores.drafts.set(box.place, ""),
    };
    desk.current = next;
    setDesk(key, next);
  });
  useEffect(() => () => removeDesk(key, desk.current), [key]);

  /** Only some agents take a message while they work. */
  const steer = facts.composer?.followUp.steer === true;
  const agent = lane.session.agentType ?? null;
  const models = facts.composer?.models ?? null;
  useEffect(() => {
    if (agent) rememberModels(data, agent, models);
  }, [data, agent, models]);

  const newChat = (withDraft: boolean) => navigation.navigate("NewChat", { machine: lane.machine, session: lane.session.sessionId, ...(withDraft ? { chat: key } : {}) });
  const settings = () => navigation.navigate("ChatSettings", { chat: key });
  const savedDrafts = () => navigation.navigate("SavedDrafts", { chat: key });

  useKeys(({ key: pressed, command, shift, alt }) => {
    if (command && pressed === "enter") {
      const [oldest] = box.queue.rows.filter(({ state }) => state === "queued");
      if (shift) return void (oldest && !asked && box.act({ action: "sendNow", id: oldest.id }));
      return void box.send(facts.running && steer ? "now" : undefined);
    }
    if (command && shift && pressed === "a") return control.nextAccess();
    if (command && pressed === "s") return void (draft.body.trim() === "" ? savedDrafts() : box.save());
    if (command || (alt && pressed !== "up")) return;
    if (alt) {
      const last = box.queue.rows.filter(({ state }) => state === "queued").at(-1);
      return void (last && box.setEditing(last.id));
    }
    if (pressed === "escape") return asked ? shelf.current?.fold() : undefined;
    // Keys that write belong to the text while there is some.
    const free = !input.current?.isFocused() || draft.body === "";
    if (asked && free && /^[1-9]$/.test(pressed)) return card.current?.digit(Number(pressed));
    if (asked && free && (pressed === "left" || pressed === "right")) return shelf.current?.step(pressed === "left" ? -1 : 1);
    if ((pressed === "up" || pressed === "down") && input.current?.isFocused()) box.recallStep(pressed);
  });

  const decisions: Decision[] = [
    ...box.unresolved.map((message): Decision => ({
      id: message.id,
      content: (
        <Unconfirmed
          message={message}
          onCheck={async () => {
            const found = await box.delivery.check(message);
            if (found === "arrived") box.say(say.unknown.arrived);
            return found;
          }}
          onAgain={() => void box.delivery.again(message).then((result) => box.told(result, { from: "box" }))}
          onEdit={() => void box.delivery.edit(box.place, message).then(() => input.current?.focus())}
          onDiscard={() => void box.delivery.discard(box.place, message)}
        />
      ),
    })),
    ...(asked ? [{
      id: asked.prompt.id,
      content: <PromptCard key={asked.prompt.id} ref={card} asked={asked} prompting={box.prompting} current={box.current} typed={box.typed} onTyped={box.onTyped} onNote={(note) => void box.sendNote(note)} />,
    }] : []),
  ];

  const name = (agent && agentDisplayNameForType(agent)) ?? agent ?? "";
  const notice = box.notice?.offer === "newChat" ? { ...box.notice, action: { label: say.refusals.startWithIt, onPress: () => newChat(true) } } : box.notice;

  return (
          <View style={[styles.place, { backgroundColor: colors.background, borderColor: colors.border, paddingBottom: typing ? 0 : bottom }]}>
        <View style={styles.width}>
          <Shelf ref={shelf} items={decisions} />
          <Continuation lane={lane} />
          <Queue rows={box.queue.rows} running={facts.running} asking={asked !== null} editing={box.editing} onEditing={box.setEditing} onSendNow={({ id }) => void box.act({ action: "sendNow", id })} onInterrupt={(row) => void box.interrupt(row)} onRetry={({ id }) => void box.act({ action: "retry", id })} onEdit={({ id }, text) => box.act({ action: "edit", id, text })} onRemove={({ id }) => void box.act({ action: "remove", id })} />
          <Held rows={box.held} onSend={(row) => void box.sendHeld(row)} onEdit={box.editHeld} onRemove={box.removeHeld} />
          {box.unsaved ? <NoticeLine notice={{ text: say.unsaved, problem: true }} /> : null}
          {notice ? <NoticeLine notice={notice} onDismiss={box.dismiss} /> : null}
          {suggestions ? <Suggestions items={suggestions.items} onPick={box.choose} /> : null}
          <View style={[styles.box, { backgroundColor: colors.control, borderColor: writing ? colors.link : colors.inputBorder }]}>
            <Tiles named={draft.named} files={box.files} uploading={box.attachments.uploading} onDrop={draft.unname} onRemove={(file) => void box.removeAttachment(file)} />
            <TextInput
              ref={input}
              testID="message"
              multiline
              accessibilityLabel={say.message}
              placeholder={asked ? say.answerPlaceholder : say.placeholder(name)}
              placeholderTextColor={colors.textTertiary}
              value={draft.body}
              selection={draft.move}
              onChangeText={box.type}
              onSelectionChange={({ nativeEvent }) => draft.onSelection(nativeEvent.selection)}
              onContentSizeChange={({ nativeEvent }: NativeSyntheticEvent<TextInputContentSizeChangeEventData>) => setHeight(nativeEvent.contentSize.height)}
              onFocus={() => setWriting(true)}
              onBlur={() => setWriting(false)}
              // Return writes a new line, so it also never sends a syllable that is still being composed.
              submitBehavior="newline"
              scrollEnabled={height > TALLEST - 2 * space.s}
              lineBreakStrategyIOS="hangul-word"
              textAlignVertical="top"
              style={[styles.input, { color: colors.text }]}
            />
            <Bar box={box} running={facts.running} steer={steer} used={facts.contextTokens} limit={limitOf(models)} model={models?.choices.find(({ id }) => id === models.current)?.label ?? null} recall={facts.sentPrompts.length > 0} onSettings={settings} onSaved={savedDrafts} />
          </View>
        </View>
      </View>
  );
}

const limitOf = (models: NonNullable<ComposerProps["facts"]["composer"]>["models"] | null): number | null => models?.choices.find(({ id }) => id === models.current)?.contextTokens ?? null;

type BarProps = { box: Composing; running: boolean; steer: boolean; used: number | null; limit: number | null; model: string | null; recall: boolean; onSettings: () => void; onSaved: () => void };

function Bar({ box, running, steer, used, limit, model, recall, onSettings, onSaved }: BarProps) {
  const say = strings.chatWriting;
  const { draft: { body, draft }, attachments, stopping, control, onTheWay } = box;
  const empty = draft.trim() === "";
  const attach: readonly MenuAction[] = [
    { label: say.files.photos, icon: "photo", onSelect: () => void attachments.from("photos") },
    { label: say.files.camera, icon: "camera", onSelect: () => void attachments.from("camera") },
    { label: say.files.files, icon: "document", onSelect: () => void attachments.from("files") },
    { label: say.files.paste, icon: "copy", onSelect: () => void box.paste() },
    empty ? { label: say.saved.open, icon: "bookmark", onSelect: onSaved } : { label: say.saved.save, icon: "bookmark", onSelect: () => void box.save() },
    ...(recall && body === "" ? [{ label: say.recall, icon: "undo", onSelect: () => void box.recallStep("up") } as const] : []),
  ];
  return (
    <View style={styles.bar}>
      <Menu actions={attach}>
        {(open) => (open ? <IconButton testID="attach" icon="add" label={say.files.attach} color="textSecondary" onPress={open} /> : <Sign icon="add" label={say.files.attach} testID="attach" />)}
      </Menu>
      <Touch testID="chat-settings" accessibilityLabel={[say.controls.open, control.pending ?? model].filter(Boolean).join(", ")} feedback="dim" onPress={onSettings} style={styles.settings}>
        <Icon name="settings" size={18} color="textSecondary" />
        {control.pending ?? model ? <Text variant="caption" color="textSecondary" numberOfLines={1} style={styles.model}>{control.pending ?? model}</Text> : null}
      </Touch>
      <ContextRing used={used} limit={limit} />
      <View style={styles.gap} />
      {running ? (
        <Touch testID="stop" accessibilityLabel={stopping.armed ? say.stopArmedLabel : say.stop} feedback="dim" onPress={stopping.press} style={styles.stop}>
          {stopping.armed ? <Text variant="caption" color="danger">{say.stopArmed}</Text> : null}
          <Icon name="stop" size={24} color={stopping.armed ? "danger" : "text"} />
        </Touch>
      ) : null}
      {onTheWay ? <Loading label={say.queue.sending} inline /> : running && empty ? null : <SendButton running={running} steer={steer} asking={box.prompting.asked !== null} disabled={empty || attachments.uploading > 0 || box.prompting.busy} onSend={(when) => void box.send(when)} />}
    </View>
  );
}

function SendButton({ running, steer, asking, disabled, onSend }: { running: boolean; steer: boolean; asking: boolean; disabled: boolean; onSend: (when?: When) => void }) {
  const say = strings.chatWriting;
  const { colors } = useTheme();
  const choices: readonly MenuAction[] = [
    ...(running ? [
      { label: say.later, icon: "snooze", onSelect: () => onSend("later") } as const,
      ...(steer ? [{ label: say.now, icon: "send", onSelect: () => onSend("now") } as const] : []),
    ] : []),
    { label: say.hold, icon: "bookmark", onSelect: () => onSend("hold") },
  ];
  const label = asking ? say.prompt.sendAnswer : running ? say.sendQueued : say.send;
  return (
    <Menu actions={disabled ? [] : choices} onLongPress>
      {(open) => (
        <Touch testID="send" accessibilityLabel={label} accessibilityState={{ disabled }} disabled={disabled} round feedback="dim" onPress={() => onSend()} onLongPress={open ?? undefined} style={[styles.send, { backgroundColor: colors.primary }, disabled && styles.disabled]}>
          <Icon name="send" size={20} color="onPrimary" />
        </Touch>
      )}
    </Menu>
  );
}

/** iOS opens the menu itself. */
const Sign = ({ icon, label, testID }: { icon: "add"; label: string; testID: string }) => (
  <View testID={testID} accessible accessibilityRole="button" accessibilityLabel={label} style={styles.sign}>
    <Icon name={icon} size={24} color="textSecondary" />
  </View>
);

const styles = StyleSheet.create({
  place: { borderTopWidth: StyleSheet.hairlineWidth, alignItems: "center" },
  width: { width: "100%", maxWidth: CONTENT_WIDTH },
  box: { margin: space.s, borderWidth: 1, borderRadius: radius.card },
  input: { ...type.body, minHeight: TOUCH, maxHeight: TALLEST, paddingHorizontal: space.m, paddingVertical: space.m },
  bar: { flexDirection: "row", alignItems: "center", minHeight: TOUCH, paddingRight: space.xs, paddingBottom: space.xs },
  settings: { minHeight: TOUCH, minWidth: TOUCH, flexShrink: 1, flexDirection: "row", alignItems: "center", justifyContent: "center", gap: space.xs, paddingHorizontal: space.s },
  model: { flexShrink: 1 },
  gap: { flex: 1 },
  stop: { minHeight: TOUCH, minWidth: TOUCH, flexDirection: "row", alignItems: "center", justifyContent: "center", gap: space.xs, paddingHorizontal: space.s },
  send: { width: TOUCH, height: TOUCH, borderRadius: TOUCH / 2, alignItems: "center", justifyContent: "center" },
  disabled: { opacity: 0.45 },
  sign: { minWidth: TOUCH, minHeight: TOUCH, alignItems: "center", justifyContent: "center" },
});
