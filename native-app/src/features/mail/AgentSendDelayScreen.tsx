import { useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { parseAgentSendDelay } from "./attachmentSafety";
import type { AgentSendDelayScreenProps, AgentSendDelaySeconds } from "./types";
import { AGENT_SEND_DELAY_DEFAULT, AGENT_SEND_DELAY_OPTIONS } from "./types";

/**
 * Configures `agent.mail_send_delay_seconds` (10, 20, 30, or 60 seconds; default 30).
 *
 * Disables selection while initial read or write is in flight so a slow initial read
 * cannot overwrite a user's choice, and strictly parses stored integers (fixes Section 8 defects).
 *
 * CHECK: Contract Section 7b specifies no 0s/immediate option and says read failure
 * silently keeps default 30. When `error` is passed by the caller, we still render
 * `ErrorNote` while keeping default 30 selected so mobile users aren't left guessing.
 *
 * CHECK: Contract Section 7b does not specify whether options should be disabled
 * while offline; disabled here to avoid predictable failed writes.
 */
export function AgentSendDelayScreen({
  storedValue,
  loading,
  offline,
  error,
  onSaveDelay,
  onRetry,
  deps,
}: AgentSendDelayScreenProps) {
  const [selected, setSelected] = useState<AgentSendDelaySeconds>(() =>
    parseAgentSendDelay(storedValue),
  );
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const savingRef = useRef(false);

  // Sync from storedValue only when not actively saving.
  useEffect(() => {
    if (!savingRef.current && !loading) {
      setSelected(parseAgentSendDelay(storedValue));
    }
  }, [storedValue, loading]);

  const handleSelect = async (next: AgentSendDelaySeconds) => {
    if (loading || savingRef.current || offline || next === selected) return;
    const previous = selected;
    savingRef.current = true;
    setSaving(true);
    setSaveError(null);
    setSelected(next);

    try {
      const result = await onSaveDelay(next);
      if (!result.ok) {
        setSelected(previous);
        setSaveError(result.error ?? "Could not save send delay setting.");
        deps.haptic("error");
        return;
      }
      deps.haptic("success");
    } catch {
      setSelected(previous);
      setSaveError("Could not save send delay setting.");
      deps.haptic("error");
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  if (loading) {
    return (
      <Screen testID="agent-send-delay-screen">
        <Loading
          label="Loading send delay setting"
          slow={onRetry ? { message: "Still loading your setting.", onRetry } : undefined}
        />
      </Screen>
    );
  }

  return (
    <Screen testID="agent-send-delay-screen">
      <View style={[styles.page, { gap: deps.tokens.space.m }]}>
        {offline ? (
          <View style={[styles.banner, { paddingHorizontal: deps.tokens.space.l }]}>
            <Status kind="offline" label="Offline — reconnect to change this setting" />
          </View>
        ) : null}

        {error ? (
          <ErrorNote
            message={error}
            action={onRetry ? { label: "Try again", onPress: onRetry } : undefined}
          />
        ) : null}

        <RowGroup
          title="Agent send delay"
          footer={`Wait time before emails drafted by an agent are sent. Default is ${AGENT_SEND_DELAY_DEFAULT} seconds.`}
        >
          {AGENT_SEND_DELAY_OPTIONS.map((seconds) => (
            <Row
              key={seconds}
              testID={`delay-option-${seconds}`}
              title={`${seconds} seconds`}
              value={seconds === AGENT_SEND_DELAY_DEFAULT ? "Default" : undefined}
              selected={selected === seconds}
              disabled={saving || offline}
              onPress={() => void handleSelect(seconds)}
            />
          ))}
        </RowGroup>

        {saveError ? <ErrorNote message={saveError} /> : null}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { paddingBottom: 16 },
  banner: { flexDirection: "row", alignItems: "center" },
});
