// The settings mail sign-in and instant alerts need, compiled into the app (`option_env!`). They
// come from the owner's Google and Microsoft registrations. A build without them works, but each
// missing one switches off what it names; scripts/tauri.mjs says so on every release build.

const SETTINGS = [
  { name: "FERRYX_GOOGLE_IOS_CLIENT_ID", platforms: ["ios"], without: "Gmail sign-in is unavailable" },
  { name: "FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH", platforms: ["android"], without: "Microsoft sign-in is unavailable" },
  { name: "FERRYX_GOOGLE_SERVER_CLIENT_ID", platforms: ["android"], without: "instant Gmail alerts cannot be turned on" },
  { name: "FERRYX_MAIL_GMAIL_TOPIC", platforms: ["ios", "android"], without: "instant Gmail alerts cannot be turned on" },
];

/**
 * The warning about what the Tauri command `args` (`ios build ...`) builds without, naming each
 * missing setting; `null` when nothing is missing or it is no release build.
 */
export function mailSettingsWarning(args, env) {
  const [platform, command, ...options] = args;
  if (command !== "build" || options.includes("--debug") || options.includes("-d")) return null;
  // The app treats a blank value like an absent one.
  const missing = SETTINGS.filter(({ name, platforms }) => platforms.includes(platform) && !env[name]?.trim());
  if (missing.length === 0) return null;
  return [
    `WARNING: this ${platform} release build lacks ${missing.length} mail setting(s) (mobile/README.md, "Mail settings"):`,
    ...missing.map(({ name, without }) => `WARNING:   ${name} is not set: ${without}`),
  ].join("\n");
}
