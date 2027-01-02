import { Linking, Platform, StyleSheet, View } from "react-native";

import type { PlanLimit } from "../../connection/types";
import { strings } from "../../strings";
import { Button, Icon, Screen, space, Text } from "../../ui";

export const PRICING_URL = "https://ferryx.dev/docs/pricing/";

const DATE = new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" });
const dateOf = (seconds: number | undefined): string | null => {
  const date = new Date((seconds ?? Number.NaN) * 1_000);
  return Number.isNaN(date.getTime()) ? null : DATE.format(date);
};

export type PlanLimitNoticeProps = { limit: PlanLimit; busy: boolean; onRetry: () => void; onSignOut: () => void };

/** Takes the place of the computers while the plan stops their connections. It says only what the service said. */
export function PlanLimitNotice({ limit: state, busy, onRetry, onSignOut }: PlanLimitNoticeProps) {
  const say = strings.account.plan;
  const { suspended, limit, used } = state;
  const plan = state.plan && (say.names[state.plan] ?? state.plan);
  const [grace, stopped] = [dateOf(state.graceEndsAt), dateOf(state.stoppedAt)];
  const facts = [
    limit !== undefined && used !== undefined ? say.usage(used, limit) : limit !== undefined ? say.limit(limit) : used !== undefined ? say.used(used) : null,
    grace && (suspended ? say.graceEnded(grace) : say.graceEnds(grace)),
    stopped && say.stopped(stopped),
  ].filter(Boolean);
  // App Store guideline 3.1.1: the iPhone app neither sells a plan nor points at one sold elsewhere.
  const sells = Platform.OS !== "ios";
  return (
    <Screen testID="plan-limit">
      <View style={styles.page}>
        <Icon name="alert" size={28} color="warning" />
        <Text variant="title" accessibilityRole="header" style={styles.centered}>
          {suspended ? say.suspended : say.reached}
        </Text>
        <Text color="textSecondary" style={styles.centered}>
          {suspended ? say.suspendedDetail(plan) : say.reachedDetail(plan)}
        </Text>
        {facts.map((fact) => (
          <Text key={String(fact)} variant="secondary" color="textSecondary" style={styles.centered}>
            {fact}
          </Text>
        ))}
        {sells ? (
          <Text variant="secondary" color="textSecondary" style={styles.centered}>
            {say.soon}
          </Text>
        ) : null}
        <View style={styles.actions}>
          <Button testID="plan-retry" wide kind="primary" label={say.retry} busy={busy} onPress={onRetry} />
          {sells ? <Button testID="pricing" wide label={say.pricing} onPress={() => void Linking.openURL(PRICING_URL).catch(() => {})} /> : null}
          <Button testID="plan-sign-out" wide kind="plain" label={strings.account.signOut} onPress={onSignOut} />
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { alignItems: "center", gap: space.m, paddingHorizontal: space.xl, paddingTop: space.xxl },
  centered: { textAlign: "center" },
  actions: { alignSelf: "stretch", gap: space.s, paddingTop: space.m },
});
