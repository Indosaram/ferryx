import { render } from "@testing-library/react-native";
import type { ReactNode } from "react";

import type { MenuAction } from "./menuTypes";
import { Row } from "./Row";

const mockMenu = jest.fn<ReactNode, [{ children: (open: (() => void) | null) => ReactNode }]>(({ children }) => children(null));

jest.mock("./Menu", () => ({
  Menu: (props: { children: (open: (() => void) | null) => ReactNode }) => mockMenu(props),
}));

jest.mock("./Text", () => ({
  Text: ({ children }: { children?: ReactNode }) => children ?? null,
}));

jest.mock("./Touch", () => ({
  Touch: ({ children }: { children?: ReactNode }) => children ?? null,
}));

beforeEach(() => {
  mockMenu.mockClear();
});

it("does not wrap a disabled choices row in Menu", async () => {
  const choices: readonly MenuAction[] = [];
  await render(<Row title="Agent" choices={choices} disabled />);
  expect(mockMenu).not.toHaveBeenCalled();

  await render(<Row title="Agent" choices={choices} />);
  expect(mockMenu).toHaveBeenCalledTimes(1);
});
