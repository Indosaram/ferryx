import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import {
  DockedDecisionShelf,
  decisionShortcutIndex,
  type DecisionShelfItem,
} from "./DockedDecisionShelf";

afterEach(cleanup);

const item = (id: string, label: string): DecisionShelfItem => ({
  id,
  label,
  content: <button type="button" role="radio" aria-checked={false}>{`${label} option`}</button>,
});

describe("DockedDecisionShelf", () => {
  it("pages through decisions, folds on Escape and unfolds on Show", () => {
    render(<DockedDecisionShelf items={[item("a", "Allow command?"), item("b", "Pick a plan")]} />);
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Allow command?");
    fireEvent.click(screen.getByTestId("decision-shelf-next"));
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("2 of 2");
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Pick a plan");

    fireEvent.keyDown(screen.getByRole("radio", { name: "Pick a plan option" }), { key: "Escape" });
    expect(screen.getByTestId("decision-shelf-folded")).toHaveTextContent("2 decisions waiting");
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();

    fireEvent.click(screen.getByTestId("decision-shelf-show"));
    expect(screen.getByRole("radio", { name: "Pick a plan option" })).toHaveFocus();
  });

  it("unfolds again when a decision it has not shown arrives", () => {
    const { rerender } = render(<DockedDecisionShelf items={[item("a", "First")]} />);
    fireEvent.click(screen.getByTestId("decision-shelf-later"));
    expect(screen.getByTestId("decision-shelf-folded")).toHaveTextContent("1 decision waiting");
    rerender(<DockedDecisionShelf items={[item("a", "First")]} />);
    expect(screen.getByTestId("decision-shelf-folded")).toBeInTheDocument();
    rerender(<DockedDecisionShelf items={[item("a", "First"), item("b", "Second")]} />);
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Second");
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("2 of 2");
  });

  it("reads a digit as a pick only outside text fields", () => {
    const onDigit = vi.fn();
    render(
      <div>
        <textarea data-testid="draft" />
        <section data-testid="card" tabIndex={-1} />
      </div>,
    );
    const card = screen.getByTestId("card");
    const listen = (event: KeyboardEvent) => onDigit(decisionShortcutIndex(event, card));
    document.addEventListener("keydown", listen);
    fireEvent.keyDown(screen.getByTestId("draft"), { key: "1" });
    fireEvent.keyDown(card, { key: "2" });
    fireEvent.keyDown(card, { key: "2", metaKey: true });
    document.removeEventListener("keydown", listen);
    expect(onDigit.mock.calls.map(([index]) => index)).toEqual([null, 1, null]);
  });
});
