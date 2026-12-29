import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { SupervisorModelPicker, type PickerHarness } from "./SupervisorModelPicker";

afterEach(cleanup);

const harnesses: readonly PickerHarness[] = [
  {
    id: "omo", label: "omo", logo: "omo", available: true, unavailableReason: null, defaultModel: "a/one", permissionModes: [], images: true,
    models: [{ id: "a/one", name: "a/one", images: true, efforts: ["low", "high"] }, { id: "b/two", name: "b/two", images: true }],
  },
  { id: "codex", label: "Codex", logo: "codex", available: false, unavailableReason: "Codex is not installed", defaultModel: null, models: [], permissionModes: [], images: false },
];

function picker(onSelect = vi.fn()) {
  render(
    <SupervisorModelPicker
      harnesses={harnesses} selectedHarnessId="omo" selectedModelId="a/one" onSelect={onSelect} effort="low"
      onEffortChange={vi.fn()} notice={null} favorites={[]} onToggleFavorite={vi.fn()} mobile={false}
    />,
  );
  return onSelect;
}

it("searches the models of every harness and picks one with the keys", () => {
  const onSelect = picker();
  const search = screen.getByRole("textbox", { name: "Search models" });
  fireEvent.change(search, { target: { value: "two" } });
  fireEvent.keyDown(search, { key: "Enter" });
  expect(onSelect).toHaveBeenCalledWith("omo", "b/two");
});

it("says why a harness cannot run", () => {
  picker();
  fireEvent.click(screen.getByRole("button", { name: "Codex (unavailable)" }));
  expect(screen.getByTestId("chat-harness-unavailable")).toHaveTextContent("Codex is not installed");
});

it("groups models by provider and walks them with the arrows", () => {
  picker();
  expect(screen.getByRole("region", { name: "a" })).toHaveTextContent("one");
  const rows = screen.getAllByTestId("chat-model-row").map((row) => row.querySelector("button")!);
  rows[0]!.focus();
  fireEvent.keyDown(rows[0]!, { key: "ArrowDown" });
  expect(rows[1]).toHaveFocus();
});
