import { useNavigation } from "@react-navigation/native";
import * as Clipboard from "expo-clipboard";
import { useEffect, useMemo, useRef } from "react";
import { Alert, Linking } from "react-native";

import { strings } from "../../strings";
import { haptic, useWide } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import type { WorktreeNavigation } from "./screens";
import { closeSession, resetAgents } from "./sessionActions";
import { LAUNCHABLE_CHAT_AGENTS, type LaneAction, type SessionEntry } from "./shared";
import { type Place, type SessionTarget, targetOf } from "./target";
import { removeProject } from "./worktreeActions";
import { useWorktrees } from "./WorktreesProvider";

const FIRST_AGENT = "omo";
export type WorktreeActions = ReturnType<typeof useWorktreeActions>;

/** What a person can do with a worktree or a session, the same from every screen. */
export function useWorktreeActions() {
  const { fleet, messages, opener } = useWorktrees();
  const navigation = useNavigation<WorktreeNavigation>();
  const { data } = useAccount();
  const wide = useWide();
  const openToken = useRef(0);
  useEffect(() => {
    const cancel = () => {
      openToken.current += 1;
    };
    const unsubscribe = navigation.addListener("blur", cancel);
    return () => {
      unsubscribe();
      cancel();
    };
  }, [navigation]);
  return useMemo(() => {
    const say = strings.worktrees;
    const show = (target: SessionTarget | null) => {
      if (!target) return;
      openToken.current += 1;
      // Goes back to the home that is open. Not `popTo`: the sheet that asked may be closed by now.
      if (wide) navigation.navigate("Home", { session: target }, { pop: true });
      else navigation.navigate("Session", target);
    };
    const copy = async (text: string) => {
      await Clipboard.setStringAsync(text);
      haptic("success");
    };
    return {
      /** The agent of a new chat, as it was chosen last. */
      agent(): string {
        const chosen = data.preference("preferredHarness");
        return chosen !== null && LAUNCHABLE_CHAT_AGENTS.has(chosen) ? chosen : FIRST_AGENT;
      },
      show,
      async open(place: Place) {
        const token = ++openToken.current;
        const target = await opener.open(place);
        if (openToken.current === token) show(target);
      },
      openSession: (place: Place, session: SessionEntry, title: string) => show(targetOf(place, session, title)),
      async start(place: Place, agent: string | null) {
        const token = ++openToken.current;
        const target = await opener.start(place, agent);
        if (openToken.current === token) show(target);
      },
      sessions: ({ section, node }: Place) => navigation.navigate("Sessions", { machine: section.key, worktree: node.key }),
      lane({ section: { machineId }, node, label }: Place, action: LaneAction) {
        haptic("select");
        fleet.lanes.act({ machineId, node }, action, label);
      },
      copyPath: (path: string) => void copy(path),
      copyBranch: (branch: string) => void copy(branch.replace(/^refs\/heads\//, "")),
      // The address comes from the computer: only a web page is opened.
      openPullRequest: (url: string) => void (/^https?:\/\//i.test(url) ? Linking.openURL(url).catch(() => messages.say(url)) : messages.say(url)),
      async reset({ section, sessions }: Place) {
        const computer = fleet.computer(section.key);
        if (!computer) return messages.say(strings.home.gone(section.name));
        const result = await resetAgents(computer, sessions);
        messages.say(result.ok ? strings.sessions.resetDone : result.message);
      },
      remove: ({ section, node }: Place) => navigation.navigate("DeleteWorktree", { machine: section.key, worktree: node.key }),
      /** `closed` runs once the computer ended it. */
      close({ section }: Place, session: SessionEntry, title: string, closed?: () => void) {
        const ask = strings.sessions;
        const end = async () => {
          const computer = fleet.computer(section.key);
          const result = computer ? await closeSession(computer, section.name, session) : { ok: false as const, message: ask.closeFailed.unreachable(section.name) };
          if (!result.ok) return messages.say(result.message);
          haptic("success");
          closed?.();
        };
        Alert.alert(ask.closeQuestion(title), ask.closeDetail, [
          { text: ask.cancel, style: "cancel" },
          { text: ask.close, style: "destructive", onPress: () => void end() },
        ]);
      },
      addWorktree: (machine?: string, project?: string) => navigation.navigate("NewWorktree", { machine, project }),
      removeProject(machine: string, name: string, project: { readonly label: string; readonly workspaceId: string }) {
        const end = async () => {
          const computer = fleet.computer(machine);
          const result = computer ? await removeProject(computer, name, project.workspaceId) : { ok: false as const, message: say.project.unreachable(name) };
          if (!result.ok) messages.say(result.message);
        };
        Alert.alert(say.project.question(project.label, name), say.project.detail, [
          { text: say.project.cancel, style: "cancel" },
          { text: say.project.remove, style: "destructive", onPress: () => void end() },
        ]);
      },
    };
  }, [fleet, messages, opener, navigation, data, wide]);
}
