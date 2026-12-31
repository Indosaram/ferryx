import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ChatDensityProvider } from "./ChatDensityContext";
import {
  DockedDecisionShelf,
  decisionShortcutIndex,
  type DecisionShelfItem,
} from "./DockedDecisionShelf";
import {
  inboxAskDecisionShelfItem,
  inboxAskToReferencePrompt,
} from "./ReferencePromptCard";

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

  it("stays on the decision being read when others arrive before it or leave", () => {
    const { rerender } = render(<DockedDecisionShelf items={[item("a", "First"), item("b", "Second")]} />);
    fireEvent.click(screen.getByTestId("decision-shelf-next"));
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Second");
    rerender(<DockedDecisionShelf items={[item("c", "New"), item("a", "First"), item("b", "Second")]} />);
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Second");
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("3 of 3");
    rerender(<DockedDecisionShelf items={[item("b", "Second"), item("d", "Later")]} />);
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Second");
    // answered: the one that took its place is shown
    rerender(<DockedDecisionShelf items={[item("d", "Later")]} />);
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Later");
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

  it("renders universal AgentControlOp::Ask cards with option #2 selection and free-text parity", async () => {
    const onSubmit = vi.fn(async () => true);
    const askItem = inboxAskDecisionShelfItem(
      {
        itemId: "inbox-v1:deploy-env",
        sessionId: "sess-1",
        agent: "gemini",
        title: "Deploy target",
        question: "Which environment should we deploy?",
        options: [
          { label: "Dev", description: "Local sandbox" },
          { label: "Staging", description: "Pre-prod cluster" },
          { label: "Prod" },
        ],
        allowFreeText: true,
      },
      { onSubmit },
    );

    render(
      <ChatDensityProvider value="mobile">
        <DockedDecisionShelf items={[askItem]} />
      </ChatDensityProvider>,
    );

    expect(screen.getByTestId("decision-shelf")).toHaveAttribute("data-decision-kind", "question");
    expect(screen.getByText("Which environment should we deploy?")).toBeInTheDocument();
    expect(screen.getByTestId("reference-prompt-custom-input")).toBeInTheDocument();

    const stagingRadio = screen.getByRole("radio", { name: /Staging/ });
    fireEvent.click(stagingRadio);
    expect(stagingRadio).toHaveAttribute("aria-checked", "true");
    fireEvent.click(screen.getByTestId("reference-prompt-submit"));

    await waitFor(() => {
      expect(onSubmit).toHaveBeenCalledWith({
        askId: "inbox-v1:deploy-env",
        optionIndex: 1,
        answer: "Staging",
      });
    });
  });

  it("omits custom free-text input when allowFreeText is false and renders on desktop density", () => {
    const prompt = inboxAskToReferencePrompt({
      itemId: "inbox-v1:strict",
      sessionId: "sess-2",
      question: "Pick strictly",
      options: ["Alpha", "Beta"],
      allowFreeText: false,
    });
    expect(prompt.customOptionIndex).toBeNull();
    expect(prompt.options).toHaveLength(2);

    const askItem = inboxAskDecisionShelfItem(
      {
        itemId: "inbox-v1:strict",
        sessionId: "sess-2",
        question: "Pick strictly",
        options: ["Alpha", "Beta"],
        allowFreeText: false,
      },
      { onSubmit: () => true },
    );
    render(
      <ChatDensityProvider value="desktop">
        <DockedDecisionShelf items={[askItem]} />
      </ChatDensityProvider>,
    );
    expect(screen.queryByTestId("reference-prompt-custom-input")).not.toBeInTheDocument();
    expect(screen.getByRole("radio", { name: /Alpha/ })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: /Beta/ })).toBeInTheDocument();
  });

  it("coexists with OMO cards in the pager and deduplicates duplicate card ids", () => {
    const omoCard = item("omo:ask-1", "OMO plan question");
    const universalAsk = inboxAskDecisionShelfItem(
      {
        itemId: "inbox-v1:universal-1",
        sessionId: "sess-1",
        title: "Universal ask",
        question: "Continue migration?",
        options: ["Yes", "No"],
      },
      { onSubmit: () => true },
    );
    const duplicateUniversal = inboxAskDecisionShelfItem(
      {
        itemId: "inbox-v1:universal-1",
        sessionId: "sess-1",
        title: "Duplicate should be dropped",
        question: "Continue migration?",
        options: ["Yes", "No"],
      },
      { onSubmit: () => true },
    );

    render(<DockedDecisionShelf items={[omoCard, universalAsk, duplicateUniversal]} />);
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("OMO plan question");

    fireEvent.click(screen.getByTestId("decision-shelf-next"));
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("2 of 2");
    expect(screen.getByTestId("decision-shelf-label")).toHaveTextContent("Universal ask");
    expect(screen.getByText("Continue migration?")).toBeInTheDocument();
  });
});
