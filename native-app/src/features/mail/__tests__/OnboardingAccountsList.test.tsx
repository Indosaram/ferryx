import { fireEvent, render, waitFor } from "@testing-library/react-native";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import { OnboardingAccountsList } from "../OnboardingAccountsList";

describe("OnboardingAccountsList", () => {
  it("catches rejected onDeleteAccount without an unhandled rejection", async () => {
    const storage = createMemoryThemeStorage();
    const onDeleteAccount = jest.fn(async () => {
      throw new Error("delete failed");
    });

    const { getByTestId } = await render(
      <ThemeProvider storage={storage}>
        <OnboardingAccountsList
          accounts={[{ id: "acc-1", email: "user@example.com" }]}
          onDeleteAccount={onDeleteAccount}
        />
      </ThemeProvider>,
    );

    await fireEvent.press(getByTestId("onboarding-delete-acc-1"));

    await waitFor(() => {
      expect(onDeleteAccount).toHaveBeenCalledTimes(1);
    });
    expect(getByTestId("onboarding-delete-acc-1").props.accessibilityState?.disabled).not.toBe(true);
  });
});
