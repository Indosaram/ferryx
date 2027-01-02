import { useEffect, useState } from "react";
import { KeyboardController, KeyboardEvents } from "react-native-keyboard-controller";

/** How much of the window the keyboard covers from below, as soon as it starts to move; 0 while it is away. */
export function useKeyboard(): { readonly open: boolean; readonly height: number } {
  const [height, setHeight] = useState<number | null>(() => (KeyboardController.isVisible() ? KeyboardController.state().height : null));
  useEffect(() => {
    const events = [
      KeyboardEvents.addListener("keyboardWillShow", (event) => setHeight(event.height)),
      KeyboardEvents.addListener("keyboardDidShow", (event) => setHeight(event.height)),
      KeyboardEvents.addListener("keyboardWillHide", () => setHeight(null)),
      KeyboardEvents.addListener("keyboardDidHide", () => setHeight(null)),
    ];
    return () => events.forEach((event) => event.remove());
  }, []);
  return { open: height !== null, height: height ?? 0 };
}
