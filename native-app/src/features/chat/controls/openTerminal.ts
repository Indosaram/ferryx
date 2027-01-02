import { createContext, useContext } from "react";

/** Shows the terminal of the chat's session. The screen that holds both gives it; null where there is none. */
const OpenTerminal = createContext<(() => void) | null>(null);
export const OpenTerminalProvider = OpenTerminal.Provider;
export const useOpenTerminal = () => useContext(OpenTerminal);
