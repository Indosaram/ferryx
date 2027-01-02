import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { randomUUID } from "expo-crypto";
import { useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, ErrorNote, haptic, Row, RowGroup, Screen, Sheet, space, Text, TextField } from "../../ui";
import type { Section } from "./fleet";
import { hostOf } from "./opener";
import { placesOf } from "./places";
import type { WorktreeParams } from "./screens";
import type { ProjectNode } from "./shared";
import type { Place } from "./target";
import { useWorktreeActions } from "./useWorktreeActions";
import { createWorktree, slugFrom } from "./worktreeActions";
import { useFleetState, useWorktrees } from "./WorktreesProvider";

type Site = { readonly key: string; readonly section: Section; readonly project: ProjectNode };
const isSsh = ({ project }: Site) => project.primaryWorkspaceId.startsWith("ssh:");

const sitesOf = (sections: readonly Section[]): Site[] =>
  sections.flatMap((section) => (section.state === "ok" && section.model ? section.model.projects.map((project) => ({ key: `${section.key}/${project.groupId}`, section, project })) : []));

/** An SSH project gets its worktree from the computer that hosts it, when this phone reaches that one. */
function hostSite(site: Site, sections: readonly Section[]): Site | null {
  if (!isSsh(site)) return site;
  const place = [...placesOf(site.section).values()].find(({ project }) => project === site.project);
  const host: Place | undefined = place && hostOf(place, { sections, reading: "done", refreshing: false, notice: null });
  return host && host !== place ? { key: site.key, section: host.section, project: host.project } : null;
}

/** Names a worktree, creates it and opens its first terminal. */
export function NewWorktreeSheet({ navigation, route: { params } }: NativeStackScreenProps<WorktreeParams, "NewWorktree">) {
  const { sections } = useFleetState();
  const { fleet } = useWorktrees();
  const actions = useWorktreeActions();
  const say = strings.worktrees.create;
  const all = sitesOf(sections);
  const asked = all.find(({ section, project }) => section.key === params?.machine && project.groupId === params?.project);
  const choices = asked ? [asked] : all.filter((site) => !isSsh(site));
  const [chosen, setChosen] = useState<string | null>(null);
  const site = choices.find(({ key }) => key === chosen) ?? choices[0] ?? null;
  const host = site && hostSite(site, sections);
  const [typed, setTyped] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const requestId = useRef(randomUUID());
  const slug = slugFrom(typed);
  /** Known at once, where `busy` is known after the next drawing. */
  const running = useRef(false);
  const mounted = useRef(true);
  useEffect(() => () => { mounted.current = false; }, []);
  useEffect(() => navigation.setOptions({ gestureEnabled: !busy }), [navigation, busy]);
  useEffect(
    () => navigation.addListener("beforeRemove", (event) => {
      if (running.current) event.preventDefault();
    }),
    [navigation],
  );

  /** Another name or another project is another request. */
  function anew(): void {
    setError(null);
    requestId.current = randomUUID();
  }
  const onSite = (key: string) => {
    setChosen(key);
    anew();
  };

  async function create(): Promise<void> {
    if (running.current || !host) return;
    if (slug === "") return setError(say.help);
    const { section, project } = host;
    const computer = fleet.computer(section.key);
    if (!computer) return setError(say.unreachable(section.name));
    running.current = true;
    setBusy(true);
    setError(null);
    const result = await createWorktree({ computer, name: section.name, workspaceId: project.primaryWorkspaceId, slug, requestId: requestId.current });
    running.current = false;
    if (!mounted.current) return;
    setBusy(false);
    if (!result.ok) {
      haptic("error");
      return setError(result.message);
    }
    haptic("success");
    navigation.goBack();
    const now = fleet.state().sections.find(({ key }) => key === section.key);
    const place = now && [...placesOf(now).values()].find(({ node }) => node.workspaceId === project.primaryWorkspaceId && node.worktreeSlug === slug);
    if (place) await actions.start(place, null);
  }

  return (
    <Sheet title={say.title} onClose={() => running.current || navigation.goBack()} scrolls>
      <Screen>
        <View style={styles.form}>
          {site && !host ? <ErrorNote message={say.sshElsewhere(site.section.name)} /> : null}
          {site ? null : <ErrorNote message={say.noTarget} />}
          {host ? (
            <>
              <TextField
                testID="worktree-name"
                label={say.name}
                value={typed}
                onChangeText={(text) => {
                  setTyped(text);
                  anew();
                }}
                help={slug === "" ? say.help : say.preview(slug)}
                error={error ?? (typed.trim() !== "" && slug === "" ? say.help : undefined)}
                autoFocus
                code
                autoCapitalize="none"
                autoCorrect={false}
                disabled={busy}
                returnKeyType="done"
                onSubmitEditing={() => void create()}
              />
              <Text testID="worktree-target" variant="secondary" color="textSecondary">{say.on(host.project.label, host.section.name)}</Text>
              <Button testID="create-worktree" label={say.submit} kind="primary" wide busy={busy} disabled={slug === ""} onPress={() => void create()} />
            </>
          ) : null}
        </View>
        {choices.length > 1 ? (
          <RowGroup title={say.project}>
            {choices.map((choice) => (
              <Row key={choice.key} testID={`site:${choice.project.label}`} title={choice.project.label} detail={choice.section.name} selected={choice === site} disabled={busy} onPress={() => onSite(choice.key)} />
            ))}
          </RowGroup>
        ) : null}
      </Screen>
    </Sheet>
  );
}

const styles = StyleSheet.create({ form: { paddingHorizontal: space.l, paddingBottom: space.xl, gap: space.l } });
