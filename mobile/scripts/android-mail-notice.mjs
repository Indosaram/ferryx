// Scheduled-mail notifications: installs android-templates/MailNoticeBridge.kt beside MainActivity
// and declares its receiver. src-tauri/src/mail/notices_android.rs loads the class over JNI.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";

export const MAIL_NOTICE_TEMPLATE = "android-templates/MailNoticeBridge.kt";
export const MAIL_NOTICE_TARGET = "app/src/main/java/com/ferryx/mobile/MailNoticeBridge.kt";
export const MAIL_NOTICE_PROGUARD = "app/proguard-mail-notice-bridge.pro";
export const MAIL_NOTICE_KEEP_RULE = `-keep class com.ferryx.mobile.MailNoticeBridge {
    public static *;
}
`;
const BOOT_PERMISSION = "android.permission.RECEIVE_BOOT_COMPLETED";
const RECEIVER = `        <receiver android:name=".MailNoticeReceiver" android:exported="false">
            <intent-filter>
                <action android:name="android.intent.action.BOOT_COMPLETED"/>
            </intent-filter>
        </receiver>`;

export function installMailNoticeBridge(mobileRoot, genRoot) {
  const source = readFileSync(path.join(mobileRoot, MAIL_NOTICE_TEMPLATE), "utf8");
  const anchors = [/^package com\.ferryx\.mobile$/m, /\bobject MailNoticeBridge\b/, /\bclass MailNoticeReceiver\b/];
  if (anchors.some(anchor => !anchor.test(source))) throw new Error("android patch anchor missing: MailNoticeBridge template");
  const installed = path.join(genRoot, MAIL_NOTICE_TARGET);
  mkdirSync(path.dirname(installed), { recursive: true });
  writeFileSync(installed, source);
  writeFileSync(path.join(genRoot, MAIL_NOTICE_PROGUARD), MAIL_NOTICE_KEEP_RULE);
  return installed;
}

export function patchManifestMailNotice(source) {
  if (source.includes(".MailNoticeReceiver")) return source;
  if (!/<application\b/.test(source) || !/<\/application>/.test(source)) {
    throw new Error("android patch anchor missing: AndroidManifest application for MailNoticeReceiver");
  }
  return source
    .replace(/<application\b/, `<uses-permission android:name="${BOOT_PERMISSION}"/>\n    <application`)
    .replace(/<\/application>/, `${RECEIVER}\n    </application>`);
}
