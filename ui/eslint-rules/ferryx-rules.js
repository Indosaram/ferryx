// Custom ESLint v10 flat-config plugin for Ferryx UI guardrails.
// Uses ESLint v10 `context.sourceCode` exclusively (never the removed `context.getSourceCode()`).

const STANDALONE_HEX_COLOR_RE = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;
const BRACKETED_HEX_COLOR_RE = /\[#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})(?:\/[^\]]+)?\]/;
const CSS_HEX_COLOR_RE = /(?:^|[\s:(,])#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})(?=$|[\s;),])/;

const RAW_ERROR_IDENT_RE = /^(?:err|error|cause|caught|failure|ex)$/i;
const MOTION_DURATION_VALUE_RE = /^\s*(?:\d+(?:\.\d+)?)\s*(?:ms|s)\s*$/i;
const ZERO_DURATION_RE = /^\s*0(?:\.0+)?\s*(?:ms|s)?\s*$/i;

function findHardcodedHex(text) {
  if (typeof text !== "string" || !text.includes("#")) return null;
  const trimmed = text.trim();
  if (STANDALONE_HEX_COLOR_RE.test(trimmed)) return trimmed;
  const bracketed = text.match(BRACKETED_HEX_COLOR_RE);
  if (bracketed) return bracketed[0];
  const cssHex = text.match(CSS_HEX_COLOR_RE);
  if (cssHex) return cssHex[0].trim();
  return null;
}

function isFetchCallee(callee) {
  if (!callee) return false;
  if (callee.type === "Identifier" && callee.name === "fetch") return true;
  if (callee.type === "MemberExpression") {
    const obj = callee.object;
    const prop = callee.property;
    const isGlobalObj =
      obj &&
      obj.type === "Identifier" &&
      (obj.name === "window" || obj.name === "globalThis" || obj.name === "self");
    const isFetchProp =
      (!callee.computed && prop && prop.type === "Identifier" && prop.name === "fetch") ||
      (callee.computed && prop && prop.type === "Literal" && prop.value === "fetch");
    return Boolean(isGlobalObj && isFetchProp);
  }
  return false;
}

function getPropertyName(prop) {
  if (!prop) return null;
  if (prop.type === "Property") {
    if (!prop.computed && prop.key.type === "Identifier") return prop.key.name;
    if (prop.key.type === "Literal" && typeof prop.key.value === "string") return prop.key.value;
  }
  return null;
}

const noRawFetch = {
  meta: {
    type: "problem",
    docs: {
      description:
        "Disallow direct fetch() calls in UI components and remote views; route network I/O through typed transport clients.",
    },
    schema: [],
    messages: {
      noRawFetch:
        "Avoid calling raw `fetch()` directly in UI components; use the typed transport client instead.",
    },
  },
  create(context) {
    // Access ESLint v10 sourceCode cleanly so the plugin exercises the v10 context contract.
    void context.sourceCode;
    return {
      CallExpression(node) {
        if (isFetchCallee(node.callee)) {
          context.report({ node, messageId: "noRawFetch" });
        }
      },
    };
  },
};

const noHardcodedColors = {
  meta: {
    type: "problem",
    docs: {
      description:
        "Disallow hardcoded hex color literals (#rgb/#rrggbb/#rrggbbaa); use semantic theme CSS tokens.",
    },
    schema: [],
    messages: {
      noHardcodedColor:
        "Avoid hardcoded hex color '{{color}}'; use semantic theme tokens (CSS variables / Tailwind theme classes) instead.",
    },
  },
  create(context) {
    void context.sourceCode;
    function checkText(node, value) {
      const match = findHardcodedHex(value);
      if (match) {
        context.report({
          node,
          messageId: "noHardcodedColor",
          data: { color: match },
        });
      }
    }
    return {
      Literal(node) {
        if (typeof node.value === "string") {
          checkText(node, node.value);
        }
      },
      TemplateElement(node) {
        checkText(node, node.value?.raw ?? "");
      },
    };
  },
};

const noDynamicClientErrorMessage = {
  meta: {
    type: "problem",
    docs: {
      description:
        "Disallow exposing raw caught `String(err)` or `err.message` directly in supervisor surfaces; map through structured ChatError / userMessage.",
    },
    schema: [],
    messages: {
      noDynamicError:
        "Do not surface raw `{{expr}}` directly in supervisor UI; map failures to structured `ChatError` / `userMessage`.",
    },
  },
  create(context) {
    const sourceCode = context.sourceCode;
    const catchParamStack = [];

    function activeCatchParams() {
      const names = new Set();
      for (const set of catchParamStack) {
        for (const name of set) names.add(name);
      }
      return names;
    }

    function pushParams(paramNode) {
      const names = new Set();
      if (paramNode && paramNode.type === "Identifier") {
        names.add(paramNode.name);
      }
      catchParamStack.push(names);
    }

    function isPromiseCatchCallback(fnNode) {
      const parent = fnNode.parent;
      if (
        !parent ||
        parent.type !== "CallExpression" ||
        parent.callee.type !== "MemberExpression" ||
        parent.callee.computed ||
        parent.callee.property.type !== "Identifier" ||
        parent.callee.property.name !== "catch"
      ) {
        return false;
      }
      return parent.arguments[0] === fnNode;
    }

    return {
      CatchClause(node) {
        pushParams(node.param);
      },
      "CatchClause:exit"() {
        catchParamStack.pop();
      },
      ArrowFunctionExpression(node) {
        if (isPromiseCatchCallback(node)) {
          pushParams(node.params[0]);
        }
      },
      "ArrowFunctionExpression:exit"(node) {
        if (isPromiseCatchCallback(node)) {
          catchParamStack.pop();
        }
      },
      FunctionExpression(node) {
        if (isPromiseCatchCallback(node)) {
          pushParams(node.params[0]);
        }
      },
      "FunctionExpression:exit"(node) {
        if (isPromiseCatchCallback(node)) {
          catchParamStack.pop();
        }
      },
      CallExpression(node) {
        if (
          node.callee.type === "Identifier" &&
          node.callee.name === "String" &&
          node.arguments.length === 1 &&
          node.arguments[0].type === "Identifier"
        ) {
          const argName = node.arguments[0].name;
          const inCatch = activeCatchParams().has(argName);
          const inJsx = node.parent && node.parent.type === "JSXExpressionContainer";
          if (inCatch || (inJsx && RAW_ERROR_IDENT_RE.test(argName))) {
            context.report({
              node,
              messageId: "noDynamicError",
              data: { expr: sourceCode.getText(node) },
            });
          }
        }
      },
      MemberExpression(node) {
        if (
          !node.computed &&
          node.object.type === "Identifier" &&
          node.property.type === "Identifier" &&
          node.property.name === "message"
        ) {
          const objName = node.object.name;
          const inCatch = activeCatchParams().has(objName);
          if (inCatch) {
            // Allow logging caught error messages via console.*, flag UI surfacing / throws.
            let cur = node.parent;
            while (cur) {
              if (
                cur.type === "CallExpression" &&
                cur.callee.type === "MemberExpression" &&
                cur.callee.object.type === "Identifier" &&
                cur.callee.object.name === "console"
              ) {
                return;
              }
              cur = cur.parent;
            }
            context.report({
              node,
              messageId: "noDynamicError",
              data: { expr: sourceCode.getText(node) },
            });
          }
        }
      },
    };
  },
};

const motionTokens = {
  meta: {
    type: "suggestion",
    docs: {
      description:
        "Encourage semantic CSS motion tokens instead of hardcoded inline transitionDuration / animationDuration values.",
    },
    schema: [],
    messages: {
      useMotionToken:
        "Avoid hardcoded inline `{{prop}}: {{value}}`; use CSS motion tokens (e.g. `var(--motion-duration-*)`) or token classes.",
    },
  },
  create(context) {
    const sourceCode = context.sourceCode;
    return {
      Property(node) {
        const name = getPropertyName(node);
        if (name !== "transitionDuration" && name !== "animationDuration") return;
        const val = node.value;
        if (val.type === "Literal") {
          if (typeof val.value === "number" && val.value > 0) {
            context.report({
              node,
              messageId: "useMotionToken",
              data: { prop: name, value: sourceCode.getText(val) },
            });
          } else if (
            typeof val.value === "string" &&
            !val.value.includes("var(") &&
            MOTION_DURATION_VALUE_RE.test(val.value) &&
            !ZERO_DURATION_RE.test(val.value)
          ) {
            context.report({
              node,
              messageId: "useMotionToken",
              data: { prop: name, value: sourceCode.getText(val) },
            });
          }
        } else if (val.type === "TemplateLiteral") {
          const raw = val.quasis.map((q) => q.value.raw).join("");
          if (!raw.includes("var(") && /\b(?:ms|s)\b/.test(raw)) {
            context.report({
              node,
              messageId: "useMotionToken",
              data: { prop: name, value: sourceCode.getText(val) },
            });
          }
        }
      },
    };
  },
};

export const rules = {
  "no-raw-fetch": noRawFetch,
  "no-hardcoded-colors": noHardcodedColors,
  "no-dynamic-client-error-message": noDynamicClientErrorMessage,
  "motion-tokens": motionTokens,
};

const ferryxPlugin = {
  meta: {
    name: "eslint-plugin-ferryx",
    version: "1.0.0",
  },
  rules,
};

export default ferryxPlugin;
