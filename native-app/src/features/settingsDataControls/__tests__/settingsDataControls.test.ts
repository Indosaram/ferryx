import {
  ComposerSettingPillsController,
  selectComposerSettingPillsViewModel,
  type ComposerAccessMode,
  type ComposerModelConfig,
  type EffortLabelFormatter,
  type ModelFavoritesStore,
} from "../composerSettingPills";
import {
  DRAFT_KEY_PREFIX,
  DraftStorageManager,
  SUPERVISOR_HELD,
  SUPERVISOR_SERVED_BY,
  UNKNOWN_DRAFT_HOST,
  draftKey,
  isQuotaExceededError,
  type DraftKeyValueStore,
} from "../draftStorage";
import {
  MobileSecretsController,
  canSubmitSecret,
  isSecretsListEmpty,
  type NativeSecretStore,
} from "../mobileSecretsSettings";
import {
  CAPABILITIES_PATH,
  CRON_PATH,
  PROJECT_MEMORY_PATH,
  PhoneSupervisorSettingsController,
  SUPERVISOR_SETTINGS_CAPABILITY,
  decodeResponseBody,
  getUnavailableMessage,
  type ProjectMemoryParser,
  type ProjectMemoryRow,
  type SupervisorFetch,
  type SupervisorFetchInit,
  type SupervisorFetchResponse,
} from "../phoneSupervisorSettings";
import type {
  Clock,
  Logger,
  TimerHandle,
  Translator,
  Utf8Decoder,
} from "../shared";

class FakeClock implements Clock {
  private currentTime = 0;
  private nextId = 1;
  private readonly timers = new Map<
    number,
    { readonly fireAt: number; readonly callback: () => void }
  >();

  now(): number {
    return this.currentTime;
  }

  setTimeout(callback: () => void, delayMs: number): TimerHandle {
    const id = this.nextId++;
    this.timers.set(id, { fireAt: this.currentTime + delayMs, callback });
    return id as unknown as TimerHandle;
  }

  clearTimeout(handle: TimerHandle): void {
    this.timers.delete(handle as unknown as number);
  }

  advanceBy(ms: number): void {
    const target = this.currentTime + ms;
    while (true) {
      let earliestId: number | null = null;
      let earliestTime = target + 1;
      for (const [id, entry] of this.timers.entries()) {
        if (entry.fireAt <= target && entry.fireAt < earliestTime) {
          earliestTime = entry.fireAt;
          earliestId = id;
        }
      }
      if (earliestId === null) {
        break;
      }
      const entry = this.timers.get(earliestId);
      this.timers.delete(earliestId);
      if (entry !== undefined) {
        this.currentTime = entry.fireAt;
        entry.callback();
      }
    }
    this.currentTime = target;
  }

  pendingCount(): number {
    return this.timers.size;
  }
}

async function flushMicrotasks(rounds = 8): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

const koTranslator: Translator = {
  tr(_en: string, ko: string): string {
    return ko;
  },
};

const utf8Decoder: Utf8Decoder = {
  decode(bytes: Uint8Array): string {
    return new TextDecoder("utf-8").decode(bytes);
  },
};

// ============================================================================
// 1. Composer Setting Pills
// ============================================================================

describe("composerSettingPills", () => {
  const effortFormatter: EffortLabelFormatter = {
    formatEffortLabel(level: string): string {
      return level.toUpperCase();
    },
  };

  function createFavoritesStore(initial: readonly string[] = []): {
    store: ModelFavoritesStore;
    writes: (readonly string[])[];
    emitExternal: (next: readonly string[]) => void;
  } {
    let data = [...initial];
    const writes: (readonly string[])[] = [];
    const subs = new Set<(next: readonly string[]) => void>();
    return {
      store: {
        readModelFavorites: () => data,
        writeModelFavorites: (next) => {
          data = [...next];
          writes.push([...next]);
        },
        subscribe: (listener) => {
          subs.add(listener);
          return () => subs.delete(listener);
        },
      },
      writes,
      emitExternal: (next) => {
        data = [...next];
        for (const sub of subs) sub(next);
      },
    };
  }

  test("returns visible: false when no sections are shown", () => {
    const { store } = createFavoritesStore();
    const controller = new ComposerSettingPillsController(store);
    const vm = selectComposerSettingPillsViewModel(
      { desktop: true },
      controller.getState(),
      { effortFormatter },
    );
    expect(vm.visible).toBe(false);
    expect(vm.pills).toEqual([]);
    expect(vm.containerTestId).toBe("composer-session-options");
  });

  test("switches containerTestId and filters pills by `only` prop", () => {
    const { store } = createFavoritesStore();
    const controller = new ComposerSettingPillsController(store);
    const baseInput = {
      desktop: true,
      disabled: true,
      access: {
        current: "auto" as ComposerAccessMode,
        modes: ["supervised", "auto"] as readonly ComposerAccessMode[],
        onChange: jest.fn(),
      },
      model: {
        modelId: null,
        logo: null,
        onSelect: jest.fn(),
      },
      level: {
        testId: "composer-effort-control",
        label: "Effort",
        current: "medium",
        levels: ["low", "medium", "high"],
        onChange: jest.fn(),
      },
    };

    const accessOnly = selectComposerSettingPillsViewModel(
      { ...baseInput, only: "access" },
      controller.getState(),
      { effortFormatter },
    );
    expect(accessOnly.containerTestId).toBe("composer-access-options");
    expect(accessOnly.pills.map((p) => p.testId)).toEqual([
      "composer-mode-pill",
    ]);
    expect(accessOnly.pills[0]?.disabled).toBe(true);

    const modelOnly = selectComposerSettingPillsViewModel(
      { ...baseInput, only: "model" },
      controller.getState(),
      { effortFormatter },
    );
    expect(modelOnly.containerTestId).toBe("composer-session-options");
    expect(modelOnly.pills.map((p) => p.testId)).toEqual([
      "composer-model-pill",
      "composer-tune-pill",
    ]);
  });

  test("preserves pill order, section order, option order, and ignores unknown runtime access modes", () => {
    const onAccessChange = jest.fn();
    const { store } = createFavoritesStore(["a"]);
    const controller = new ComposerSettingPillsController(store);

    const modes = [
      "plan",
      "unknown-runtime-mode" as ComposerAccessMode,
      "full-access",
    ] as const;

    const vm = selectComposerSettingPillsViewModel(
      {
        desktop: true,
        access: {
          current: "plan",
          modes,
          onChange: onAccessChange,
        },
        modeSections: [
          { testId: "extra-mode-sec", label: "Extra", options: [] },
        ],
        model: {
          modelId: null,
          logo: "harness-logo",
          onSelect: jest.fn(),
        },
        level: {
          testId: "own-level",
          label: "Effort",
          current: "high",
          levels: ["low", "high"],
          onChange: jest.fn(),
        },
        tuneSections: [
          { testId: "extra-tune-sec", label: "Tune extra", options: [] },
        ],
      },
      controller.getState(),
      { effortFormatter },
    );

    expect(vm.pills.map((p) => p.testId)).toEqual([
      "composer-mode-pill",
      "composer-model-pill",
      "composer-tune-pill",
    ]);

    const accessPill = vm.pills[0];
    expect(accessPill?.kind).toBe("access");
    if (accessPill?.kind === "access") {
      expect(accessPill.sections.map((s) => s.testId)).toEqual([
        "composer-permission-control",
        "extra-mode-sec",
      ]);
      expect(accessPill.sections[0]?.options.map((o) => o.value)).toEqual([
        "plan",
        "full-access",
      ]);
      accessPill.sections[0]?.onSelect?.("full-access");
      accessPill.sections[0]?.onSelect?.("bogus");
      expect(onAccessChange).toHaveBeenCalledTimes(1);
      expect(onAccessChange).toHaveBeenCalledWith("full-access");
    }

    const tunePill = vm.pills[2];
    expect(tunePill?.kind).toBe("tune");
    if (tunePill?.kind === "tune") {
      expect(tunePill.icon).toBe("Gauge");
      expect(tunePill.valueText).toBe("Effort HIGH");
      expect(tunePill.sections.map((s) => s.testId)).toEqual([
        "own-level",
        "extra-tune-sec",
      ]);
      expect(tunePill.sections[0]?.useHorizontalSlider).toBe(true);
    }
  });

  test("hides ownLevel when model.modelId is non-empty, treats '' consistently with null, and switches tune icon", () => {
    const { store } = createFavoritesStore();
    const controller = new ComposerSettingPillsController(store);

    const withModel = selectComposerSettingPillsViewModel(
      {
        desktop: false,
        model: { modelId: "gpt-5", logo: null, onSelect: jest.fn() },
        level: {
          testId: "own-level",
          label: "Effort",
          current: "low",
          levels: ["low"],
          onChange: jest.fn(),
        },
        tuneSections: [{ testId: "other-tune", label: "Other", options: [] }],
      },
      controller.getState(),
      { effortFormatter },
    );

    const modelPill = withModel.pills[0];
    if (modelPill?.kind === "model") {
      expect(modelPill.showLogo).toBe(false);
      expect(modelPill.popoverAlign).toBeUndefined();
      expect(modelPill.mobilePicker).toBe(true);
      expect(modelPill.hasSelectedModel).toBe(true);
    }

    const tunePill = withModel.pills[1];
    if (tunePill?.kind === "tune") {
      expect(tunePill.icon).toBe("SlidersHorizontal");
      expect(tunePill.valueText).toBeUndefined();
      expect(tunePill.sections.map((s) => s.testId)).toEqual(["other-tune"]);
    }

    const withEmptyModelId = selectComposerSettingPillsViewModel(
      {
        desktop: false,
        model: { modelId: "", logo: null, onSelect: jest.fn() },
        level: {
          testId: "own-level",
          label: "Effort",
          current: "low",
          levels: ["low"],
          onChange: jest.fn(),
        },
      },
      controller.getState(),
      { effortFormatter },
    );
    const emptyModelPill = withEmptyModelId.pills[0];
    if (emptyModelPill?.kind === "model") {
      expect(emptyModelPill.hasSelectedModel).toBe(false);
    }
    const emptyTunePill = withEmptyModelId.pills[1];
    if (emptyTunePill?.kind === "tune") {
      expect(emptyTunePill.sections[0]?.useHorizontalSlider).toBe(false);
    }
  });

  test("toggles favorites in order, writes once per toggle, syncs externally, and keeps model picker open unless close() is called", () => {
    const { store, writes, emitExternal } = createFavoritesStore(["m1", "m2"]);
    const controller = new ComposerSettingPillsController(store);

    controller.toggleFavorite("m3");
    expect(controller.getState().favorites).toEqual(["m1", "m2", "m3"]);
    controller.toggleFavorite("m2");
    expect(controller.getState().favorites).toEqual(["m1", "m3"]);
    expect(writes).toEqual([
      ["m1", "m2", "m3"],
      ["m1", "m3"],
    ]);

    emitExternal(["m9"]);
    expect(controller.getState().favorites).toEqual(["m9"]);

    controller.setModelOpen(true);
    const stayingOpenModel: ComposerModelConfig = {
      modelId: null,
      onSelect: jest.fn(),
    };
    controller.selectModel(stayingOpenModel, "h1", "m1");
    expect(controller.getState().modelOpen).toBe(true);

    const closingModel: ComposerModelConfig = {
      modelId: null,
      onSelect: (_h, _m, close) => close(),
    };
    controller.selectModel(closingModel, "h1", "m1");
    expect(controller.getState().modelOpen).toBe(false);
    controller.dispose();
  });
});

// ============================================================================
// 2. Chat Draft Storage & Revocation
// ============================================================================

describe("draftStorage", () => {
  function createMemoryKV(options?: {
    failSetWith?: unknown;
    failRemoveKeys?: ReadonlySet<string>;
    failGetAllKeys?: boolean;
  }): {
    store: DraftKeyValueStore;
    map: Map<string, string>;
  } {
    const map = new Map<string, string>();
    return {
      map,
      store: {
        async getItem(key: string): Promise<string | null> {
          return map.get(key) ?? null;
        },
        async setItem(key: string, value: string): Promise<void> {
          if (options?.failSetWith !== undefined) {
            throw options.failSetWith;
          }
          map.set(key, value);
        },
        async removeItem(key: string): Promise<void> {
          if (options?.failRemoveKeys?.has(key)) {
            throw new Error("remove failed");
          }
          map.delete(key);
        },
        async getAllKeys(): Promise<readonly string[]> {
          if (options?.failGetAllKeys) {
            throw new Error("restricted storage");
          }
          return Array.from(map.keys());
        },
      },
    };
  }

  test("encodes legacy TargetRef and ScopedDraftTarget keys including Korean text", async () => {
    const legacy = draftKey({
      hostId: "h1",
      ownerId: "o1",
      epoch: "e1",
      backendSessionId: "s1",
    });
    expect(legacy).toBe(
      `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify(["h1", "o1", "e1", "s1"]))}`,
    );

    const sup = draftKey({
      hostId: "h1",
      supervisorId: "bot-1",
      threadId: "t-1",
    });
    expect(sup).toBe(
      `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify(["h1", "supervisor:bot-1", "t-1"]))}`,
    );

    const sess = draftKey({ hostId: "h1", sessionId: "s-2" });
    expect(sess).toBe(
      `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify(["h1", "session:s-2", ""]))}`,
    );

    const { store } = createMemoryKV();
    const mgr = new DraftStorageManager(store);
    const target = { hostId: "h1", sessionId: "s-2" };
    await mgr.saveDraft(target, {
      text: "안녕하세요 한글 초안",
      attachments: [
        {
          attachmentId: "att-1",
          mediaType: "image/png",
          sizeBytes: 128,
          name: "사진.png",
        },
      ],
    });
    const loaded = await mgr.loadDraft(target);
    expect(loaded.text).toBe("안녕하세요 한글 초안");
    expect(loaded.attachments).toHaveLength(1);
    expect(loaded.attachments[0]?.name).toBe("사진.png");
  });

  test("deletes key when saving empty draft and detects all quota exceeded error shapes", async () => {
    const { store, map } = createMemoryKV();
    const mgr = new DraftStorageManager(store);
    const target = { hostId: "h1", sessionId: "s1" };

    await mgr.saveDraft(target, { text: "hello", attachments: [] });
    expect(map.size).toBe(1);

    const res = await mgr.saveDraft(target, { text: "", attachments: [] });
    expect(res).toEqual({ ok: true, quotaExceeded: false });
    expect(map.size).toBe(0);

    expect(isQuotaExceededError({ name: "QuotaExceededError" })).toBe(true);
    expect(isQuotaExceededError({ name: "NS_ERROR_DOM_QUOTA_REACHED" })).toBe(true);
    expect(isQuotaExceededError({ code: 22 })).toBe(true);
    expect(isQuotaExceededError({ code: 1014 })).toBe(true);
    expect(isQuotaExceededError(new Error("other"))).toBe(false);

    const quotaKV = createMemoryKV({
      failSetWith: { name: "QuotaExceededError" },
    });
    const quotaMgr = new DraftStorageManager(quotaKV.store);
    const quotaRes = await quotaMgr.saveDraft(target, {
      text: "big",
      attachments: [],
    });
    expect(quotaRes).toEqual({ ok: false, quotaExceeded: true });
  });

  test("returns empty draft for corrupt JSON or invalid attachment item shape", async () => {
    const { store, map } = createMemoryKV();
    const mgr = new DraftStorageManager(store);
    const target = { hostId: "h1", sessionId: "s1" };
    const key = draftKey(target);

    map.set(key, "{not-json");
    expect(await mgr.loadDraft(target)).toEqual({ text: "", attachments: [] });

    map.set(
      key,
      JSON.stringify({
        text: "ok",
        attachments: [{ attachmentId: 123, mediaType: "text/plain" }],
      }),
    );
    expect(await mgr.loadDraft(target)).toEqual({ text: "", attachments: [] });
  });

  test("revokeDrafts follows exact 4-step order, removes .sent drafts, isolates errors, and blocks stale saves", async () => {
    const { store, map } = createMemoryKV();
    const mgr = new DraftStorageManager(store);

    const hostATarget = { hostId: "host-a", sessionId: "s1" };
    const hostBTarget = { hostId: "host-b", sessionId: "s2" };
    const directTarget = { hostId: UNKNOWN_DRAFT_HOST, sessionId: "s3" };
    const botDraftTarget = { hostId: "supervisor:bot1", sessionId: "s4" };

    await mgr.saveDraft(hostATarget, { text: "a", attachments: [] });
    map.set(`${draftKey(hostATarget)}.sent`, JSON.stringify({ text: "a-sent", attachments: [] }));
    await mgr.saveDraft(hostBTarget, { text: "b", attachments: [] });
    await mgr.saveDraft(directTarget, { text: "d", attachments: [] });
    await mgr.saveDraft(botDraftTarget, { text: "bot", attachments: [] });
    map.set(`${SUPERVISOR_SERVED_BY}bot1`, "host-a");
    map.set(`${SUPERVISOR_HELD}bot1`, "queued-payload");

    const beforeRev = mgr.draftRevocation("host-a");
    const calls: string[] = [];
    mgr.onDraftsRevoked(() => {
      calls.push("throwing");
      throw new Error("listener boom");
    });
    mgr.onDraftsRevoked((revokes) => {
      calls.push(`second:${revokes("host-a")}:${revokes("host-b")}:${revokes(UNKNOWN_DRAFT_HOST)}`);
    });

    await mgr.revokeDrafts("host-a");

    expect(mgr.draftRevocation("host-a")).toBe(beforeRev + 1);
    expect(mgr.draftRevocation(UNKNOWN_DRAFT_HOST)).toBe(1);
    expect(mgr.draftRevocation("host-b")).toBe(0);

    expect(map.has(draftKey(hostATarget))).toBe(false);
    expect(map.has(`${draftKey(hostATarget)}.sent`)).toBe(false);
    expect(map.has(draftKey(directTarget))).toBe(false);
    expect(map.has(draftKey(botDraftTarget))).toBe(false);
    expect(map.has(`${SUPERVISOR_SERVED_BY}bot1`)).toBe(false);
    expect(map.has(`${SUPERVISOR_HELD}bot1`)).toBe(false);
    expect(map.has(draftKey(hostBTarget))).toBe(true);

    expect(calls).toEqual(["throwing", "second:true:false:true"]);

    // Stale save started before revocation does not resurrect draft.
    const staleSave = await mgr.saveDraft(
      hostATarget,
      { text: "resurrected", attachments: [] },
      beforeRev,
    );
    expect(staleSave.skippedDueToRevocation).toBe(true);
    expect(map.has(draftKey(hostATarget))).toBe(false);
  });

  test("revokeDrafts still notifies listeners even if storage throws on getAllKeys", async () => {
    const { store } = createMemoryKV({ failGetAllKeys: true });
    const mgr = new DraftStorageManager(store);
    const notified = jest.fn();
    mgr.onDraftsRevoked(notified);

    await mgr.revokeDrafts();
    expect(notified).toHaveBeenCalledTimes(1);
    expect(mgr.draftRevocation("any-host")).toBe(1);
  });
});

// ============================================================================
// 3. Mobile Secrets Settings
// ============================================================================

describe("mobileSecretsSettings", () => {
  function createMockSecretStore(initial: readonly string[] = []): {
    store: NativeSecretStore;
    saved: Map<string, string>;
    setNextSaveError: (err: unknown) => void;
    deferNextList: () => { resolve: (names: readonly string[]) => void };
  } {
    const saved = new Map<string, string>(initial.map((n) => [n, "secret"]));
    let nextSaveError: unknown = undefined;
    let deferredList: ((names: readonly string[]) => void) | null = null;

    return {
      saved,
      setNextSaveError(err: unknown) {
        nextSaveError = err;
      },
      deferNextList() {
        let resolver!: (names: readonly string[]) => void;
        const p = new Promise<readonly string[]>((res) => {
          resolver = res;
        });
        deferredList = resolver;
        void p;
        return {
          resolve: (names: readonly string[]) => {
            if (deferredList !== null) {
              const fn = deferredList;
              deferredList = null;
              fn(names);
            }
          },
        };
      },
      store: {
        listNames(): Promise<readonly string[]> {
          if (deferredList !== null) {
            return new Promise<readonly string[]>((res) => {
              const prev = deferredList;
              deferredList = (names) => {
                prev?.(names);
                res(names);
              };
            });
          }
          return Promise.resolve(Array.from(saved.keys()));
        },
        async save(name: string, value: string): Promise<void> {
          if (nextSaveError !== undefined) {
            const err = nextSaveError;
            nextSaveError = undefined;
            throw err;
          }
          saved.set(name, value);
        },
        async remove(name: string): Promise<void> {
          if (!saved.has(name)) {
            throw { code: "SECRET_NOT_FOUND" };
          }
          saved.delete(name);
        },
      },
    };
  }

  test("starts in loading state on native so empty state does not flash before listNames resolves", async () => {
    const mock = createMockSecretStore(["Z_KEY", "A_KEY"]);
    const deferred = mock.deferNextList();
    const ctrl = new MobileSecretsController({
      isMobileCompanion: true,
      store: mock.store,
    });

    expect(ctrl.getState().status.kind).toBe("loading");
    expect(isSecretsListEmpty(ctrl.getState())).toBe(false);

    const initPromise = ctrl.initialize();
    expect(ctrl.getState().status.kind).toBe("loading");

    deferred.resolve(["Z_KEY", "A_KEY"]);
    await initPromise;

    expect(ctrl.getState().status.kind).toBe("idle");
    // Preserves exact order returned by listNames()
    expect(ctrl.getState().names).toEqual(["Z_KEY", "A_KEY"]);
  });

  test("rejects Hangul in secret name without wiping value, and clears error on edit", async () => {
    const mock = createMockSecretStore();
    const ctrl = new MobileSecretsController({
      isMobileCompanion: true,
      store: mock.store,
    });
    await ctrl.initialize();

    ctrl.setDraftName("비밀번호_키");
    ctrl.setHasValue(true);
    const outcome = await ctrl.save("한글값도허용");
    expect(outcome).toEqual({ ok: false, shouldWipeValue: false });
    expect(ctrl.getState().status).toEqual({
      kind: "error",
      code: "INVALID_SECRET_NAME",
      message: "Use letters, digits, '_', '.' or '-' for the name.",
    });

    // Editing clears error
    ctrl.setDraftName("GITHUB_TOKEN");
    expect(ctrl.getState().status).toEqual({ kind: "idle" });
    expect(canSubmitSecret(ctrl.getState())).toBe(true);

    // USER_CANCELLED does not wipe value
    mock.setNextSaveError({ code: "USER_CANCELLED" });
    const cancelled = await ctrl.save("ghp_123");
    expect(cancelled).toEqual({ ok: false, shouldWipeValue: false });
    expect(ctrl.getState().status).toEqual({
      kind: "error",
      code: "USER_CANCELLED",
      message: "Cancelled.",
    });

    // Successful save wipes value, clears draftName, and refreshes
    const saved = await ctrl.save("ghp_123");
    expect(saved).toEqual({ ok: true, shouldWipeValue: true });
    expect(ctrl.getState().draftName).toBe("");
    expect(ctrl.getState().hasValue).toBe(false);
    expect(ctrl.getState().names).toEqual(["GITHUB_TOKEN"]);
  });

  test("keeps busy status until refresh completes and blocks double-taps", async () => {
    const mock = createMockSecretStore();
    const ctrl = new MobileSecretsController({
      isMobileCompanion: true,
      store: mock.store,
    });
    await ctrl.initialize();

    ctrl.setDraftName("API_KEY");
    ctrl.setHasValue(true);

    const deferredRefresh = mock.deferNextList();
    const save1 = ctrl.save("val-1");
    await flushMicrotasks();

    // Still busy while listNames() is pending
    expect(ctrl.getState().status).toEqual({
      kind: "busy",
      operation: "saving",
    });

    // Rapid second tap is ignored
    const save2 = await ctrl.save("val-2");
    expect(save2).toEqual({ ok: false, shouldWipeValue: false });

    deferredRefresh.resolve(["API_KEY"]);
    const res1 = await save1;
    expect(res1).toEqual({ ok: true, shouldWipeValue: true });
    expect(ctrl.getState().status).toEqual({ kind: "idle" });
  });

  test("requires confirmation flow for delete and ignores stale completions after dispose", async () => {
    const mock = createMockSecretStore(["OLD_KEY"]);
    const ctrl = new MobileSecretsController({
      isMobileCompanion: true,
      store: mock.store,
    });
    await ctrl.initialize();

    ctrl.requestDelete("OLD_KEY");
    expect(ctrl.getState().pendingDeleteName).toBe("OLD_KEY");

    ctrl.cancelDelete();
    expect(ctrl.getState().pendingDeleteName).toBeNull();

    ctrl.requestDelete("OLD_KEY");
    const removed = await ctrl.confirmDelete();
    expect(removed).toBe(true);
    expect(ctrl.getState().names).toEqual([]);
    expect(isSecretsListEmpty(ctrl.getState())).toBe(true);

    // Dispose suppresses state updates from in-flight init
    const deferred = mock.deferNextList();
    const initPromise = ctrl.initialize();
    ctrl.dispose();
    deferred.resolve(["GHOST"]);
    await initPromise;
    expect(ctrl.getState().names).toEqual([]);
  });
});

// ============================================================================
// 4. Phone Supervisor Settings
// ============================================================================

describe("phoneSupervisorSettings", () => {
  const parser: ProjectMemoryParser<ProjectMemoryRow> = {
    parseProjectMemory(decoded: unknown): readonly ProjectMemoryRow[] {
      if (!Array.isArray(decoded)) {
        return [];
      }
      return decoded as ProjectMemoryRow[];
    },
  };

  test("enforces viewOnly precedence over capabilities and localizes unavailable messages", async () => {
    const clock = new FakeClock();
    const fetchLike: SupervisorFetch = async () => ({
      status: 200,
      body: JSON.stringify({
        permission: "view",
        capabilities: [SUPERVISOR_SETTINGS_CAPABILITY],
      }),
    });

    const ctrl = new PhoneSupervisorSettingsController({
      fetchLike,
      clock,
      utf8Decoder,
      projectMemoryParser: parser,
      translator: koTranslator,
    });

    await ctrl.checkAccess();
    expect(ctrl.getState().access).toBe("viewOnly");
    expect(getUnavailableMessage("viewOnly", koTranslator)).toContain("제어 권한");
    expect(getUnavailableMessage("unsupported", koTranslator)).toContain("업데이트");
  });

  test("decodes UTF-8 Uint8Array responses including Korean and falls back to raw string on SyntaxError", () => {
    const bytes = new TextEncoder().encode(JSON.stringify({ msg: "안녕하세요" }));
    expect(decodeResponseBody(bytes, utf8Decoder)).toEqual({
      msg: "안녕하세요",
    });
    expect(decodeResponseBody("", utf8Decoder)).toBeUndefined();
    expect(decodeResponseBody("plain-text-error", utf8Decoder)).toBe(
      "plain-text-error",
    );
  });

  test("does not retry non-retryable 401/403/404 capabilities responses, but retries 5xx and network throws with exponential backoff", async () => {
    const clock = new FakeClock();
    const warnings: string[] = [];
    const logger: Logger = {
      warn(msg: string) {
        warnings.push(msg);
      },
    };

    const fetch403: SupervisorFetch = async () => ({
      status: 403,
      body: JSON.stringify({ error: { code: "FORBIDDEN", message: "Denied" } }),
    });

    const ctrl = new PhoneSupervisorSettingsController({
      fetchLike: fetch403,
      clock,
      utf8Decoder,
      projectMemoryParser: parser,
      logger,
      reconnectPolicy: { initialDelayMs: 1_000, maxDelayMs: 4_000, maxRetries: 3 },
    });

    await ctrl.checkAccess();
    expect(ctrl.getState().access).toBe("offline");
    expect(ctrl.getState().retryableOffline).toBe(false);
    expect(clock.pendingCount()).toBe(0);

    // Swap to flaky transport: network error -> 503 -> 200 ready
    let attempt = 0;
    const flakyFetch: SupervisorFetch = async () => {
      attempt += 1;
      if (attempt === 1) throw new Error("socket closed");
      if (attempt === 2) return { status: 503, body: "" };
      return {
        status: 200,
        body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
      };
    };

    await ctrl.setTransport(flakyFetch);
    expect(ctrl.getState().access).toBe("offline");
    expect(ctrl.getState().retryableOffline).toBe(true);
    expect(warnings).toContain("supervisor settings: capabilities unreadable");

    // 1st retry after 1000ms -> 503
    clock.advanceBy(1_000);
    await flushMicrotasks();
    expect(attempt).toBe(2);
    expect(ctrl.getState().access).toBe("offline");
    expect(ctrl.getState().retryAttempt).toBe(1);

    // 2nd retry after 2000ms -> 200 ready
    clock.advanceBy(1_999);
    await flushMicrotasks();
    expect(attempt).toBe(2);

    clock.advanceBy(1);
    await flushMicrotasks();
    expect(attempt).toBe(3);
    expect(ctrl.getState().access).toBe("ready");
    expect(clock.pendingCount()).toBe(0);
  });

  test("guards against stale transport responses and handles request timeouts via injected clock", async () => {
    const clock = new FakeClock();
    let resolveSlow!: (res: SupervisorFetchResponse) => void;
    const slowFetch: SupervisorFetch = () =>
      new Promise<SupervisorFetchResponse>((res) => {
        resolveSlow = res;
      });

    const ctrl = new PhoneSupervisorSettingsController({
      fetchLike: slowFetch,
      clock,
      utf8Decoder,
      projectMemoryParser: parser,
      requestTimeoutMs: 500,
      reconnectPolicy: { initialDelayMs: 1_000, maxDelayMs: 4_000, maxRetries: 2 },
    });

    const checkPromise = ctrl.checkAccess();
    clock.advanceBy(500);
    await checkPromise;
    expect(ctrl.getState().access).toBe("offline");

    // Swap transport before slow promise resolves
    const fastUnsupported: SupervisorFetch = async () => ({
      status: 200,
      body: JSON.stringify({ capabilities: [] }),
    });
    await ctrl.setTransport(fastUnsupported);
    expect(ctrl.getState().access).toBe("unsupported");

    // Late resolution from old transport must be ignored
    resolveSlow({
      status: 200,
      body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
    });
    await flushMicrotasks();
    expect(ctrl.getState().access).toBe("unsupported");
  });

  test("queues and coalesces project memory toggles offline, flushes on reconnect, and deduplicates double taps", async () => {
    const clock = new FakeClock();
    let online = false;
    const sentPayloads: string[] = [];

    const fetchLike: SupervisorFetch = async (
      path: string,
      init?: SupervisorFetchInit,
    ) => {
      if (!online) {
        throw new Error("offline");
      }
      if (path === CAPABILITIES_PATH) {
        return {
          status: 200,
          body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
        };
      }
      if (path === PROJECT_MEMORY_PATH && init?.method === "POST") {
        sentPayloads.push(init.body ?? "");
        const parsed = JSON.parse(init.body ?? "{}") as ProjectMemoryRow;
        return {
          status: 200,
          body: JSON.stringify([parsed]),
        };
      }
      return { status: 404, body: "" };
    };

    const ctrl = new PhoneSupervisorSettingsController({
      fetchLike,
      clock,
      utf8Decoder,
      projectMemoryParser: parser,
      reconnectPolicy: { initialDelayMs: 1_000, maxDelayMs: 4_000, maxRetries: 5 },
    });

    await ctrl.checkAccess();
    expect(ctrl.getState().access).toBe("offline");

    // Toggle repo-1 twice offline -> coalesced to final value `false`; repo-2 stays second in FIFO
    const q1 = await ctrl.setProjectMemory("repo-1", true);
    const q2 = await ctrl.setProjectMemory("repo-2", true);
    const q3 = await ctrl.setProjectMemory("repo-1", false);
    expect(q1.ok).toBe(false);
    expect(q2.ok).toBe(false);
    expect(q3.ok).toBe(false);
    expect(ctrl.getState().pendingProjectMemoryQueue).toEqual([
      { repoIdentity: "repo-1", enabled: false },
      { repoIdentity: "repo-2", enabled: true },
    ]);

    // Come back online and advance clock for retry
    online = true;
    clock.advanceBy(1_000);
    await flushMicrotasks();

    expect(ctrl.getState().access).toBe("ready");
    expect(ctrl.getState().pendingProjectMemoryQueue).toEqual([]);
    expect(sentPayloads).toEqual([
      JSON.stringify({ repoIdentity: "repo-1", enabled: false }),
      JSON.stringify({ repoIdentity: "repo-2", enabled: true }),
    ]);

    // Double-tap deduplication while online
    let resolveInFlight!: (res: SupervisorFetchResponse) => void;
    let postCount = 0;
    const slowOnlineFetch: SupervisorFetch = async (path, init) => {
      if (path === CAPABILITIES_PATH) {
        return {
          status: 200,
          body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
        };
      }
      if (path === PROJECT_MEMORY_PATH && init?.method === "POST") {
        postCount += 1;
        return new Promise<SupervisorFetchResponse>((res) => {
          resolveInFlight = res;
        });
      }
      return { status: 404, body: "" };
    };

    await ctrl.setTransport(slowOnlineFetch);
    const p1 = ctrl.setProjectMemory("repo-3", true);
    const p2 = ctrl.setProjectMemory("repo-3", true);
    expect(postCount).toBe(1);

    resolveInFlight({
      status: 200,
      body: JSON.stringify([{ repoIdentity: "repo-3", enabled: true }]),
    });
    const [r1, r2] = await Promise.all([p1, p2]);
    expect(r1.ok).toBe(true);
    expect(r2.ok).toBe(true);
  });

  test("cron proxy returns uniform HubCronIpcReply for 2xx, non-2xx, malformed 2xx, and network errors", async () => {
    const clock = new FakeClock();
    let mode: "ok" | "http500" | "malformed" | "throw" = "ok";

    const fetchLike: SupervisorFetch = async (path) => {
      if (path !== CRON_PATH) {
        return { status: 404, body: "" };
      }
      if (mode === "ok") {
        return {
          status: 200,
          body: JSON.stringify({ status: 200, value: { jobs: [] } }),
        };
      }
      if (mode === "http500") {
        return { status: 500, body: "" };
      }
      if (mode === "malformed") {
        return { status: 200, body: JSON.stringify({ unexpected: true }) };
      }
      throw new Error("connection reset");
    };

    const ctrl = new PhoneSupervisorSettingsController({
      fetchLike,
      clock,
      utf8Decoder,
      projectMemoryParser: parser,
      translator: koTranslator,
    });

    expect(await ctrl.callCron("GET", "/jobs")).toEqual({
      status: 200,
      value: { jobs: [] },
    });

    mode = "http500";
    expect(await ctrl.callCron("GET", "/jobs")).toEqual({
      status: 500,
      value: { code: "HTTP_ERROR", message: "요청에 실패했습니다 (500)" },
    });

    mode = "malformed";
    expect(await ctrl.callCron("GET", "/jobs")).toEqual({
      status: 502,
      value: {
        code: "INVALID_CRON_RESPONSE",
        message: "Invalid hub cron response for GET /jobs",
      },
    });

    mode = "throw";
    expect(await ctrl.callCron("GET", "/jobs")).toEqual({
      status: 0,
      value: { code: "NETWORK_ERROR", message: "connection reset" },
    });
  });
});
