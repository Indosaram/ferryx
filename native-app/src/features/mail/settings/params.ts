import type { Wire } from "../data";

type OfAccount = { accountId: string };
type Mine = OfAccount & { email: string };

export type SettingsParams = {
  MailSettings: undefined;
  MailBehavior: undefined;
  MailAlerts: undefined;
  MailSignatures: undefined;
  MailSignature: { signature?: Wire.Signature; accountId?: string } | undefined;
  MailTemplates: undefined;
  MailTemplate: { template?: Wire.EmailTemplate } | undefined;
  MailRules: undefined;
  MailRule: OfAccount & { ruleId?: string };
  MailSecurity: undefined;
  MailPgpKeys: Mine;
  MailPgpGenerate: Mine;
  MailPgpImport: OfAccount;
  MailSmimeCerts: Mine;
  MailSmimeImport: OfAccount;
  MailCalendarSettings: undefined;
  MailCalendarWorkingHours: { start: string; end: string };
  MailCalendarCaldav: undefined;
  MailCalendarCategories: undefined;
  MailCalendarCategoryEdit: OfAccount & { category?: Wire.CalendarCategory };
  MailCalendarHolidays: undefined;
  MailCalendarExport: undefined;
};
