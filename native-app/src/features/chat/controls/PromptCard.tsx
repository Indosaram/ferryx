import { type ReactNode, type Ref, useEffect, useImperativeHandle, useState } from "react";
import { ScrollView, StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { Button, haptic, Icon, IconButton, Menu, type MenuAction, radius, space, Text, TextField, Touch, useTheme } from "../../../ui";
import type { ChatLane } from "../transcript/contract";
import { AnswerFiles, useAnswerFiles } from "./AnswerFiles";
import { useOpenTerminal } from "./openTerminal";
import type { Asked } from "./prompt";
import { type Answer, type Prompt, referenceAnswerTextWithAttachments, referenceApprovalRows, referenceOptionRemembers, referenceSelectableIndices } from "./shared";
import type { Prompting } from "./usePrompt";

/** An option that was typed or chosen with a key and still has to be confirmed. */
export type Typed = { readonly promptId: string; readonly answer: Answer };
export type PromptCardHandle = { /** The key with this number was pressed. */ digit(number: number): void };
export type PromptCardProps = {
  readonly asked: Asked;
  readonly prompting: Prompting;
  readonly current: () => ChatLane;
  readonly typed: Typed | null;
  readonly onTyped: (typed: Typed | null) => void;
  /** What the agent should do instead, once it took the refusal. */
  readonly onNote: (note: string) => void;
  readonly ref?: Ref<PromptCardHandle>;
};

const recommended = /\s*\(recommended\)$/i;
const labelOf = (prompt: Prompt, index: number) => (prompt.options[index]?.label ?? "").replace(recommended, "");

export function PromptCard({ asked, prompting, current, typed, onTyped, onNote, ref }: PromptCardProps) {
  const { prompt } = asked;
  const say = strings.chatWriting.prompt;
  const [problem, setProblem] = useState<string | null>(null);
  const [ticked, setTicked] = useState<readonly number[]>([]);
  const [own, setOwn] = useState("");
  const [noting, setNoting] = useState(false);
  const files = useAnswerFiles(current);
  const openTerminal = useOpenTerminal();
  const { busy } = prompting;
  useEffect(() => {
    setProblem(null);
    setTicked([]);
    setOwn("");
    setNoting(false);
  }, [prompt.id]);

  const selectable = referenceSelectableIndices(prompt);
  const approval = referenceApprovalRows(prompt);
  const answerable = !busy && prompt.answerStatus === undefined && prompt.fallback !== true;
  const canPick = answerable && files.paths !== null;

  const send = async (answer: Answer) => {
    if (!answerable) return;
    haptic("commit");
    setProblem(null);
    const answered = await prompting.answer(asked, answer);
    if (answered !== "busy") setProblem(answered);
  };
  /** An option with files goes as text, because only text can name them. */
  const pick = (index: number) => {
    if (files.paths === null) return;
    const text = files.paths.length > 0 ? referenceAnswerTextWithAttachments(String(index + 1), files.paths) : null;
    void send(text === null ? { optionIndex: index } : { customText: text });
  };
  const toggle = (index: number) => setTicked((now) => (now.includes(index) ? now.filter((other) => other !== index) : [...now, index]));
  const sendOwn = (words: string) => {
    const text = files.paths && referenceAnswerTextWithAttachments(words, files.paths);
    if (text) void send({ customText: text });
  };
  useImperativeHandle(ref, () => ({
    digit(number) {
      const index = number - 1;
      if (!canPick || !selectable.includes(index)) return;
      if (prompt.multiSelect) toggle(index);
      else if (prompt.kind === "question") pick(index);
      else onTyped({ promptId: prompt.id, answer: { optionIndex: index } });
    },
  }));

  const confirm = typed?.promptId === prompt.id ? typed.answer : null;
  const takesText = prompt.customOptionIndex !== null && prompt.customOptionIndex !== undefined;

  return (
    <View testID="prompt-card" style={styles.card}>
      <ScrollView style={styles.scroll} alwaysBounceVertical={false} keyboardShouldPersistTaps="handled" contentContainerStyle={styles.body}>
        <Steps prompt={prompt} />
        <Text variant="headline" accessibilityRole="header">{prompt.question || prompt.title}</Text>
        {prompt.title !== prompt.question && prompt.question !== "" ? <Text variant="caption" color="textSecondary">{prompt.title}</Text> : null}
        {prompt.body ? <Body>{prompt.body}</Body> : null}
        {prompt.answerStatus === "outcomeUnknown" ? (
          <>
            <Text variant="secondary" color="warning" accessibilityRole="alert">{say.unknown}</Text>
            <Button label={say.unknownDismiss} busy={busy} onPress={() => void prompting.resolve(asked).then((done) => done !== "busy" && setProblem(done ? null : say.dismissFailed))} />
          </>
        ) : prompt.fallback || prompt.answerStatus === "terminalOnly" ? (
          <>
            <Text variant="secondary" color="textSecondary">{openTerminal ? say.unsupported : say.noTerminal}</Text>
            {openTerminal ? <Button testID="prompt-terminal" label={say.openTerminal} icon="terminal" onPress={openTerminal} /> : null}
          </>
        ) : confirm ? (
          <>
            <Text>{say.confirmQuestion(labelOf(prompt, confirm.optionIndex ?? 0))}</Text>
            <View style={styles.pair}>
              <Button label={say.confirm} kind="primary" busy={busy} onPress={() => void send(confirm)} />
              <Button label={say.cancel} disabled={busy} onPress={() => onTyped(null)} />
            </View>
          </>
        ) : approval ? (
          <Approval prompt={prompt} rows={approval} busy={busy || !answerable} noting={noting} onPick={pick} onNote={setNoting} />
        ) : (
          <>
            {selectable.map((index) => (
              <Choice key={index} prompt={prompt} index={index} ticked={prompt.multiSelect ? ticked.includes(index) : undefined} disabled={!canPick} onPress={() => (prompt.multiSelect ? toggle(index) : pick(index))} />
            ))}
            {prompt.multiSelect && selectable.length > 0 ? (
              <Button testID="prompt-submit" label={ticked.length > 0 ? say.submitCount(ticked.length) : say.submit} kind="primary" wide busy={busy} disabled={!canPick || ticked.length === 0}
                onPress={() => {
                  const indices = [...ticked].sort((a, b) => a - b);
                  const text = files.paths && files.paths.length > 0 ? referenceAnswerTextWithAttachments(indices.map((index) => index + 1).join(" "), files.paths) : null;
                  void send(text === null ? { optionIndices: indices } : { customText: text });
                }}
              />
            ) : null}
            {takesText ? <OwnAnswer label={say.custom} action={say.sendAnswer} value={own} busy={busy} ready={files.paths !== null} onChange={setOwn} onSend={() => sendOwn(own)} /> : null}
            {takesText ? (
              <>
                <AnswerFiles files={files} />
                <Button label={say.attach} kind="plain" icon="attach" disabled={busy} onPress={() => void files.add()} />
              </>
            ) : null}
          </>
        )}
        {noting && approval ? <DeclineNote busy={busy} ready={answerable && !confirm} onSend={(note) => void declineWith(note)} /> : null}
        {problem && problem !== say.unknown ? <Text variant="secondary" color="danger" accessibilityRole="alert" accessibilityLiveRegion="polite">{problem}</Text> : null}
      </ScrollView>
    </View>
  );

  /** The agent takes the refusal first. The note is the next message, so it goes only once that arrived. */
  async function declineWith(note: string): Promise<void> {
    if (!approval || !answerable) return;
    setProblem(null);
    const answered = await prompting.answer(asked, { optionIndex: approval.declineIndex });
    if (answered === null) onNote(note);
    else if (answered !== "busy") setProblem(answered);
  }
}

function Steps({ prompt: { steps } }: { prompt: Prompt }) {
  if (!steps || steps.length < 2) return null;
  const at = steps.findIndex(({ current }) => current);
  return <Text variant="caption" color="textSecondary">{at < 0 ? steps.map(({ label }) => label).join(", ") : `${strings.chatWriting.prompt.position(at + 1, steps.length)} ${steps[at]?.label ?? ""}`}</Text>;
}

function Body({ children }: { children: string }) {
  const { colors } = useTheme();
  return (
    <ScrollView horizontal style={[styles.code, { backgroundColor: colors.control }]} contentContainerStyle={styles.codeBody}>
      <Text variant="mono" selectable>{children}</Text>
    </ScrollView>
  );
}

function Choice({ prompt, index, ticked, disabled, onPress }: { prompt: Prompt; index: number; ticked?: boolean; disabled: boolean; onPress: () => void }) {
  const { colors } = useTheme();
  const say = strings.chatWriting.prompt;
  const option = prompt.options[index];
  const label = labelOf(prompt, index);
  const best = recommended.test(option?.label ?? "");
  const remembers = referenceOptionRemembers(label);
  return (
    <Touch
      testID={`prompt-option-${index}`}
      accessibilityRole={ticked === undefined ? "button" : "checkbox"}
      accessibilityLabel={[label, best ? say.recommended : null, option?.description, remembers ? say.remembers : null].filter(Boolean).join(", ")}
      accessibilityState={{ disabled, checked: ticked }}
      disabled={disabled}
      feedback="dim"
      onPress={onPress}
      style={[styles.choice, { backgroundColor: colors.control }, disabled && styles.disabled]}
    >
      {ticked ? <Icon name="check" size={20} color="link" /> : <Text color="textSecondary" style={styles.number}>{index + 1}</Text>}
      <View style={styles.words}>
        <Text>{label}{best ? <Text variant="caption" color="textSecondary">{`  ${say.recommended}`}</Text> : null}</Text>
        {option?.description ? <Text variant="secondary" color="textSecondary">{option.description}</Text> : null}
        {remembers ? <Text variant="caption" color="warning">{say.remembers}</Text> : null}
      </View>
    </Touch>
  );
}

type ApprovalProps = { prompt: Prompt; rows: { acceptIndex: number; declineIndex: number }; busy: boolean; noting: boolean; onPick: (index: number) => void; onNote: (on: boolean) => void };

function Approval({ prompt, rows, busy, noting, onPick, onNote }: ApprovalProps) {
  const say = strings.chatWriting.prompt;
  const more = referenceSelectableIndices(prompt).filter((index) => index !== rows.acceptIndex && index !== rows.declineIndex);
  const actions: readonly MenuAction[] = [
    { label: say.declineNote, icon: "edit", onSelect: () => onNote(!noting) },
    ...more.map((index): MenuAction => {
      const label = labelOf(prompt, index);
      return { label: referenceOptionRemembers(label) ? `${label} (${say.remembers})` : label, onSelect: () => onPick(index) };
    }),
  ];
  return (
    <View style={styles.pair}>
      <Button testID="prompt-approve" label={say.approve} kind="primary" busy={busy} onPress={() => onPick(rows.acceptIndex)} />
      <Button testID="prompt-decline" label={say.decline} disabled={busy} onPress={() => onPick(rows.declineIndex)} />
      <Menu actions={actions}>{(open) => (open ? <IconButton testID="prompt-more" icon="more" label={say.moreOptions} onPress={open} /> : <MoreSign label={say.moreOptions} />)}</Menu>
    </View>
  );
}

/** iOS opens the menu itself. */
const MoreSign = ({ label }: { label: string }): ReactNode => (
  <View testID="prompt-more" accessible accessibilityRole="button" accessibilityLabel={label} style={styles.more}>
    <Icon name="more" size={24} />
  </View>
);

/** What was typed stays while the refusal cannot be sent. */
function DeclineNote({ busy, ready, onSend }: { busy: boolean; ready: boolean; onSend: (note: string) => void }) {
  const [note, setNote] = useState("");
  const say = strings.chatWriting.prompt;
  return <OwnAnswer label={say.note} action={say.noteSend} value={note} busy={busy} ready={ready} onChange={setNote} onSend={() => onSend(note)} />;
}

function OwnAnswer({ label, action, value, busy, ready, onChange, onSend }: { label: string; action: string; value: string; busy: boolean; ready: boolean; onChange: (text: string) => void; onSend: () => void }) {
  return (
    <View style={styles.own}>
      <View style={styles.field}><TextField testID="prompt-own" label={label} value={value} onChangeText={onChange} disabled={busy} submitBehavior="blurAndSubmit" /></View>
      <Button testID="prompt-send-own" label={action} busy={busy} disabled={!ready || value.trim() === ""} onPress={onSend} />
    </View>
  );
}

const styles = StyleSheet.create({
  card: { flexShrink: 1 },
  scroll: { flexGrow: 0, flexShrink: 1 },
  body: { padding: space.l, gap: space.m },
  pair: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.s },
  choice: { minHeight: 48, flexDirection: "row", alignItems: "center", gap: space.m, paddingHorizontal: space.m, paddingVertical: space.m, borderRadius: radius.control, overflow: "hidden" },
  number: { fontVariant: ["tabular-nums"] },
  words: { flex: 1, gap: space.xs / 2 },
  disabled: { opacity: 0.45 },
  code: { maxHeight: 180, borderRadius: radius.control },
  codeBody: { padding: space.m },
  own: { gap: space.s },
  field: { marginHorizontal: -space.l },
  more: { minWidth: 48, minHeight: 48, alignItems: "center", justifyContent: "center" },
});
