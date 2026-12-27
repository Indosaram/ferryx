import {act, fireEvent, render, screen} from "@testing-library/react";
import {expect, it, vi} from "vitest";
import * as api from "../../../api";
import {setMailTransport, getMailTransport, type MailTransport} from "../../../../shellTransport";
import {ComposeForm} from "../ComposeForm";
import {TestProviders, createMockAccount} from "../../../test/mocks";
import {MailSourceContext} from "../../../pane_scope";
import {takeStashedDraft} from "../../../source_drafts";

vi.mock("../../../api", () => ({
  listSignatures: vi.fn(async () => []),
  listTemplates: vi.fn(async () => []),
  searchContacts: vi.fn(async () => []),
  searchContactGroups: vi.fn(async () => []),
  getAppSetting: vi.fn(async () => null),
  saveDraft: vi.fn(async () => "draft-1"),
}));
vi.mock("../../../hooks/usePopoutWindow", () => ({emitMailUpdated: vi.fn(async () => undefined)}));

it("holds a composition being sent, returns it when the send fails, and stays on its transport", async () => {
  const account = createMockAccount();
  const first = {kind: "mobile"} as unknown as MailTransport;
  const second = {kind: "remote"} as unknown as MailTransport;
  let fail!: (error: Error) => void;
  let boundDuringSend: MailTransport | null = null;
  const onSendRequested = vi.fn(() => {
    boundDuringSend = getMailTransport();
    return new Promise<void>((_, reject) => { fail = reject; });
  });
  setMailTransport(first);
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(
      <MailSourceContext.Provider value="local">
        <ComposeForm onClose={() => {}} accountId={account.id} accounts={[account]} initialTo="a@example.com" initialSubject="Kept" onSendRequested={onSendRequested} />
      </MailSourceContext.Provider>,
      {wrapper: TestProviders},
    );
  });
  await act(async () => {
    fireEvent.click(screen.getByRole("button", {name: "Send"}));
    // The source changes before the send reaches its delivery step.
    setMailTransport(second);
  });
  view.unmount();
  expect(boundDuringSend).toBe(first);
  expect(takeStashedDraft("local")).toBeNull();

  await act(async () => { fail(new Error("offline")); });

  expect(takeStashedDraft("local")).toMatchObject({to: "a@example.com", subject: "Kept"});
  expect(onSendRequested).toHaveBeenCalledTimes(1);
  setMailTransport(null);
});

it("keeps an open composition under its source after the view unmounts", async () => {
  const account = createMockAccount();
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(
      <MailSourceContext.Provider value="local">
        <ComposeForm onClose={() => {}} accountId={account.id} accounts={[account]} initialTo="a@example.com" initialSubject="Kept" />
      </MailSourceContext.Provider>,
      {wrapper: TestProviders},
    );
  });
  view.unmount();
  expect(takeStashedDraft("local")).toMatchObject({accountId: account.id, to: "a@example.com", subject: "Kept"});
  expect(takeStashedDraft("paired:a")).toBeNull();
});

it("saves a restored composition as a draft when it is closed untouched", async () => {
  const account = createMockAccount();
  let close!: () => void;
  const closed = new Promise<void>((resolve) => {
    close = resolve;
  });
  await act(async () => {
    render(
      <ComposeForm onClose={close} accountId={account.id} accounts={[account]} initialTo="a@example.com" initialSubject="Restored" initialBody="Hello" initialBodyIsComplete initialRestored />,
      {wrapper: TestProviders},
    );
  });
  await act(async () => {
    fireEvent.keyDown(screen.getByDisplayValue("Restored"), {key: "Escape"});
    await closed;
  });
  expect(api.saveDraft).toHaveBeenCalledWith(expect.objectContaining({account_id: account.id, subject: "Restored"}));
});
