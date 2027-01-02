import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useRef, useState } from "react";
import { Alert, Share, StyleSheet, View } from "react-native";

import {
  Button,
  EmptyState,
  ErrorNote,
  headerActions,
  Loading,
  Row,
  RowGroup,
  Screen,
  Sheet,
  space,
  TextField,
  useTheme,
} from "../../../ui";
import { notifyCalendarChange, subscribeCalendarChange } from "../calendar/model";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import {
  CALDAV_PRESETS,
  CATEGORY_COLORS,
  HOLIDAY_LOCALES,
  type HolidayLocale,
  isValidIsoDate,
} from "./calendarPrefs";
import { useChosenAccount } from "./useChosenAccount";
import { calendarSettingsWords as say } from "./words/calendar";

/** Configures a CalDAV server for a mail account and runs an initial sync. */
export function CalendarCaldavScreen({ navigation }: NativeStackScreenProps<MailParams, "MailCalendarCaldav">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { accounts, account, choices } = useChosenAccount();
  const [url, setUrl] = useState<string>(CALDAV_PRESETS.icloud);
  /** The address of the account until something else was typed. */
  const [typed, setTyped] = useState<{ accountId: string; username: string } | null>(null);
  const username = typed && typed.accountId === account?.id ? typed.username : (account?.email ?? "");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const savingRef = useRef(false);

  async function save() {
    if (savingRef.current || !account || !url.trim()) return;
    savingRef.current = true;
    setSaving(true);
    setProblem(null);
    try {
      await source.call("ConfigureCaldav", account.id, url.trim(), username.trim(), password);
      await source.call("SyncAccountCalendar", account.id);
      notifyCalendarChange();
      notices.say(say.caldav.saved);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] CalDAV setup failed", mailError(error).code);
      setProblem(say.caldav.failed);
      savingRef.current = false;
      setSaving(false);
    }
  }

  if (!account) {
    return accounts.value ? (
      <EmptyState title={say.noAccounts} />
    ) : accounts.error ? (
      <EmptyState title={say.errors.load} action={{ label: say.retry, onPress: () => void accounts.refresh() }} />
    ) : (
      <Loading label={say.caldav.title} />
    );
  }

  const presetLabel =
    url === CALDAV_PRESETS.icloud
      ? say.caldav.presets.icloud
      : url === CALDAV_PRESETS.fastmail
        ? say.caldav.presets.fastmail
        : say.caldav.presets.custom;

  return (
    <Screen testID="calendar-caldav">
      <View style={styles.form}>
        {problem ? <ErrorNote message={problem} /> : null}
        <RowGroup>
          <Row
            testID="caldav-account"
            title={say.account}
            value={account.email}
            choices={choices}
          />
          <Row
            testID="caldav-preset"
            title={say.caldav.preset}
            value={presetLabel}
            choices={[
              {
                label: say.caldav.presets.icloud,
                selected: url === CALDAV_PRESETS.icloud,
                onSelect: () => setUrl(CALDAV_PRESETS.icloud),
              },
              {
                label: say.caldav.presets.fastmail,
                selected: url === CALDAV_PRESETS.fastmail,
                onSelect: () => setUrl(CALDAV_PRESETS.fastmail),
              },
              {
                label: say.caldav.presets.custom,
                selected: url !== CALDAV_PRESETS.icloud && url !== CALDAV_PRESETS.fastmail,
                onSelect: () => setUrl(CALDAV_PRESETS.custom),
              },
            ]}
          />
        </RowGroup>

        <TextField
          testID="caldav-url"
          label={say.caldav.url}
          placeholder={say.caldav.urlPlaceholder}
          value={url}
          onChangeText={setUrl}
          keyboardType="url"
          autoCapitalize="none"
          autoCorrect={false}
        />
        <TextField
          testID="caldav-username"
          label={say.caldav.username}
          value={username}
          onChangeText={(next) => setTyped({ accountId: account.id, username: next })}
          autoCapitalize="none"
          autoCorrect={false}
        />
        <TextField
          testID="caldav-password"
          label={say.caldav.password}
          value={password}
          onChangeText={setPassword}
          secureTextEntry
          autoCapitalize="none"
          autoCorrect={false}
        />
        <View style={styles.actions}>
          <Button
            testID="caldav-save"
            kind="primary"
            wide
            label={say.save}
            busy={saving}
            disabled={saving || !url.trim()}
            onPress={() => void save()}
          />
        </View>
      </View>
    </Screen>
  );
}

/** Lists calendar categories for an account, with add, edit, and delete. */
export function CalendarCategoriesScreen({ navigation }: NativeStackScreenProps<MailParams, "MailCalendarCategories">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { accounts, account, choices } = useChosenAccount();
  const accountId = account?.id ?? "";
  const [categories, setCategories] = useState<{ of: string; list: readonly Wire.CalendarCategory[] } | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const loadIdRef = useRef(0);
  const busyRef = useRef(false);

  const load = useCallback(async () => {
    if (!accountId) return;
    const id = ++loadIdRef.current;
    setLoadFailed(false);
    try {
      const list = await source.call("ListCalendarCategories", accountId);
      if (id === loadIdRef.current) setCategories({ of: accountId, list });
    } catch (error) {
      if (id !== loadIdRef.current) return;
      console.warn("[mail] calendar categories were not read", mailError(error).code);
      setLoadFailed(true);
    }
  }, [source, accountId]);
  useEffect(() => {
    void load();
    return subscribeCalendarChange(() => void load());
  }, [load]);

  useEffect(() => {
    navigation.setOptions(
      accountId
        ? headerActions([
            {
              icon: "add",
              label: say.categories.add,
              onPress: () => navigation.navigate("MailCalendarCategoryEdit", { accountId }),
            },
          ])
        : headerActions([]),
    );
  }, [navigation, accountId]);

  function confirmDelete(category: Wire.CalendarCategory) {
    Alert.alert(say.categories.deleteTitle(category.name), say.categories.deleteMessage, [
      { text: say.cancel, style: "cancel" },
      {
        text: say.delete,
        style: "destructive",
        onPress: () => void remove(category),
      },
    ]);
  }

  async function remove(category: Wire.CalendarCategory) {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyId(category.id);
    try {
      await source.call("DeleteCalendarCategory", category.id);
      notices.say(say.categories.deleted);
      notifyCalendarChange();
    } catch (error) {
      console.warn("[mail] calendar category was not deleted", mailError(error).code);
      notices.fail(say.categories.deleteFailed);
    } finally {
      busyRef.current = false;
      setBusyId(null);
    }
  }

  const shown = categories?.of === accountId ? categories.list : null;
  if (accounts.value && !account) return <EmptyState title={say.noAccounts} />;
  if (!shown) {
    return loadFailed || accounts.error ? (
      <EmptyState title={say.categories.loadFailed} action={{ label: say.retry, onPress: () => void (account ? load() : accounts.refresh()) }} />
    ) : (
      <Loading label={say.categories.title} />
    );
  }

  return (
    <Screen testID="calendar-categories">
      <View style={styles.form}>
        {loadFailed ? <ErrorNote message={say.categories.loadFailed} action={{ label: say.retry, onPress: () => void load() }} /> : null}
        {choices ? (
          <RowGroup>
            <Row
              testID="categories-account"
              title={say.account}
              value={account?.email}
              choices={choices}
            />
          </RowGroup>
        ) : null}

        {shown.length === 0 ? (
          <EmptyState
            title={say.categories.emptyTitle}
            message={say.categories.emptyMessage}
            action={{
              label: say.categories.add,
              onPress: () => navigation.navigate("MailCalendarCategoryEdit", { accountId }),
            }}
          />
        ) : (
          <RowGroup>
            {shown.map((category) => (
              <Row
                key={category.id}
                testID={`category-${category.id}`}
                title={category.name}
                leading={<ColorDot color={category.color} />}
                disabled={busyId === category.id}
                choices={[
                  {
                    label: say.edit,
                    icon: "edit",
                    onSelect: () => navigation.navigate("MailCalendarCategoryEdit", { accountId, category }),
                  },
                  {
                    label: say.delete,
                    icon: "delete",
                    destructive: true,
                    onSelect: () => confirmDelete(category),
                  },
                ]}
              />
            ))}
          </RowGroup>
        )}
      </View>
    </Screen>
  );
}

/** Sheet for creating or editing a calendar category. */
export function CalendarCategorySheet({
  navigation,
  route: { params },
}: NativeStackScreenProps<MailParams, "MailCalendarCategoryEdit">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const editing = params.category;
  const [name, setName] = useState(editing?.name ?? "");
  const [color, setColor] = useState(editing?.color ?? CATEGORY_COLORS[0].hex);
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const savingRef = useRef(false);

  async function save() {
    if (savingRef.current || !name.trim()) return;
    savingRef.current = true;
    setSaving(true);
    setProblem(null);
    try {
      if (editing) {
        await source.call("UpdateCalendarCategory", editing.id, name.trim(), color);
      } else {
        await source.call("CreateCalendarCategory", params.accountId, name.trim(), color);
      }
      notifyCalendarChange();
      notices.say(say.categories.saved);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] calendar category was not saved", mailError(error).code);
      setProblem(say.categories.saveFailed);
      savingRef.current = false;
      setSaving(false);
    }
  }

  const colorEntry = CATEGORY_COLORS.find((item) => item.hex.toLowerCase() === color.toLowerCase());

  return (
    <Sheet title={editing ? say.categories.editTitle : say.categories.newTitle} onClose={() => navigation.goBack()}>
      <View testID="calendar-category-sheet" style={styles.sheet}>
        {problem ? <ErrorNote message={problem} /> : null}
        <TextField
          testID="category-name"
          label={say.categories.name}
          placeholder={say.categories.namePlaceholder}
          value={name}
          onChangeText={setName}
          autoFocus
        />
        <RowGroup>
          <Row
            testID="category-color"
            title={say.categories.color}
            leading={<ColorDot color={color} />}
            value={colorEntry ? say.categories.colors[colorEntry.key] : color}
            choices={CATEGORY_COLORS.map((entry) => ({
              label: say.categories.colors[entry.key],
              selected: entry.hex.toLowerCase() === color.toLowerCase(),
              onSelect: () => setColor(entry.hex),
            }))}
          />
        </RowGroup>
        <View style={styles.actions}>
          <Button
            testID="category-save"
            kind="primary"
            wide
            label={say.save}
            busy={saving}
            disabled={saving || !name.trim()}
            onPress={() => void save()}
          />
        </View>
      </View>
    </Sheet>
  );
}

/** Sheet for subscribing an account to a regional holiday calendar. */
export function CalendarHolidaysSheet({ navigation }: NativeStackScreenProps<MailParams, "MailCalendarHolidays">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { accounts, account, choices } = useChosenAccount();
  const [locale, setLocale] = useState<HolidayLocale>("en_US");
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const savingRef = useRef(false);

  async function subscribe() {
    if (savingRef.current || !account) return;
    savingRef.current = true;
    setSaving(true);
    setProblem(null);
    try {
      await source.call("SubscribeHolidayCalendar", account.id, locale);
      notifyCalendarChange();
      notices.say(say.holidays.subscribed);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] holiday calendar subscribe failed", mailError(error).code);
      setProblem(say.holidays.failed);
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  }

  return (
    <Sheet title={say.holidays.title} onClose={() => navigation.goBack()}>
      <View testID="calendar-holidays-sheet" style={styles.sheet}>
        {accounts.error && !account ? (
          <ErrorNote message={say.errors.load} action={{ label: say.retry, onPress: () => void accounts.refresh() }} />
        ) : !account ? (
          <Loading label={say.holidays.title} inline />
        ) : (
          <>
            {problem ? <ErrorNote message={problem} /> : null}
            <RowGroup>
              {choices ? (
                <Row
                  testID="holiday-account"
                  title={say.account}
                  value={account.email}
                  choices={choices}
                />
              ) : null}
              <Row
                testID="holiday-locale"
                title={say.holidays.region}
                value={say.holidays.locales[locale]}
                choices={HOLIDAY_LOCALES.map((code) => ({
                  label: say.holidays.locales[code],
                  selected: code === locale,
                  onSelect: () => setLocale(code),
                }))}
              />
            </RowGroup>
            <View style={styles.actions}>
              <Button
                testID="holiday-subscribe"
                kind="primary"
                wide
                label={say.holidays.subscribe}
                busy={saving}
                disabled={saving}
                onPress={() => void subscribe()}
              />
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

/** Sheet for exporting an account's calendar as ICS text and sharing it. */
export function CalendarExportSheet({ navigation }: NativeStackScreenProps<MailParams, "MailCalendarExport">) {
  const { source } = useMailStore();
  const notices = useNotices();
  const { accounts, account, choices } = useChosenAccount();
  const [fromDate, setFromDate] = useState("");
  const [toDate, setToDate] = useState("");
  const [exporting, setExporting] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const exportingRef = useRef(false);

  async function runExport() {
    if (exportingRef.current || !account) return;
    const from = fromDate.trim();
    const to = toDate.trim();
    if ((from && !isValidIsoDate(from)) || (to && !isValidIsoDate(to))) {
      return setProblem(say.export.dateInvalid);
    }
    if (from && to && from > to) {
      return setProblem(say.export.dateOrder);
    }
    exportingRef.current = true;
    setExporting(true);
    setProblem(null);
    try {
      const ics = await source.call("ExportCalendarIcs", {
        account_id: account.id,
        ...(from ? { from_date: from } : {}),
        ...(to ? { to_date: to } : {}),
      });
      await Share.share({ message: ics, title: say.export.shareTitle });
      notices.say(say.export.done);
      navigation.goBack();
    } catch (error) {
      console.warn("[mail] calendar export failed", mailError(error).code);
      setProblem(say.export.failed);
    } finally {
      exportingRef.current = false;
      setExporting(false);
    }
  }

  return (
    <Sheet title={say.export.title} onClose={() => navigation.goBack()}>
      <View testID="calendar-export-sheet" style={styles.sheet}>
        {accounts.error && !account ? (
          <ErrorNote message={say.errors.load} action={{ label: say.retry, onPress: () => void accounts.refresh() }} />
        ) : !account ? (
          <Loading label={say.export.title} inline />
        ) : (
          <>
            {problem ? <ErrorNote message={problem} /> : null}
            {choices ? (
              <RowGroup>
                <Row
                  testID="export-account"
                  title={say.account}
                  value={account.email}
                  choices={choices}
                />
              </RowGroup>
            ) : null}
            <TextField
              testID="export-from"
              label={say.export.fromDate}
              help={say.export.dateHelp}
              value={fromDate}
              onChangeText={(text) => {
                setFromDate(text);
                setProblem(null);
              }}
              keyboardType="numbers-and-punctuation"
              autoCorrect={false}
            />
            <TextField
              testID="export-to"
              label={say.export.toDate}
              help={say.export.dateHelp}
              value={toDate}
              onChangeText={(text) => {
                setToDate(text);
                setProblem(null);
              }}
              keyboardType="numbers-and-punctuation"
              autoCorrect={false}
            />
            <View style={styles.actions}>
              <Button
                testID="export-run"
                kind="primary"
                wide
                label={say.export.action}
                busy={exporting}
                disabled={exporting}
                onPress={() => void runExport()}
              />
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

function ColorDot({ color }: { color: string }) {
  const { colors } = useTheme();
  return <View style={[styles.dot, { backgroundColor: color, borderColor: colors.border }]} />;
}

const styles = StyleSheet.create({
  form: { gap: space.l, paddingBottom: space.l },
  sheet: { gap: space.l, paddingBottom: space.l },
  actions: { paddingHorizontal: space.l },
  dot: { width: 16, height: 16, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth },
});
