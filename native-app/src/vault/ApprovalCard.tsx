import { type NavigationProp, useNavigation } from "@react-navigation/native";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { AccessibilityInfo, Platform, ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";
import Animated, { FadeInUp } from "react-native-reanimated";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { FullWindowOverlay } from "react-native-screens";

import { strings } from "../strings";
import { Button, ErrorNote, haptic, Icon, IconButton, radius, RowGroup, space, SwitchRow, Text, Touch, useTheme } from "../ui";
import { Choice } from "./Choice";
import type { VaultParams } from "./screens";
import type { Vault } from "./VaultProvider";
import { purposeText, requesterOf, titleOf, vaultError } from "./words";
import type { Approval } from "./wire";

const say = strings.vault;
const DURATIONS = [300, 900, 3600, 14400, 86400] as const;
const USES = [1, 5, 20, 100] as const;
const CARD_WIDTH = 520;

/** An iPhone presents a sheet above every other view of the app, so the card needs its own place over them. */
const Above = ({ children }: { children: ReactNode }) =>
  Platform.OS === "ios" ? <FullWindowOverlay unstable_accessibilityContainerViewIsModal={false}>{children}</FullWindowOverlay> : children;

export type ApprovalCardProps = {
  vault: Vault;
  approval: Approval;
  /** How many requests wait behind this one. */
  more: number;
  /** Whether the computer takes this phone's signature. */
  accepted: boolean;
};

/**
 * One request to a computer's vault. It lies over the app without blocking it, and grants nothing by
 * itself: approving shows the system's biometric prompt, and only its signature is sent.
 */
export function ApprovalCard({ vault, approval, more, accepted }: ApprovalCardProps) {
  const { colors } = useTheme();
  const insets = useSafeAreaInsets();
  const { height } = useWindowDimensions();
  const navigation = useNavigation<NavigationProp<VaultParams>>();
  const [shown] = useState(approval);
  const [small, setSmall] = useState(false);
  const [ttlSeconds, setTtlSeconds] = useState<(typeof DURATIONS)[number]>(900);
  const [maxUses, setMaxUses] = useState<(typeof USES)[number]>(1);
  const [interpreterApproved, setInterpreterApproved] = useState(false);
  const [busy, setBusy] = useState<"approve" | "reject" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const working = useRef(false);
  const { kind } = shown;
  const { items, machines } = vault.listing!;
  const requester = requesterOf(shown.principal, machines);
  const title = titleOf(shown, items, requester);
  const purpose = kind.kind === "lease" ? kind.purpose : null;
  const interpreter = purpose?.kind === "exec" && purpose.interpreter;
  useEffect(() => AccessibilityInfo.announceForAccessibility(title), [title]);

  const decide = async (verb: "approve" | "reject") => {
    if (working.current) return;
    working.current = true;
    setBusy(verb);
    setError(null);
    try {
      await (
        verb === "approve"
          ? vault.approvals.approve(shown, { ttlSeconds: kind.kind === "list_items" ? undefined : ttlSeconds, maxUses, interpreterApproved })
          : vault.approvals.deny(shown)
      );
      haptic(verb === "approve" ? "success" : "commit");
    } catch (failure) {
      haptic("error");
      setError(vaultError(failure, verb === "approve" ? say.approveFailed : say.rejectFailed));
      working.current = false;
      setBusy(null);
    }
  };

  const place = { top: insets.top + space.s };
  const look = { backgroundColor: colors.surface, borderColor: colors.border };
  if (small) {
    return (
      <Above>
        <View pointerEvents="box-none" style={[styles.place, place]}>
          <Touch testID="vault-approval-small" onPress={() => setSmall(false)} style={[styles.card, styles.small, look]}>
            <Icon name="lock" color="link" />
            <Text numberOfLines={1} style={styles.fill}>
              {title}
            </Text>
            <Icon name="expand" size={18} color="textSecondary" />
          </Touch>
        </View>
      </Above>
    );
  }
  return (
    <Above>
      <View pointerEvents="box-none" style={[styles.place, place]}>
        <Animated.View entering={FadeInUp.duration(200)} role="alertdialog" aria-label={title} testID="vault-approval" style={[styles.card, look, { maxHeight: height - place.top - insets.bottom - space.s }]}>
          <ScrollView bounces={false} contentContainerStyle={styles.body}>
            <View style={styles.head}>
              <View style={styles.fill}>
                <Text variant="caption" color="textSecondary">
                  {say.computer(vault.name)}
                </Text>
                <Text testID="vault-approval-title" variant="headline" accessibilityRole="header">
                  {title}
                </Text>
              </View>
              <IconButton testID="vault-approval-minimize" icon="close" label={say.minimize} color="textSecondary" onPress={() => setSmall(true)} />
            </View>
            <View style={styles.words}>
              <Text variant="secondary" color="textSecondary">
                {purposeText(shown)}
              </Text>
              {"reason" in kind && kind.reason ? <Text variant="secondary">{say.reason(kind.reason)}</Text> : null}
              {requester !== shown.principal ? <Detail label={say.details.from}>{shown.principal}</Detail> : null}
              {purpose?.kind === "exec" ? (
                <>
                  <Detail label={say.details.program}>{purpose.programPath}</Detail>
                  {purpose.programSha256 ? <Detail label={say.details.hash}>{purpose.programSha256.slice(0, 12)}</Detail> : null}
                  {purpose.argv?.length ? <Detail label={say.details.command}>{purpose.argv.join(" ")}</Detail> : null}
                </>
              ) : null}
              {purpose?.kind === "http" ? (
                <>
                  <Detail label={say.details.hosts}>{purpose.hostAllow.join(", ") || say.details.none}</Detail>
                  <Detail label={say.details.header}>{purpose.headerName}</Detail>
                </>
              ) : null}
              {interpreter ? (
                <View style={styles.warning}>
                  <Icon name="alert" color="danger" size={20} />
                  <Text variant="secondary" color="danger" style={styles.fill}>
                    {say.interpreter}
                  </Text>
                </View>
              ) : null}
              {more > 0 ? (
                <Text testID="vault-approval-more" variant="caption" color="textSecondary">
                  {say.waiting(more)}
                </Text>
              ) : null}
            </View>
            {accepted && kind.kind !== "need" && kind.kind !== "list_items" ? (
              <View>
                <RowGroup>
                  {interpreter ? <SwitchRow testID="vault-interpreter" title={say.interpreterAllow} on={interpreterApproved} disabled={busy !== null} onChange={setInterpreterApproved} /> : null}
                  {purpose ? <Choice testID="vault-uses" label={say.uses} value={maxUses} options={USES.map((value) => ({ value, label: value === 1 ? say.usesOnce : say.usesUpTo(value) }))} onChange={setMaxUses} /> : null}
                  <Choice testID="vault-duration" label={say.duration} value={ttlSeconds} options={DURATIONS.map((value) => ({ value, label: say.durations[value] }))} onChange={setTtlSeconds} />
                </RowGroup>
              </View>
            ) : null}
            {error ? <ErrorNote message={error} /> : null}
            {accepted ? null : <Setup vault={vault} />}
            <View style={styles.actions}>
              <Button testID="vault-reject" label={say.reject} busy={busy === "reject"} disabled={busy !== null} onPress={() => void decide("reject")} />
              {!accepted ? null : kind.kind === "need" ? (
                <Button testID="vault-answer" kind="primary" label={say.enter} disabled={busy !== null} onPress={() => navigation.navigate("VaultNeed", { machine: vault.machine, approval: shown.id })} />
              ) : (
                <Button testID="vault-approve" kind="primary" label={say.approve} busy={busy === "approve"} disabled={busy !== null || (interpreter && !interpreterApproved)} onPress={() => void decide("approve")} />
              )}
            </View>
            <Text variant="caption" color="textSecondary" style={styles.words}>
              {say.presence}
            </Text>
          </ScrollView>
        </Animated.View>
      </View>
    </Above>
  );
}

/** Asks the computer's owner to accept this phone, and shows the code to compare there. */
function Setup({ vault }: { vault: Vault }) {
  const [code, setCode] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const ask = async () => {
    setBusy(true);
    setError(null);
    try {
      setCode(await vault.approvals.requestSetup());
    } catch (failure) {
      haptic("error");
      setError(vaultError(failure, say.setup.failed));
    } finally {
      setBusy(false);
    }
  };
  return (
    <View testID="vault-setup" style={styles.setup}>
      <Text variant="secondary" accessibilityLiveRegion="polite" style={styles.words}>
        {code ? say.setup.accept(vault.name, code) : say.setup.needed(vault.name)}
      </Text>
      {error ? <ErrorNote message={error} /> : null}
      {code ? null : (
        <View style={styles.words}>
          <Button testID="vault-setup-ask" wide kind="primary" label={say.setup.ask} busy={busy} onPress={() => void ask()} />
        </View>
      )}
    </View>
  );
}

function Detail({ label, children }: { label: string; children: ReactNode }) {
  return (
    <View accessible style={styles.detail}>
      <Text variant="caption" color="textSecondary">
        {label}
      </Text>
      <Text variant="mono">{children}</Text>
    </View>
  );
}

const styles = StyleSheet.create({
  place: { position: "absolute", left: space.m, right: space.m, alignItems: "center" },
  card: {
    width: "100%",
    maxWidth: CARD_WIDTH,
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: "hidden",
    boxShadow: "0 6px 24px rgba(0, 0, 0, 0.28)",
  },
  small: { minHeight: 52, paddingHorizontal: space.l, flexDirection: "row", alignItems: "center", gap: space.m },
  body: { paddingVertical: space.m, gap: space.m },
  head: { paddingLeft: space.l, paddingRight: space.xs, flexDirection: "row", alignItems: "flex-start" },
  fill: { flex: 1 },
  words: { paddingHorizontal: space.l, gap: space.s },
  detail: { gap: 2 },
  warning: { flexDirection: "row", gap: space.s },
  setup: { gap: space.m },
  actions: { paddingHorizontal: space.l, flexDirection: "row", flexWrap: "wrap", justifyContent: "flex-end", gap: space.s },
});
