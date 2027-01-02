import config from "./app.config";

const env = process.env;
beforeEach(() => {
  process.env = { ...env };
  delete process.env.FERRYX_APP_VARIANT;
  delete process.env.FERRYX_ANDROID_VERSION_CODE;
  delete process.env.FERRYX_APP_ID_SUFFIX;
  delete process.env.FERRYX_IOS_BUILD_NUMBER;
});
afterAll(() => {
  process.env = env;
});

test("a build without a variant gets the development id", () => {
  expect(config().ios?.bundleIdentifier).toBe("com.ferryx.mobile.next");
  expect(config().android?.package).toBe("com.ferryx.mobile.next");
});

test("the release variant keeps the id of the published app", () => {
  process.env.FERRYX_APP_VARIANT = "release";
  expect(config().ios?.bundleIdentifier).toBe("com.ferryx.mobile");
  expect(config().android?.package).toBe("com.ferryx.mobile");
});

test("the iPhone's camera is for scanning codes, Android's stays closed, and nothing records sound", () => {
  const { ios, android } = config();
  expect(android?.permissions).not.toContain("android.permission.CAMERA");
  expect(android?.blockedPermissions).toContain("android.permission.CAMERA");
  expect(android?.blockedPermissions).toContain("android.permission.RECORD_AUDIO");
  expect(ios?.infoPlist?.NSCameraUsageDescription).toMatch(/scan/);
  expect(ios?.infoPlist?.NSFaceIDUsageDescription).toMatch(/vault/);
});

test("the camera plugin leaves both texts in the Info.plist; iOS ends an app that asks without one", async () => {
  const app = config();
  const [, options] = app.plugins?.find((plugin) => plugin[0] === "expo-camera") as [string, object];
  const camera = jest.requireActual("expo-camera/app.plugin.js");
  const { mods } = (camera.default ?? camera)({ ...app }, options);
  const { modResults } = await mods.ios.infoPlist({ ...app, modRequest: {}, modResults: { ...app.ios?.infoPlist } });
  expect(modResults).toMatchObject({
    NSCameraUsageDescription: expect.stringMatching(/scan/),
    NSMicrophoneUsageDescription: expect.stringMatching(/does not record/),
  });
});

test("only the internal build has the screens for its developers", () => {
  expect(config().extra?.internal).toBe(true);
  process.env.FERRYX_APP_VARIANT = "release";
  expect(config().extra?.internal).toBe(false);
});

test("an unknown variant is refused", () => {
  process.env.FERRYX_APP_VARIANT = "relase";
  expect(config).toThrow("FERRYX_APP_VARIANT");
});

test("the version code is above every 1.x build and can be set", () => {
  expect(config().android?.versionCode).toBeGreaterThan(1_999_999);
  process.env.FERRYX_ANDROID_VERSION_CODE = "2000123";
  expect(config().android?.versionCode).toBe(2_000_123);
  process.env.FERRYX_ANDROID_VERSION_CODE = "12a";
  expect(config).toThrow("FERRYX_ANDROID_VERSION_CODE");
});

test("a suffix gives a development build its own id, and only a development build", () => {
  process.env.FERRYX_APP_ID_SUFFIX = "rel";
  expect(config().android?.package).toBe("com.ferryx.mobile.next.rel");
  expect(config().ios?.bundleIdentifier).toBe("com.ferryx.mobile.next.rel");
  process.env.FERRYX_APP_VARIANT = "release";
  expect(config).toThrow("FERRYX_APP_ID_SUFFIX");
});

test("computers on the local network are the only exception to TLS on iOS", () => {
  expect(config().ios?.infoPlist?.NSAppTransportSecurity).toEqual({ NSAllowsLocalNetworking: true });
});

test("the iOS build number can be set", () => {
  process.env.FERRYX_IOS_BUILD_NUMBER = "2000007";
  expect(config().ios?.buildNumber).toBe("2000007");
});
