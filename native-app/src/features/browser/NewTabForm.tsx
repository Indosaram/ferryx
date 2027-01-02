import { useEffect, useMemo, useState } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Button, EmptyState, ErrorNote, Loading, Screen, space, Text, TextField } from "../../ui";
import { sizeText } from "../files/FileProblems";
import type { Computer } from "../preview/computer";
import { useHostEvents, useHostRequest } from "./host";
import { createNewTab, type NewTabPhase } from "./newTab";
import type { Tab } from "./reference";

const say = strings.browser;

export type NewTabFormProps = {
  computer: Computer;
  listFailed: boolean;
  onOpened: (tab: Tab) => void;
  onCheckAgain: () => void;
  onLeave: () => void;
};

export function NewTabForm({ computer, listFailed, onOpened, onCheckAgain, onLeave }: NewTabFormProps) {
  const request = useHostRequest(computer);
  const [address, setAddress] = useState("");
  const [phase, setPhase] = useState<NewTabPhase>({ kind: "form", error: null });
  const newTab = useMemo(() => createNewTab(request, setPhase, onOpened), [request, onOpened]);
  useEffect(() => newTab.stop, [newTab]);
  useHostEvents(computer, newTab.onEvent);

  const leave = <Button testID="browser-leave" kind="plain" label={say.leave} onPress={onLeave} />;
  const body = () => {
    switch (phase.kind) {
      case "form":
      case "opening": {
        const open = () => address.trim() !== "" && newTab.open(address);
        return (
          <>
            {listFailed ? <ErrorNote message={say.listFailed} action={{ label: say.checkAgain, onPress: onCheckAgain }} /> : null}
            <Text color="textSecondary" style={styles.words}>
              {say.noTab(computer.target.name)}
            </Text>
            <TextField
              testID="new-tab-address"
              label={say.address}
              placeholder="example.com"
              value={address}
              onChangeText={setAddress}
              error={phase.kind === "form" ? (phase.error ?? undefined) : undefined}
              disabled={phase.kind === "opening"}
              keyboardType="url"
              autoCapitalize="none"
              autoCorrect={false}
              returnKeyType="go"
              onSubmitEditing={open}
            />
            <View style={styles.actions}>
              <Button testID="new-tab-open" kind="primary" wide label={say.openTab} busy={phase.kind === "opening"} disabled={address.trim() === "" || !computer.live} onPress={open} />
              {listFailed ? null : <Button testID="browser-check-again" label={say.checkAgain} onPress={onCheckAgain} />}
              {leave}
            </View>
          </>
        );
      }
      case "needsInstall":
        return <EmptyState title={say.install.title} message={say.install.why(computer.target.name)} action={{ label: say.install.start, onPress: newTab.install }} />;
      case "installing": {
        const { received, total, joined } = phase;
        return (
          <View testID="engine-installing" style={styles.centered}>
            <Loading inline label={joined ? say.install.joined : say.install.running} />
            {received !== null && total ? (
              <Text variant="secondary" color="textSecondary" accessibilityRole="progressbar" accessibilityValue={{ min: 0, max: 100, now: Math.round((received / total) * 100) }}>
                {say.install.progress(sizeText(received), sizeText(total), Math.floor((received / total) * 100))}
              </Text>
            ) : null}
          </View>
        );
      }
      case "installFailed":
        return (
          <>
            <ErrorNote message={phase.message} action={{ label: say.install.retry, onPress: newTab.install }} />
            {phase.detail ? (
              <Text variant="mono" color="textSecondary" selectable style={styles.words}>
                {phase.detail}
              </Text>
            ) : null}
            <View style={styles.actions}>
              <Button testID="install-back" kind="plain" label={say.install.back} onPress={newTab.reset} />
            </View>
          </>
        );
      case "unsupported":
        return (
          <>
            <EmptyState title={say.unsupported} message={say.unsupportedHelp} />
            <View style={styles.actions}>{leave}</View>
          </>
        );
    }
  };
  return (
    <Screen testID="new-tab">
      <View style={styles.form}>{body()}</View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  form: { gap: space.l, paddingVertical: space.l },
  words: { paddingHorizontal: space.l },
  actions: { paddingHorizontal: space.l, gap: space.s },
  centered: { alignItems: "center", gap: space.s, padding: space.l },
});
