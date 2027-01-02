import { fireEvent, render, waitFor } from "@testing-library/react-native";
import type { ReactElement } from "react";
import * as ReactNative from "react-native";
import { StyleSheet, Text, View } from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";

import { DEFAULT_PALETTES } from "../../../ui/theme/palette";
import { createMemoryThemeStorage, type ThemeMode } from "../../../ui/theme/storage";
import { ThemeProvider } from "../../../ui/theme/ThemeProvider";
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
  PROJECT_MEMORY_PATH,
  SUPERVISOR_SETTINGS_CAPABILITY,
  SupervisorSettingsScreen,
} from "../SupervisorSettingsScreen";
import type { DraftKeyValueStore, NativeSecretStore, SupervisorFetch } from "../types";

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

function renderWithTheme(ui: ReactElement, mode: ThemeMode = "light") {
  const storage = createMemoryThemeStorage();
  storage.write({ mode, document: null });
  return render(
    <SafeAreaProvider initialMetrics={{ frame: { x: 0, y: 0, width: 390, height: 844 }, insets: { top: 47, left: 0, right: 0, bottom: 34 } }}>
      <ThemeProvider storage={storage}>{ui}</ThemeProvider>
    </SafeAreaProvider>,
  );
}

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

const WINDOW = ReactNative.Dimensions.get("window");

function mockFontScale(scale: number) {
  ReactNative.Dimensions.set({ window: { ...WINDOW, fontScale: scale } });
}

afterEach(() => {
  ReactNative.Dimensions.set({ window: WINDOW });
  jest.restoreAllMocks();
});

// ---------------------------------------------------------------------------
// 1. ComposerSettingPillsScreen
// ---------------------------------------------------------------------------

describe("ComposerSettingPillsScreen", () => {
  it("renders nothing when none of access, model, or tune sections are shown", async () => {
    const view = await renderWithTheme(<ComposerSettingPillsScreen />);
    expect(view.queryByTestId("composer-pills-row")).toBeNull();
  });

  it("renders loading, error, and offline states", async () => {
    const onRetry = jest.fn();
    const loadingView = await renderWithTheme(<ComposerSettingPillsScreen loading />);
    expect(loadingView.getByLabelText("Loading composer settings")).toBeTruthy();

    const errorView = await renderWithTheme(<ComposerSettingPillsScreen error="Could not load options." onRetry={onRetry} />);
    expect(errorView.getByText("Could not load options.")).toBeTruthy();
    await fireEvent.press(errorView.getByLabelText("Try again"));
    expect(onRetry).toHaveBeenCalledTimes(1);

    const offlineView = await renderWithTheme(
      <ComposerSettingPillsScreen
        offline
        access={{ current: "supervised", modes: ["supervised", "plan"], onChange: jest.fn() }}
      />,
    );
    expect(offlineView.getByText("Offline")).toBeTruthy();
  });

  it("switches container testID by `only`, hides ownLevel when modelId is set, and selects access mode", async () => {
    const onAccessChange = jest.fn();
    const { getByTestId, queryByTestId, getByText } = await renderWithTheme(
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

    await fireEvent.press(getByTestId("composer-mode-pill"));
    await fireEvent.press(getByText("Plan"));
    expect(onAccessChange).toHaveBeenCalledWith("plan");
  });

  it("toggles favorites in order and persists once outside state updater", async () => {
    const write = jest.fn();
    const { getByTestId } = await renderWithTheme(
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

    await fireEvent.press(getByTestId("composer-model-pill"));
    await fireEvent.press(getByTestId("toggle-b"));
    expect(write).toHaveBeenCalledTimes(1);
    expect(write).toHaveBeenCalledWith(["a", "b"]);
  });

  it("uses the shared LARGE_TEXT (1.35) threshold for stacking and theme surface colors in dark mode", async () => {
    mockFontScale(1.3);
    const belowThreshold = await renderWithTheme(
      <ComposerSettingPillsScreen
        access={{ current: "supervised", modes: ["supervised"], onChange: jest.fn() }}
        model={{ modelId: null, onSelect: jest.fn() }}
      />,
      "dark",
    );
    expect(StyleSheet.flatten(belowThreshold.getByTestId("composer-pills-row").props.style).flexDirection).toBe("row");
    expect(StyleSheet.flatten(belowThreshold.getByTestId("composer-mode-pill").props.style).backgroundColor).toBe(
      DEFAULT_PALETTES.dark.surface,
    );

    mockFontScale(1.35);
    const atThreshold = await renderWithTheme(
      <ComposerSettingPillsScreen
        access={{ current: "supervised", modes: ["supervised"], onChange: jest.fn() }}
        model={{ modelId: null, onSelect: jest.fn() }}
      />,
      "dark",
    );
    expect(StyleSheet.flatten(atThreshold.getByTestId("composer-pills-row").props.style).flexDirection).toBe("column");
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

  it("shows non-native capability notice when not mobile companion", async () => {
    const { getByTestId } = await renderWithTheme(<SavedSecretsScreen isNativeCompanion={false} store={makeStore()} />);
    expect(getByTestId("mobile-secrets-capability")).toBeTruthy();
  });

  it("shows loading state then empty state, and handles offline indicator", async () => {
    let resolveList: ((names: readonly string[]) => void) | undefined;
    const store = makeStore({
      listNames: jest.fn(() => new Promise<readonly string[]>((resolve) => { resolveList = resolve; })),
    });

    const { getByLabelText, getByTestId } = await renderWithTheme(<SavedSecretsScreen offline store={store} />);
    expect(getByLabelText("Loading saved secrets")).toBeTruthy();
    expect(getByTestId("mobile-secrets-offline")).toBeTruthy();

    resolveList?.([]);
    await waitFor(() => {
      expect(getByTestId("mobile-secrets-empty")).toBeTruthy();
    });
  });

  it("rejects Korean secret name without wiping the value and maps biometric errors", async () => {
    const haptic = jest.fn();
    const store = makeStore({
      save: jest.fn(async () => {
        throw { code: "USER_CANCELLED" };
      }),
    });

    const { getByLabelText, getByTestId, getByText } = await renderWithTheme(
      <SavedSecretsScreen store={store} haptic={haptic} />,
    );
    await waitFor(() => expect(getByTestId("mobile-secrets-empty")).toBeTruthy());

    await fireEvent.changeText(getByLabelText("Secret name"), "비밀번호");
    await fireEvent.changeText(getByLabelText("Secret value"), "super-secret");
    await fireEvent.press(getByTestId("save-secret-button"));

    expect(getByText("Use letters, digits, '_', '.' or '-' for the name.")).toBeTruthy();
    expect(store.save).not.toHaveBeenCalled();

    // Editing clears error and valid name proceeds without re-entering value.
    await fireEvent.changeText(getByLabelText("Secret name"), "GITHUB_TOKEN");
    await fireEvent.press(getByTestId("save-secret-button"));

    await waitFor(() => {
      expect(getByText("Cancelled.")).toBeTruthy();
    });
  });

  it("saves a valid secret, resets the uncontrolled TextField value, and refreshes the list", async () => {
    const haptic = jest.fn();
    const save = jest.fn(async () => undefined);
    const listNames = jest
      .fn<Promise<readonly string[]>, []>()
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce(["GITHUB_TOKEN"]);

    const { getByLabelText, getByTestId, getByText } = await renderWithTheme(
      <SavedSecretsScreen store={makeStore({ listNames, save })} haptic={haptic} />,
    );
    await waitFor(() => expect(getByTestId("mobile-secrets-empty")).toBeTruthy());

    await fireEvent.changeText(getByLabelText("Secret name"), "GITHUB_TOKEN");
    await fireEvent.changeText(getByLabelText("Secret value"), "ghp_12345");
    await fireEvent.press(getByTestId("save-secret-button"));

    await waitFor(() => {
      expect(save).toHaveBeenCalledWith("GITHUB_TOKEN", "ghp_12345");
      expect(getByText("GITHUB_TOKEN")).toBeTruthy();
    });
    expect(haptic).toHaveBeenCalledWith("success");

    // Re-entering only a name keeps Save disabled because the secret value was wiped.
    await fireEvent.changeText(getByLabelText("Secret name"), "ANOTHER_TOKEN");
    expect(getByTestId("save-secret-button").props.accessibilityState?.disabled).toBe(true);
  });

  it("requires confirmation before deleting a saved secret and works at largest text", async () => {
    mockFontScale(2.0);
    const haptic = jest.fn();
    const remove = jest.fn(async () => undefined);
    const listNames = jest
      .fn<Promise<readonly string[]>, []>()
      .mockResolvedValueOnce(["API_KEY"])
      .mockResolvedValueOnce([]);

    const { getByLabelText, getByTestId } = await renderWithTheme(
      <SavedSecretsScreen store={makeStore({ listNames, remove })} haptic={haptic} />,
    );
    await waitFor(() => expect(getByLabelText("Delete API_KEY")).toBeTruthy());

    await fireEvent.press(getByLabelText("Delete API_KEY"));
    expect(remove).not.toHaveBeenCalled();

    await fireEvent.press(getByTestId("confirm-delete-yes-API_KEY"));
    await waitFor(() => {
      expect(remove).toHaveBeenCalledWith("API_KEY");
      expect(getByTestId("mobile-secrets-empty")).toBeTruthy();
    });
    expect(haptic).toHaveBeenCalledWith("commit");
  });
});

// ---------------------------------------------------------------------------
// 4. SupervisorSettingsScreen
// ---------------------------------------------------------------------------

describe("SupervisorSettingsScreen", () => {
  it("shows loading while checking, then ready with project memory above automations", async () => {
    let answer = () => {};
    const answered = new Promise<void>((resolve) => { answer = resolve; });
    const fetchLike: SupervisorFetch = jest.fn(async (path) => {
      await answered;
      if (path === CAPABILITIES_PATH) {
        return { status: 200, body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }) };
      }
      return { status: 200, body: JSON.stringify([]) };
    });

    const { getByLabelText, getByTestId } = await renderWithTheme(
      <SupervisorSettingsScreen
        fetchLike={fetchLike}
        renderProjectMemory={() => <Text>MemoryPanel</Text>}
        renderAutomations={() => <Text>AutomationsPanel</Text>}
      />,
    );

    expect(getByLabelText("Checking computer capabilities")).toBeTruthy();
    answer();
    await waitFor(() => {
      expect(getByTestId("phone-supervisor-settings")).toBeTruthy();
      expect(getByTestId("phone-supervisor-project-memory")).toBeTruthy();
      expect(getByTestId("phone-supervisor-automations")).toBeTruthy();
    });
  });

  it("renders a single Try again action when default project memory list fails", async () => {
    const fetchLike: SupervisorFetch = jest.fn(async (path) => {
      if (path === CAPABILITIES_PATH) {
        return { status: 200, body: JSON.stringify({ capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }) };
      }
      if (path === PROJECT_MEMORY_PATH) {
        return { status: 500, body: JSON.stringify({ error: { code: "FAIL", message: "Could not load projects" } }) };
      }
      return { status: 200, body: JSON.stringify([]) };
    });

    const { getByText, getAllByLabelText } = await renderWithTheme(
      <SupervisorSettingsScreen fetchLike={fetchLike} />,
    );

    await waitFor(() => {
      expect(getByText("Could not load projects")).toBeTruthy();
    });
    expect(getAllByLabelText("Try again")).toHaveLength(1);
  });

  it("prioritizes viewOnly over supervisorSettingsV1 capability and supports Korean translation", async () => {
    const fetchLike: SupervisorFetch = jest.fn(async () => ({
      status: 200,
      body: JSON.stringify({ permission: "view", capabilities: [SUPERVISOR_SETTINGS_CAPABILITY] }),
    }));

    const { getByTestId, getByText } = await renderWithTheme(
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
    const uView = await renderWithTheme(<SupervisorSettingsScreen fetchLike={unsupportedFetch} />);
    await waitFor(() => {
      expect(
        uView.getByText("Update Ferryx on that computer to manage automations and project decisions from here."),
      ).toBeTruthy();
    });

    const errorFetch: SupervisorFetch = jest.fn(async () => ({
      status: 500,
      body: JSON.stringify({ error: { code: "SERVER_ERR", message: "Backend down" } }),
    }));
    const eView = await renderWithTheme(<SupervisorSettingsScreen fetchLike={errorFetch} />);
    await waitFor(() => {
      expect(eView.getByTestId("phone-supervisor-settings-error")).toBeTruthy();
      expect(eView.getByText("Backend down")).toBeTruthy();
    });

    const offlineFetch: SupervisorFetch = jest.fn(async () => {
      throw new Error("Network down");
    });
    const oView = await renderWithTheme(<SupervisorSettingsScreen fetchLike={offlineFetch} />);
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
