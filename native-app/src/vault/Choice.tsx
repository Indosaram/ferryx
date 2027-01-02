import { View } from "react-native";

import { Menu, type MenuAction, Row } from "../ui";

export type ChoiceProps<T extends string | number> = {
  label: string;
  value: T;
  options: readonly { value: T; label: string }[];
  onChange: (value: T) => void;
  testID?: string;
};

/** One of several values, in a row that opens the system's menu. */
export function Choice<T extends string | number>({ label, value, options, onChange, testID }: ChoiceProps<T>) {
  const chosen = options.find((option) => option.value === value)?.label;
  const actions = options.map((option): MenuAction => ({ label: option.label, selected: option.value === value, onSelect: () => onChange(option.value) }));
  return (
    <Menu actions={actions}>
      {(open) =>
        open ? (
          <Row testID={testID} title={label} value={chosen} onPress={open} />
        ) : (
          <View testID={testID} accessible accessibilityRole="button" accessibilityLabel={label} accessibilityValue={{ text: chosen }}>
            <Row title={label} value={chosen} />
          </View>
        )
      }
    </Menu>
  );
}
