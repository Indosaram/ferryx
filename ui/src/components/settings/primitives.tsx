import {
  forwardRef,
  type ComponentPropsWithoutRef,
  type ElementRef,
  type HTMLAttributes,
  type LabelHTMLAttributes,
  type ReactNode,
} from "react";

import { cn } from "../../lib/cn";
import { Button, type ButtonProps } from "../ui/button";
import { SelectTrigger } from "../ui/select";

export function SettingsHeading({
  icon,
  title,
  description,
}: {
  icon: ReactNode;
  title: string;
  description: string;
}) {
  return (
    <header className="mb-7">
      <div className="mb-2 flex items-center gap-2.5">
        <span className="flex size-8 shrink-0 items-center justify-center rounded-lg bg-panel text-muted-foreground [&>svg]:size-[18px]">
          {icon}
        </span>
        <h2 className="text-[20px] font-semibold leading-7 tracking-[-0.015em] text-foreground">{title}</h2>
      </div>
      <p className="max-w-[600px] text-[14px] leading-[21px] text-muted-foreground">{description}</p>
    </header>
  );
}

export function SettingsGroup({
  title,
  action,
  description,
  bare,
  children,
}: {
  title: string;
  action?: ReactNode;
  description?: string;
  /** Renders children without the card chrome for surfaces that style their own shell. */
  bare?: boolean;
  children: ReactNode;
}) {
  return (
    <div className="settings-card-group mb-8">
      <div className="mb-2.5 flex items-end justify-between gap-3 px-1">
        <div className="min-w-0">
          <h3 className="text-[15px] font-semibold leading-5 tracking-[-0.01em] text-foreground">{title}</h3>
          {description ? (
            <p className="mt-1 text-[13px] leading-[18px] text-muted-foreground">{description}</p>
          ) : null}
        </div>
        {action ? <div className="flex shrink-0 items-center gap-2">{action}</div> : null}
      </div>
      {bare ? (
        children
      ) : (
        <div className="settings-card rounded-[10px] border border-border bg-panel">
          {children}
        </div>
      )}
    </div>
  );
}

export function SettingRow({
  label,
  title,
  description,
  children,
}: {
  label?: string;
  title?: string;
  description?: ReactNode;
  children: ReactNode;
}) {
  const heading = label ?? title ?? "";
  return (
    <div className="flex items-center justify-between gap-6 border-b border-border/50 px-4 py-3.5 first:rounded-t-[9px] last:rounded-b-[9px] last:border-b-0 min-h-[56px]">
      <div className="min-w-0 max-w-[540px]">
        <div className="text-[14px] font-medium leading-5 text-foreground">{heading}</div>
        {description ? (
          <div className="mt-0.5 text-[13px] leading-[19px] text-muted-foreground">{description}</div>
        ) : null}
      </div>
      <div className="shrink-0">{children}</div>
    </div>
  );
}

/** One labeled field inside a settings card: a 14px label, the control, then 13px helper text. */
export function SettingField({
  label,
  htmlFor,
  description,
  children,
}: {
  label: ReactNode;
  htmlFor?: string;
  description?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="border-b border-border/50 px-4 py-3.5 first:rounded-t-[9px] last:rounded-b-[9px] last:border-b-0">
      <label htmlFor={htmlFor} className="mb-1.5 block text-[14px] font-medium leading-5 text-foreground">
        {label}
      </label>
      {children}
      {description ? (
        <p className="mt-1.5 text-[13px] leading-[19px] text-muted-foreground">{description}</p>
      ) : null}
    </div>
  );
}

export const FieldSelectTrigger = forwardRef<
  ElementRef<typeof SelectTrigger>,
  ComponentPropsWithoutRef<typeof SelectTrigger>
>(({ className, ...props }, ref) => (
  <SelectTrigger
    ref={ref}
    className={cn("h-8 w-[200px] text-[13px]", className)}
    {...props}
  />
));
FieldSelectTrigger.displayName = "FieldSelectTrigger";

export const MicroButton = forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, size = "sm", ...props }, ref) => (
    <Button
      ref={ref}
      size={size}
      className={cn("h-7 px-2.5 text-[13px]", className)}
      {...props}
    />
  ),
);
MicroButton.displayName = "MicroButton";

export const FieldLabel = forwardRef<
  HTMLLabelElement,
  LabelHTMLAttributes<HTMLLabelElement>
>(({ className, ...props }, ref) => (
  <label
    ref={ref}
    className={cn("text-[14px] font-medium text-foreground", className)}
    {...props}
  />
));
FieldLabel.displayName = "FieldLabel";

export const AlertText = forwardRef<
  HTMLParagraphElement,
  HTMLAttributes<HTMLParagraphElement>
>(({ className, role = "alert", ...props }, ref) => (
  <p
    ref={ref}
    role={role}
    className={cn("text-[13px] text-destructive", className)}
    {...props}
  />
));
AlertText.displayName = "AlertText";

export const SubsectionHeading = forwardRef<
  HTMLHeadingElement,
  HTMLAttributes<HTMLHeadingElement>
>(({ className, ...props }, ref) => (
  <h4
    ref={ref}
    className={cn("text-[14px] font-semibold text-foreground", className)}
    {...props}
  />
));
SubsectionHeading.displayName = "SubsectionHeading";
