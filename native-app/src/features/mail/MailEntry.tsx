import { strings } from "../../strings";
import { Row } from "../../ui";
import { useLocalMail, usePhoneMailNow } from "./data";

/** The way into the mail of this phone. Nothing where the engine is missing. */
export function MailEntry({ onPress }: { onPress: () => void }) {
  const { state, unread } = useLocalMail();
  const say = strings.mail;
  if (!usePhoneMailNow()) return null;
  const hasMail = state === "ready" || state === "reset";
  return (
    <Row
      testID="phone-mail"
      icon="mail"
      title={hasMail ? say.open : say.addAccount}
      detail={hasMail ? undefined : say.openDetail}
      value={unread > 0 ? say.unread(unread) : undefined}
      opens
      onPress={onPress}
    />
  );
}
