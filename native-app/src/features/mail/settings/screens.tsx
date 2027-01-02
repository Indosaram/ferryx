import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { useSheetOptions } from "../../../ui";
import { opened } from "../accounts/opened";
import type { MailParams } from "../lists/params";
import { AlertsScreen } from "./AlertsScreen";
import { BehaviorScreen } from "./BehaviorScreen";
import { CalendarSettingsScreen, CalendarWorkingHoursSheet } from "./CalendarSettingsScreen";
import { CalendarCaldavScreen, CalendarCategoriesScreen, CalendarCategorySheet, CalendarExportSheet, CalendarHolidaysSheet } from "./CalendarSubScreens";
import { MailSettingsScreen } from "./MailSettingsScreen";
import { GeneratePgpSheet, ImportPgpSheet, PgpKeysScreen } from "./PgpKeysScreen";
import { RuleScreen } from "./RuleScreen";
import { RulesScreen } from "./RulesScreen";
import { SecurityScreen } from "./SecurityScreen";
import { SignatureScreen } from "./SignatureScreen";
import { SignaturesScreen } from "./SignaturesScreen";
import { ImportSmimeSheet, SmimeCertsScreen } from "./SmimeCertsScreen";
import { TemplateScreen } from "./TemplateScreen";
import { TemplatesScreen } from "./TemplatesScreen";
import { alertWords } from "./words/alerts";
import { behaviorWords } from "./words/behavior";
import { calendarSettingsWords } from "./words/calendar";
import { settingsWords } from "./words/home";
import { rulesWords } from "./words/rules";
import { securityWords } from "./words/security";
import { signatureWords } from "./words/signatures";

const Stack = createNativeStackNavigator<MailParams>();
const Settings = opened(MailSettingsScreen);
const Behavior = opened(BehaviorScreen);
const Alerts = opened(AlertsScreen);
const Signatures = opened(SignaturesScreen);
const Signature = opened(SignatureScreen);
const Templates = opened(TemplatesScreen);
const Template = opened(TemplateScreen);
const Rules = opened(RulesScreen);
const Rule = opened(RuleScreen);
const Security = opened(SecurityScreen);
const PgpKeys = opened(PgpKeysScreen);
const PgpGenerate = opened(GeneratePgpSheet);
const PgpImport = opened(ImportPgpSheet);
const SmimeCerts = opened(SmimeCertsScreen);
const SmimeImport = opened(ImportSmimeSheet);
const CalendarSettings = opened(CalendarSettingsScreen);
const CalendarWorkingHours = opened(CalendarWorkingHoursSheet);
const CalendarCaldav = opened(CalendarCaldavScreen);
const CalendarCategories = opened(CalendarCategoriesScreen);
const CalendarCategoryEdit = opened(CalendarCategorySheet);
const CalendarHolidays = opened(CalendarHolidaysSheet);
const CalendarExport = opened(CalendarExportSheet);

/** The settings of mail and its calendar. */
export function useSettingsScreens() {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="MailSettings" component={Settings} options={{ title: settingsWords.title }} />
      <Stack.Screen name="MailBehavior" component={Behavior} options={{ title: behaviorWords.title }} />
      <Stack.Screen name="MailAlerts" component={Alerts} options={{ title: alertWords.title }} />
      <Stack.Screen name="MailSignatures" component={Signatures} options={{ title: signatureWords.signatures.title }} />
      <Stack.Screen name="MailSignature" component={Signature} options={{ title: signatureWords.signatures.newTitle }} />
      <Stack.Screen name="MailTemplates" component={Templates} options={{ title: signatureWords.templates.title }} />
      <Stack.Screen name="MailTemplate" component={Template} options={{ title: signatureWords.templates.newTitle }} />
      <Stack.Screen name="MailRules" component={Rules} options={{ title: rulesWords.title }} />
      <Stack.Screen name="MailRule" component={Rule} options={{ title: rulesWords.form.newTitle }} />
      <Stack.Screen name="MailSecurity" component={Security} options={{ title: securityWords.title }} />
      <Stack.Screen name="MailPgpKeys" component={PgpKeys} options={{ title: securityWords.pgp.title }} />
      <Stack.Screen name="MailPgpGenerate" component={PgpGenerate} options={sheet()} />
      <Stack.Screen name="MailPgpImport" component={PgpImport} options={sheet()} />
      <Stack.Screen name="MailSmimeCerts" component={SmimeCerts} options={{ title: securityWords.smime.title }} />
      <Stack.Screen name="MailSmimeImport" component={SmimeImport} options={sheet()} />
      <Stack.Screen name="MailCalendarSettings" component={CalendarSettings} options={{ title: calendarSettingsWords.title }} />
      <Stack.Screen name="MailCalendarWorkingHours" component={CalendarWorkingHours} options={sheet()} />
      <Stack.Screen name="MailCalendarCaldav" component={CalendarCaldav} options={{ title: calendarSettingsWords.caldav.title }} />
      <Stack.Screen name="MailCalendarCategories" component={CalendarCategories} options={{ title: calendarSettingsWords.categories.title }} />
      <Stack.Screen name="MailCalendarCategoryEdit" component={CalendarCategoryEdit} options={sheet()} />
      <Stack.Screen name="MailCalendarHolidays" component={CalendarHolidays} options={sheet()} />
      <Stack.Screen name="MailCalendarExport" component={CalendarExport} options={sheet()} />
    </>
  );
}
