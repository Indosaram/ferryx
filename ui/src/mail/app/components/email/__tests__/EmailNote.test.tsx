import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../../api", () => ({
  getEmailNote: vi.fn(),
  setEmailNote: vi.fn(),
}));

import * as api from "../../../api";
import { EmailNote } from "../EmailNote";

describe("EmailNote", () => {
  beforeEach(() => {
    vi.mocked(api.getEmailNote).mockReset();
    vi.mocked(api.setEmailNote).mockReset();
  });

  it("shows a stored note and saves an edit on blur", async () => {
    vi.mocked(api.getEmailNote).mockResolvedValue({ body: "call back", updated_at: "2026-12-03T00:00:00Z" });
    vi.mocked(api.setEmailNote).mockResolvedValue({ body: "call back Tuesday", updated_at: "2026-12-03T00:01:00Z" });
    render(<EmailNote emailId="e1" />);
    const note = await screen.findByRole("textbox", { name: "Private note" });
    expect(note).toHaveValue("call back");
    fireEvent.change(note, { target: { value: "call back Tuesday" } });
    fireEvent.blur(note);
    await waitFor(() => expect(api.setEmailNote).toHaveBeenCalledWith("e1", "call back Tuesday"));
  });

  it("offers a note on a message without one and does not save an unchanged blank note", async () => {
    vi.mocked(api.getEmailNote).mockResolvedValue(null);
    render(<EmailNote emailId="e2" />);
    fireEvent.click(await screen.findByRole("button", { name: "Add note" }));
    fireEvent.blur(screen.getByRole("textbox", { name: "Private note" }));
    expect(api.setEmailNote).not.toHaveBeenCalled();
  });

  it("reports a note that did not save", async () => {
    vi.mocked(api.getEmailNote).mockResolvedValue({ body: "a", updated_at: "x" });
    vi.mocked(api.setEmailNote).mockRejectedValue(new Error("store locked"));
    render(<EmailNote emailId="e3" />);
    const note = await screen.findByRole("textbox", { name: "Private note" });
    fireEvent.change(note, { target: { value: "b" } });
    fireEvent.blur(note);
    const alert = await screen.findByRole("alert");
    expect(alert.firstElementChild).toHaveTextContent("The note was not saved");
    expect(alert.firstElementChild).not.toHaveTextContent("store locked");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("store locked");
  });
});
