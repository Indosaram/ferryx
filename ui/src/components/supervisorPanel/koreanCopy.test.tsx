import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { writeMailLanguageOverride } from "../../mail/app/i18n/language";
import { CHAT_COPY } from "../../remote/chat/chatCopy";
import { MobileChatComposer } from "../../remote/chat/MobileChatComposer";
import { SUPERVISOR_COPY } from "./copy";
import { ORCHESTRATION_COPY } from "./OrchestrationPanel";

const HANGUL = /[\uac00-\ud7a3]/;

/** Every word of a table, with its functions called on sample arguments. */
function words(table: object): [string, string][] {
  return Object.keys(table).flatMap((key): [string, string][] => {
    const value: unknown = Reflect.get(table, key);
    if (typeof value === "string") return [[key, value]];
    if (typeof value === "function") return [[key, String(value(2, "x", 3))]];
    return [];
  });
}

afterEach(() => {
  writeMailLanguageOverride(null);
  cleanup();
});

describe("the supervisor and chat words in Korean mode", () => {
  it("are all Korean, and English mode stays English", () => {
    writeMailLanguageOverride("ko");
    for (const table of [CHAT_COPY, SUPERVISOR_COPY, ORCHESTRATION_COPY]) {
      for (const [key, text] of words(table)) expect(`${key}: ${text}`).toMatch(HANGUL);
    }
    writeMailLanguageOverride("en");
    for (const table of [CHAT_COPY, SUPERVISOR_COPY, ORCHESTRATION_COPY]) {
      for (const [key, text] of words(table)) expect(`${key}: ${text}`).not.toMatch(HANGUL);
    }
  });

  it("follow the language at render time in the chat's message box", () => {
    writeMailLanguageOverride("ko");
    render(<MobileChatComposer onSend={() => undefined} />);
    expect(screen.getByRole("textbox").getAttribute("placeholder")).toMatch(HANGUL);
    expect(screen.getByTestId("send-button").getAttribute("aria-label")).toMatch(HANGUL);
  });
});
