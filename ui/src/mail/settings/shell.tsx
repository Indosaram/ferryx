// Pane chrome the Mail settings panes share. Ported from Maho `maho_settings/react/domain_panes.tsx`
// (`Project-Maho/maho-browser@c2830251`): only the parts the Mail panes render.

import React, {useEffect, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';

import {Select, SelectContent, SelectItem, SelectTrigger, SelectValue} from '../common/ui/select';
import {Switch} from '../common/ui/switch';
import {cn} from '../common/lib/utils';
import type {PaneDefinition} from './models';

const SETTING_ROW_CLASS =
    'grid gap-4 border-t border-border px-4 py-4 sm:grid-cols-[minmax(0,1fr)_minmax(270px,344px)] sm:px-6 sm:items-start';
const SETTING_COPY_CLASS = 'min-w-0';
const SETTING_TITLE_CLASS = 'text-sm font-medium text-foreground';
const SETTING_DESCRIPTION_CLASS = 'mt-1 text-xs leading-5 text-muted-foreground';
const SETTING_CONTROL_CLASS = 'flex w-full items-center justify-start gap-2 sm:justify-end';
const SELECT_SHELL_CLASS = 'w-full min-w-0';
const SELECT_TRIGGER_CLASS = 'bg-background/70';

function useMountedRef(): React.MutableRefObject<boolean> {
  const mountedRef = useRef(true);

  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  return mountedRef;
}

interface PaneShellProps {
  pane: PaneDefinition;
  children: React.ReactNode;
}

export function PaneShell({pane, children}: PaneShellProps) {
  return (
    <section
      className="mx-auto w-full max-w-3xl px-4 py-6 sm:px-6 sm:py-8"
      data-pane={pane.key}
      id={`section-${pane.key}`}
    >
      <div className="mb-6 flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h2 className="text-2xl font-semibold tracking-tight">{pane.title}</h2>
      </div>
      {children}
    </section>
  );
}

interface SectionCardProps {
  title: string;
  description?: string;
  action?: React.ReactNode;
  children: React.ReactNode;
  className?: string;
  padded?: boolean;
  headerBanner?: React.ReactNode;
}

export function SectionCard({title, description, action, children, className, padded, headerBanner}: SectionCardProps) {
  return (
    <div className={cn("space-y-3", className)}>
      <div className="flex flex-wrap items-start justify-between gap-4 px-1">
        <div className="space-y-1">
          <h3 className="text-base font-semibold tracking-tight">{title}</h3>
          {description ? <p className="text-sm text-muted-foreground">{description}</p> : null}
        </div>
        {action || null}
      </div>
      {(headerBanner || children) ? (
        <div className="overflow-hidden rounded-xl border border-border/60 bg-card/60">
          {headerBanner || null}
          <div className={cn(padded ? "p-6" : "[&>section:first-child]:border-t-0")}>
            {children}
          </div>
        </div>
      ) : null}
    </div>
  );
}

export function Toggle(
    {ariaDescribedBy, disabled, enabled, label, onToggle}: {
      ariaDescribedBy?: string;
      disabled?: boolean;
      enabled: boolean;
      label: string;
      onToggle: (nextEnabled: boolean) => Promise<void> | void;
    }) {
  const {t} = useTranslation();
  const [isBusy, setIsBusy] = useState(false);
  const mountedRef = useMountedRef();

  return (
    <div className="flex items-center space-x-2">
      <Switch
        checked={enabled}
        disabled={disabled || isBusy}
        aria-label={label}
        aria-describedby={ariaDescribedBy}
        onCheckedChange={async (checked) => {
          if (isBusy) return;
          if (mountedRef.current) {
            setIsBusy(true);
          }
          try {
            await onToggle(checked);
          } finally {
            if (mountedRef.current) {
              setIsBusy(false);
            }
          }
        }}
      />
      <span className="text-sm text-muted-foreground">{enabled ? t('mailSettings.common.on') : t('mailSettings.common.off')}</span>
    </div>
  );
}

export function ManagedSettingRow(
    {children, className, controlClassName, description, title}: {
      children?: React.ReactNode;
      className?: string;
      controlClassName?: string;
      description: React.ReactNode;
      title: string;
    }) {
  return (
    <section className={cn(SETTING_ROW_CLASS, className)}>
      <div className={SETTING_COPY_CLASS}>
        <h4 className={SETTING_TITLE_CLASS}>{title}</h4>
        <p className={SETTING_DESCRIPTION_CLASS}>{description}</p>
      </div>
      <div className={cn(SETTING_CONTROL_CLASS, controlClassName)}>{children}</div>
    </section>
  );
}

export function AiMailReadConsentSetting(
    {allowed, onSave}: {
      allowed: boolean;
      onSave: (allowed: boolean) => Promise<boolean>;
    }) {
  const {t} = useTranslation();
  const descriptionId = 'ai-mail-read-consent-description';
  const [displayedAllowed, setDisplayedAllowed] = useState(allowed);
  const [saveError, setSaveError] = useState<string | null>(null);

  useEffect(() => {
    setDisplayedAllowed(allowed);
  }, [allowed]);

  return (
    <ManagedSettingRow
      description={
        <span id={descriptionId}>
          {t('mailSettings.aiRead.description')}
        </span>
      }
      title={t('mailSettings.aiRead.title')}>
      <div className="flex flex-col items-end gap-2">
        <Toggle
          ariaDescribedBy={descriptionId}
          enabled={displayedAllowed}
          label={t('mailSettings.aiRead.title')}
          onToggle={async nextAllowed => {
            setSaveError(null);
            setDisplayedAllowed(nextAllowed);
            const saved = await onSave(nextAllowed);
            if (!saved) {
              setDisplayedAllowed(allowed);
              setSaveError(t('mailSettings.aiRead.saveError'));
            }
          }}
        />
        {saveError ? (
          <p className="max-w-72 text-right text-xs text-destructive" role="alert">
            {saveError}
          </p>
        ) : null}
      </div>
    </ManagedSettingRow>
  );
}

export function SelectShell<T extends string>(
    {ariaLabel, onChange, options, value}: {
      ariaLabel: string;
      onChange: (value: T) => void;
      options: Array<{label: string; value: T; disabled?: boolean; description?: string}>;
      value: T;
    }) {
  const unknownValue = value !== '' && !options.some(option => option.value === value);

  return (
    <div className={SELECT_SHELL_CLASS}>
      <Select value={value} onValueChange={nextValue => onChange(nextValue as T)}>
        <SelectTrigger aria-label={ariaLabel} className={SELECT_TRIGGER_CLASS}>
          <SelectValue placeholder={ariaLabel}>
            {unknownValue ? value : undefined}
          </SelectValue>
        </SelectTrigger>
        <SelectContent>
          {options.map(option => (
            <SelectItem key={option.value} value={option.value} disabled={option.disabled}>
              <div className="flex flex-col text-left">
                <span className="font-medium">{option.label}</span>
                {option.description && (
                  <span className="text-xs text-muted-foreground">{option.description}</span>
                )}
              </div>
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </div>
  );
}
