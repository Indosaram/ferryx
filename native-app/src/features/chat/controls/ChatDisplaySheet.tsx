import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";

import { ANNOUNCE_LEVELS, TOOL_CALL_VISIBILITIES } from "../../../../modules/ferryx-migration";
import { strings } from "../../../strings";
import { ErrorNote, Row, RowGroup, Screen, Sheet, SwitchRow } from "../../../ui";
import { useAccount, usePhoneData } from "../../account/AccountProvider";
import type { ChatSheetParams } from "./screens";

/** How every chat on this phone is shown and read out. */
export function ChatDisplaySheet({ navigation }: NativeStackScreenProps<ChatSheetParams, "ChatDisplay">) {
  const say = strings.chatWriting.preferences;
  const { data } = useAccount();
  const math = usePhoneData((stored) => stored.preference("renderMath"));
  const tools = usePhoneData((stored) => stored.preference("toolCallVisibility"));
  const announce = usePhoneData((stored) => stored.preference("announceLevel"));
  const [failed, setFailed] = useState(false);
  const keep = (write: Promise<void>) => void write.then(() => setFailed(false), () => setFailed(true));
  return (
    <Sheet title={say.title} onClose={navigation.goBack} scrolls>
      <Screen testID="chat-display">
        {failed ? <ErrorNote message={say.failed} /> : null}
        <RowGroup>
          <SwitchRow testID="show-math" title={say.math} detail={say.mathDetail} on={math} onChange={(on) => keep(data.setPreference("renderMath", on))} />
        </RowGroup>
        <RowGroup title={say.tools} footer={say.toolsFooter}>
          {TOOL_CALL_VISIBILITIES.map((level) => <Row key={level} testID={`tools:${level}`} title={say.toolNames[level]} detail={say.toolDetails[level]} selected={level === tools} onPress={() => keep(data.setPreference("toolCallVisibility", level))} />)}
        </RowGroup>
        <RowGroup title={say.announce}>
          {ANNOUNCE_LEVELS.map((level) => <Row key={level} testID={`announce:${level}`} title={say.announceNames[level]} detail={say.announceDetails[level]} selected={level === announce} onPress={() => keep(data.setPreference("announceLevel", level))} />)}
        </RowGroup>
      </Screen>
    </Sheet>
  );
}
