import type { MailSettingsErrorClassifier } from "../mailAccounts";
import {
  applyActionTypeChange,
  applyConditionFieldChange,
  buildUpsertRulePayload,
  createEmptyRuleDraft,
  createMailRulesController,
  describeRule,
  type MailRulesEventsPort,
  type MailRulesTransport,
  parseMailRules,
  validateRuleDraft,
} from "../mailRules";
import {
  createDeferred,
  createFakeClock,
  createFakeConnectivity,
  flushMicrotasks,
} from "./testDoubles";

function makeClassifier(): MailSettingsErrorClassifier {
  return {
    classifyLoadFailure: (err, fallback, unavailable) =>
      err?.code === "UNAVAILABLE"
        ? { status: "unavailable", messageKey: unavailable }
        : { status: "error", messageKey: fallback },
    localizedOAuthError: () => null,
    failureKey: (_err, fallback) => fallback,
  };
}

function makeHarness() {
  const clock = createFakeClock();
  const connectivity = createFakeConnectivity(true);

  const transport: jest.Mocked<MailRulesTransport> = {
    mailListAccounts: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        { id: "acc-1", email: "one@example.com" },
        { id: "acc-2", email: "two@example.com" },
      ]),
    }),
    mailListRules: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        {
          id: "r2",
          account_id: "acc-1",
          name: "Second",
          priority: 2,
          is_enabled: true,
          stop_processing: false,
          conditions: [{ field: "from", operator: "contains", value: "news" }],
          actions: [{ type: "mark_read", value: null }],
        },
        {
          id: "r1",
          account_id: "acc-1",
          name: "First",
          priority: 1,
          is_enabled: false,
          stop_processing: true,
          conditions: [{ field: "subject", operator: "equals", value: "VIP" }],
          actions: [{ type: "move_to_folder", value: "Priority" }],
        },
      ]),
    }),
    mailUpsertRule: jest.fn().mockResolvedValue({ ok: true, resultJson: "{}" }),
    mailDeleteRule: jest.fn().mockResolvedValue({ ok: true }),
    mailReorderRules: jest.fn().mockResolvedValue({ ok: true }),
    listFolders: jest.fn().mockResolvedValue([{ name: "Inbox" }, { name: "Priority" }]),
    getAppSetting: jest.fn().mockResolvedValue("true"),
    setGatekeeperEnabled: jest.fn().mockResolvedValue(undefined),
    listScreenedSenders: jest.fn().mockResolvedValue([
      { account_id: "acc-1", sender_email: "bob@example.com", sender_name: "Bob" },
    ]),
    approveSender: jest.fn().mockResolvedValue(undefined),
    blockSender: jest.fn().mockResolvedValue(undefined),
    unblockSender: jest.fn().mockResolvedValue(undefined),
  };

  const confirm = { confirm: jest.fn().mockResolvedValue(true) };
  const events: MailRulesEventsPort = {
    onMailRulesChanged: () => () => {},
    onMailAccountsChanged: () => () => {},
  };

  const controller = createMailRulesController({
    transport,
    confirm,
    classifier: makeClassifier(),
    events,
    clock,
    connectivity,
    timeoutMs: 1_000,
  });

  return { clock, connectivity, transport, confirm, controller };
}

describe("mailRules pure helpers", () => {
  test("parseMailRules sorts by priority ascending with stable clientIds (Defect #10)", () => {
    let seq = 0;
    const rules = parseMailRules(
      JSON.stringify([
        { id: "b", name: "B", priority: 5, conditions: [], actions: [] },
        { id: "a", name: "A", priority: 1, conditions: [], actions: [] },
      ]),
      () => `id_${++seq}`,
    );
    expect(rules?.map((r) => r.id)).toEqual(["a", "b"]);
  });

  test("draft field/action transitions, validation, atomic create payload (Defect #9), and locale quotes", () => {
    let seq = 0;
    const nextId = () => `k_${++seq}`;
    const draft = createEmptyRuleDraft(nextId);

    const switched = applyConditionFieldChange(draft.conditions[0]!, "has_attachment");
    expect(switched).toMatchObject({ field: "has_attachment", operator: "equals", value: "true" });
    const switchedBack = applyConditionFieldChange(switched, "subject");
    expect(switchedBack.value).toBe("");

    const actionSwitched = applyActionTypeChange(draft.actions[0]!, "add_star");
    expect(actionSwitched).toMatchObject({ type: "add_star", value: null });

    const validated = validateRuleDraft({
      id: null,
      name: "  Alerts ",
      isEnabled: false,
      stopProcessing: true,
      conditions: [{ clientId: "c1", field: "from", operator: "contains", value: " ops@ " }],
      actions: [{ clientId: "a1", type: "move_to_folder", value: " Ops " }],
    });
    expect(validated.ok).toBe(true);
    if (validated.ok) {
      // Defect #9: `is_enabled: false` sent in the single create payload.
      const payload = buildUpsertRulePayload(validated.value, "acc-1");
      expect(payload).toMatchObject({
        account_id: "acc-1",
        name: "Alerts",
        is_enabled: false,
        stop_processing: true,
        conditions: [{ field: "from", operator: "contains", value: "ops@" }],
        actions: [{ type: "move_to_folder", value: "Ops" }],
      });

      const summary = describeRule(
        {
          conditions: [{ clientId: "c1", ...validated.value.conditions[0]! }],
          actions: [{ clientId: "a1", ...validated.value.actions[0]! }],
        },
        { quote: (v) => `「${v}」`, andJoiner: " 및 ", thenArrow: " → ", commaJoiner: ", " },
      );
      expect(summary).toBe("from contains 「ops@」 → move_to_folder 「Ops」");
    }
  });
});

describe("mailRulesController", () => {
  test("decouples Gatekeeper from Mail Rules load failure (Defect #7)", async () => {
    const h = makeHarness();
    h.transport.mailListRules.mockResolvedValueOnce({
      ok: false,
      error: { code: "UNAVAILABLE" },
    });

    await h.controller.loadAll();

    expect(h.controller.getState().loadState.status).toBe("unavailable");
    expect(h.controller.getState().gatekeeper.status).toBe("ready");
    expect(h.controller.getState().gatekeeper.enabled).toBe(true);
    expect(h.controller.getState().gatekeeper.senders).toHaveLength(1);

    h.controller.dispose();
  });

  test("guards Gatekeeper tab-switch race and surfaces real errors (Defect #8)", async () => {
    const h = makeHarness();
    const slowPending = createDeferred<readonly unknown[]>();
    const fastBlocked = createDeferred<readonly unknown[]>();

    h.transport.listScreenedSenders
      .mockReturnValueOnce(slowPending.promise)
      .mockReturnValueOnce(fastBlocked.promise);

    const p1 = h.controller.setGatekeeperTab("pending");
    const p2 = h.controller.setGatekeeperTab("blocked");

    fastBlocked.resolve([
      { account_id: "acc-1", sender_email: "spam@example.com", sender_name: "Spam" },
    ]);
    await p2;

    slowPending.resolve([
      { account_id: "acc-1", sender_email: "stale@example.com", sender_name: "Stale" },
    ]);
    await p1;

    expect(h.controller.getState().gatekeeper.tab).toBe("blocked");
    expect(h.controller.getState().gatekeeper.senders.map((s) => s.senderEmail)).toEqual([
      "spam@example.com",
    ]);

    // Real backend error is surfaced rather than silently turned into disabled/empty
    h.transport.getAppSetting.mockRejectedValueOnce(new Error("db down"));
    await h.controller.loadGatekeeper("blocked");
    expect(h.controller.getState().gatekeeper.status).toBe("error");
    expect(h.controller.getState().gatekeeper.errorKey).toBe("gatekeeper.loadFailed");

    h.controller.dispose();
  });

  test("creates a disabled rule in a single atomic mailUpsertRule call (Defect #9)", async () => {
    const h = makeHarness();
    await h.controller.loadAll();

    h.controller.openNewRule();
    h.controller.updateDraft((d) => ({
      ...d,
      name: "Quiet",
      isEnabled: false,
      conditions: [{ ...d.conditions[0]!, value: "digest" }],
      actions: [{ ...d.actions[0]!, value: "Archive" }],
    }));

    const ok = await h.controller.saveRule();
    expect(ok).toBe(true);
    expect(h.transport.mailUpsertRule).toHaveBeenCalledTimes(1);
    const body = JSON.parse(h.transport.mailUpsertRule.mock.calls[0]![0]) as Record<string, unknown>;
    expect(body.is_enabled).toBe(false);

    h.controller.dispose();
  });

  test("queues offline Gatekeeper toggle and rule reorder, then flushes on reconnect", async () => {
    const h = makeHarness();
    await h.controller.loadAll();
    expect(h.controller.getState().rules.map((r) => r.id)).toEqual(["r1", "r2"]);

    h.connectivity.setOnline(false);
    await h.controller.toggleGatekeeper(false);
    await h.controller.moveRule(0, 1);

    expect(h.controller.getState().gatekeeper.enabled).toBe(false);
    expect(h.controller.getState().rules.map((r) => r.id)).toEqual(["r2", "r1"]);
    expect(h.controller.getState().offlineQueueSize).toBe(2);

    h.connectivity.setOnline(true);
    await flushMicrotasks();

    expect(h.transport.setGatekeeperEnabled).toHaveBeenCalledWith(false, expect.any(String));
    expect(h.transport.mailReorderRules).toHaveBeenCalledWith(
      "acc-1",
      JSON.stringify(["r2", "r1"]),
      expect.any(String),
    );
    expect(h.controller.getState().offlineQueueSize).toBe(0);

    h.controller.dispose();
  });
});
