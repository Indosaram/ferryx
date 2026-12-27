import i18n from "../i18n";
import en from "../i18n/locales/en.json";

/** The localized text of a phone sign-in failure; `null` for a code the catalog does not name. */
export function localizedOAuthError(code: string | undefined): string | null {
  return code && Object.prototype.hasOwnProperty.call(en.oauthErrors, code) ? i18n.t(`oauthErrors.${code}`) : null;
}
