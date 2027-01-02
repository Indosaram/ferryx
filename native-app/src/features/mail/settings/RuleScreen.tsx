import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, EmptyState, ErrorNote, Loading, Row, RowGroup, Screen, space, SwitchRow, TextField } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import {
  actionLabel,
  changeActionType,
  changeConditionField,
  emptyAction,
  emptyCondition,
  emptyRuleForm,
  fieldLabel,
  formToCreateRequest,
  formToUpdateRequest,
  operatorLabel,
  RULE_ACTIONS,
  RULE_FIELDS,
  RULE_OPERATORS,
  type RuleForm,
  ruleToForm,
  validateRuleForm,
} from "./rules";
import { rulesWords as say } from "./words/rules";

type Props = NativeStackScreenProps<MailParams, "MailRule">;

export function RuleScreen({ navigation, route: { params } }: Props) {
  const { accountId, ruleId } = params;
  const { source } = useMailStore();

  const mountedRef = useRef(true);
  const loadSeq = useRef(0);
  const foldersSeq = useRef(0);

  const [form, setForm] = useState<RuleForm | null>(() => (ruleId ? null : emptyRuleForm()));
  const [loadFailed, setLoadFailed] = useState(false);
  const [missing, setMissing] = useState(false);
  const [folderNames, setFolderNames] = useState<readonly string[]>([]);
  const [formError, setFormError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useLayoutEffect(() => {
    navigation.setOptions({ title: ruleId ? say.form.editTitle : say.form.newTitle });
  }, [navigation, ruleId]);

  const loadRule = useCallback(async () => {
    if (!ruleId) return;
    const seq = ++loadSeq.current;
    setLoadFailed(false);
    setMissing(false);
    try {
      const rules = await source.call("ListMailRules", accountId);
      if (!mountedRef.current || seq !== loadSeq.current) return;
      const found = rules.find((rule) => rule.id === ruleId);
      if (found) setForm(ruleToForm(found));
      else setMissing(true);
    } catch (error) {
      if (!mountedRef.current || seq !== loadSeq.current) return;
      console.warn("[mail] rule was not read", mailError(error).code);
      setLoadFailed(true);
    }
  }, [source, accountId, ruleId]);

  useEffect(() => {
    void loadRule();
  }, [loadRule]);

  useEffect(() => {
    const seq = ++foldersSeq.current;
    source
      .call("ListFolders", accountId)
      .then((folders) => {
        if (mountedRef.current && seq === foldersSeq.current) setFolderNames(folders.map((folder) => folder.name));
      })
      .catch(() => {
        // Folder names only fill suggestions; the field accepts any name.
      });
  }, [source, accountId]);

  function edit(patch: Partial<RuleForm>) {
    setFormError(null);
    setForm((current) => (current ? { ...current, ...patch } : current));
  }

  function editCondition(index: number, next: (condition: Wire.RuleCondition) => Wire.RuleCondition) {
    if (!form) return;
    edit({ conditions: form.conditions.map((condition, at) => (at === index ? next(condition) : condition)) });
  }

  function editAction(index: number, next: (action: Wire.RuleAction) => Wire.RuleAction) {
    if (!form) return;
    edit({ actions: form.actions.map((action, at) => (at === index ? next(action) : action)) });
  }

  async function save() {
    if (!form || saving) return;
    const problem = validateRuleForm(form);
    if (problem) {
      setFormError(say.form.problems[problem]);
      return;
    }
    setSaving(true);
    setFormError(null);
    try {
      if (form.id) {
        await source.call("UpdateMailRule", formToUpdateRequest(form.id, form));
      } else {
        const created = await source.call("CreateMailRule", formToCreateRequest(accountId, form));
        // Saving again after a failure must change this rule, not make another.
        if (mountedRef.current) setForm({ ...form, id: created.id });
        // The engine makes every rule enabled.
        if (!form.is_enabled) await source.call("UpdateMailRule", { id: created.id, is_enabled: false });
      }
      if (mountedRef.current) navigation.goBack();
    } catch (error) {
      console.warn("[mail] rule save failed", mailError(error).code);
      if (mountedRef.current) {
        setFormError(say.errors.save);
        setSaving(false);
      }
    }
  }

  if (loadFailed) return <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void loadRule() }} />;
  if (missing) return <EmptyState title={say.errors.notFound} />;
  if (!form) return <Loading label={say.form.editTitle} />;

  return (
    <Screen testID="mail-rule-form">
      <View style={styles.body}>
        {formError ? <ErrorNote message={formError} /> : null}

        <TextField
          testID="rule-name"
          label={say.form.name}
          placeholder={say.form.namePlaceholder}
          value={form.name}
          disabled={saving}
          onChangeText={(name) => edit({ name })}
        />

        {form.conditions.map((condition, index) => (
          <RowGroup
            key={index}
            title={say.form.conditionTitle(index + 1)}
            footer={index === form.conditions.length - 1 ? say.form.conditionsFooter : undefined}
          >
            <Row
              testID={`condition-field-${index}`}
              title={say.form.field}
              value={fieldLabel(condition.field, say)}
              disabled={saving}
              choices={RULE_FIELDS.map((field) => ({
                label: fieldLabel(field, say),
                selected: condition.field === field,
                onSelect: () => editCondition(index, (current) => changeConditionField(current, field)),
              }))}
            />
            {condition.field === "has_attachment" ? (
              <Row
                testID={`condition-attachment-${index}`}
                title={say.form.attachment}
                value={condition.value === "false" ? say.form.hasAttachmentNo : say.form.hasAttachmentYes}
                disabled={saving}
                choices={[
                  {
                    label: say.form.hasAttachmentYes,
                    selected: condition.value !== "false",
                    onSelect: () => editCondition(index, (current) => ({ ...current, value: "true" })),
                  },
                  {
                    label: say.form.hasAttachmentNo,
                    selected: condition.value === "false",
                    onSelect: () => editCondition(index, (current) => ({ ...current, value: "false" })),
                  },
                ]}
              />
            ) : (
              <>
                <Row
                  testID={`condition-operator-${index}`}
                  title={say.form.operator}
                  value={operatorLabel(condition.operator, say)}
                  disabled={saving}
                  choices={RULE_OPERATORS.map((operator) => ({
                    label: operatorLabel(operator, say),
                    selected: condition.operator === operator,
                    onSelect: () => editCondition(index, (current) => ({ ...current, operator })),
                  }))}
                />
                <View style={styles.fieldRow}>
                  <TextField
                    testID={`condition-value-${index}`}
                    label={say.form.value}
                    placeholder={say.form.valuePlaceholder}
                    value={condition.value}
                    disabled={saving}
                    onChangeText={(value) => editCondition(index, (current) => ({ ...current, value }))}
                  />
                </View>
              </>
            )}
            <Row
              testID={`condition-remove-${index}`}
              title={say.form.removeCondition}
              destructive
              disabled={saving || form.conditions.length <= 1}
              onPress={() => edit({ conditions: form.conditions.filter((_, at) => at !== index) })}
            />
          </RowGroup>
        ))}

        <View style={styles.addRow}>
          <Button
            testID="add-condition"
            kind="plain"
            icon="add"
            label={say.form.addCondition}
            disabled={saving}
            onPress={() => edit({ conditions: [...form.conditions, emptyCondition()] })}
          />
        </View>

        {form.actions.map((action, index) => (
          <RowGroup
            key={index}
            title={say.form.actionTitle(index + 1)}
            footer={index === form.actions.length - 1 ? say.form.actionsFooter : undefined}
          >
            <Row
              testID={`action-type-${index}`}
              title={say.form.actionType}
              value={actionLabel(action.type, say)}
              disabled={saving}
              choices={RULE_ACTIONS.map((type) => ({
                label: actionLabel(type, say),
                selected: action.type === type,
                onSelect: () => editAction(index, (current) => changeActionType(current, type)),
              }))}
            />
            {action.type === "move_to_folder" ? (
              <>
                <View style={styles.fieldRow}>
                  <TextField
                    testID={`action-folder-${index}`}
                    label={say.form.folder}
                    placeholder={say.form.folderPlaceholder}
                    value={action.value ?? ""}
                    disabled={saving}
                    onChangeText={(value) => editAction(index, (current) => ({ ...current, value }))}
                  />
                </View>
                {folderNames.length > 0 ? (
                  <Row
                    testID={`action-folder-pick-${index}`}
                    title={say.form.pickFolder}
                    icon="folder"
                    disabled={saving}
                    choices={folderNames.map((name) => ({
                      label: name,
                      selected: (action.value ?? "") === name,
                      onSelect: () => editAction(index, (current) => ({ ...current, value: name })),
                    }))}
                  />
                ) : null}
              </>
            ) : null}
            <Row
              testID={`action-remove-${index}`}
              title={say.form.removeAction}
              destructive
              disabled={saving || form.actions.length <= 1}
              onPress={() => edit({ actions: form.actions.filter((_, at) => at !== index) })}
            />
          </RowGroup>
        ))}

        <View style={styles.addRow}>
          <Button
            testID="add-action"
            kind="plain"
            icon="add"
            label={say.form.addAction}
            disabled={saving}
            onPress={() => edit({ actions: [...form.actions, emptyAction()] })}
          />
        </View>

        <RowGroup title={say.form.options}>
          <SwitchRow
            testID="rule-enabled"
            title={say.form.enabled}
            on={form.is_enabled}
            disabled={saving}
            onChange={(is_enabled) => edit({ is_enabled })}
          />
          <SwitchRow
            testID="rule-stop"
            title={say.form.stopProcessing}
            on={form.stop_processing}
            disabled={saving}
            onChange={(stop_processing) => edit({ stop_processing })}
          />
        </RowGroup>

        <View style={styles.save}>
          <Button testID="rule-save" kind="primary" wide label={say.form.save} busy={saving} disabled={saving} onPress={() => void save()} />
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m },
  fieldRow: { paddingVertical: space.s },
  addRow: { paddingHorizontal: space.m, marginTop: -space.m, marginBottom: space.s },
  save: { paddingHorizontal: space.l, paddingBottom: space.l },
});
