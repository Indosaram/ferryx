import { type DependencyList, useEffect, useState } from "react";

/** One value for a message that the screen can do without: null until it is there, and when it cannot be read, which `failed` tells. */
export function useOptional<T>(load: () => Promise<T>, needs: DependencyList): [value: T | null, setValue: (value: T | null) => void, failed: boolean] {
  const [value, setValue] = useState<T | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    let current = true;
    setFailed(false);
    load().then(
      (loaded) => current && setValue(loaded),
      (error: unknown) => {
        console.warn("[mail] a detail of the message was not read", error);
        if (current) setFailed(true);
      },
    );
    return () => {
      current = false;
    };
    // The caller names what the value depends on.
  }, needs);
  return [value, setValue, failed];
}
