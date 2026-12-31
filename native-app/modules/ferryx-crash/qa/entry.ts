// The entry of a crash QA build only (scripts/release/unsigned.gradle): the app, plus a JavaScript
// error on request of the QA receiver, so that a fatal error of the release bundle can be checked.
import { requireNativeModule } from "expo";

import "../../../index";

type QaEvents = { addListener(name: "onQaCrash", listener: (event: { message: string }) => void): void };

requireNativeModule<QaEvents>("FerryxCrash").addListener("onQaCrash", ({ message }) => {
  setTimeout(() => {
    throw new Error(message);
  }, 0);
});
