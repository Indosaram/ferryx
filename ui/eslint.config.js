// Flat ESLint v10 config: React hooks rules plus Ferryx architectural guardrails.
import tseslint from "typescript-eslint";
import reactHooks from "eslint-plugin-react-hooks";
import ferryxPlugin from "./eslint-rules/ferryx-rules.js";

const VERIFIED_RAW_FETCH_ALLOWLIST = [
  "**/*.test.{ts,tsx}",
  "**/*.check.{ts,tsx}",
  "src/components/automations/cronClient.ts",
  "src/remote/remoteClient.ts",
  "src/remote/relayE2E.ts",
  "src/remote/accountSession.ts",
  "src/remote/supervisorPanel/phoneBots.ts",
  "src/remote/chat/messages/imageActions.ts",
];

// Legacy voice-call modal & 2D pixel canvas carry intentional fixed dark call palettes.
const LEGACY_VOICE_CALL_ALLOWLIST = [
  "src/components/supervisor/PixelCallCanvas.tsx",
  "src/components/supervisor/VoiceCallSurface.tsx",
];

export default tseslint.config(
  { ignores: ["dist/**", "node_modules/**", "coverage/**"] },
  {
    files: ["src/**/*.{ts,tsx}"],
    languageOptions: { parser: tseslint.parser },
    plugins: {
      "react-hooks": reactHooks,
      ferryx: ferryxPlugin,
    },
    rules: {
      "react-hooks/rules-of-hooks": "error",
      "react-hooks/exhaustive-deps": "warn",
    },
  },
  {
    files: ["src/components/**/*.{ts,tsx}", "src/remote/**/*.{ts,tsx}"],
    ignores: VERIFIED_RAW_FETCH_ALLOWLIST,
    rules: {
      "ferryx/no-raw-fetch": "error",
    },
  },
  {
    files: ["src/components/supervisor*/**/*.{ts,tsx}", "src/remote/supervisor*/**/*.{ts,tsx}"],
    ignores: ["**/*.test.{ts,tsx}", "src/themes/**", ...LEGACY_VOICE_CALL_ALLOWLIST],
    rules: {
      "ferryx/no-hardcoded-colors": "error",
    },
  },
  {
    files: ["src/**/*.{ts,tsx}"],
    ignores: [
      "**/*.test.{ts,tsx}",
      "src/themes/**",
      "src/components/supervisor*/**",
      "src/remote/supervisor*/**",
    ],
    rules: {
      "ferryx/no-hardcoded-colors": "warn",
    },
  },
  {
    files: [
      "src/components/supervisorChat/**/*.{ts,tsx}",
      "src/components/supervisorPanel/**/*.{ts,tsx}",
      "src/components/supervisorBots/**/*.{ts,tsx}",
      "src/remote/supervisorChat/**/*.{ts,tsx}",
      "src/remote/supervisorPanel/**/*.{ts,tsx}",
    ],
    ignores: ["**/*.test.{ts,tsx}"],
    rules: {
      "ferryx/no-dynamic-client-error-message": "error",
      "ferryx/motion-tokens": "warn",
    },
  },
  {
    files: ["src/components/supervisor/**/*.{ts,tsx}"],
    ignores: ["**/*.test.{ts,tsx}"],
    rules: {
      "ferryx/no-dynamic-client-error-message": "warn",
      "ferryx/motion-tokens": "warn",
    },
  },
);
