import type * as Wire from "../data/wire";
import type { rulesWords } from "./words/rules";

export const RULE_FIELDS = ["from", "to", "subject", "body", "has_attachment"] as const;
export const RULE_OPERATORS = ["contains", "not_contains", "equals", "not_equals", "starts_with", "ends_with"] as const;
export const RULE_ACTIONS = ["move_to_folder", "mark_read", "mark_unread", "add_star", "remove_star", "delete"] as const;
export const GATEKEEPER_TABS = ["pending", "approved", "blocked"] as const;

export type RuleField = (typeof RULE_FIELDS)[number];
export type RuleOperator = (typeof RULE_OPERATORS)[number];
export type RuleActionKind = (typeof RULE_ACTIONS)[number];
export type GatekeeperTab = (typeof GATEKEEPER_TABS)[number];

export type RuleForm = {
  id?: string;
  name: string;
  conditions: Wire.RuleCondition[];
  actions: Wire.RuleAction[];
  is_enabled: boolean;
  stop_processing: boolean;
};

export type RuleProblem = "name" | "condition" | "action" | "folder";

const VALUELESS_ACTIONS: ReadonlySet<string> = new Set(["mark_read", "mark_unread", "add_star", "remove_star", "delete"]);

export const emptyCondition = (): Wire.RuleCondition => ({ field: "from", operator: "contains", value: "" });

export const emptyAction = (): Wire.RuleAction => ({ type: "move_to_folder", value: "" });

export const emptyRuleForm = (): RuleForm => ({
  name: "",
  conditions: [emptyCondition()],
  actions: [emptyAction()],
  is_enabled: true,
  stop_processing: false,
});

export function ruleToForm(rule: Wire.MailRule): RuleForm {
  return {
    id: rule.id,
    name: rule.name,
    conditions: rule.conditions.length > 0 ? rule.conditions.map((condition) => ({ ...condition })) : [emptyCondition()],
    actions: rule.actions.length > 0 ? rule.actions.map((action) => ({ ...action })) : [emptyAction()],
    is_enabled: rule.is_enabled,
    stop_processing: rule.stop_processing,
  };
}

export function changeConditionField(condition: Wire.RuleCondition, field: RuleField): Wire.RuleCondition {
  if (field === "has_attachment") return { ...condition, field, operator: "equals", value: "true" };
  if (condition.field === "has_attachment") {
    return { ...condition, field, operator: "contains", value: "" };
  }
  return { ...condition, field };
}

export function changeActionType(action: Wire.RuleAction, type: RuleActionKind): Wire.RuleAction {
  if (type === "move_to_folder") return { ...action, type, value: action.value ?? "" };
  return { type };
}

export function validateRuleForm(form: RuleForm): RuleProblem | null {
  if (!form.name.trim()) return "name";
  const filledConditions = form.conditions.filter((condition) => condition.field === "has_attachment" || condition.value.trim().length > 0);
  if (filledConditions.length === 0) return "condition";
  if (form.actions.length === 0) return "action";
  if (form.actions.some((action) => action.type === "move_to_folder" && !(action.value ?? "").trim())) return "folder";
  return null;
}

function cleanConditions(conditions: readonly Wire.RuleCondition[]): Wire.RuleCondition[] {
  return conditions
    .filter((condition) => condition.field === "has_attachment" || condition.value.trim().length > 0)
    .map((condition) =>
      condition.field === "has_attachment"
        ? { ...condition, operator: "equals", value: condition.value === "false" ? "false" : "true" }
        : { ...condition, value: condition.value.trim() },
    );
}

function cleanActions(actions: readonly Wire.RuleAction[]): Wire.RuleAction[] {
  return actions.map((action) => {
    if (action.type === "move_to_folder") return { ...action, type: "move_to_folder", value: (action.value ?? "").trim() };
    if (VALUELESS_ACTIONS.has(action.type)) return { type: action.type };
    return { ...action };
  });
}

export function formToCreateRequest(accountId: string, form: RuleForm): Wire.CreateRuleRequest {
  return {
    account_id: accountId,
    name: form.name.trim(),
    conditions: cleanConditions(form.conditions),
    actions: cleanActions(form.actions),
    stop_processing: form.stop_processing,
  };
}

export function formToUpdateRequest(id: string, form: RuleForm): Wire.UpdateRuleRequest {
  return {
    id,
    name: form.name.trim(),
    is_enabled: form.is_enabled,
    conditions: cleanConditions(form.conditions),
    actions: cleanActions(form.actions),
    stop_processing: form.stop_processing,
  };
}

export function moveRuleInList<T>(items: readonly T[], index: number, direction: "up" | "down"): T[] | null {
  const target = direction === "up" ? index - 1 : index + 1;
  if (index < 0 || index >= items.length || target < 0 || target >= items.length) return null;
  const next = [...items];
  const current = next[index];
  const other = next[target];
  if (current === undefined || other === undefined) return null;
  next[index] = other;
  next[target] = current;
  return next;
}

export function fieldLabel(field: string, say: typeof rulesWords): string {
  return field in say.fields ? say.fields[field as keyof typeof say.fields] : field;
}

export function operatorLabel(operator: string, say: typeof rulesWords): string {
  return operator in say.operators ? say.operators[operator as keyof typeof say.operators] : operator;
}

export function actionLabel(type: string, say: typeof rulesWords): string {
  return type in say.actionTypes ? say.actionTypes[type as keyof typeof say.actionTypes] : type;
}

export function describeRule(rule: Pick<Wire.MailRule, "conditions" | "actions">, say: typeof rulesWords): string {
  const conditions = rule.conditions
    .map((condition) =>
      condition.field === "has_attachment"
        ? condition.value === "true"
          ? say.form.hasAttachmentYes
          : say.form.hasAttachmentNo
        : `${fieldLabel(condition.field, say)} ${operatorLabel(condition.operator, say)} "${condition.value}"`,
    )
    .join(", ");
  const actions = rule.actions
    .map((action) => (action.type === "move_to_folder" ? `${actionLabel(action.type, say)} "${action.value ?? ""}"` : actionLabel(action.type, say)))
    .join(", ");
  return say.summary(conditions, actions);
}

export const isGatekeeperOn = (value: string | null): boolean => value === "true" || value === "1";

export function pickAccountId(accounts: readonly Wire.AccountSummary[], currentId: string): string {
  if (currentId && accounts.some((account) => account.id === currentId)) return currentId;
  return accounts[0]?.id ?? "";
}
