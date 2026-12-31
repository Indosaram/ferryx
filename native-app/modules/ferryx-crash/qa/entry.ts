// The entry of a crash QA build only (scripts/release/unsigned.gradle): the app, plus a JavaScript
// error on request of the QA receiver, so that a fatal error of the release bundle can be checked.
import { requireNativeModule, type NativeModule } from "expo";

import "../../../index";

type QaEvents = { onQaCrash: (event: { message: string }) => void };

requireNativeModule<NativeModule<QaEvents>>("FerryxCrash").addListener("onQaCrash", ({ message }) => {
  setTimeout(() => {
    throw new Error(message);
  }, 0);
});
