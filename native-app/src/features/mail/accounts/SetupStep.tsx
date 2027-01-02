import { strings } from "../../../strings";
import { space, Text } from "../../../ui";

/** Where the person is between choosing a provider and reading mail. */
export function SetupStep({ step }: { step: 1 | 2 | 3 | 4 }) {
  const say = strings.mail.setup;
  return (
    <Text variant="caption" color="textSecondary" style={{ paddingHorizontal: space.l }}>
      {say.step(step, say.steps[step - 1]!)}
    </Text>
  );
}
