import { act, fireEvent, screen } from "@testing-library/react-native";

import { openPhone } from "../../testing/phone";
import { account, fakePhoneMail } from "../data/testing";

type Mail = Parameters<typeof fakePhoneMail>;

/** The whole app, on one settings screen of this phone's mail. */
export async function openSettings(name: string, answers: Mail[0] = {}, options: Mail[1] = {}, stored: Record<string, string> = {}) {
  const fake = fakePhoneMail({ ListAccounts: () => [account("a")], ...answers }, options);
  const phone = await openPhone({ mail: fake.phone, stored: { "ferryx.mail.onboardingCompleted": "true", ...stored } });
  if (screen.queryByTestId("phone-mail")) {
    await fireEvent.press(screen.getByTestId("phone-mail"));
    await phone.settled();
  }
  await act(async () => phone.navigate(name));
  await phone.settled();
  return {
    ...phone,
    fake,
    async press(testID: string) {
      await fireEvent.press(screen.getByTestId(testID));
      await phone.settled();
    },
  };
}

export const isOn = (testID: string): boolean => screen.getByTestId(testID).props.accessibilityState.checked;
