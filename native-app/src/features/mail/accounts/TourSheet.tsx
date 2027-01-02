import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, Icon, Sheet, space, Text } from "../../../ui";
import { useAccount } from "../../account/AccountProvider";
import type { MailAccountParams } from "./screens";

/** What mail can do, once. Closing it in any way is the end of it. */
export function TourSheet({ navigation }: NativeStackScreenProps<MailAccountParams, "MailTour">) {
  const { data } = useAccount();
  const [at, setAt] = useState(0);
  const say = strings.mail.tour;
  const step = say.steps[at]!;
  const last = at === say.steps.length - 1;
  useEffect(
    () => () => {
      data.setPreference("mailTourDone", true).catch((error: unknown) => console.warn("[mail] the end of the introduction was not saved", error));
    },
    [data],
  );
  return (
    <Sheet title={step.title} onClose={navigation.goBack}>
      <View testID="mail-tour" style={{ padding: space.l, gap: space.l }}>
        <Icon name={step.icon} color="link" />
        <Text>{step.body}</Text>
        <Text variant="caption" color="textSecondary" accessibilityLiveRegion="polite">{say.step(at + 1, say.steps.length)}</Text>
        <Button testID="tour-next" kind="primary" wide label={last ? say.start : say.next} onPress={() => (last ? navigation.goBack() : setAt(at + 1))} />
        {at > 0 ? <Button testID="tour-back" wide label={say.back} onPress={() => setAt(at - 1)} /> : null}
        {last ? null : <Button testID="tour-skip" kind="plain" label={say.skip} onPress={navigation.goBack} />}
      </View>
    </Sheet>
  );
}
