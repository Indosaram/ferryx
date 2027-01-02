import { type DependencyList, useEffect, useState } from "react";

/** One value for a message that the screen can do without: null until it is there, and when it cannot be read. */
export function useOptional<T>(load: () => Promise<T>, needs: DependencyList): [T | null, (value: T | null) => void] {
  const [value, setValue] = useState<T | null>(null);
  useEffect(() => {
    let current = true;
    load().then(
      (loaded) => current && setValue(loaded),
      (error: unknown) => console.warn("[mail] a detail of the message was not read", error),
    );
    return () => {
      current = false;
    };
    // The caller names what the value depends on.
  }, needs);
  return [value, setValue];
}
