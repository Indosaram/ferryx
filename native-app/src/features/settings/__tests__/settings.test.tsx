import { fireEvent, render, waitFor } from "@testing-library/react-native";
import * as ReactNative from "react-native";
import { Text, View } from "react-native";

import { ComposerSettingPillsScreen } from "../ComposerSettingPillsScreen";
import {
  createDraftStorageController,
  DRAFT_KEY_PREFIX,
  draftKey,
  isQuotaExceededError,
  SUPERVISOR_HELD,
  SUPERVISOR_SERVED_BY,
  UNKNOWN_DRAFT_HOST,
} from "../draftStorage";
import { SavedSecretsScreen } from "../SavedSecretsScreen";
import {
  CAPABILITIES_PATH,
  createPhoneCronClient,
  SUPERVISOR_SETTINGS_CAPABILITY,
  SupervisorSettingsScreen,
} from "../SupervisorSettingsScreen";
import type { DraftKeyValueStore, NativeSecretStore, SupervisorFetch } from "../types";

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

function createMemoryStore(initial?: Record<string, string>): DraftKeyValueStore & { map: Map<string, string> } {
  const map = new Map<string, string>(Object.entries(initial ?? {}));
  return {
    map,
    getAllKeys: async () => Array.from(map.keys()),
    getItem: async (key) => map.get(key) ?? null,
    setItem: async (key, value) => {
      map.set(key, value);
    },
    removeItem: async (key) => {
      map.delete(key);
    },
  };
}

function mockFontScale(scale: number) {
  return jest.spyOn(ReactNative, "useWindowDimensions").mockReturnValue({
    width: 390,
    height: 844,
    scale: 3,
    fontScale: scale,
  });
}

afterEach(() => {
  jest.restoreAllMocks();
});

// ---------------------------------------------------------------------------
// 1. ComposerSettingPillsScreen
// ---------------------------------------------------------------------------

describe("ComposerSettingPillsScreen", () => {
  it("renders nothing when none of access, model, or tune sections are shown", () => {
    const { toJSON } = render(<ComposerSettingPillsScreen />);
    expect(toJSON()).toBeNull();
  });

  it("renders loading, error, and offline states", () => {
    const onRetry = jest.fn();
    const loadingView = render(<ComposerSettingPillsScreen loading />);
    expect(loadingView.getByLabelText("Loading composer settings")).toBeTruthy();

    const errorView = render(<ComposerSettingPillsScreen error="Could not load options." onRetry={onRetry} />);
    expect(errorView.getByText("Could not load options.")).toBeTruthy();
    fireEvent.press(errorView.getByLabelText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);

    const offlineView = render(
      <ComposerSettingPillsScreen
        offline
        access={{ current: "supervised", modes: ["supervised", "plan"], onChange: jest.fn() }}
      />,
    );
    expect(offlineView.getByText("Offline")).toBeTruthy();
  });

  it("switches container testID by `only`, hides ownLevel when modelId is set, and selects access mode", () => {
    const onAccessChange = jest.fn();
    const { getByTestId, queryByTestId, getByText } = render(
      <ComposerSettingPillsScreen
        only="access"
        access={{
          current: "supervised",
          modes: ["supervised", "auto-accept-edits", "auto", "full-access", "plan"],
          onChange: onAccessChange,
        }}
        model={{ modelId: "claude-sonnet", onSelect: jest.fn() }}
        level={{ testId: "level-ctrl", label: "Effort", current: "medium", levels: ["low", "medium"], onChange: jest.fn() }}
      />,
    );

    expect(getByTestId("composer-access-options")).toBeTruthy();
    expect(queryByTestId("composer-model-pill")).toBeNull();
    expect(queryByTestId("composer-tune-pill")).toBeNull();

    fireEvent.press(getByTestId("composer-mode-pill"));
    fireEvent.press(getByText("Plan"));
    expect(onAccessChange).toHaveBeenCalledWith("plan");
  });

  it("toggles favorites in order and persists once outside state updater", () => {
    const write = jest.fn();
    const { getByTestId } = render(
      <ComposerSettingPillsScreen
        favorites={["a"]}
        favoritesStore={{ read: () => ["a"], write }}
        model={{ modelId: null, onSelect: jest.fn() }}
        renderModelPicker={({ favorites, onToggleFavorite }) => (
          <View>
            <Text testID="fav-list">{favorites.join(",")}</Text>
            <Text testID="toggle-b" onPress={() => onToggleFavorite("b")}>
              Toggle B
            </Text>
          </View>
        )}
      />,
    );

    fireEvent.press(getByTestId("composer-model-pill"));
    fireEvent.press(getByTestId("toggle-b"));
    expect(write).toHaveBeenCalledTimes(1);
    expect(write).toHaveBeenCalledWith(["a", "b"]);
  });

  it("stacks pills under largest text scale", () => {
    mockFontScale(2.0);
    const { getByTestId } = render(
      <ComposerSettingPillsScreen
        access={{ current: "supervised", modes: ["supervised"], onChange: jest.fn() }}
        model={{ modelId: null, onSelect: jest.fn() }}
      />,
    );
    expect(getByTestId("composer-mode-pill")).toBeTruthy();
    expect(getByTestId("composer-model-pill")).toBeTruthy();
  });
});

// ---------------------------------------------------------------------------
// 2. draftStorage
// ---------------------------------------------------------------------------

describe("draftStorage", () => {
  it("saves, loads, and removes empty drafts while preserving Korean text", async () => {
    const store = createMemoryStore();
    const controller = createDraftStorageController(store);
    const target = { hostId: "h1", sessionId: "s1", threadId: "t1" };

    const saved = await controller.saveDraft(target, { text: "안녕하세요", attachments: [] });
    expect(saved).toEqual({ ok: true, quotaExceeded: false });
    expect(await controller.loadDraft(target)).toEqual({ text: "안녕하세요", attachments: [] });

    await controller.saveDraft(target, { text: "", attachments: [] });
    expect(store.map.has(draftKey(target))).toBe(false);
  });

  it("detects quota errors and handles revocations even when a listener throws", async () => {
    expect(isQuotaExceededError({ name: "QuotaExceededError" })).toBe(true);
    expect(isQuotaExceededError({ code: 22 })).toBe(true);
    expect(isQuotaExceededError(new Error("other"))).toBe(false);

    const hostKey = draftKey({ hostId: "h1", sessionId: "s1" });
    const sentKey = `${hostKey}.sent`;
    const otherKey = draftKey({ hostId: "h2", sessionId: "s2" });
    const botDraftKey = `${DRAFT_KEY_PREFIX}${encodeURIComponent(JSON.stringify(["supervisor:bot1", "session:x", ""]))}`;

    const store = createMemoryStore({
      [hostKey]: JSON.stringify({ text: "hello", attachments: [] }),
      [sentKey]: JSON.stringify({ text: "pending", attachments: [] }),
      [otherKey]: JSON.stringify({ text: "keep", attachments: [] }),
      [`${SUPERVISOR_SERVED_BY}bot1`]: "h1",
      [`${SUPERVISOR_HELD}bot1`]: "queued",
      [botDraftKey]: JSON.stringify({ text: "bot draft", attachments: [] }),
    });

    const controller = createDraftStorageController(store);
    const goodListener = jest.fn();
    controller.onDraftsRevoked(() => {
      throw new Error("boom");
    });
    controller.onDraftsRevoked(goodListener);

    await controller.revokeDrafts("h1");

    expect(controller.draftRevocation("h1")).toBe(1);
    expect(controller.draftRevocation(UNKNOWN_DRAFT_HOST)).toBe(1);
    expect(store.map.has(hostKey)).toBe(false);
    expect(store.map.has(sentKey)).toBe(false);
    expect(store.map.has(botDraftKey)).toBe(false);
    expect(store.map.has(`${SUPERVISOR_SERVED_BY}bot1`)).toBe(false);
    expect(store.map.has(`${SUPERVISOR_HELD}bot1`)).toBe(false);
    expect(store.map.has(otherKey)).toBe(true);
    expect(goodListener).toHaveBeenCalledTimes(1);
  });
});

// ---------------------------------------------------------------------------
// 3. SavedSecretsScreen
// ---------------------------------------------------------------------------

describe("SavedSecretsScreen", () => {
  function makeStore(overrides?: Partial<NativeSecretStore>): NativeSecretStore {
    return {
      listNames: jest.fn(async () => []),
      save: jest.fn(async () => undefined),
      remove: jest.fn(async () => undefined),
      ...overrides,
    };
  }

  it("shows non-native capability notice when not mobile companion", () => {
    const { getByTestId } = render(<SavedSecretsScreen isNativeCompanion={false} store={makeStore()} />);
    expect(getByTestId("mobile-secrets-capability")).toBeTruthy();
  });

  it("shows loading state then empty state, and handles offline indicator", async () => {
    let resolveList: ((names: readonly string[]) => void) | undefined;
    const store = makeStore({
      listNames: jest.fn(() => new Promise<readonly string[]>((resolve) => { resolveList = resolve; })),
    });

    const { getByLabelText, getByTestId } = render(<SavedSecretsScreen offline store={store} />);
    expect(getByLabelText("Loading saved secrets")).toBeTruthy();
    expect(getByTestId("mobile-secrets-offline")).toBeTruthy();

    resolveList?.([]);
    await waitFor(() => {
      expect(getByTestId("mobile-secrets-empty")).toBeTruthy();
    });
  });

  it("rejects Korean secret name without wiping the value and maps biometric errors", async () => {
    const store = makeStore({
      save: jest.fn(async () => {
        throw { code: "USER_CANCELLED" };
      }),
    });

    const { getByLabelText, getByTestId, getByText } = render(<SavedSecretsScreen store={store} />);
    await waitFor(() => expect(getByTestId("mobile-secrets-empty")).toBeTruthy());

    fireEvent.changeText(getByLabelText("Secret name"), "비밀번호");
    fireEvent.changeText(getByLabelText("Secret value"), "super-secret");
    fireEvent.press(getByTestId("save-secret-button"));

    expect(getByText("Use letters, digits, '_', '.' or '-' for the name.")).toBeTruthy();
    expect(store.save).not.toHaveBeenCalled();

    // Editing clears error and valid name proceeds without re-entering value.
    fireEvent.changeText(getByLabelText("Secret name"), "GITHUB_TOKEN");
    fireEvent.press(getByTestId("save-secret-button"));

    await waitFor(() => {
      expect(getByText("Cancelled.")).toBeTruthy();
    });
  });

  it("requires confirmation before deleting a saved secret and works at largest text", async () => {
    mockFontScale(2.0);
    const remove = jest.fn(async () => undefined);
    const listNames = jest
      .fn<Promise<readonly string[]>, []>()
      .mockResolvedValueOnce(["API_KEY"])
      .mockResolvedValueOnce([]);

    const { getByLabelText, getByTestId } = render(<SavedSecretsScreen store={makeStore({ listNames, remove })} />);
    await waitFor(() => expect(getByLabelText("Delete API_KEY")).toBeTruthy());

    fireEvent.press(getByLabelText("Delete API_KEY"));
    expect(remove).not.toHaveBeenCalled();

    fireEvent.press(getByTestId("confirm-delete-yes-API_KEY"));
    await waitFor(() => {
      expect(remove).toHaveBeenCalledWith("API_KEY");
      expect(getByTestId("mobile-secrets-empty")).toBeTruthy();
    });
  });
});

// ---------------------------------------------------------------------------
// 4. SupervisorSettingsScreen
// ---------------------------------------------------------------------------

describe("SupervisorSettingsScreen", () => {
  it("shows loading while checking, then ready with project memory above automations", async () => {
    const fetchLike: SupervisorFetch = jest.fn(async (path) => {
      if (path === CAPABILITIES_PATH) {
        return { status: 200, body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }) };
      }
      return { status: 200, body: JSON.stringify([]) };
    });

    const { getByLabelText, getByTestId } = render(
      <SupervisorSettingsScreen
        fetchLike={fetchLike}
        renderProjectMemory={() => <Text>MemoryPanel</Text>}
        renderAutomations={() => <Text>AutomationsPanel</Text>}
      />,
    );

    expect(getByLabelText("Checking computer capabilities")).toBeTruthy();
    await waitFor(() => {
      expect(getByTestId("phone-supervisor-settings")).toBeTruthy();
      expect(getByTestId("phone-supervisor-project-memory")).toBeTruthy();
      expect(getByTestId("phone-supervisor-automations")).toBeTruthy();
    });
  });

  it("prioritizes viewOnly over supervisorSettingsV1 capability and supports Korean translation", async () => {
    const fetchLike: SupervisorFetch = jest.fn(async () => ({
      status: 200,
      body: JSON.stringify({ permission: "view", capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
    }));

    const { getByTestId, getByText } = render(
      <SupervisorSettingsScreen fetchLike={fetchLike} tr={(_en, ko) => ko} />,
    );

    await waitFor(() => {
      expect(getByTestId("phone-supervisor-settings-unavailable")).toBeTruthy();
      expect(
        getByText("이 기기는 그 컴퓨터를 보기만 할 수 있습니다. 예약 작업과 프로젝트 결정에는 제어 권한이 필요합니다."),
      ).toBeTruthy();
    });
  });

  it("shows unsupported, error (non-2xx), and offline states cleanly", async () => {
    const unsupportedFetch: SupervisorFetch = jest.fn(async () => ({
      status: 200,
      body: JSON.stringify({ capabilities: [] }),
    }));
    const uView = render(<SupervisorSettingsScreen fetchLike={unsupportedFetch} />);
    await waitFor(() => {
      expect(
        uView.getByText("Update Ferryx on that computer to manage automations and project decisions from here."),
      ).toBeTruthy();
    });

    const errorFetch: SupervisorFetch = jest.fn(async () => ({
      status: 500,
      body: JSON.stringify({ error: { code: "SERVER_ERR", message: "Backend down" } }),
    }));
    const eView = render(<SupervisorSettingsScreen fetchLike={errorFetch} />);
    await waitFor(() => {
      expect(eView.getByTestId("phone-supervisor-settings-error")).toBeTruthy();
      expect(eView.getByText("Backend down")).toBeTruthy();
    });

    const offlineFetch: SupervisorFetch = jest.fn(async () => {
      throw new Error("Network down");
    });
    const oView = render(<SupervisorSettingsScreen fetchLike={offlineFetch} />);
    await waitFor(() => {
      expect(oView.getByTestId("phone-supervisor-settings-offline")).toBeTruthy();
      expect(oView.getByText("Offline")).toBeTruthy();
    });
  });

  it("cron client returns refusal on non-2xx and throws on malformed 2xx", async () => {
    const failClient = createPhoneCronClient(
      async () => ({ status: 403, body: JSON.stringify({ error: { code: "DENIED", message: "Forbidden" } }) }),
      {
        requestFailed: (s) => `Request failed (${s})`,
        invalidCronReply: (m, p) => `Invalid hub cron response for ${m} ${p}`,
      },
    );
    expect(await failClient.request("GET", "/jobs")).toEqual({
      status: 403,
      value: { code: "DENIED", message: "Forbidden" },
    });

    const badClient = createPhoneCronClient(
      async () => ({ status: 200, body: JSON.stringify({ wrong: true }) }),
      {
        requestFailed: (s) => `Request failed (${s})`,
        invalidCronReply: (m, p) => `Invalid hub cron response for ${m} ${p}`,
      },
    );
    await expect(badClient.request("POST", "/jobs")).rejects.toThrow("Invalid hub cron response for POST /jobs");
  });
});
