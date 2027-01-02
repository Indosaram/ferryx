import { useState } from "react";

import type { MenuAction } from "../../../ui";
import { useAccounts } from "../data";

/** The account a settings screen is about: the first one until another is chosen. `choices` exist when there are several. */
export function useChosenAccount() {
  const accounts = useAccounts();
  const [chosen, choose] = useState("");
  const list = accounts.value;
  const account = list?.find(({ id }) => id === chosen) ?? list?.[0] ?? null;
  const choices: MenuAction[] | undefined =
    list && list.length > 1 ? list.map(({ id, email }) => ({ label: email, selected: id === account?.id, onSelect: () => choose(id) })) : undefined;
  return { accounts, account, choices };
}
