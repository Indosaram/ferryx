import { createRef } from "react";
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { Select, SelectContent, SelectItem, SelectValue } from "../ui/select";
import {
  AlertText,
  FieldLabel,
  FieldSelectTrigger,
  MicroButton,
  SettingRow,
  SettingsGroup,
  SettingsHeading,
  SubsectionHeading,
} from "./primitives";

afterEach(() => {
  cleanup();
});

describe("settings compact control primitives", () => {
  it("FieldSelectTrigger renders SelectTrigger with its compact class contract and merges overrides", () => {
    const ref = createRef<HTMLButtonElement>();
    render(
      <Select value="google">
        <FieldSelectTrigger ref={ref} aria-label="Default search engine" className="no-drag w-[220px]">
          <SelectValue />
        </FieldSelectTrigger>
        <SelectContent>
          <SelectItem value="google">Google</SelectItem>
        </SelectContent>
      </Select>,
    );

    const trigger = screen.getByRole("combobox", { name: "Default search engine" });
    expect(trigger).toHaveAttribute("data-slot", "select-trigger");
    expect(trigger).toHaveClass("h-8", "text-[13px]", "no-drag", "w-[220px]");
    expect(trigger).not.toHaveClass("w-[200px]");
    expect(ref.current).toBe(trigger);

    cleanup();

    render(
      <Select value="google">
        <FieldSelectTrigger aria-label="Search engine default width">
          <SelectValue />
        </FieldSelectTrigger>
        <SelectContent>
          <SelectItem value="google">Google</SelectItem>
        </SelectContent>
      </Select>,
    );

    const defaultTrigger = screen.getByRole("combobox", { name: "Search engine default width" });
    expect(defaultTrigger).toHaveClass("h-8", "w-[200px]", "text-[13px]");
    expect(defaultTrigger).not.toHaveClass("h-9");
    expect(defaultTrigger).not.toHaveClass("text-sm");
  });

  it("MicroButton renders a compact sm Button with its class contract and forwards props", () => {
    const ref = createRef<HTMLButtonElement>();
    render(
      <MicroButton ref={ref} type="button" variant="outline" className="gap-1">
        Remove
      </MicroButton>,
    );

    const button = screen.getByRole("button", { name: "Remove" });
    expect(button).toHaveAttribute("data-slot", "button");
    expect(button).toHaveAttribute("type", "button");
    expect(button).toHaveClass("h-7", "px-2.5", "text-[13px]", "gap-1");
    expect(button).not.toHaveClass("h-8");
    expect(button).not.toHaveClass("px-3");
    expect(button).not.toHaveClass("text-xs");
    expect(ref.current).toBe(button);
  });

  it("FieldLabel renders a label with its typography class contract", () => {
    const ref = createRef<HTMLLabelElement>();
    render(
      <FieldLabel ref={ref} htmlFor="account-id" className="block">
        Account id
      </FieldLabel>,
    );

    const label = screen.getByText("Account id");
    expect(label.tagName).toBe("LABEL");
    expect(label).toHaveAttribute("for", "account-id");
    expect(label).toHaveClass("text-[14px]", "font-medium", "text-foreground", "block");
    expect(ref.current).toBe(label);
  });

  it("AlertText renders a role=alert paragraph with destructive classes", () => {
    const ref = createRef<HTMLParagraphElement>();
    render(
      <AlertText ref={ref} data-testid="settings-error" className="mt-1">
        Failed to save
      </AlertText>,
    );

    const alert = screen.getByRole("alert");
    expect(alert.tagName).toBe("P");
    expect(alert).toHaveTextContent("Failed to save");
    expect(alert).toHaveAttribute("data-testid", "settings-error");
    expect(alert).toHaveClass("text-[13px]", "text-destructive", "mt-1");
    expect(ref.current).toBe(alert);
  });

  it("SubsectionHeading renders an h4 with its semibold class contract", () => {
    const ref = createRef<HTMLHeadingElement>();
    render(
      <SubsectionHeading ref={ref} className="mb-2">
        Claude
      </SubsectionHeading>,
    );

    const heading = screen.getByRole("heading", { level: 4, name: "Claude" });
    expect(heading.tagName).toBe("H4");
    expect(heading).toHaveClass("text-[14px]", "font-semibold", "text-foreground", "mb-2");
    expect(ref.current).toBe(heading);
  });

  it("SettingsHeading, SettingsGroup, and SettingRow preserve a monotonic typography hierarchy", () => {
    render(
      <>
        <SettingsHeading icon={<span />} title="General" description="Startup and tab behavior." />
        <SettingsGroup title="Startup" description="Controls launch behavior.">
          <SettingRow label="Show sidebar" description="Keep the project sidebar open.">
            <span>Control</span>
          </SettingRow>
        </SettingsGroup>
      </>,
    );

    expect(screen.getByRole("heading", { level: 2, name: "General" })).toHaveClass("text-[20px]", "font-semibold");
    expect(screen.getByText("Startup and tab behavior.")).toHaveClass("text-[14px]");
    expect(screen.getByRole("heading", { level: 3, name: "Startup" })).toHaveClass("text-[15px]", "font-semibold");
    expect(screen.getByText("Controls launch behavior.")).toHaveClass("text-[13px]");
    expect(screen.getByText("Show sidebar")).toHaveClass("text-[14px]", "font-medium");
    expect(screen.getByText("Keep the project sidebar open.")).toHaveClass("text-[13px]");
  });
});
