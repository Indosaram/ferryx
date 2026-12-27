// Compiler settings the vendored OpenSSL and SQLCipher builds need when cross-compiling for a phone.
// scripts/tauri.mjs applies them, so local, box and workflow builds share them.
import path from "node:path";

const NDK_HOSTS = { darwin: "darwin-x86_64", linux: "linux-x86_64", win32: "windows-x86_64" };

/** Returns `env` plus the settings for a `tauri ios|android` run; a caller's own value wins. */
export function nativeBuildEnv(env, platform, { host, iosMinimum, androidApi, ndkVersion, exists }) {
  if (platform === "ios") return { IPHONEOS_DEPLOYMENT_TARGET: iosMinimum, ...env };
  if (platform !== "android") return { ...env };
  const sdk = env.ANDROID_HOME ?? env.ANDROID_SDK_ROOT;
  const ndk = env.NDK_HOME ?? (sdk ? path.join(sdk, "ndk", ndkVersion) : undefined);
  // Without an NDK there is nothing to point at; the Tauri CLI reports that itself.
  if (!ndk || !exists(ndk)) return { ...env };
  const bin = path.join(ndk, "toolchains/llvm/prebuilt", NDK_HOSTS[host], "bin");
  const script = host === "win32" ? ".cmd" : "";
  const exe = host === "win32" ? ".exe" : "";
  const pathKey = Object.keys(env).find(key => key.toUpperCase() === "PATH") ?? "PATH";
  return {
    ANDROID_NDK_ROOT: ndk,
    CC_aarch64_linux_android: path.join(bin, `aarch64-linux-android${androidApi}-clang${script}`),
    AR_aarch64_linux_android: path.join(bin, `llvm-ar${exe}`),
    RANLIB_aarch64_linux_android: path.join(bin, `llvm-ranlib${exe}`),
    ...env,
    [pathKey]: [bin, env[pathKey]].filter(Boolean).join(path.delimiter),
  };
}
