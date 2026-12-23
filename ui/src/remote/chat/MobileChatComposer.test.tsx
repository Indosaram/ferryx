/**
 * Composer regressions (plan task 12).
 *
 *
 * The composer no longer keeps browser-side attachment blobs and no longer blocks sending while
 * one is attached: a file is staged on the OWNING host and its mention is plain text in the
 * draft. The scenarios that asserted the blocked-attachment path are replaced by the contract
 * that exists now, and the send/IME/stop scenarios are kept.
 */
import "@testing-library/jest-dom/vitest";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen, fireEvent } from "@testing-library/react";
import { MobileChatComposer } from "./MobileChatComposer";
import type { VoiceConversationProps } from "../../components/supervisor/VoiceConversationButton";
import type { ReferenceFileReceipt } from "./referenceTypes";

function stagedFile(overrides: Partial<ReferenceFileReceipt> = {}): ReferenceFileReceipt {
  return {
    receipt: { hostId: "local", attachmentId: "att-1", sha256: "abc", sizeBytes: 2048, mediaType: "text/plain" },
    displayName: "notes.txt",
    mentionText: "@notes.txt ",
    ...overrides,
  };
}

function setCoarsePointer(coarse: boolean) {
  window.matchMedia = ((media: string) =>
    Object.assign(new EventTarget(), {
      media,
      matches: coarse && media === "(pointer: coarse)",
      onchange: null,
      addListener() {},
      removeListener() {},
    })) as unknown as typeof window.matchMedia;
}

describe("MobileChatComposer touch safety", () => {
  const originalMatchMedia = window.matchMedia;
  beforeEach(cleanup);
  afterEach(() => {
    cleanup();
    window.matchMedia = originalMatchMedia;
  });

  it("puts Stop at the opposite edge from Send while a prompt is open", () => {
    render(
      <MobileChatComposer onSend={vi.fn()} onStop={vi.fn()} isRunning promptOpen value="1" />,
    );
    const stop = screen.getByTestId("stop-button");
    const send = screen.getByTestId("send-button");
    expect(stop).toHaveClass("size-11");
    expect(stop).toHaveAccessibleName("Stop the running turn");
    // different flex groups at either end of a justify-between row
    expect(stop.parentElement).not.toBe(send.parentElement);
    expect(stop.parentElement?.parentElement).toHaveClass("justify-between");
  });

  it("needs a second tap to stop on a touch screen", () => {
    setCoarsePointer(true);
    const onStop = vi.fn();
    render(<MobileChatComposer onSend={vi.fn()} onStop={onStop} isRunning />);
    fireEvent.click(screen.getByTestId("stop-button"));
    expect(onStop).not.toHaveBeenCalled();
    expect(screen.getByTestId("stop-button")).toHaveAccessibleName("Tap again to stop the running turn");
    fireEvent.click(screen.getByTestId("stop-button"));
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  // composer.md:31 "Enter sends. In a list or quote, Shift+Enter continues it" has no pointer
  // exception, and t3code's editor hands Enter to the composer's key handler whatever the
  // pointer type (ComposerPromptEditorTiptap.tsx:1471-1479). A hardware keyboard on a tablet
  // therefore sends, exactly like a desktop one.
  it("sends on Enter from a hardware keyboard on a touch screen", () => {
    setCoarsePointer(true);
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);
    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "line one" } });
    fireEvent.keyDown(textarea, { key: "Enter", keyCode: 13 });
    expect(onSend).toHaveBeenCalledWith("line one");
  });

  it("keeps the Send button as the touch path for a draft", () => {
    setCoarsePointer(true);
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);
    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "line one" } });
    fireEvent.click(screen.getByTestId("send-button"));
    expect(onSend).toHaveBeenCalledWith("line one");
  });

  it("names held rows with a short excerpt, not the whole message", () => {
    const long = "a".repeat(200);
    render(<MobileChatComposer onSend={vi.fn()} heldMessages={[{ id: "h", text: long }]} />);
    const name = screen.getByTestId("held-message-send-h").getAttribute("aria-label") ?? "";
    expect(name.length).toBeLessThan(70);
    expect(screen.getByTestId("held-message-remove-h")).toHaveClass("size-11");
  });

  it("draws the warning's action as a 44px button and runs it", () => {
    const onAction = vi.fn();
    const { rerender } = render(<MobileChatComposer onSend={vi.fn()} warning="Lost the connection." />);
    expect(screen.queryByTestId("chat-composer-warning-action")).not.toBeInTheDocument();

    rerender(
      <MobileChatComposer
        onSend={vi.fn()}
        warning="Lost the connection."
        warningAction={{ label: "Reconnect", onAction }}
      />,
    );
    const action = screen.getByRole("button", { name: "Reconnect" });
    expect(action).toHaveClass("min-h-11");
    expect(screen.getByTestId("chat-composer-warning")).toContainElement(action);
    fireEvent.click(action);
    expect(onAction).toHaveBeenCalledTimes(1);
  });

  it("gives held-row send, edit and remove 44px hit areas", () => {
    render(<MobileChatComposer onSend={vi.fn()} heldMessages={[{ id: "h", text: "later" }]} />);
    for (const id of ["held-message-send-h", "held-message-edit-h", "held-message-remove-h"]) {
      expect(screen.getByTestId(id)).toHaveClass("size-11");
    }
  });

  it("caps the banners and held rows in their own scroller and never draws a prompt card in the footer", () => {
    render(
      <MobileChatComposer onSend={vi.fn()} promptOpen warning="w" heldMessages={[{ id: "h", text: "later" }]} />,
    );
    expect(screen.getByTestId("chat-composer-extras")).toHaveClass("overflow-y-auto");
    expect(screen.getByTestId("chat-composer-extras")).toContainElement(screen.getByTestId("chat-composer-held-toggle"));
    expect(screen.queryByTestId("chat-composer-prompt")).not.toBeInTheDocument();
  });

  it("folds staged files and held rows behind count chips that expand on tap", () => {
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        attachments={[stagedFile(), stagedFile({ receipt: { ...stagedFile().receipt, attachmentId: "att-2" } })]}
        heldMessages={[{ id: "h", text: "later" }]}
      />,
    );
    const files = screen.getByTestId("chat-composer-files-toggle");
    const held = screen.getByTestId("chat-composer-held-toggle");
    expect(files).toHaveTextContent("2 files");
    expect(held).toHaveTextContent("1 held");
    expect(files).toHaveClass("min-h-11");
    expect(held).toHaveClass("min-h-11");
    expect(files).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByTestId("chat-composer-attachments")).not.toBeVisible();
    expect(screen.getByTestId("chat-composer-held")).not.toBeVisible();

    fireEvent.click(files);
    expect(files).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("chat-composer-attachments")).toBeVisible();
    expect(screen.getByTestId("chat-composer-held")).not.toBeVisible();

    fireEvent.click(held);
    expect(held).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("chat-composer-held")).toBeVisible();
    expect(screen.getByRole("button", { name: "Send held message later" })).toBeInTheDocument();
  });
});

describe("MobileChatComposer", () => {
  beforeEach(cleanup);
  afterEach(cleanup);

  it("host-staged attachments allocate no blob URLs on selection, send, removal or unmount", () => {
    const create = vi.fn(() => "blob:attachment");
    const revoke = vi.fn();
    const originalCreate = URL.createObjectURL;
    const originalRevoke = URL.revokeObjectURL;
    URL.createObjectURL = create;
    URL.revokeObjectURL = revoke;
    try {
      const attach = vi.fn();
      const remove = vi.fn();
      const send = vi.fn();
      const { unmount } = render(<MobileChatComposer
        onSend={send} value="@notes.txt" attachments={[stagedFile()]}
        onAttachFiles={attach} onRemoveAttachment={remove}
      />);
      const image = new File(["image"], "image.png", { type: "image/png" });
      fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [image] } });
      expect(attach).toHaveBeenCalledWith([image], expect.any(Number));
      fireEvent.click(screen.getByTestId("send-button"));
      expect(send).toHaveBeenCalledWith("@notes.txt");
      fireEvent.click(screen.getByTestId("remove-attachment-att-1"));
      expect(remove).toHaveBeenCalledWith("att-1");
      unmount();
      // No browser-owned resource exists to revoke: host receipts replace blob previews.
      expect(create).not.toHaveBeenCalled();
      expect(revoke).not.toHaveBeenCalled();
    } finally {
      URL.createObjectURL = originalCreate;
      URL.revokeObjectURL = originalRevoke;
    }
  });

  it("renders the composer row with attach and a 44px send control, and no dead mic button", () => {
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);

    expect(screen.getByTestId("chat-composer-textarea")).toHaveAttribute("placeholder", "Ask the agent…");
    expect(screen.getByTestId("attach-file-button")).toBeInTheDocument();
    expect(screen.queryByTestId("mic-button")).not.toBeInTheDocument();
    expect(screen.getByTestId("send-button")).toHaveClass("size-11");
    expect(screen.getByTestId("attach-file-button")).toHaveClass("size-11");
    expect(screen.getByTestId("chat-composer-textarea")).toHaveAccessibleName("Ask the agent");
    expect(screen.getByTestId("file-upload-input")).toBeInTheDocument();
    expect(screen.queryByTestId("mobile-chat-quick-actions")).not.toBeInTheDocument();
    expect(screen.queryByTestId("terminal-accessory-bar")).not.toBeInTheDocument();
  });

  it("handles Korean IME composition safely and sends the text alone", () => {
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);

    const textarea = screen.getByTestId("chat-composer-textarea");
    const sendButton = screen.getByTestId("send-button");
    expect(sendButton).toBeDisabled();

    fireEvent.change(textarea, { target: { value: "안녕하세요" } });
    expect(sendButton).not.toBeDisabled();

    fireEvent.compositionStart(textarea);
    fireEvent.keyDown(textarea, { key: "Enter" });
    expect(onSend).not.toHaveBeenCalled();

    fireEvent.compositionEnd(textarea);
    fireEvent.keyDown(textarea, { key: "Enter" });
    expect(onSend).toHaveBeenCalledWith("안녕하세요");
  });

  it("does not send on Enter while the IME is confirming (isComposing or keyCode 229)", () => {
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);

    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "안녕하세요" } });

    fireEvent.keyDown(textarea, { key: "Enter", isComposing: true });
    expect(onSend).not.toHaveBeenCalled();
    fireEvent.keyDown(textarea, { key: "Enter", keyCode: 229 });
    expect(onSend).not.toHaveBeenCalled();

    fireEvent.keyDown(textarea, { key: "Enter", keyCode: 13 });
    expect(onSend).toHaveBeenCalledTimes(1);
  });

  it("toggles between send and stop buttons based on isRunning prop", () => {
    const onSend = vi.fn();
    const onStop = vi.fn();
    const { rerender } = render(<MobileChatComposer onSend={onSend} onStop={onStop} isRunning={false} />);

    expect(screen.getByTestId("send-button")).toBeInTheDocument();
    expect(screen.queryByTestId("stop-button")).not.toBeInTheDocument();

    rerender(<MobileChatComposer onSend={onSend} onStop={onStop} isRunning={true} />);
    expect(screen.queryByTestId("send-button")).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId("stop-button"));
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  it("does not call onSend with an empty or whitespace-only draft", () => {
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} />);

    const textarea = screen.getByTestId("chat-composer-textarea");
    expect(screen.getByTestId("send-button")).toBeDisabled();
    fireEvent.click(screen.getByTestId("send-button"));
    expect(onSend).not.toHaveBeenCalled();

    fireEvent.change(textarea, { target: { value: "   \n  " } });
    expect(screen.getByTestId("send-button")).toBeDisabled();
    fireEvent.keyDown(textarea, { key: "Enter" });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("does not send while a file is still staging, so the file is not left behind", () => {
    const onSend = vi.fn();
    const { rerender } = render(<MobileChatComposer onSend={onSend} value="see this" attaching={true} />);
    expect(screen.getByTestId("send-button")).toBeDisabled();
    fireEvent.click(screen.getByTestId("send-button"));
    fireEvent.keyDown(screen.getByTestId("chat-composer-textarea"), { key: "Enter" });
    expect(onSend).not.toHaveBeenCalled();

    rerender(<MobileChatComposer onSend={onSend} value="see this @shot.png " attaching={false} />);
    fireEvent.click(screen.getByTestId("send-button"));
    expect(onSend).toHaveBeenCalledWith("see this @shot.png");
  });

  it("keeps the draft when the owner refuses the send", () => {
    const onSend = vi.fn(() => false);
    render(<MobileChatComposer onSend={onSend} />);

    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "held text" } });
    fireEvent.click(screen.getByTestId("send-button"));

    expect(onSend).toHaveBeenCalledWith("held text");
    // the owner kept it (a prompt took it as a held row): the box must not clear
    expect((textarea as HTMLTextAreaElement).value).toBe("held text");
  });

  it("reports the caret it wants a staged file inserted at", () => {
    const onAttachFiles = vi.fn();
    render(<MobileChatComposer onSend={vi.fn()} onAttachFiles={onAttachFiles} />);

    const textarea = screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    fireEvent.change(textarea, { target: { value: "look at this" } });
    Object.defineProperty(textarea, "selectionStart", { value: 5, configurable: true });

    const file = new File(["abc"], "notes.txt", { type: "text/plain" });
    fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });

    expect(onAttachFiles).toHaveBeenCalledTimes(1);
    expect(onAttachFiles.mock.calls[0][0]).toEqual([file]);
    expect(onAttachFiles.mock.calls[0][1]).toBe(5);
  });

  it("shows a staged file with its mention and removes it explicitly", () => {
    const onRemoveAttachment = vi.fn();
    render(
      <MobileChatComposer onSend={vi.fn()} attachments={[stagedFile()]} onRemoveAttachment={onRemoveAttachment} />
    );

    const chip = screen.getByTestId("attachment-preview-att-1");
    expect(chip).toHaveTextContent("notes.txt");
    expect(chip).toHaveTextContent("@notes.txt");
    fireEvent.click(screen.getByTestId("remove-attachment-att-1"));
    expect(onRemoveAttachment).toHaveBeenCalledWith("att-1");
    // nothing about the old blocked-attachment path is left
    expect(screen.queryByTestId("chat-composer-attachments-blocked")).not.toBeInTheDocument();
  });

  it("sends while a staged file is attached: the mention is plain text, not an upload", () => {
    const onSend = vi.fn();
    render(<MobileChatComposer onSend={onSend} attachments={[stagedFile()]} value="@notes.txt " />);

    expect(screen.getByTestId("send-button")).not.toBeDisabled();
    fireEvent.click(screen.getByTestId("send-button"));
    expect(onSend).toHaveBeenCalledWith("@notes.txt");
  });

  it("shows an unsaved draft notice without discarding the draft", () => {
    render(<MobileChatComposer onSend={vi.fn()} value="kept locally" draftUnsaved={true} />);

    expect(screen.getByTestId("chat-composer-draft-unsaved")).toHaveTextContent(/could not be saved/i);
    expect(screen.getByTestId("chat-composer-textarea")).toHaveValue("kept locally");
  });

  it("renders held rows and only sends one when its own button is pressed", () => {
    const onSendHeld = vi.fn();
    const onEditHeld = vi.fn();
    const onRemoveHeld = vi.fn();
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        heldMessages={[{ id: "held-1", text: "waiting to send" }]}
        onSendHeld={onSendHeld}
        onEditHeld={onEditHeld}
        onRemoveHeld={onRemoveHeld}
      />
    );

    const row = screen.getByTestId("held-message-held-1");
    expect(row).toHaveTextContent("waiting to send");
    expect(onSendHeld).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("held-message-send-held-1"));
    expect(onSendHeld).toHaveBeenCalledWith("held-1");

    fireEvent.click(screen.getByTestId("held-message-edit-held-1"));
    fireEvent.change(screen.getByTestId("held-message-input-held-1"), { target: { value: "edited" } });
    fireEvent.keyDown(screen.getByTestId("held-message-input-held-1"), { key: "Enter" });
    expect(onEditHeld).toHaveBeenCalledWith("held-1", "edited");

    fireEvent.click(screen.getByTestId("held-message-remove-held-1"));
    expect(onRemoveHeld).toHaveBeenCalledWith("held-1");
  });

  it("does not commit a held edit on the Enter that confirms an IME candidate (Safari keyCode 229)", () => {
    const onEditHeld = vi.fn();
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        heldMessages={[{ id: "held-1", text: "waiting to send" }]}
        onEditHeld={onEditHeld}
      />
    );
    fireEvent.click(screen.getByTestId("held-message-edit-held-1"));
    const input = screen.getByTestId("held-message-input-held-1");
    fireEvent.change(input, { target: { value: "안녕" } });
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(onEditHeld).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Enter", keyCode: 13 });
    expect(onEditHeld).toHaveBeenCalledWith("held-1", "안녕");
  });

  it("keeps Send while a prompt is open and reports attach progress", () => {
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        promptOpen
        isRunning
        attaching={true}
        attachError="the host refused the file"
        warning="The stop request was not delivered."
      />
    );

    expect(screen.getByTestId("send-button")).toBeInTheDocument();
    expect(screen.getByTestId("attach-file-button")).toBeDisabled();
    expect(screen.getByTestId("chat-composer-attach-error")).toHaveTextContent("refused");
    expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent("stop request");
  });

  it("provides title tooltips matching accessible names on icon buttons (+, send, stop)", () => {
    const { rerender } = render(
      <MobileChatComposer onSend={vi.fn()} onStop={vi.fn()} isRunning={false} value="hello" />
    );

    expect(screen.getByTestId("attach-file-button")).toHaveAttribute("title", "Attach file");
    expect(screen.getByTestId("send-button")).toHaveAttribute("title", "Send message");

    rerender(
      <MobileChatComposer onSend={vi.fn()} onStop={vi.fn()} isRunning={true} value="hello" />
    );
    expect(screen.getByTestId("stop-button")).toHaveAttribute("title", "Stop the running turn");
  });

  it("hides queue and steer while the agent is working when follow-up is not advertised", () => {
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        onStop={vi.fn()}
        isRunning
        value="later"
        composerCapabilities={{ models: null, options: [], slashCommands: [], followUp: { queue: false, steer: false } }}
      />,
    );
    expect(screen.queryByTestId("queue-follow-up-button")).not.toBeInTheDocument();
    expect(screen.queryByTestId("steer-button")).not.toBeInTheDocument();
    expect(screen.queryByTestId("send-button")).not.toBeInTheDocument();
    expect(screen.getByTestId("stop-button")).toBeInTheDocument();
  });

  it("offers queue and steer only for the advertised actions, and Enter queues", () => {
    const onSend = vi.fn();
    const onQueue = vi.fn(() => true);
    const onSteer = vi.fn(() => true);
    const { rerender } = render(
      <MobileChatComposer
        onSend={onSend}
        onQueue={onQueue}
        onSteer={onSteer}
        isRunning
        value="after this turn"
        composerCapabilities={{ models: null, options: [], slashCommands: [], followUp: { queue: true, steer: true } }}
      />,
    );
    expect(screen.getByTestId("queue-follow-up-button")).toBeInTheDocument();
    expect(screen.getByTestId("steer-button")).toBeInTheDocument();
    expect(screen.queryByTestId("send-button")).not.toBeInTheDocument();
    fireEvent.keyDown(screen.getByTestId("chat-composer-textarea"), { key: "Enter", keyCode: 13 });
    expect(onQueue).toHaveBeenCalledWith("after this turn");
    expect(onSteer).not.toHaveBeenCalled();
    expect(onSend).not.toHaveBeenCalled();

    rerender(
      <MobileChatComposer
        onSend={onSend}
        onQueue={onQueue}
        onSteer={onSteer}
        isRunning
        value="now"
        composerCapabilities={{ models: null, options: [], slashCommands: [], followUp: { queue: false, steer: true } }}
      />,
    );
    expect(screen.queryByTestId("queue-follow-up-button")).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId("steer-button"));
    expect(onSteer).toHaveBeenCalledWith("now");
  });

  it("shows a queued row and cancels it only before delivery", () => {
    const onCancelQueued = vi.fn();
    render(
      <MobileChatComposer
        onSend={vi.fn()}
        queuedMessages={[
          { id: "q1", text: "first", ownerId: "o", epoch: "1", phase: "queued", requestId: null },
          { id: "q2", text: "second", ownerId: "o", epoch: "1", phase: "unknown", requestId: "r2" },
        ]}
        onCancelQueued={onCancelQueued}
      />,
    );
    expect(screen.getByTestId("queued-follow-up-q1")).toHaveTextContent("first");
    expect(screen.getByTestId("queued-follow-up-q2")).toHaveTextContent("Not confirmed");
    fireEvent.click(screen.getByTestId("queued-follow-up-cancel-q1"));
    expect(onCancelQueued).toHaveBeenCalledWith("q1");
    expect(screen.getByTestId("queued-follow-up-cancel-q2")).toBeDisabled();
  });
});

const commandCapabilities = {
  models: {
    current: "sonnet",
    choices: [
      { id: "sonnet", label: "Sonnet", efforts: ["low", "high"] },
      { id: "opus", label: "Opus", efforts: [] },
    ],
    apply: "command" as const,
  },
  options: [
    { id: "thinking", label: "Thinking", values: ["on", "off"], current: "off", apply: "command" as const },
    { id: "theme", label: "Theme", values: ["dark"], current: "dark", apply: "start-only" as const },
  ],
  slashCommands: [{ name: "compact", description: "Compact the transcript" }],
  followUp: { queue: false, steer: false },
};

describe("composer capabilities and dictation", () => {
  afterEach(() => {
    cleanup();
    delete (window as { SpeechRecognition?: unknown }).SpeechRecognition;
  });

  it("hides model, option, and slash controls when capabilities are absent or empty", () => {
    const { rerender } = render(<MobileChatComposer onSend={vi.fn()} value="/compact" />);
    expect(screen.queryByTestId("composer-model-control")).not.toBeInTheDocument();
    expect(screen.queryByTestId("composer-slash-list")).not.toBeInTheDocument();
    expect(screen.queryByTestId("dictation-mic-button")).not.toBeInTheDocument();
    rerender(
      <MobileChatComposer
        onSend={vi.fn()}
        value="/compact"
        composerCapabilities={{ models: null, options: [], slashCommands: [], followUp: { queue: false, steer: false } }}
      />,
    );
    expect(screen.queryByTestId("composer-session-options")).not.toBeInTheDocument();
    expect(screen.queryByTestId("composer-slash-list")).not.toBeInTheDocument();
  });

  it("inserts a slash command at the caret and does not send", () => {
    const onSend = vi.fn();
    const onValueChange = vi.fn();
    render(
      <MobileChatComposer
        onSend={onSend}
        value="please /co"
        onValueChange={onValueChange}
        composerCapabilities={commandCapabilities}
      />,
    );
    const textarea = screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    fireEvent.keyUp(textarea);
    const option = screen.getByTestId("composer-slash-option-compact");
    fireEvent.click(option);
    expect(onSend).not.toHaveBeenCalled();
    expect(onValueChange).toHaveBeenCalledWith("please /compact ");
  });

  it("inserts dictation at the caret and discards a late result when the target changes", () => {
    const onSend = vi.fn();
    const onValueChange = vi.fn();
    const instances: Array<{ onresult: ((event: unknown) => void) | null; start: () => void; stop: () => void; abort: () => void }> = [];
    class FakeSpeech {
      continuous = false;
      interimResults = false;
      onresult: ((event: unknown) => void) | null = null;
      onerror: ((event: unknown) => void) | null = null;
      onend: (() => void) | null = null;
      constructor() {
        instances.push(this);
      }
      start() {}
      stop() {}
      abort() {}
    }
    (window as { SpeechRecognition?: unknown }).SpeechRecognition = FakeSpeech;
    const view = render(
      <MobileChatComposer onSend={onSend} onValueChange={onValueChange} value="hello" dictationFence="pane-a" />,
    );
    const textarea = screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement;
    textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    fireEvent.click(screen.getByTestId("dictation-mic-button"));
    const handler = instances.at(-1)?.onresult;
    expect(handler).toEqual(expect.any(Function));
    textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    handler?.({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: " there" }, length: 1 }] });
    expect(onValueChange).toHaveBeenCalledWith("hello there");
    expect(onSend).not.toHaveBeenCalled();
    const late = instances.at(-1)?.onresult ?? handler;
    view.rerender(
      <MobileChatComposer onSend={onSend} onValueChange={onValueChange} value="other" dictationFence="pane-b" />,
    );
    late?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: "nope" }, length: 1 }] });
    expect(onValueChange).not.toHaveBeenCalledWith(expect.stringContaining("nope"));
    expect(onSend).not.toHaveBeenCalled();
  });

  it("shows one mic: a talk button that cannot run stays out beside dictation", () => {
    class FakeSpeech {
      continuous = false;
      interimResults = false;
      onresult: ((event: unknown) => void) | null = null;
      onerror: ((event: unknown) => void) | null = null;
      onend: (() => void) | null = null;
      start() {}
      stop() {}
      abort() {}
    }
    (window as { SpeechRecognition?: unknown }).SpeechRecognition = FakeSpeech;
    const port = {
      status: async () => null,
      record: async () => null,
      transcribe: async () => "",
      speak: async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 }),
      play: async () => undefined,
      stopRecording: () => undefined,
      stopPlayback: () => undefined,
    } as unknown as VoiceConversationProps["port"];
    const unavailable = {
      port,
      host: { send: () => "" },
      status: { available: false, reason: "Voice is not configured on this hub." },
    } as unknown as VoiceConversationProps;
    const view = render(<MobileChatComposer onSend={vi.fn()} voiceConversation={unavailable} />);
    expect(screen.getByTestId("dictation-mic-button")).toBeInTheDocument();
    expect(screen.queryByTestId("voice-conversation-button")).not.toBeInTheDocument();

    // A hub that can talk keeps its button, drawn as a waveform rather than a second mic.
    const ready = { ...unavailable, status: { ...unavailable.status, available: true, reason: null } } as VoiceConversationProps;
    view.rerender(<MobileChatComposer onSend={vi.fn()} voiceConversation={ready} />);
    const talk = screen.getByTestId("voice-conversation-button");
    expect(talk.querySelector(".lucide-mic")).toBeNull();
    expect(screen.getAllByRole("button").filter((button) => button.querySelector(".lucide-mic"))).toHaveLength(1);
  });

  it("stages an image via file input, shows thumbnail preview, and clears after send", async () => {
    const onSend = vi.fn();
    const stageAttachment = vi.fn(async (file: File, _signal: AbortSignal) => ({
      attachmentId: "att-staged-1",
      mediaType: file.type,
      name: file.name,
      sizeBytes: file.size,
      sha256: "abc123",
    }));

    render(<MobileChatComposer onSend={onSend} stageAttachment={stageAttachment} />);
    const file = new File(["pngbytes"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });

    expect(stageAttachment).toHaveBeenCalledTimes(1);
    expect(await screen.findByText("Ready")).toBeInTheDocument();
    expect(screen.getByTestId("staged-attachments-list")).toHaveTextContent("shot.png");

    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "see screenshot" } });
    fireEvent.click(screen.getByTestId("send-button"));

    expect(onSend).toHaveBeenCalledWith("see screenshot");
    expect(screen.queryByTestId("staged-attachments-list")).not.toBeInTheDocument();
  });

  it("stages dropped files and pasted images through stageAttachment", async () => {
    const stageAttachment = vi.fn(async (file: File, _signal: AbortSignal) => ({
      attachmentId: `att-${file.name}`,
      mediaType: file.type,
      name: file.name,
      sizeBytes: file.size,
      sha256: "deadbeef",
    }));

    render(<MobileChatComposer onSend={vi.fn()} stageAttachment={stageAttachment} />);
    const textarea = screen.getByTestId("chat-composer-textarea");

    const droppedPdf = new File(["%PDF-1.4"], "spec.pdf", { type: "application/pdf" });
    fireEvent.drop(textarea, { dataTransfer: { files: [droppedPdf] } });

    const pastedPng = new File(["png"], "paste.png", { type: "image/png" });
    fireEvent.paste(textarea, {
      clipboardData: {
        items: [{ kind: "file", getAsFile: () => pastedPng }],
      },
    });

    expect(stageAttachment).toHaveBeenCalledTimes(2);
    expect(await screen.findByText("spec.pdf")).toBeInTheDocument();
    expect(await screen.findByText("paste.png")).toBeInTheDocument();
  });

  it("rejects oversized files and disallowed MIME types without calling stageAttachment", () => {
    const stageAttachment = vi.fn();
    render(<MobileChatComposer onSend={vi.fn()} stageAttachment={stageAttachment} />);
    const input = screen.getByTestId("file-upload-input");

    const disallowed = new File(["<svg/>"], "bad.svg", { type: "image/svg+xml" });
    fireEvent.change(input, { target: { files: [disallowed] } });
    expect(stageAttachment).not.toHaveBeenCalled();
    expect(screen.getByTestId("chat-composer-attach-error")).toHaveTextContent(/unsupported file type/i);

    const oversized = new File([new Uint8Array(10 * 1024 * 1024 + 1)], "huge.png", { type: "image/png" });
    fireEvent.change(input, { target: { files: [oversized] } });
    expect(stageAttachment).not.toHaveBeenCalled();
    expect(screen.getByTestId("chat-composer-attach-error")).toHaveTextContent(/10 MB/i);
  });

  it("aborts an in-flight upload when cancel is clicked", () => {
    let capturedSignal: AbortSignal | undefined;
    const stageAttachment = vi.fn((_file: File, signal: AbortSignal) => {
      capturedSignal = signal;
      return new Promise<never>(() => {});
    });

    render(<MobileChatComposer onSend={vi.fn()} stageAttachment={stageAttachment} />);
    const file = new File(["png"], "slow.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });

    const cancelBtn = screen.getByRole("button", { name: /cancel upload slow\.png/i });
    expect(screen.getByRole("progressbar", { name: /uploading slow\.png/i })).toBeInTheDocument();
    fireEvent.click(cancelBtn);

    expect(capturedSignal?.aborted).toBe(true);
    expect(screen.queryByTestId("staged-attachments-list")).not.toBeInTheDocument();
  });

  it("shows CHAT_ATTACHMENTS_NOT_QUEUEABLE offline and retains draft text and attachments", async () => {
    const onSend = vi.fn();
    const stageAttachment = vi.fn(async (file: File, _signal: AbortSignal) => ({
      attachmentId: "att-offline-1",
      mediaType: file.type,
      name: file.name,
      sizeBytes: file.size,
      sha256: "offline123",
    }));

    render(<MobileChatComposer onSend={onSend} stageAttachment={stageAttachment} offline={true} />);
    const file = new File(["png"], "keep.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("file-upload-input"), { target: { files: [file] } });
    expect(await screen.findByText("Ready")).toBeInTheDocument();

    const textarea = screen.getByTestId("chat-composer-textarea");
    fireEvent.change(textarea, { target: { value: "keep this draft" } });
    fireEvent.click(screen.getByTestId("send-button"));

    expect(onSend).not.toHaveBeenCalled();
    expect(screen.getByTestId("chat-attachments-not-queueable")).toHaveTextContent(
      "CHAT_ATTACHMENTS_NOT_QUEUEABLE",
    );
    expect(textarea).toHaveValue("keep this draft");
    expect(screen.getByTestId("staged-attachments-list")).toHaveTextContent("keep.png");
  });
});
