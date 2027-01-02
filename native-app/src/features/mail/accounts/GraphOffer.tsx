import { useEffect, useRef, useState } from "react";
import { View } from "react-native";

import { strings } from "../../../strings";
import { Button, Loading, space, Status, Text } from "../../../ui";
import { mailError, useMailStore, usePhoneMail, type Wire } from "../data";
import { MailErrorNote } from "./MailErrorNote";

/** Offered for a Microsoft account whose organization turned off IMAP or SMTP. Nothing changes until it is accepted. */
export function GraphOffer({ account }: { account: string }) {
  const { source } = useMailStore();
  const { phone } = usePhoneMail();
  const [access, setAccess] = useState<Wire.MicrosoftAccess | null>(null);
  const [state, setState] = useState<"offered" | "waiting" | "done">("offered");
  const [error, setError] = useState<unknown>(null);
  const active = useRef(false);
  const say = strings.mail.graph;
  useEffect(() => {
    let over = false;
    source.call("ProbeMicrosoftAccess", account).then(
      (found) => void (over || setAccess(found)),
      (failure: unknown) => console.warn("[mail] the access to Microsoft 365 is unknown", mailError(failure).code),
    );
    return () => {
      over = true;
    };
  }, [source, account]);
  useEffect(
    () => () => {
      if (active.current) void phone.cancelSignIn().catch(() => {});
    },
    [phone],
  );
  if (!access?.switch_offered || source.kind === "computer") return null;
  if (state === "done") {
    return (
      <View style={{ paddingHorizontal: space.l }}>
        <Status kind="done" label={say.done} />
      </View>
    );
  }
  const accept = async () => {
    active.current = true;
    setState("waiting");
    setError(null);
    try {
      await phone.signIn("outlook_graph", account);
      active.current = false;
      setState("done");
    } catch (failure) {
      active.current = false;
      setState("offered");
      if (mailError(failure).code !== "OAUTH_CANCELLED") setError(failure);
    }
  };
  const cancel = async () => {
    try {
      if (!(await phone.cancelSignIn())) {
        active.current = false;
        setState("offered");
      }
    } catch {
      active.current = false;
      setState("offered");
    }
  };
  return (
    <View testID="graph-offer" style={{ gap: space.m }}>
      <View style={{ paddingHorizontal: space.l, gap: space.s }}>
        <Text variant="headline">{say.title}</Text>
        <Text>{access.imap === "disabled" ? say.imap : say.smtp}</Text>
        <Text color="textSecondary">{say.consent}</Text>
        <Text color="textSecondary">{say.approval}</Text>
      </View>
      {error ? <MailErrorNote lead={strings.mail.auth.failed} error={error} /> : null}
      {state === "waiting" ? (
        <>
          <Loading inline label={strings.mail.oauthStep.waiting("Microsoft")} />
          <Button kind="plain" label={strings.mail.cancel} onPress={() => void cancel()} />
        </>
      ) : (
        <View style={{ paddingHorizontal: space.l }}>
          <Button testID="graph-accept" label={say.title} onPress={() => void accept()} />
        </View>
      )}
    </View>
  );
}
