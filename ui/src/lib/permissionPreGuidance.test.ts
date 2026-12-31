import { afterEach, describe, expect, it, vi } from "vitest";

import { showPermissionPreGuidance } from "./permissionPreGuidance";
import { PERMISSION_PRE_GUIDANCE_STORAGE_PREFIX } from "./storageKeys";

const toastMock = vi.hoisted(() => vi.fn());
vi.mock("sonner", () => ({ toast: toastMock }));

function createMockStorage(): Storage {
  const map = new Map<string, string>();
  return {
    get length() {
      return map.size;
    },
    clear: () => map.clear(),
    getItem: (key: string) => (map.has(key) ? map.get(key)! : null),
    key: (index: number) => Array.from(map.keys())[index] ?? null,
    removeItem: (key: string) => void map.delete(key),
    setItem: (key: string, value: string) => void map.set(key, value),
  };
}

afterEach(() => {
  toastMock.mockClear();
});

describe("showPermissionPreGuidance", () => {
  it("explains what and why before the notification prompt, once per install", () => {
    const storage = createMockStorage();

    expect(showPermissionPreGuidance("notifications", { storage })).toBe(true);
    expect(toastMock).toHaveBeenCalledTimes(1);
    const [title, body] = toastMock.mock.calls[0] as unknown as [string, { description: string }];
    expect(title).toContain("notification");
    expect(body.description).toContain("macOS is about to show");

    expect(showPermissionPreGuidance("notifications", { storage })).toBe(false);
    expect(toastMock).toHaveBeenCalledTimes(1);
  });

  it("shows guidance again when a denied prompt is retried", () => {
    const storage = createMockStorage();
    showPermissionPreGuidance("accessibility", { storage });

    expect(showPermissionPreGuidance("accessibility", { storage, repeat: true })).toBe(true);
    expect(toastMock).toHaveBeenCalledTimes(2);
    const [title] = toastMock.mock.calls[1] as unknown as [string];
    expect(title).toContain("Accessibility");
  });

  it("is a no-op for unknown permission keys", () => {
    expect(showPermissionPreGuidance("camera", { storage: createMockStorage() })).toBe(false);
    expect(toastMock).not.toHaveBeenCalled();
  });

  it("records the guidance under the ferryx.* storage prefix", () => {
    const storage = createMockStorage();
    showPermissionPreGuidance("screenRecording", { storage });

    expect(storage.getItem(`${PERMISSION_PRE_GUIDANCE_STORAGE_PREFIX}screenRecording`)).toBe("shown");
  });
});
