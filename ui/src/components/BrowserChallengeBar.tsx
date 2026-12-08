import { useEffect, useRef, useState } from "react";
import { KeyRound, ShieldAlert } from "lucide-react";

import {
  answerBrowserChallenge,
  extractBrowserErrorCode,
  focusAppWebview,
  onBrowserChallenge,
  onBrowserChallengeClosed,
  type BrowserChallenge,
  type BrowserChallengeAnswer,
} from "../lib/browserTauri";
import { browserErrorText } from "../lib/browserErrorText";

/**
 * A page load waiting on the user: an untrusted certificate (proceed once or go back) or an HTTP
 * login (user name and password). It sits in flow above the page and is deliberately not a
 * `role="dialog"`, which would hide this pane's native page view along with every other pane's.
 */
export function BrowserChallengeBar({ browserId }: { browserId: string }) {
  const [challenges, setChallenges] = useState<BrowserChallenge[]>([]);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const usernameRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    setChallenges([]);
    setError(null);
    let disposed = false;
    const cleanups: (() => void)[] = [];
    const keep = (subscription: Promise<() => void>) =>
      void subscription.then(
        (unlisten) => {
          if (disposed) unlisten();
          else cleanups.push(unlisten);
        },
        (failure: unknown) => {
          if (!disposed) setError(extractBrowserErrorCode(failure));
        },
      );
    keep(
      onBrowserChallenge((challenge) => {
        if (challenge.browserId !== browserId) return;
        setChallenges((current) =>
          current.some((existing) => existing.challengeId === challenge.challengeId) ? current : [...current, challenge],
        );
      }),
    );
    // A challenge that was answered, timed out, or that the engine or a navigation cancelled
    // can no longer be answered. The host closes every challenge it raised, so this is the only
    // place one leaves the bar without the user answering it.
    keep(
      onBrowserChallengeClosed((closed) => {
        if (closed.browserId !== browserId) return;
        setChallenges((current) => current.filter((pending) => pending.challengeId !== closed.challengeId));
      }),
    );
    return () => {
      disposed = true;
      for (const cleanup of cleanups) cleanup();
    };
  }, [browserId]);

  const challenge = challenges[0];
  const credentialsId = challenge?.kind === "credentials" ? challenge.challengeId : null;

  useEffect(() => {
    setUsername("");
    setPassword("");
    if (!credentialsId) return;
    // The page view holds OS keyboard focus, so the app webview takes it back before the field
    // is focused, and the field is focused again once that settled.
    let cancelled = false;
    usernameRef.current?.focus();
    void focusAppWebview()
      .catch((failure: unknown) => console.warn("Taking keyboard focus for the login prompt failed", failure))
      .then(() => {
        if (!cancelled) usernameRef.current?.focus();
      });
    return () => {
      cancelled = true;
    };
  }, [credentialsId]);

  if (!challenge) {
    return error ? (
      <div role="alert" className="border-b border-destructive/20 bg-destructive/10 px-3 py-1.5 text-xs text-destructive">
        Certificate and login prompts unavailable: {browserErrorText(error)}
      </div>
    ) : null;
  }

  const answer = (reply: BrowserChallengeAnswer) => {
    setChallenges((current) => current.filter((pending) => pending.challengeId !== challenge.challengeId));
    void answerBrowserChallenge(browserId, challenge.challengeId, reply).then(
      () => setError(null),
      (failure: unknown) => setError(extractBrowserErrorCode(failure)),
    );
  };

  const errorText = error ? (
    <span className="text-destructive" data-error-code={error}>
      {browserErrorText(error)}
    </span>
  ) : null;

  if (challenge.kind === "certificate") {
    return (
      <div
        role="group"
        aria-label="Untrusted certificate"
        data-testid="browser-challenge-certificate"
        className="flex flex-wrap items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-[11px]"
      >
        <ShieldAlert className="size-3.5 shrink-0 text-destructive" />
        <span className="min-w-0 flex-1">
          The certificate of <span className="font-mono">{challenge.host}</span> is not trusted. Someone may be
          impersonating the site.
          {challenge.detail ? <span className="text-muted-foreground"> {challenge.detail}</span> : null}
        </span>
        <button
          type="button"
          onClick={() => answer({ action: "cancel" })}
          className="rounded border border-border bg-foreground px-2 py-1 text-background hover:opacity-90"
        >
          Back to safety
        </button>
        <button
          type="button"
          onClick={() => answer({ action: "proceed" })}
          className="rounded border border-destructive/40 px-2 py-1 text-destructive hover:bg-destructive/10"
        >
          Proceed once (unsafe)
        </button>
        {errorText}
      </div>
    );
  }

  return (
    <form
      aria-label="Sign in to site"
      data-testid="browser-challenge-credentials"
      className="flex flex-wrap items-center gap-2 border-b border-border bg-popover px-3 py-1.5 text-[11px]"
      onSubmit={(event) => {
        event.preventDefault();
        answer({ action: "credentials", username, password });
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          answer({ action: "cancel" });
        }
      }}
    >
      <KeyRound className="size-3.5 shrink-0" />
      <span className="min-w-0">
        <span className="font-mono">{challenge.host}</span> asks you to sign in
        {challenge.realm ? <span className="text-muted-foreground"> ({challenge.realm})</span> : null}
      </span>
      <input
        ref={usernameRef}
        value={username}
        onChange={(event) => setUsername(event.target.value)}
        aria-label="User name"
        placeholder="User name"
        autoComplete="username"
        className="h-6 w-32 rounded border border-border bg-background px-1.5 text-[11px] outline-none focus:border-ring"
      />
      <input
        type="password"
        value={password}
        onChange={(event) => setPassword(event.target.value)}
        aria-label="Password"
        placeholder="Password"
        autoComplete="current-password"
        className="h-6 w-32 rounded border border-border bg-background px-1.5 text-[11px] outline-none focus:border-ring"
      />
      <button
        type="button"
        onClick={() => answer({ action: "cancel" })}
        className="rounded border border-border px-2 py-1 hover:bg-accent"
      >
        Cancel
      </button>
      <button type="submit" className="rounded border border-border bg-foreground px-2 py-1 text-background hover:opacity-90">
        Sign in
      </button>
      {errorText}
    </form>
  );
}
