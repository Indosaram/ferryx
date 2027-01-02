// The messages being written, above the navigator: a send can be undone after its screen is gone.
import { useNavigation } from "@react-navigation/native";
import { randomUUID } from "expo-crypto";
import { createContext, type ReactNode, type RefObject, useContext, useEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { AppState } from "react-native";

import { phoneClock } from "../../account/AccountProvider";
import { mailError, type MailStore, useMailStoreNow, type Wire } from "../data";
import type { MailNavigation } from "../lists/params";
import { dayAndTime } from "../lists/times";
import { useNotices } from "../reader/Notices";
import { type Composition, openComposition, type Opening, type Queued, queueMessage } from "./composition";
import type { EditorHandle } from "./EditorPage";
import { composeWords as say } from "./words";

export type Written = {
  readonly id: string;
  composition: Composition | null;
  failed: boolean;
  /** It is on its way, or thrown away: nothing of it is kept. */
  sent: boolean;
  editor: RefObject<EditorHandle | null>;
  load(): void;
};

export interface Compositions {
  /** They are mail of this phone, not of a computer. */
  readonly ofPhone: boolean;
  write(opening: Opening): void;
  find(id: string): Written | null;
  subscribe(listener: () => void): () => void;
  version(): number;
  /** The screen of it is gone: what changed is kept as a draft. */
  close(id: string): void;
  /** True when it is on its way. */
  send(id: string, at?: Date): Promise<boolean>;
  /** Sends what was written elsewhere, with the same time to undo. */
  queue(request: Wire.ComposeEmailRequest): Promise<void>;
  discard(id: string): Promise<void>;
}

const Context = createContext<Compositions | null>(null);
export function useCompositions(): Compositions {
  const compositions = useContext(Context);
  if (!compositions) throw new Error("useCompositions needs a ComposeLayer above it");
  return compositions;
}
/** The message with this id, once it is read. */
export function useWritten(id: string): Written | null {
  const compositions = useCompositions();
  useSyncExternalStore(compositions.subscribe, compositions.version);
  return compositions.find(id);
}

const ports = { clock: phoneClock, newId: () => randomUUID() };

export function ComposeLayer({ children }: { children: (compositions: Compositions | null) => ReactNode }) {
  const navigation = useNavigation<MailNavigation>();
  const notices = useNotices();
  const store = useMailStoreNow();
  const places = useRef({ navigation, notices });
  places.current = { navigation, notices };
  const compositions = useMemo(() => store && create(store, places), [store]);
  useEffect(() => {
    if (!compositions) return;
    const app = AppState.addEventListener("change", (state) => {
      if (state === "background") compositions.saveAll();
    });
    return () => {
      app.remove();
      compositions.saveAll();
    };
  }, [compositions]);
  return <Context.Provider value={compositions}>{children(compositions)}</Context.Provider>;
}

type Places = RefObject<{ navigation: MailNavigation; notices: ReturnType<typeof useNotices> }>;

function create(store: MailStore, places: Places): Compositions & { saveAll(): void } {
  const all = new Map<string, Written>();
  const listeners = new Set<() => void>();
  let version = 0;
  const changed = () => {
    version += 1;
    for (const listener of [...listeners]) listener();
  };
  const show = (id: string) => places.current.navigation.navigate("MailCompose", { id });
  function forget(id: string) {
    all.get(id)?.composition?.dispose();
    all.delete(id);
  }
  function told(queued: Queued, undo: () => Promise<void>) {
    const text = !queued.later ? say.done.sending : queued.asks ? say.done.asks(dayAndTime(queued.at)) : say.done.scheduled(dayAndTime(queued.at));
    const action = { label: say.done.undo, onPress: () => void undo().catch(() => places.current.notices.fail(say.errors.undo)) };
    if (queued.undoMs > 0 || queued.later) places.current.notices.say(text, action, queued.later ? undefined : queued.undoMs);
    else places.current.notices.say(text);
  }

  return {
    ofPhone: store.source.kind === "phone",
    find: (id) => all.get(id) ?? null,
    version: () => version,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    write(opening) {
      const id = ports.newId();
      const written = {
        id,
        composition: null as Composition | null,
        failed: false,
        sent: false,
        editor: { current: null },
        load() {
          written.failed = false;
          changed();
          openComposition(store, opening, ports).then(
            (composition) => {
              if (!all.has(id)) return composition.dispose();
              written.composition = composition;
              changed();
            },
            (error: unknown) => {
              console.warn("[mail] a message was not opened", mailError(error).code);
              written.failed = true;
              changed();
            },
          );
        },
      };
      all.set(id, written);
      written.load();
      show(id);
    },
    close(id) {
      const written = all.get(id);
      if (!written || written.sent) return;
      const { composition } = written;
      if (!composition?.touched()) {
        if (composition?.kept()) places.current.notices.say(say.done.saved);
        return forget(id);
      }
      const open = { label: say.open, onPress: () => show(id) };
      composition.save().then(
        (kept) => {
          if (!kept) return places.current.notices.say(say.errors.saveAway, open);
          forget(id);
          places.current.notices.say(say.done.saved);
        },
        (error: unknown) => {
          console.warn("[mail] the draft was not saved", mailError(error).code);
          places.current.notices.say(say.errors.saveAway, open);
        },
      );
    },
    async send(id, at) {
      const written = all.get(id);
      const queued = await written?.composition?.send(at);
      if (!written || !queued) return false;
      written.sent = true;
      const gone = ports.clock.after(Math.max(queued.undoMs, 10_000), () => forget(id));
      told(queued, async () => {
        if (!(await written.composition!.undo(queued))) return places.current.notices.fail(say.errors.undoLate);
        gone();
        written.sent = false;
        show(id);
      });
      return true;
    },
    async queue(request) {
      const queued = await queueMessage(store.source, request, ports);
      told(queued, async () => {
        const { state } = await store.source.call("CancelScheduleHandoff", queued.id);
        if (state !== "cancelled") return places.current.notices.fail(say.errors.undoLate);
        places.current.notices.say(say.done.notSent);
      });
    },
    async discard(id) {
      const written = all.get(id);
      if (!written) return;
      written.sent = true;
      await written.composition?.discard();
      forget(id);
    },
    saveAll() {
      for (const { composition, sent } of all.values()) {
        if (!sent && composition?.touched()) composition.save().catch((error: unknown) => console.warn("[mail] a draft was not saved", mailError(error).code));
      }
    },
  };
}
