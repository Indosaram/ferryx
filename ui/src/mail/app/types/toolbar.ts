import type { ComponentType } from "react";
import {
  Archive,
  Reply,
  Forward,
  Sparkles,
  Trash2,
  Printer,
  Pin,
  Clock,
  BellRing,
  BellOff,
  Maximize2,
  Star,
  Send,
} from "lucide-react";
import type { ActionId } from "../utils/toolbarConfig";

export * from "../utils/toolbarConfig";

export type ActionVariant = "default" | "primary" | "destructive";

export interface ActionSpec {
  id: ActionId;
  labelKey: string;
  icon: ComponentType<{ size?: number | string; className?: string }>;
  variant: ActionVariant;
  hasLoading: boolean;
  hasToggle: boolean;
}

export const ACTION_REGISTRY: readonly ActionSpec[] = [
  { id: "archive",   labelKey: "email.actions.archive",   icon: Archive,   variant: "default",     hasLoading: false, hasToggle: false },
  { id: "reply",     labelKey: "email.actions.reply",     icon: Reply,     variant: "default",     hasLoading: false, hasToggle: false },
  { id: "reply-ai",  labelKey: "email.actions.replyAi",   icon: Sparkles,  variant: "primary",     hasLoading: true,  hasToggle: false },
  { id: "forward",   labelKey: "email.actions.forward",   icon: Forward,   variant: "default",     hasLoading: false, hasToggle: false },
  { id: "star",      labelKey: "email.actions.star",      icon: Star,      variant: "default",     hasLoading: false, hasToggle: true  },
  { id: "delete",    labelKey: "email.actions.delete",    icon: Trash2,    variant: "destructive", hasLoading: false, hasToggle: false },
  { id: "print",     labelKey: "email.actions.print",     icon: Printer,   variant: "default",     hasLoading: false, hasToggle: false },
  { id: "pin",       labelKey: "email.actions.pin",       icon: Pin,       variant: "default",     hasLoading: false, hasToggle: false },
  { id: "snooze",    labelKey: "email.actions.snooze",    icon: Clock,     variant: "default",     hasLoading: false, hasToggle: false },
  { id: "remind",    labelKey: "email.actions.remind",    icon: BellRing,  variant: "default",     hasLoading: false, hasToggle: false },
  { id: "delegate",  labelKey: "email.actions.delegate",  icon: Send,      variant: "default",     hasLoading: false, hasToggle: false },
  { id: "mute",      labelKey: "email.actions.mute",      icon: BellOff,   variant: "default",     hasLoading: false, hasToggle: true  },
  { id: "pop-out",   labelKey: "email.actions.popOut",    icon: Maximize2, variant: "default",     hasLoading: false, hasToggle: false },
];

export const ACTION_BY_ID: Readonly<Record<ActionId, ActionSpec>> = Object.fromEntries(
  ACTION_REGISTRY.map((s) => [s.id, s]),
) as Record<ActionId, ActionSpec>;
