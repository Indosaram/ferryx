import { StrictMode, useState } from "react";
import { fireEvent } from "@testing-library/react-native";
import { layOut, openRow } from "../../testing/phone";
import { render } from "../../testing/render";

import { createMemoryThemeStorage, ThemeProvider } from "../../../ui";
import type { CollapsedSectionMap, MailSummary } from "../listTypes";
import { SmartInboxScreen } from "../SmartInboxScreen";

const SAMPLE_EMAIL: MailSummary = {
  id: "m-1",
  sender: { email: "bob@example.com", name: "Bob" },
  subject: "Hello",
  snippet: "Body",
  receivedAtLabel: "09:00",
  is_unread: false,
  smart_category: "personal",
};

describe("SmartInboxScreen", () => {
  it("invokes onCollapsedChange once outside setState updater in StrictMode", async () => {
    const storage = createMemoryThemeStorage();
    const onChangeSpy = jest.fn();
    const consoleErrorSpy = jest.spyOn(console, "error").mockImplementation(() => undefined);

    function Wrapper() {
      const [, setParentMap] = useState<CollapsedSectionMap>({});
      return (
        <SmartInboxScreen
          emails={[SAMPLE_EMAIL]}
          loading={false}
          onPressEmail={jest.fn()}
          onCollapsedChange={(next) => {
            onChangeSpy(next);
            setParentMap(next);
          }}
        />
      );
    }

    const { getByTestId } = await render(
      <StrictMode>
        <ThemeProvider storage={storage}>
          <Wrapper />
        </ThemeProvider>
      </StrictMode>,
    );

    await layOut("smart-inbox-screen");
    await openRow("smart-section-toggle-personal");
    expect(onChangeSpy).toHaveBeenCalledTimes(1);
    const updatedWhileRendering = consoleErrorSpy.mock.calls.filter(([message]) => String(message).includes("Cannot update a component"));
    expect(updatedWhileRendering).toEqual([]);

    consoleErrorSpy.mockRestore();
  });
});
