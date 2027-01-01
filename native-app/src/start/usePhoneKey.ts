import { useEffect } from "react";
import { AppState } from "react-native";

import type { Phone } from "./startPhone";

const FIRST_MS = 5_000;
const LONGEST_MS = 60_000;

/** Until connections can use the phone's key, looks for it again: after a while, and when the app comes back. */
export function usePhoneKey(phone: Phone | null): void {
  useEffect(() => {
    const data = phone?.data;
    if (!data || data.attachIdentity() === "ready") return;
    let wait = FIRST_MS;
    let over = false;
    let timer: ReturnType<typeof setTimeout>;
    const later = () => {
      clearTimeout(timer);
      timer = setTimeout(() => void look(), wait);
      wait = Math.min(LONGEST_MS, wait * 2);
    };
    const look = async () => {
      if (over) return;
      if (AppState.currentState !== "background") await data.retryIdentity();
      if (data.attachIdentity() === "ready") stop();
      if (!over) later();
    };
    const subscription = AppState.addEventListener("change", (state) => void (state === "active" && look()));
    const stop = () => {
      over = true;
      clearTimeout(timer);
      subscription.remove();
    };
    later();
    return stop;
  }, [phone]);
}
