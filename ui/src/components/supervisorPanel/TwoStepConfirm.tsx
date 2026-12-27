// A control that warns before it acts: the trigger opens the warning with a confirm and a way back.
import { useRef, useState, type ReactNode, type Ref } from "react";

import { cn } from "../../lib/cn";

type Trigger = {
  readonly ref: Ref<HTMLButtonElement>;
  readonly "aria-expanded": boolean | undefined;
  readonly onClick: () => void;
};

export function TwoStepConfirm({
  active = true,
  label,
  warning,
  confirmText,
  keepText,
  pending,
  button,
  onConfirm,
  children,
}: {
  /** When false the trigger acts at once. */
  active?: boolean;
  label: string;
  warning: string;
  confirmText: string;
  keepText: string;
  pending: boolean;
  button: string;
  onConfirm: () => void;
  /** The row holding the trigger; spread `trigger` on its button. */
  children: (trigger: Trigger) => ReactNode;
}) {
  const [confirming, setConfirming] = useState(false);
  const opener = useRef<HTMLButtonElement>(null);
  return (
    <>
      {children({
        ref: opener,
        "aria-expanded": active ? confirming : undefined,
        onClick: active ? () => setConfirming(true) : onConfirm,
      })}
      {active && confirming ? (
        <div role="group" aria-label={label} className="flex flex-wrap items-center gap-2">
          <p className="min-w-0 basis-full text-status-warning">{warning}</p>
          <button
            type="button"
            disabled={pending}
            onClick={() => {
              setConfirming(false);
              onConfirm();
            }}
            className={cn(button, "text-status-warning")}
          >
            {confirmText}
          </button>
          <button
            type="button"
            onClick={() => {
              setConfirming(false);
              opener.current?.focus();
            }}
            className={button}
          >
            {keepText}
          </button>
        </div>
      ) : null}
    </>
  );
}
