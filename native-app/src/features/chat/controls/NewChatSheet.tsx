import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../../strings";
import { AgentLogo, Button, EmptyState, ErrorNote, haptic, Row, RowGroup, Screen, Sheet, space, Text, TextField } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import { useWorktreeActions } from "../../worktrees/useWorktreeActions";
import { useWorktrees } from "../../worktrees/WorktreesProvider";
import { useDesk } from "../composer/desk";
import { newChatPlace } from "../composer/outbox";
import { storesOf } from "../composer/stores";
import { type ChatOptions, type Launched, startChat } from "./launch";
import { Models } from "./Models";
import { EFFORTS, keepNextChat, knownModels, nextChat } from "./nextChat";
import type { ChatSheetParams } from "./screens";
import { agentDisplayNameForType, getChatAgentLaunchCapabilities, LAUNCHABLE_CHAT_AGENTS } from "./shared";
import { Steps } from "./Steps";
import { type At, useWhere } from "./useWhere";

const nameOf = (agent: string) => agentDisplayNameForType(agent) ?? agent;

/** Starts a chat with a chosen agent, model, effort and access. The choice is kept for the next one. */
export function NewChatSheet({ navigation, route: { params } }: NativeStackScreenProps<ChatSheetParams, "NewChat">) {
  const at = useWhere(params.machine, params);
  const say = strings.chatWriting.newChat;
  return (
    <Sheet title={say.title} onClose={navigation.goBack} scrolls>
      <Screen testID="new-chat-sheet">
        {at ? <Form at={at} chat={params.chat} close={navigation.goBack} /> : <EmptyState title={say.gone} />}
      </Screen>
    </Sheet>
  );
}

function Form({ at, chat, close }: { at: At; chat?: string; close: () => void }) {
  const say = strings.chatWriting.newChat;
  const { data } = useAccount();
  const { clock } = useWorktrees();
  const actions = useWorktreeActions();
  const stores = storesOf(data, clock);
  useSyncExternalStore(stores.subscribe, stores.version);
  const desk = useDesk(chat ?? "");
  const [options, setOptions] = useState<ChatOptions>(() => nextChat(data));
  const [other, setOther] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<Exclude<Launched, { state: "started" }> | null>(null);
  const once = useRef(false);
  // The first message is a draft of this worktree until the chat has started.
  const place = useMemo(() => newChatPlace(at.place.section.key, at.place.node.key), [at.place.section.key, at.place.node.key]);
  const first = stores.drafts.read(place).text;
  const brought = useRef(false);
  useEffect(() => {
    if (brought.current || !desk || desk.draft.trim() === "") return;
    brought.current = true;
    void stores.texts.together(() => {
      stores.drafts.set(place, desk.draft);
      desk.clear();
    }).catch(() => undefined);
  }, [desk, place, stores]);

  const spec = getChatAgentLaunchCapabilities(options.agent);
  const models = knownModels(data, options.agent);
  const efforts = EFFORTS.filter((id) => id === "standard" || spec?.supportedEfforts.includes(id) || (id === "max" && spec?.supportedEfforts.includes("xhigh")));
  const change = (more: Partial<ChatOptions>) => {
    haptic("select");
    const next = more.agent === undefined ? { ...options, ...more } : { ...nextChat(data, more.agent), effort: options.effort, access: options.access };
    setOptions(next);
    setOther("");
    keepNextChat(data, next).catch(() => console.warn("The choice for the next chat could not be kept"));
  };

  async function start(): Promise<void> {
    if (once.current || !at.where) return;
    once.current = true;
    haptic("commit");
    setBusy(true);
    setResult(null);
    const text = first.trim();
    const typed = other.trim();
    const outcome = await startChat(at.where, { ...options, ...(typed === "" ? {} : { model: typed }) });
    setBusy(false);
    if (outcome.state !== "started") {
      haptic("error");
      // Without an answer another start could run a second chat: the sessions tell.
      once.current = outcome.state === "unknown";
      return setResult(outcome);
    }
    const target = at.target(outcome);
    if (text !== "") {
      await stores.texts.together(() => {
        stores.outbox.setFirst(target.machine, target.sessionId, text);
        stores.drafts.set(place, "");
      }).catch(() => undefined);
    }
    haptic("success");
    close();
    actions.show(target);
  }

  return (
    <>
      {result ? (
        <View style={styles.note}>
          <ErrorNote message={result.message} action={result.state === "failed" ? { label: say.retry, onPress: () => void start() } : undefined} />
          {result.state === "unknown" ? <Button testID="show-sessions" label={say.sessions} onPress={() => {
            close();
            actions.sessions(at.place);
          }} /> : null}
        </View>
      ) : null}
      <View style={styles.form}>
        <TextField testID="first-message" label={say.first} multiline value={first} onChangeText={(text) => stores.drafts.set(place, text)} disabled={busy} />
        <Button testID="start-chat" label={result?.state === "failed" ? say.retry : say.start} kind="primary" wide busy={busy} disabled={!at.where || result?.state === "unknown"} onPress={() => void start()} />
        <Text variant="caption" color="textSecondary">{at.where ? `${at.place.label}, ${at.where.name}` : say.gone}</Text>
      </View>
      <RowGroup title={say.agent}>
        {[...LAUNCHABLE_CHAT_AGENTS].map((agent) => <Row key={agent} testID={`agent:${agent}`} leading={<AgentLogo agent={agent} />} title={nameOf(agent)} selected={agent === options.agent} disabled={busy} onPress={() => change({ agent })} />)}
      </RowGroup>
      {efforts.length > 1 ? <Steps testID="next-effort" label={strings.chatWriting.controls.effort} values={efforts.map((id) => ({ id, label: say.efforts[id] }))} current={options.effort} disabled={busy} onPick={(effort) => change({ effort })} /> : null}
      {spec && spec.supportedPermissionModes.length > 0 ? (
        <RowGroup title={strings.chatWriting.controls.access}>
          {spec.supportedPermissionModes.map((mode) => <Row key={mode} testID={`access:${mode}`} title={strings.chatWriting.controls.modes[mode] ?? mode} detail={strings.chatWriting.controls.modeDetails[mode]} selected={mode === options.access} disabled={busy} onPress={() => change({ access: mode })} />)}
        </RowGroup>
      ) : null}
      {spec?.supportsModel ? (
        <>
          <Models key={options.agent} agent={options.agent} models={models} current={options.model} none={say.modelDefault} onPick={(model) => change({ model })} />
          <View style={styles.form}><TextField testID="other-model" label={say.modelOther} help={say.modelHelp} value={other} onChangeText={setOther} autoCapitalize="none" autoCorrect={false} disabled={busy} /></View>
        </>
      ) : null}
    </>
  );
}

const styles = StyleSheet.create({
  note: { paddingHorizontal: space.l, gap: space.m, marginBottom: space.l },
  form: { gap: space.m, marginBottom: space.l },
});
