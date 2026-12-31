import { ActivityIndicator, StyleSheet, View } from "react-native";

import { haptic } from "./haptics";
import { Icon } from "./Icon";
import { Text } from "./Text";
import { useTheme } from "./theme/ThemeProvider";
import { radius, space } from "./tokens";
import { Touch } from "./Touch";

export type QuestionCardProps = {
  question: string;
  /** Who asks, such as the session name. */
  from?: string;
  detail?: string;
  choices: readonly string[];
  /** Index of the choice the agent recommends. */
  recommended?: number;
  /** Index of the choice that was picked; the others can no longer be pressed. */
  answer?: { choice: number; state: "sending" | "sent" };
  onAnswer: (choice: number) => void;
};

/** A question from an agent. Choices read like list rows, in the order and with the numbers of the terminal prompt. */
export function QuestionCard({ question, from, detail, choices, recommended, answer, onAnswer }: QuestionCardProps) {
  const { colors } = useTheme();
  return (
    <View style={[styles.card, { backgroundColor: colors.raised }]}>
      <View style={styles.words}>
        {from !== undefined ? (
          <Text variant="caption" color="textSecondary">
            {from}
          </Text>
        ) : null}
        <Text variant="headline" accessibilityRole="header">
          {question}
        </Text>
        {detail !== undefined ? (
          <Text variant="secondary" color="textSecondary">
            {detail}
          </Text>
        ) : null}
      </View>
      <View style={styles.choices}>
        {choices.map((choice, index) => {
          const picked = answer?.choice === index;
          const filled = answer ? picked : recommended === index;
          const ink = filled ? "onPrimary" : "text";
          return (
            <Touch
              key={index}
              accessibilityLabel={`${choice}${recommended === index ? ", recommended" : ""}`}
              accessibilityState={{ disabled: answer !== undefined, selected: picked, busy: picked && answer.state === "sending" }}
              disabled={answer !== undefined}
              feedback="dim"
              onPress={() => {
                haptic("commit");
                onAnswer(index);
              }}
              style={[styles.choice, { backgroundColor: filled ? colors.primary : colors.control }, answer && !picked && styles.passed]}
            >
              <Text color={filled ? "onPrimary" : "textSecondary"} style={styles.number}>
                {index + 1}
              </Text>
              <Text color={ink} style={styles.label}>
                {choice}
              </Text>
              {picked ? (
                <View style={styles.state}>
                  {answer.state === "sending" ? <ActivityIndicator color={colors[ink]} /> : <Icon name="check" size={20} color={ink} />}
                </View>
              ) : null}
            </Touch>
          );
        })}
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  card: { marginHorizontal: space.l, padding: space.l, gap: space.l, borderRadius: radius.card },
  words: { gap: space.xs },
  choices: { gap: space.s },
  choice: {
    minHeight: 48,
    paddingHorizontal: space.m + 2,
    paddingVertical: space.m,
    flexDirection: "row",
    alignItems: "baseline",
    gap: space.m - 2,
    borderRadius: radius.control,
    overflow: "hidden",
  },
  number: { fontVariant: ["tabular-nums"] },
  label: { flex: 1 },
  state: { alignSelf: "center" },
  passed: { opacity: 0.5 },
});
