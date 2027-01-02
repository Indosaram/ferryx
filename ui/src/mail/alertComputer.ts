import { createContext } from "react";

import type { AlertComputerSource } from "./mailAlerts";

/** The connected paired computer, if it has mail. */
export const AlertComputerContext = createContext<AlertComputerSource | null>(null);
