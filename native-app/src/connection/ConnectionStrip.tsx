import { useEffect, useState } from "react";
import { Alert, View } from "react-native";

import { strings } from "../strings";
import { Button, ErrorNote, Loading, MenuButton, Status } from "../ui";
import { useLinkState, usePreferences } from "./ConnectionProvider";
import type { Link } from "./link";
import { isTroubled, NOTICE_STEPS, type NoticeAction, noticeFor } from "./notices";
import type { Route, Target, TransportPreference } from "./types";

/** How long the connection has been in trouble, in the steps at which its notice changes. */
function useTroubledFor(troubled: boolean): number {
  const [ms, setMs] = useState(0);
  useEffect(() => {
    setMs(0);
    if (!troubled) return;
    const timers = NOTICE_STEPS.map((step) => setTimeout(() => setMs(step), step));
    return () => timers.forEach(clearTimeout);
  }, [troubled]);
  return troubled ? ms : 0;
}

export type ConnectionStripProps = {
  link: Link | null;
  target: Target;
  /** Opens the sign-in. Its caller decides what is removed from this phone first. */
  onSignIn: () => void;
};

/** Says that a computer is being reached again, or the one thing that stops it. */
export function ConnectionStrip({ link, target, onSignIn }: ConnectionStripProps) {
  const state = useLinkState(link);
  const [preferences, setPreferences] = usePreferences(target);
  const troubledFor = useTroubledFor(state !== null && isTroubled(state));
  if (!link || !state) return null;
  const notice = noticeFor(state, troubledFor, target);
  if (notice.kind === "none") return null;
  const say = strings.connection;
  if (notice.kind === "working") {
    return <Loading inline label={notice.label} slow={notice.slow ? { message: notice.slow, onRetry: link.restart } : undefined} />;
  }
  const signIn = () => {
    if (!notice.confirm) return onSignIn();
    Alert.alert(say.signInAgain, notice.confirm, [
      { text: say.cancel, style: "cancel" },
      { text: say.signInAgain, style: "destructive", onPress: onSignIn },
    ]);
  };
  const actions: Record<NoticeAction, { label: string; onPress: () => void }> = {
    signIn: { label: say.signInAgain, onPress: signIn },
    restart: { label: notice.actions.includes("useRelay") ? say.retryDirect : say.tryAgain, onPress: link.restart },
    useRelay: { label: say.useRelay, onPress: () => setPreferences({ ...preferences, transport: "relay" }) },
  };
  const [first, second] = notice.actions;
  return (
    <View testID="connection-fault">
      <ErrorNote message={notice.message} action={first && actions[first]} />
      {second ? <Button kind="plain" label={actions[second].label} onPress={actions[second].onPress} /> : null}
    </View>
  );
}

const ROUTES = ["auto", "relay", "direct"] as const satisfies readonly TransportPreference[];

/** The path in use, and the choice of another one. */
export function RouteBadge({ link, target }: { link: Link | null; target: Target }) {
  const state = useLinkState(link);
  const [preferences, setPreferences] = usePreferences(target);
  const route = useRoute(link);
  const say = strings.connection;
  if (!state) return null;
  // Only a stored pairing has addresses to insist on; for an account computer "direct" means WebRTC.
  const choices = target.kind === "paired" ? ROUTES : ROUTES.slice(0, 2);
  return (
    <View style={{ flexDirection: "row", alignItems: "center" }}>
      {route ? <Status kind="done" label={say.route[route]} /> : <Status kind="offline" label={say.noRoute} />}
      <MenuButton
        testID="route-menu"
        label={say.chooseRoute}
        actions={choices.map((transport) => ({
          label: say.transport[transport],
          selected: preferences.transport === transport,
          onSelect: () => setPreferences({ ...preferences, transport }),
        }))}
      />
    </View>
  );
}

function useRoute(link: Link | null): Route | null {
  const phase = useLinkState(link)?.phase.name;
  const [route, setRoute] = useState<Route | null>(null);
  useEffect(() => {
    const connection = link?.connection() ?? null;
    setRoute(connection?.route ?? null);
    return connection?.onRoute(setRoute);
  }, [link, phase]);
  return route;
}
