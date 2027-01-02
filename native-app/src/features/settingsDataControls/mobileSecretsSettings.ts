import { defaultEnglishTranslator, isRecord, type Translator } from "./shared";

export const SECRET_NAME_PATTERN = /^[A-Za-z0-9_.-]{1,200}$/;

export type SecretErrorCode =
  | "USER_CANCELLED"
  | "BIOMETRIC_UNAVAILABLE"
  | "BIOMETRY_LOCKED"
  | "INVALID_SECRET_NAME"
  | "INVALID_SECRET_VALUE"
  | "SECRET_NOT_FOUND"
  | "SECRET_STORE_FAILED";

export interface NativeSecretErrorShape {
  readonly code: SecretErrorCode;
  readonly message?: string;
}

export interface NativeSecretStore {
  listNames(): Promise<readonly string[]>;
  save(name: string, value: string): Promise<void>;
  remove(name: string): Promise<void>;
}

export type MobileSecretsStatus =
  | { readonly kind: "loading" }
  | { readonly kind: "idle" }
  | { readonly kind: "busy"; readonly operation: "saving" | "removing" }
  | {
      readonly kind: "error";
      readonly code: SecretErrorCode;
      readonly message: string;
    };

export interface MobileSecretsState {
  readonly isMobileCompanion: boolean;
  readonly names: readonly string[];
  readonly draftName: string;
  readonly hasValue: boolean;
  readonly pendingDeleteName: string | null;
  readonly status: MobileSecretsStatus;
}

export type MobileSecretsAction =
  | { readonly type: "LOAD_START" }
  | { readonly type: "LOAD_SUCCESS"; readonly names: readonly string[] }
  | { readonly type: "SET_DRAFT_NAME"; readonly value: string }
  | { readonly type: "SET_HAS_VALUE"; readonly hasValue: boolean }
  | { readonly type: "REQUEST_DELETE"; readonly name: string }
  | { readonly type: "CANCEL_DELETE" }
  | { readonly type: "MUTATION_START"; readonly operation: "saving" | "removing" }
  | {
      readonly type: "SAVE_COMPLETE";
      readonly names: readonly string[];
    }
  | {
      readonly type: "REMOVE_COMPLETE";
      readonly names: readonly string[];
    }
  | {
      readonly type: "SET_ERROR";
      readonly code: SecretErrorCode;
      readonly message: string;
    };

const KNOWN_SECRET_ERROR_CODES: ReadonlySet<string> = new Set<SecretErrorCode>([
  "USER_CANCELLED",
  "BIOMETRIC_UNAVAILABLE",
  "BIOMETRY_LOCKED",
  "INVALID_SECRET_NAME",
  "INVALID_SECRET_VALUE",
  "SECRET_NOT_FOUND",
  "SECRET_STORE_FAILED",
]);

function extractSecretErrorCode(error: unknown): SecretErrorCode {
  if (isRecord(error) && typeof error["code"] === "string") {
    const code = error["code"];
    if (KNOWN_SECRET_ERROR_CODES.has(code)) {
      return code as SecretErrorCode;
    }
  }
  return "SECRET_STORE_FAILED";
}

export function mapSecretError(
  error: unknown,
  translator: Translator = defaultEnglishTranslator,
): { readonly code: SecretErrorCode; readonly message: string } {
  const code = extractSecretErrorCode(error);
  // CHECK: Contract notes MobileSecretsSettings.tsx had hardcoded English copy (defect).
  // Korean translations here are inferred placeholders and should be verified against app i18n strings.
  switch (code) {
    case "USER_CANCELLED":
      return { code, message: translator.tr("Cancelled.", "취소되었습니다.") };
    case "BIOMETRIC_UNAVAILABLE":
      return {
        code,
        message: translator.tr(
          "Set up Face ID or fingerprint unlock on this device first.",
          "먼저 이 기기에서 Face ID 또는 지문 잠금 해제를 설정하세요.",
        ),
      };
    case "BIOMETRY_LOCKED":
      return {
        code,
        message: translator.tr(
          "Biometrics are locked. Unlock the device with its passcode, then try again.",
          "생체 인증이 잠겼습니다. 기기 암호로 잠금을 해제한 후 다시 시도하세요.",
        ),
      };
    case "INVALID_SECRET_NAME":
      return {
        code,
        message: translator.tr(
          "Use letters, digits, '_', '.' or '-' for the name.",
          "이름에는 영문자, 숫자, '_', '.' 또는 '-'만 사용하세요.",
        ),
      };
    case "INVALID_SECRET_VALUE":
      return {
        code,
        message: translator.tr(
          "The value is empty or too long.",
          "값이 비어 있거나 너무 깁니다.",
        ),
      };
    case "SECRET_NOT_FOUND":
      return {
        code,
        message: translator.tr(
          "That secret is no longer saved.",
          "해당 시크릿이 더 이상 저장되어 있지 않습니다.",
        ),
      };
    case "SECRET_STORE_FAILED":
      return {
        code,
        message: translator.tr(
          "The secret store failed.",
          "시크릿 저장소 작업에 실패했습니다.",
        ),
      };
  }
}

export function createInitialMobileSecretsState(
  isMobileCompanion: boolean,
): MobileSecretsState {
  return {
    isMobileCompanion,
    names: [],
    draftName: "",
    hasValue: false,
    pendingDeleteName: null,
    status: isMobileCompanion ? { kind: "loading" } : { kind: "idle" },
  };
}

export function canSubmitSecret(state: MobileSecretsState): boolean {
  const busy = state.status.kind === "busy" || state.status.kind === "loading";
  return (
    state.isMobileCompanion &&
    !busy &&
    state.draftName.trim() !== "" &&
    state.hasValue
  );
}

export function isSecretsListEmpty(state: MobileSecretsState): boolean {
  return state.status.kind !== "loading" && state.names.length === 0;
}

export function mobileSecretsReducer(
  state: MobileSecretsState,
  action: MobileSecretsAction,
): MobileSecretsState {
  switch (action.type) {
    case "LOAD_START":
      return {
        ...state,
        status: { kind: "loading" },
      };
    case "LOAD_SUCCESS":
      return {
        ...state,
        names: [...action.names],
        status: { kind: "idle" },
      };
    case "SET_DRAFT_NAME":
      return {
        ...state,
        draftName: action.value,
        status: state.status.kind === "error" ? { kind: "idle" } : state.status,
      };
    case "SET_HAS_VALUE":
      return {
        ...state,
        hasValue: action.hasValue,
        status: state.status.kind === "error" ? { kind: "idle" } : state.status,
      };
    case "REQUEST_DELETE":
      return {
        ...state,
        pendingDeleteName: action.name,
        status: state.status.kind === "error" ? { kind: "idle" } : state.status,
      };
    case "CANCEL_DELETE":
      return {
        ...state,
        pendingDeleteName: null,
      };
    case "MUTATION_START":
      return {
        ...state,
        pendingDeleteName: null,
        status: { kind: "busy", operation: action.operation },
      };
    case "SAVE_COMPLETE":
      return {
        ...state,
        names: [...action.names],
        draftName: "",
        hasValue: false,
        status: { kind: "idle" },
      };
    case "REMOVE_COMPLETE":
      return {
        ...state,
        names: [...action.names],
        pendingDeleteName: null,
        status: { kind: "idle" },
      };
    case "SET_ERROR":
      return {
        ...state,
        pendingDeleteName: null,
        status: {
          kind: "error",
          code: action.code,
          message: action.message,
        },
      };
  }
}

export interface SaveSecretOutcome {
  readonly ok: boolean;
  /** True only when the UI should wipe the uncontrolled password field. */
  readonly shouldWipeValue: boolean;
}

export interface MobileSecretsControllerOptions {
  readonly isMobileCompanion: boolean;
  readonly store: NativeSecretStore;
  readonly translator?: Translator;
  /**
   * CHECK: Contract states max value length is NOT SHOWN (only error copy
   * "The value is empty or too long."). Caller can inject a limit if enforced natively.
   */
  readonly maxValueLength?: number;
}

export class MobileSecretsController {
  private state: MobileSecretsState;
  private readonly store: NativeSecretStore;
  private readonly translator: Translator;
  private readonly maxValueLength: number | undefined;
  private readonly listeners = new Set<(state: MobileSecretsState) => void>();
  private inFlight = false;
  private disposed = false;

  constructor(options: MobileSecretsControllerOptions) {
    this.store = options.store;
    this.translator = options.translator ?? defaultEnglishTranslator;
    this.maxValueLength = options.maxValueLength;
    this.state = createInitialMobileSecretsState(options.isMobileCompanion);
  }

  getState(): MobileSecretsState {
    return this.state;
  }

  subscribe(listener: (state: MobileSecretsState) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  setDraftName(value: string): void {
    this.dispatch({ type: "SET_DRAFT_NAME", value });
  }

  setHasValue(hasValue: boolean): void {
    this.dispatch({ type: "SET_HAS_VALUE", hasValue });
  }

  requestDelete(name: string): void {
    if (this.inFlight || !this.state.isMobileCompanion) {
      return;
    }
    this.dispatch({ type: "REQUEST_DELETE", name });
  }

  cancelDelete(): void {
    this.dispatch({ type: "CANCEL_DELETE" });
  }

  async initialize(): Promise<void> {
    if (!this.state.isMobileCompanion || this.inFlight || this.disposed) {
      return;
    }
    this.inFlight = true;
    this.dispatch({ type: "LOAD_START" });
    try {
      const names = await this.store.listNames();
      if (this.disposed) {
        return;
      }
      this.dispatch({ type: "LOAD_SUCCESS", names });
    } catch (error: unknown) {
      if (this.disposed) {
        return;
      }
      const mapped = mapSecretError(error, this.translator);
      this.dispatch({
        type: "SET_ERROR",
        code: mapped.code,
        message: mapped.message,
      });
    } finally {
      this.inFlight = false;
    }
  }

  async save(rawValue: string): Promise<SaveSecretOutcome> {
    if (!this.state.isMobileCompanion || this.inFlight || this.disposed) {
      return { ok: false, shouldWipeValue: false };
    }

    const name = this.state.draftName.trim();
    // CHECK: Contract lists as a defect that MobileSecretsSettings.tsx wiped the password field
    // before validating name or completing biometrics. We validate first and only return
    // `shouldWipeValue: true` after `store.save` succeeds.
    if (!SECRET_NAME_PATTERN.test(name)) {
      const mapped = mapSecretError(
        { code: "INVALID_SECRET_NAME" },
        this.translator,
      );
      this.dispatch({
        type: "SET_ERROR",
        code: mapped.code,
        message: mapped.message,
      });
      return { ok: false, shouldWipeValue: false };
    }

    if (
      rawValue.length === 0 ||
      (this.maxValueLength !== undefined && rawValue.length > this.maxValueLength)
    ) {
      const mapped = mapSecretError(
        { code: "INVALID_SECRET_VALUE" },
        this.translator,
      );
      this.dispatch({
        type: "SET_ERROR",
        code: mapped.code,
        message: mapped.message,
      });
      return { ok: false, shouldWipeValue: false };
    }

    this.inFlight = true;
    this.dispatch({ type: "MUTATION_START", operation: "saving" });
    try {
      await this.store.save(name, rawValue);
      if (this.disposed) {
        return { ok: true, shouldWipeValue: true };
      }
      // Stay in busy state until refresh completes (fixes early re-enable defect).
      const names = await this.store.listNames();
      if (this.disposed) {
        return { ok: true, shouldWipeValue: true };
      }
      this.dispatch({ type: "SAVE_COMPLETE", names });
      return { ok: true, shouldWipeValue: true };
    } catch (error: unknown) {
      if (this.disposed) {
        return { ok: false, shouldWipeValue: false };
      }
      const mapped = mapSecretError(error, this.translator);
      this.dispatch({
        type: "SET_ERROR",
        code: mapped.code,
        message: mapped.message,
      });
      return { ok: false, shouldWipeValue: false };
    } finally {
      this.inFlight = false;
    }
  }

  async confirmDelete(): Promise<boolean> {
    const targetName = this.state.pendingDeleteName;
    if (
      targetName === null ||
      !this.state.isMobileCompanion ||
      this.inFlight ||
      this.disposed
    ) {
      return false;
    }
    return this.remove(targetName);
  }

  async remove(name: string): Promise<boolean> {
    if (!this.state.isMobileCompanion || this.inFlight || this.disposed) {
      return false;
    }

    this.inFlight = true;
    this.dispatch({ type: "MUTATION_START", operation: "removing" });
    try {
      await this.store.remove(name);
      if (this.disposed) {
        return true;
      }
      // Stay in busy state until refresh completes.
      const names = await this.store.listNames();
      if (this.disposed) {
        return true;
      }
      this.dispatch({ type: "REMOVE_COMPLETE", names });
      return true;
    } catch (error: unknown) {
      if (this.disposed) {
        return false;
      }
      const mapped = mapSecretError(error, this.translator);
      this.dispatch({
        type: "SET_ERROR",
        code: mapped.code,
        message: mapped.message,
      });
      return false;
    } finally {
      this.inFlight = false;
    }
  }

  dispose(): void {
    this.disposed = true;
    this.listeners.clear();
  }

  private dispatch(action: MobileSecretsAction): void {
    const next = mobileSecretsReducer(this.state, action);
    if (next !== this.state) {
      this.state = next;
      for (const listener of this.listeners) {
        try {
          listener(this.state);
        } catch {
          // Isolate listener failures.
        }
      }
    }
  }
}
