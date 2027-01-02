import type { CompositeScreenProps } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";

import { strings } from "../../../strings";
import { EmptyState, Row, RowGroup, Screen, Sheet } from "../../../ui";
import { type Desk, useDesk } from "../composer/desk";
import { useWorktreeActions } from "../../worktrees/useWorktreeActions";
import { Continuation } from "./Continuation";
import type { Control } from "./chatControls";
import { Models } from "./Models";
import type { ChatSheetParams } from "./screens";
import { Steps } from "./Steps";
import { useWhere } from "./useWhere";

type Props = CompositeScreenProps<NativeStackScreenProps<ChatSheetParams, "ChatSettings">, NativeStackScreenProps<ChatSheetParams>>;

/** What can be changed in the open chat, and what can be started from it. */
export function ChatSettingsSheet({ navigation, route: { params } }: Props) {
  const desk = useDesk(params.chat);
  const say = strings.chatWriting.controls;
  return (
    <Sheet title={say.title} onClose={navigation.goBack} scrolls>
      <Screen testID="chat-settings-sheet">
        {desk ? <Settings desk={desk} navigation={navigation} /> : <EmptyState title={say.unavailable} />}
      </Screen>
    </Sheet>
  );
}

function Settings({ desk: { lane, controls: { model, effort, access, others }, change }, navigation }: { desk: Desk; navigation: Props["navigation"] }) {
  const all = strings.chatWriting;
  const say = all.controls;
  const { machine, session } = lane;
  const at = useWhere(machine, { session: session.sessionId });
  const actions = useWorktreeActions();
  const pullRequest = at?.place.node.pullRequest;
  const branch = at?.place.node.branch?.replace(/^refs\/heads\//, "");
  /** What it became shows above the message box. */
  const pick = (control: Control, valueId: string) => {
    if (valueId !== control.current) change(control, valueId);
    navigation.goBack();
  };
  const go = (screen: "ChatDisplay" | "NewChat") => {
    navigation.goBack();
    if (screen === "NewChat") navigation.navigate("NewChat", { machine, session: session.sessionId });
    else navigation.navigate("ChatDisplay");
  };
  const choice = (control: Control) => (
    <RowGroup key={control.id} title={control.label}>
      {control.values.map(({ id, label }) => <Row key={id} testID={`${control.id}:${id}`} title={label} detail={control === access ? say.modeDetails[id] : undefined} selected={id === control.current} onPress={() => pick(control, id)} />)}
    </RowGroup>
  );
  return (
    <>
      {branch || pullRequest ? (
        <RowGroup>
          {branch ? <Row testID="checkout-branch" icon="branch" title={branch} detail={at?.place.project.label} /> : null}
          {pullRequest ? <Row testID="checkout-pull-request" icon="link" title={all.checkout.pullRequest(pullRequest.prNumber)} detail={pullRequest.repo} opens onPress={() => actions.openPullRequest(pullRequest.url)} /> : null}
        </RowGroup>
      ) : null}
      {effort ? <Steps testID="effort" label={effort.label} values={effort.values} current={effort.current} onPick={(id) => pick(effort, id)} /> : null}
      {access ? choice(access) : null}
      {others.map(choice)}
      {model ? <Models agent={session.agentType ?? ""} models={model.values} current={model.current} onPick={(id) => id !== null && pick(model, id)} /> : null}
      <RowGroup footer={model || effort || access || others.length > 0 ? undefined : say.none}>
        <Row testID="new-chat-options" icon="chat" title={say.newChat} detail={say.newChatDetail} opens onPress={() => go("NewChat")} />
        <Row testID="chat-display-open" icon="settings" title={say.preferences} opens onPress={() => go("ChatDisplay")} />
      </RowGroup>
      <Continuation lane={lane} modes={["resume", "fork"]} before={navigation.goBack} />
    </>
  );
}
