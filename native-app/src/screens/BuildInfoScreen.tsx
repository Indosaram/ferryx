import { type NavigationProp, useNavigation } from "@react-navigation/native";

import { coreFailure } from "../coreStart";
import { internalBuild } from "../internalBuild";
import type { RootStackParamList } from "../navigation/RootStack";
import { runtimeFacts } from "../runtimeFacts";
import { strings } from "../strings";
import { ErrorNote, List, Row } from "../ui";

/** What an internal build runs on. It is also all that any build can show when Rust did not start. */
export function BuildInfoScreen() {
  const navigation = useNavigation<NavigationProp<RootStackParamList>>();
  const internal = internalBuild();
  return (
    <List
      testID="facts"
      data={internal ? runtimeFacts() : []}
      keyOf={(fact) => fact.label}
      estimatedItemSize={52}
      renderItem={(fact) => <Row title={fact.label} value={fact.value} />}
      header={
        <>
          {coreFailure ? <ErrorNote message={strings.connectionsUnavailable(coreFailure)} /> : null}
          {internal && process.env.EXPO_PUBLIC_FERRYX_MAIL_CHECK ? <Row testID="open-mail-reader-check" icon="mail" title="Mail reader check" opens onPress={() => navigation.navigate("MailReaderCheck")} /> : null}
          {internal ? <Row testID="open-gallery" icon="palette" title="Component gallery" opens onPress={() => navigation.navigate("Gallery")} /> : null}
        </>
      }
    />
  );
}
