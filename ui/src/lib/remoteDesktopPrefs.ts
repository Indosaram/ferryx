import { RD_HOST_MACS_STORAGE_KEY, RD_HOST_QUALITY_STORAGE_KEY } from "./storageKeys";
import { RD_QUALITY_PRESETS, type RdQualityPresetId } from "./remoteDesktop";

function defaultStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function loadRdHostMacs(storage: Storage | null = defaultStorage()): Record<string, string> {
  if (!storage) return {};
  try {
    const raw = storage.getItem(RD_HOST_MACS_STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const out: Record<string, string> = {};
    for (const [hostId, mac] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof mac === "string" && mac.trim()) out[hostId] = mac.trim();
    }
    return out;
  } catch {
    return {};
  }
}

export function saveRdHostMac(hostId: string, macAddress: string, storage: Storage | null = defaultStorage()): Record<string, string> {
  const next = { ...loadRdHostMacs(storage) };
  const trimmed = macAddress.trim();
  if (trimmed) next[hostId] = trimmed;
  else delete next[hostId];
  if (storage) {
    try {
      storage.setItem(RD_HOST_MACS_STORAGE_KEY, JSON.stringify(next));
    } catch {
      return next;
    }
  }
  return next;
}

function loadRdHostQualities(storage: Storage | null): Record<string, RdQualityPresetId> {
  if (!storage) return {};
  try {
    const raw = storage.getItem(RD_HOST_QUALITY_STORAGE_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const out: Record<string, RdQualityPresetId> = {};
    for (const [hostId, preset] of Object.entries(parsed as Record<string, unknown>)) {
      const known = RD_QUALITY_PRESETS.find((item) => item.id === preset);
      if (known) out[hostId] = known.id;
    }
    return out;
  } catch {
    return {};
  }
}

/** The quality preset last chosen for `hostId`; each machine keeps its own. */
export function loadRdHostQuality(hostId: string, storage: Storage | null = defaultStorage()): RdQualityPresetId | null {
  return loadRdHostQualities(storage)[hostId] ?? null;
}

export function saveRdHostQuality(hostId: string, preset: RdQualityPresetId, storage: Storage | null = defaultStorage()): void {
  if (!storage) return;
  try {
    storage.setItem(RD_HOST_QUALITY_STORAGE_KEY, JSON.stringify({ ...loadRdHostQualities(storage), [hostId]: preset }));
  } catch {
    // Quota or disabled storage: the preset still applies to this session.
  }
}
