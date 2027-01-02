import { createNativeStackNavigator, type NativeStackScreenProps } from "@react-navigation/native-stack";
import { createContext, useContext, useEffect, useMemo, useState } from "react";

import { phoneClock } from "../../../account/AccountProvider";
import { MailStoreProvider, type Wire } from "../../data";
import { createMailStore } from "../../data/store";
import { Row, RowGroup, Screen, TextField, useStackOptions } from "../../../../ui";
import { MailNoticeProvider, type ReaderParams, useReaderScreens } from "../screens";
import { checkMail, LONG } from "./source";

type CheckParams = ReaderParams & { CheckList: undefined };
const Stack = createNativeStackNavigator<CheckParams>();

type Check = { canary: string; setCanary: (canary: string) => void; hostile: readonly Wire.Email[] };
const CheckContext = createContext<Check | null>(null);

/** Internal builds only: the reader of the app with hostile mail and a long conversation. */
export function ReaderCheckScreen() {
  const [canary, setCanary] = useState("https://127.0.0.1:8899");
  const { source, hostile } = useMemo(() => checkMail(canary), [canary]);
  const store = useMemo(() => createMailStore(source, { clock: phoneClock, network: { online: () => true, subscribe: () => () => undefined } }), [source]);
  useEffect(() => () => store.dispose(), [store]);
  const check = useMemo(() => ({ canary, setCanary, hostile }), [canary, hostile]);
  const reader = useReaderScreens();
  const options = useStackOptions();
  return (
    <CheckContext.Provider value={check}>
      <MailStoreProvider store={store}>
        <MailNoticeProvider>
          <Stack.Navigator screenOptions={options}>
            <Stack.Screen name="CheckList" component={CheckList} options={{ title: "Mail reader check" }} />
            {reader}
          </Stack.Navigator>
        </MailNoticeProvider>
      </MailStoreProvider>
    </CheckContext.Provider>
  );
}

function CheckList({ navigation }: NativeStackScreenProps<CheckParams, "CheckList">) {
  const check = useContext(CheckContext);
  if (!check) return null;
  return (
    <Screen testID="mail-reader-check">
      <TextField
        label="Canary server"
        help="It must hear nothing before you show pictures."
        value={check.canary}
        onChangeText={check.setCanary}
        autoCapitalize="none"
        autoCorrect={false}
        keyboardType="url"
      />
      <RowGroup title="Conversation">
        <Row testID="check-long" title="100 messages" opens onPress={() => navigation.navigate("MailMessage", { emailId: LONG })} />
      </RowGroup>
      <RowGroup title="Hostile mail">
        {check.hostile.map(({ id, subject }) => (
          <Row key={id} testID={`check-${id}`} title={subject} opens onPress={() => navigation.navigate("MailMessage", { emailId: id })} />
        ))}
      </RowGroup>
    </Screen>
  );
}
