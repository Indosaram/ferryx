import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { PhoneHomeHeader } from "./PhoneHomeHeader";

afterEach(cleanup);

describe("PhoneHomeHeader", () => {
  it("shows the destination title with its actions beside it", () => {
    render(<PhoneHomeHeader title="Supervisor" trailing={<button type="button">Account</button>} />);
    expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent(/^Supervisor$/);
    expect(screen.getByRole("button", { name: "Account" })).toBeInTheDocument();
  });
});
