import { tr } from "../../../mail/app/i18n/language";
import { RemoteAccessSection } from "../RemoteAccessSection";
import { SettingsGroup } from "../primitives";

export interface AdvancedSectionProps {
  nativeStatus?: string;
  migrationStatus?: string;
}

export function AdvancedSection({ nativeStatus, migrationStatus }: AdvancedSectionProps) {
  return (
    <div className="space-y-7">
      <RemoteAccessSection view="advanced" />

      <SettingsGroup
        title="Connection diagnostics"
        description={tr(
          "Local inventory and saved sign-in migration state.",
          "로컬 목록 및 저장된 로그인 정보 마이그레이션 상태입니다.",
        )}
      >
        <dl className="grid grid-cols-1 gap-x-6 gap-y-3 px-4 py-3.5 sm:grid-cols-2">
          <div>
            <dt className="text-[12px] font-medium text-muted-foreground">Native inventory</dt>
            <dd className="mt-0.5 text-[13px] text-foreground">{nativeStatus ?? "unknown"}</dd>
          </div>
          <div>
            <dt className="text-[12px] font-medium text-muted-foreground">
              {tr("Saved sign-in migration", "저장된 로그인 정보 마이그레이션")}
            </dt>
            <dd className="mt-0.5 text-[13px] text-foreground">{migrationStatus ?? "unknown"}</dd>
          </div>
        </dl>
      </SettingsGroup>
    </div>
  );
}
