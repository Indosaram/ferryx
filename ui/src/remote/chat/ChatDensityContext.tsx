/**
 * Chat density: one chat renderer serves a desktop pane (pointer, dense 13.5px reading text) and
 * a phone (touch, 44px targets, 16px inputs so iOS does not zoom). The density is decided once by
 * the surface that mounts the chat and read by every chat component below it.
 *
 * Unwrapped components read "mobile": the standalone phone client and the legacy suites that
 * mount a component on its own keep their touch targets.
 */
import React, { createContext, useContext } from "react";

export type ChatDensity = "desktop" | "mobile";

const ChatDensityContext = createContext<ChatDensity>("mobile");

export function ChatDensityProvider({ value, children }: { value: ChatDensity; children: React.ReactNode }) {
  return <ChatDensityContext.Provider value={value}>{children}</ChatDensityContext.Provider>;
}

export function useChatDensity(): ChatDensity {
  return useContext(ChatDensityContext);
}

export interface ChatDensityClasses {
  /** Assistant prose and user bubble text. */
  readonly prose: string;
  /** The composer textarea: 16px on a phone so focusing it never zooms the page. */
  readonly input: string;
  /** A square icon button. */
  readonly iconButton: string;
  /** A pill trigger in the composer toolbar or a header. */
  readonly pill: string;
  /** One work row or option row. */
  readonly row: string;
  /** The pane header bar. */
  readonly header: string;
  /** Horizontal padding of the reading column. */
  readonly gutter: string;
}

const DESKTOP: ChatDensityClasses = {
  prose: "text-[13.5px] leading-[1.55]",
  input: "text-[13.5px]",
  iconButton: "size-7",
  pill: "h-7 px-2.5 text-[12px]",
  row: "min-h-8",
  header: "h-8",
  gutter: "px-4",
};

const MOBILE: ChatDensityClasses = {
  prose: "text-[15px] leading-[1.6]",
  input: "text-base",
  iconButton: "size-11",
  pill: "min-h-11 px-3.5 text-[13.5px]",
  row: "min-h-11",
  header: "h-12",
  gutter: "px-3.5",
};

export function chatDensityClasses(density: ChatDensity): ChatDensityClasses {
  return density === "desktop" ? DESKTOP : MOBILE;
}
