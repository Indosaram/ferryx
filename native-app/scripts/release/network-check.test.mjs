import { expect, test } from "bun:test";
import { checkAndroid, checkIos, rulesFile } from "./network-check.mjs";

const SOURCE = `<?xml version="1.0" encoding="utf-8"?>
<!-- <domain-config cleartextTrafficPermitted="true"> in a comment is no rule. -->
<network-security-config>
  <base-config cleartextTrafficPermitted="false">
    <trust-anchors><certificates src="system" /><certificates src="user" /></trust-anchors>
  </base-config>
  <domain-config cleartextTrafficPermitted="true">
    <domain includeSubdomains="false">127.0.0.1</domain>
  </domain-config>
</network-security-config>`;
/** As aapt2 prints it. */
const DUMP = `E: network-security-config (line=4)
    E: base-config (line=5)
      A: cleartextTrafficPermitted="false" (Raw: "false")
        E: trust-anchors (line=6)
            E: certificates (line=6)
              A: src="system" (Raw: "system")
            E: certificates (line=6)
              A: src="user" (Raw: "user")
    E: domain-config (line=8)
      A: cleartextTrafficPermitted="true" (Raw: "true")
        E: domain (line=9)
          A: includeSubdomains="false" (Raw: "false")
            T: '127.0.0.1'
`;
const MANIFEST = `N: android=http://schemas.android.com/apk/res/android (line=2)
  E: manifest (line=2)
    A: package="com.ferryx.mobile" (Raw: "com.ferryx.mobile")
      E: application (line=20)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="com.ferryx.mobile.MainApplication" (Raw: "com.ferryx.mobile.MainApplication")
        A: http://schemas.android.com/apk/res/android:networkSecurityConfig(0x01010527)=@0x7f120002
`;
const RESOURCES = `  type xml id=12 entryCount=2
    resource 0x7f120001 xml/file_paths
      () (file) res/Aa.xml type=XML
    resource 0x7f120002 xml/network_security_config
      () (file) res/lM.xml type=XML
`;

test("the rules in an APK are found under their shortened name and have to be those of the published app", () => {
  expect(rulesFile(MANIFEST, RESOURCES)).toBe("res/lM.xml");
  expect(() => rulesFile(MANIFEST.replace(/.*networkSecurityConfig.*\n/, ""), RESOURCES)).toThrow("names no network security configuration");
  expect(() => rulesFile(MANIFEST, RESOURCES.replace("0x7f120002", "0x7f120003"))).toThrow("has 0 files");
  checkAndroid(DUMP, SOURCE);
  for (const [from, to] of [
    ['cleartextTrafficPermitted="false"', 'cleartextTrafficPermitted="true"'],
    ["'127.0.0.1'", "'10.0.0.1'"],
    ['src="user"', 'src="system"'],
    ["    E: domain-config", "    E: base-config"],
  ]) {
    expect(DUMP).toContain(from);
    expect(() => checkAndroid(DUMP.replace(from, to), SOURCE)).toThrow("not the one of the published app");
  }
});

test("an iOS app reaches computers on the local network without TLS, and nothing else", () => {
  checkIos({ NSAllowsArbitraryLoads: false, NSAllowsLocalNetworking: true });
  for (const ats of [undefined, {}, { NSAllowsLocalNetworking: false }, { NSAllowsLocalNetworking: true, NSAllowsArbitraryLoads: true }, { NSAllowsLocalNetworking: true, NSExceptionDomains: {} }]) {
    expect(() => checkIos(ats)).toThrow("App Transport Security");
  }
});
