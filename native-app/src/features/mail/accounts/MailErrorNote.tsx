import { useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, ErrorNote, space, Text } from "../../../ui";
import { plainError } from "./errorWords";

export type MailErrorNoteProps = {
  error: unknown;
  /** What did not work. */
  lead: string;
  action?: { label: string; onPress: () => void };
};

/** Says what a failure means. What the engine reported is one press away, to be copied into a report. */
export function MailErrorNote({ error, lead, action }: MailErrorNoteProps) {
  const [open, setOpen] = useState(false);
  const say = strings.mail;
  const { text, detail } = plainError(error, lead, { ...say.errors, oauth: say.oauth });
  return (
    <View>
      <ErrorNote message={text} action={action} />
      {detail ? (
        <>
          <Button kind="plain" label={open ? say.hideDetails : say.details} onPress={() => setOpen(!open)} />
          {open ? (
            <Text selectable variant="mono" color="textSecondary" style={{ paddingHorizontal: space.l }}>
              {detail}
            </Text>
          ) : null}
        </>
      ) : null}
    </View>
  );
}
