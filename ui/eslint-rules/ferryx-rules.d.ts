import type { ESLint, Rule } from "eslint";

export declare const rules: {
  readonly "no-raw-fetch": Rule.RuleModule;
  readonly "no-hardcoded-colors": Rule.RuleModule;
  readonly "no-dynamic-client-error-message": Rule.RuleModule;
  readonly "motion-tokens": Rule.RuleModule;
};

declare const ferryxPlugin: ESLint.Plugin;
export default ferryxPlugin;
