import type * as Wire from "../data/wire";
import {
  changeActionType,
  changeConditionField,
  describeRule,
  emptyRuleForm,
  formToCreateRequest,
  formToUpdateRequest,
  isGatekeeperOn,
  moveRuleInList,
  pickAccountId,
  ruleToForm,
  validateRuleForm,
} from "./rules";
import { rulesWords as say } from "./words/rules";

const sampleRule = (more: Partial<Wire.MailRule> = {}): Wire.MailRule => ({
  id: "r1",
  account_id: "a",
  name: "Receipts",
  priority: 0,
  is_enabled: true,
  conditions: [
    { field: "subject", operator: "matches_regex", value: "^INV-\\d+" },
    { field: "has_attachment", operator: "equals", value: "true" },
  ],
  actions: [
    { type: "move_to_folder", value: "Receipts" },
    { type: "mark_read" },
  ],
  stop_processing: true,
  created_at: "2027-01-01T00:00:00Z",
  updated_at: "2027-01-01T00:00:00Z",
  ...more,
});

describe("mail rules logic", () => {
  it("round-trips a wire rule without losing regex operators, flags or actions", () => {
    const wire = sampleRule({ is_enabled: false });
    const form = ruleToForm(wire);
    const update = formToUpdateRequest(wire.id, form);
    expect(update).toEqual({
      id: "r1",
      name: "Receipts",
      is_enabled: false,
      conditions: wire.conditions,
      actions: wire.actions,
      stop_processing: true,
    });
  });

  it("fills a default condition and action when a wire rule has none", () => {
    const form = ruleToForm(sampleRule({ conditions: [], actions: [] }));
    expect(form.conditions).toEqual([{ field: "from", operator: "contains", value: "" }]);
    expect(form.actions).toEqual([{ type: "move_to_folder", value: "" }]);
  });

  it("resets value when switching between has_attachment and text fields", () => {
    const attached = changeConditionField({ field: "from", operator: "ends_with", value: "@acme.com" }, "has_attachment");
    expect(attached).toEqual({ field: "has_attachment", operator: "equals", value: "true" });
    const back = changeConditionField(attached, "subject");
    expect(back).toEqual({ field: "subject", operator: "contains", value: "" });
  });

  it("drops folder value when switching to a valueless action", () => {
    expect(changeActionType({ type: "move_to_folder", value: "Receipts" }, "delete")).toEqual({ type: "delete" });
    expect(changeActionType({ type: "delete" }, "move_to_folder")).toEqual({ type: "move_to_folder", value: "" });
  });

  it("validates required name, condition, action and move folder", () => {
    const blank = emptyRuleForm();
    expect(validateRuleForm(blank)).toBe("name");
    expect(validateRuleForm({ ...blank, name: "Test" })).toBe("condition");
    expect(
      validateRuleForm({
        ...blank,
        name: "Test",
        conditions: [{ field: "has_attachment", operator: "equals", value: "false" }],
      }),
    ).toBe("folder");
    expect(
      validateRuleForm({
        ...blank,
        name: "Test",
        conditions: [{ field: "has_attachment", operator: "equals", value: "false" }],
        actions: [{ type: "add_star" }],
      }),
    ).toBeNull();
  });

  it("trims values and drops blank text conditions when building a create request", () => {
    const req = formToCreateRequest("a", {
      name: "  Bills  ",
      conditions: [
        { field: "from", operator: "contains", value: "  billing@acme.com  " },
        { field: "subject", operator: "contains", value: "   " },
      ],
      actions: [
        { type: "move_to_folder", value: "  Bills  " },
        { type: "mark_read", value: "ignored" },
      ],
      is_enabled: true,
      stop_processing: false,
    });
    expect(req).toEqual({
      account_id: "a",
      name: "Bills",
      conditions: [{ field: "from", operator: "contains", value: "billing@acme.com" }],
      actions: [{ type: "move_to_folder", value: "Bills" }, { type: "mark_read" }],
      stop_processing: false,
    });
  });

  it("swaps adjacent rules and rejects out-of-bounds moves", () => {
    expect(moveRuleInList(["a", "b", "c"], 0, "up")).toBeNull();
    expect(moveRuleInList(["a", "b", "c"], 2, "down")).toBeNull();
    expect(moveRuleInList(["a", "b", "c"], 1, "up")).toEqual(["b", "a", "c"]);
    expect(moveRuleInList(["a", "b", "c"], 1, "down")).toEqual(["a", "c", "b"]);
  });

  it("describes conditions and actions readably", () => {
    const summary = describeRule(sampleRule(), say);
    expect(summary).toContain("Receipts");
    expect(summary).toContain("Has attachment");
    expect(summary).toContain("Mark as read");
  });

  it("parses gatekeeper flag and keeps an existing account selection", () => {
    expect([isGatekeeperOn("true"), isGatekeeperOn("1"), isGatekeeperOn("false"), isGatekeeperOn(null)]).toEqual([true, true, false, false]);
    const list = [
      { id: "a", email: "a@example.com", display_name: "a" },
      { id: "b", email: "b@example.com", display_name: "b" },
    ];
    expect(pickAccountId(list, "b")).toBe("b");
    expect(pickAccountId(list, "gone")).toBe("a");
    expect(pickAccountId([], "a")).toBe("");
  });
});
