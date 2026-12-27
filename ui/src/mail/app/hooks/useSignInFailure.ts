import { useEffect } from "react";
import { useTranslation } from "react-i18next";
import { getMailTransport } from "../../shellTransport";
import { useToast } from "../components/ui/Toast";
import { localizedOAuthError } from "../utils/oauthErrors";

/** Shows a phone sign-in that failed while nothing was waiting for it. */
export function useSignInFailure(): void {
  const { t } = useTranslation();
  const { toast } = useToast();
  useEffect(
    () => getMailTransport().watchSignIn?.((code) => toast("error", localizedOAuthError(code) ?? t("onboarding.oauthFailed"))),
    [t, toast],
  );
}
