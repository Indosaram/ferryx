import { Languages, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { intlLocale } from "../../i18n/language";
import { MAIL_ERROR_CODES } from "../../mail_errors";

export interface TranslationStatusBarProps {
  fromLang: string;
  toLang: string;
  onClose: () => void;
  error?: string | null;
  /** Wire code of `error` (mail_errors.ts); `MAIL_AI_NOT_CONFIGURED` shows the AI settings hint. */
  errorCode?: string | null;
  onOpenAiSettings?: () => void;
  /** When provided, the target language becomes a picker instead of static text. */
  languages?: ReadonlyArray<{ code: string; name: string }>;
  onChangeToLang?: (code: string) => void;
}

export function TranslationStatusBar(props: TranslationStatusBarProps) {
  const { fromLang, toLang, onClose, error, errorCode, onOpenAiSettings, languages, onChangeToLang } = props;
  const { t, i18n } = useTranslation();
  const languageName = (code: string, fallback: string): string => {
    try {
      return new Intl.DisplayNames([intlLocale(i18n.language)], { type: "language" }).of(code) ?? fallback;
    } catch {
      return fallback;
    }
  };

  const needsAiConfig = errorCode === MAIL_ERROR_CODES.aiNotConfigured;
  const hasError = Boolean(error);

  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-center gap-1.5 rounded-full border border-border bg-background/70 px-2.5 py-1 text-xs font-medium text-muted-foreground">
        <Languages size={12} className="text-primary" />
        {languages && onChangeToLang ? (
          <>
            <span className="uppercase tracking-wide">{fromLang} →</span>
            <select
              aria-label={t("translation.translateInto")}
              title={t("translation.translateInto")}
              value={toLang}
              onChange={(e) => onChangeToLang(e.target.value)}
              className="rounded bg-transparent text-xs font-medium text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
            >
              {languages.map((lang) => (
                <option key={lang.code} value={lang.code}>
                  {languageName(lang.code, lang.name)}
                </option>
              ))}
            </select>
          </>
        ) : (
          <span className="uppercase tracking-wide">
            {fromLang} → {toLang}
          </span>
        )}
        <button
          type="button"
          onClick={onClose}
          aria-label={t("translation.closeTranslation")}
          title={t("translation.closeTranslation")}
          className="mail-pressable flex h-6 w-6 pointer-coarse:h-11 pointer-coarse:w-11 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <X size={12} />
        </button>
      </div>

      {hasError && needsAiConfig && (
        <div className="rounded-md border border-status-warning-border/30 bg-status-warning-container px-2 py-1 text-[11px] text-status-warning-on dark:text-status-warning-on">
          {t("translation.aiNotConfigured")}{" "}
          {onOpenAiSettings && (
            <button
              type="button"
              onClick={onOpenAiSettings}
              aria-label={t("translation.openAiSettings")}
              className="font-medium text-primary hover:underline"
            >
              {t("translation.openAiSettings")} →
            </button>
          )}
        </div>
      )}
    </div>
  );
}
