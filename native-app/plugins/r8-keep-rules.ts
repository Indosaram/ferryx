import { type ConfigPlugin, withDangerousMod } from "expo/config-plugins";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const MARKER_START = "# ferryx:r8-keep-constructors:start";
const MARKER_END = "# ferryx:r8-keep-constructors:end";

export const R8_KEEP_RULES = [
  MARKER_START,
  "# R8 full mode drops constructors of classes whose library rules keep only the class.",
  "-keep class * extends androidx.room.RoomDatabase { <init>(); }",
  "-keep class * implements androidx.startup.Initializer { <init>(); }",
  "-keep class * extends androidx.work.ListenableWorker { <init>(...); }",
  "-keep class * implements com.google.firebase.components.ComponentRegistrar { <init>(); }",
  MARKER_END,
].join("\n");

export function applyR8KeepRules(current: string): string {
  const start = current.indexOf(MARKER_START);
  const end = current.indexOf(MARKER_END);
  if (start !== -1 && end !== -1 && end >= start) {
    return `${current.slice(0, start)}${R8_KEEP_RULES}${current.slice(end + MARKER_END.length)}`;
  }
  const base = current.trimEnd();
  return base.length === 0 ? `${R8_KEEP_RULES}\n` : `${base}\n\n${R8_KEEP_RULES}\n`;
}

const withR8KeepRules: ConfigPlugin = (config) =>
  withDangerousMod(config, [
    "android",
    async (mod) => {
      const file = join(mod.modRequest.platformProjectRoot, "app", "proguard-rules.pro");
      const current = existsSync(file) ? readFileSync(file, "utf8") : "";
      writeFileSync(file, applyR8KeepRules(current), "utf8");
      return mod;
    },
  ]);

export default withR8KeepRules;
