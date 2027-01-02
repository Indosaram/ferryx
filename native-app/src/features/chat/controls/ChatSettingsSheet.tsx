import type { CompositeScreenProps } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";

import { strings } from "../../../strings";
import { EmptyState, Row, RowGroup, Screen, Sheet } from "../../../ui";
import { type Desk, useDesk } from "../composer/desk";
import { Continuation } from "./Continuation";
import type { Control } from "./chatControls";
import { Models } from "./Models";
import type { ChatSheetParams } from "./screens";
import { Steps } from "./Steps";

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
  const say = strings.chatWriting.controls;
  const { machine, session } = lane;
  /** What it became shows above the message box. */
  const pick = (control: Control, valueId: string) => {
    if (valueId !== control.current) change(control, valueId);
    navigation.goBack();
  };
  const newChat = () => {
    navigation.goBack();
    navigation.navigate("NewChat", { machine, session: session.sessionId });
  };
  const choice = (control: Control) => (
    <RowGroup key={control.id} title={control.label}>
      {control.values.map(({ id, label }) => <Row key={id} testID={`${control.id}:${id}`} title={label} detail={control === access ? say.modeDetails[id] : undefined} selected={id === control.current} onPress={() => pick(control, id)} />)}
    </RowGroup>
  );
  return (
    <>
      {effort ? <Steps testID="effort" label={effort.label} values={effort.values} current={effort.current} onPick={(id) => pick(effort, id)} /> : null}
      {access ? choice(access) : null}
      {others.map(choice)}
      {model ? <Models agent={session.agentType ?? ""} models={model.values} current={model.current} onPick={(id) => id !== null && pick(model, id)} /> : null}
      <RowGroup footer={model || effort || access || others.length > 0 ? undefined : say.none}>
        <Row testID="new-chat-options" icon="chat" title={say.newChat} detail={say.newChatDetail} opens onPress={newChat} />
      </RowGroup>
      <Continuation lane={lane} before={navigation.goBack} />
    </>
  );
}
