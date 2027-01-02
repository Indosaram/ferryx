// One line of the owner's own words and its send button.
import { useState } from "react";

import { cn } from "../../lib/cn";

export function TextReplyForm({
  label,
  placeholder,
  sendLabel,
  sendText,
  pending,
  control,
  button,
  onSend,
}: {
  readonly label: string;
  readonly placeholder: string;
  readonly sendLabel: string;
  readonly sendText: string;
  readonly pending: boolean;
  readonly control: string;
  readonly button: string;
  readonly onSend: (text: string) => void;
}) {
  const [draft, setDraft] = useState("");
  const text = draft.trim();
  return (
    <form
      className="flex w-full flex-wrap items-center gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        if (text && !pending) onSend(text);
      }}
    >
      <input
        aria-label={label}
        placeholder={placeholder}
        className={cn(control, "min-w-0 flex-1")}
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
      />
      <button type="submit" aria-label={sendLabel} disabled={pending || !text} className={button}>
        {sendText}
      </button>
    </form>
  );
}
