import type { RecipientSearchTransport } from "../ports";
import {
  createRecipientAutocomplete,
  defaultParseRecipients,
  evaluateRecipientChips,
  formatContactRecipient,
  RECIPIENT_BLUR_CLOSE_DELAY_MS,
  RECIPIENT_SEARCH_DEBOUNCE_MS,
} from "../recipients";
import { FakeClock, flushMicrotasks } from "./testClock";

describe("Recipient parsing, formatting, and validation", () => {
  it("parses quoted names with commas and semicolons", () => {
    expect(
      defaultParseRecipients('"Doe, Jane" <jane@example.com>, bob@example.com; "A;B" <ab@example.com>'),
    ).toEqual(['"Doe, Jane" <jane@example.com>', "bob@example.com", '"A;B" <ab@example.com>']);
  });

  it("encodes special characters in display names", () => {
    expect(formatContactRecipient({ name: 'Doe, "Jane" \\ Ops', email: "jane@example.com" })).toBe(
      '"Doe, \\"Jane\\" \\\\ Ops" <jane@example.com>',
    );
    expect(formatContactRecipient({ name: null, email: "plain@example.com" })).toBe("plain@example.com");
  });

  it("detects duplicates case- and format-insensitively and prioritizes invalid over duplicate (Defects #2 & #3)", () => {
    const chips = evaluateRecipientChips([
      { id: "1", raw: "Alice <Alice@Example.com>" },
      { id: "2", raw: "alice@example.com" },
      { id: "3", raw: "not-an-email" },
      { id: "4", raw: "NOT-AN-EMAIL" },
    ]);
    expect(chips.map((c) => c.status)).toEqual(["valid", "duplicate", "invalid", "invalid"]);
  });
});

describe("RecipientAutocompleteController", () => {
  it("orders groups before contacts, ignores stale async searches (Defect #1), and resets activeIndex (Defect #5)", async () => {
    const clock = new FakeClock();
    let resolveFirst!: (value: unknown) => void;
    let resolveSecond!: (value: unknown) => void;
    let callNum = 0;

    const transport: RecipientSearchTransport = {
      searchContacts: jest.fn(() => {
        callNum += 1;
        return new Promise((resolve) => {
          if (callNum === 1) resolveFirst = resolve;
          else resolveSecond = resolve;
        });
      }),
      searchContactGroups: jest.fn(async (_accountId, query) => [
        { id: "g1", name: `Team ${query}`, member_emails: ["a@example.com", "b@example.com"] },
      ]),
    };

    const ctrl = createRecipientAutocomplete({
      accountId: "acc-1",
      clock,
      transport,
    });

    ctrl.setInputValue("al");
    clock.advance(RECIPIENT_SEARCH_DEBOUNCE_MS);

    ctrl.setInputValue("alice");
    clock.advance(RECIPIENT_SEARCH_DEBOUNCE_MS);

    resolveSecond([{ id: "c2", email: "alice@example.com", name: "Alice", is_vip: true }]);
    await flushMicrotasks();

    expect(ctrl.getState().suggestions.map((s) => s.kind)).toEqual(["group", "contact"]);
    expect(ctrl.getState().activeIndex).toBe(-1);

    ctrl.onKeyDown({ key: "ArrowDown" });
    expect(ctrl.getState().activeIndex).toBe(0);

    // Late first response must NOT overwrite newer results or activeIndex.
    resolveFirst([{ id: "c1", email: "stale@example.com", name: "Stale", is_vip: false }]);
    await flushMicrotasks();

    expect(ctrl.getState().suggestions[1]).toEqual({
      kind: "contact",
      data: { id: "c2", email: "alice@example.com", name: "Alice", is_vip: true },
    });
    expect(ctrl.getState().activeIndex).toBe(0);
    ctrl.dispose();
  });

  it("blocks Enter during Korean IME composition including Safari keyCode 229 (Defect #4)", () => {
    const clock = new FakeClock();
    const transport: RecipientSearchTransport = {
      searchContacts: jest.fn(async () => []),
      searchContactGroups: jest.fn(async () => []),
    };
    const ctrl = createRecipientAutocomplete({ accountId: "acc-1", clock, transport });

    ctrl.setInputValue("홍길동");
    ctrl.onCompositionStart();
    expect(ctrl.onKeyDown({ key: "Enter" })).toBe(false);
    expect(ctrl.getState().chips).toHaveLength(0);

    ctrl.onCompositionEnd();
    expect(ctrl.onKeyDown({ key: "Enter", keyCode: 229 })).toBe(false);
    expect(ctrl.onKeyDown({ key: "Enter", nativeIsComposing: true })).toBe(false);
    expect(ctrl.getState().chips).toHaveLength(0);

    expect(ctrl.onKeyDown({ key: "Enter" })).toBe(true);
    expect(ctrl.getState().chips).toHaveLength(1);
    ctrl.dispose();
  });

  it("avoids committing partial text on touch suggestion press (Defect #6) and guards double-tap chip removal", async () => {
    const clock = new FakeClock();
    const transport: RecipientSearchTransport = {
      searchContacts: jest.fn(async () => [
        { id: "c1", email: "alice@example.com", name: "Alice", is_vip: false },
      ]),
      searchContactGroups: jest.fn(async () => []),
    };
    const ctrl = createRecipientAutocomplete({ accountId: "acc-1", clock, transport });

    ctrl.setInputValue("ali");
    clock.advance(RECIPIENT_SEARCH_DEBOUNCE_MS);
    await flushMicrotasks();

    ctrl.beginSuggestionPress();
    ctrl.onBlur();
    // Partial query "ali" must not have been committed as an invalid chip.
    expect(ctrl.getState().chips).toHaveLength(0);

    ctrl.selectSuggestion(0);
    expect(ctrl.getState().chips).toHaveLength(1);
    expect(ctrl.getState().value).toBe("Alice <alice@example.com>");

    // Double-tapping remove on the same chip ID removes only that chip.
    ctrl.setInputValue("bob@example.com");
    ctrl.commitInputAsChips();
    const firstId = ctrl.getState().chips[0]?.id ?? "";
    ctrl.removeChipById(firstId);
    ctrl.removeChipById(firstId);
    expect(ctrl.getState().chips).toHaveLength(1);
    expect(ctrl.getState().value).toBe("bob@example.com");

    clock.advance(RECIPIENT_BLUR_CLOSE_DELAY_MS);
    ctrl.dispose();
  });
});
