import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import {
  DockedDecisionShelf,
  createApprovalShelfItem,
  createGoalContractShelfItem,
  createQuestionShelfItem,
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

  it("renders approval, question (chips + secret input), and goal contract actions", () => {
    const onApproval = vi.fn();
    const onOption = vi.fn();
    const onSubmitText = vi.fn();
    const onGoal = vi.fn();

    render(
      <DockedDecisionShelf
        items={[
          createApprovalShelfItem("app-1", "Run deploy?", {
            description: "bun run deploy",
            onAction: onApproval,
          }),
          createQuestionShelfItem("q-1", "Enter API token", {
            prompt: "Choose target or paste token",
            options: [{ id: "staging", label: "Staging" }],
            allowText: true,
            secret: true,
            onSelectOption: onOption,
            onSubmitText,
          }),
          createGoalContractShelfItem("gc-1", "Goal revision ready", {
            summary: "Ship unified chat UI",
            isRevision: true,
            revisionNote: "Updated acceptance checks",
            onAction: onGoal,
          }),
        ]}
      />,
    );

    fireEvent.click(screen.getByTestId("decision-approval-accept"));
    fireEvent.click(screen.getByTestId("decision-approval-decline"));
    fireEvent.click(screen.getByTestId("decision-approval-cancel"));
    expect(onApproval.mock.calls.map(([a]) => a)).toEqual(["accept", "decline", "cancel"]);

    fireEvent.click(screen.getByTestId("decision-shelf-next"));
    fireEvent.click(screen.getByTestId("decision-question-option-staging"));
    expect(onOption).toHaveBeenCalledWith("staging");
    const input = screen.getByTestId("decision-question-input");
    expect(input).toHaveAttribute("type", "password");
    fireEvent.change(input, { target: { value: "secret-123" } });
    fireEvent.click(screen.getByTestId("decision-question-submit"));
    expect(onSubmitText).toHaveBeenCalledWith("secret-123");

    fireEvent.click(screen.getByTestId("decision-shelf-next"));
    expect(screen.getByTestId("decision-goal-revision-note")).toHaveTextContent("Updated acceptance checks");
    fireEvent.click(screen.getByTestId("decision-goal-accept-revision"));
    fireEvent.click(screen.getByTestId("decision-goal-reject-revision"));
    expect(onGoal.mock.calls.map(([a]) => a)).toEqual(["accept-revision", "reject-revision"]);
  });

  it("blocks digit shortcuts when typing in composer or during IME composition", () => {
    const onApproval = vi.fn();
    render(
      <div>
        <textarea data-testid="composer" />
        <DockedDecisionShelf
          items={[createApprovalShelfItem("app-1", "Allow write?", { onAction: onApproval })]}
        />
      </div>,
    );

    fireEvent.keyDown(screen.getByTestId("composer"), { key: "1" });
    fireEvent.keyDown(screen.getByTestId("decision-shelf"), { key: "1", keyCode: 229 });
    expect(onApproval).not.toHaveBeenCalled();

    fireEvent.keyDown(screen.getByTestId("decision-shelf"), { key: "2" });
    expect(onApproval).toHaveBeenCalledWith("decline");
  });
});
