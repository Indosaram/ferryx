// Copyright 2026 Maho Browser. All rights reserved.

import {lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState} from 'react';
import {useTranslation} from 'react-i18next';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {Plus, Trash2, Edit2, Loader2} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, createMailSettingsContentState, mailSettingsFailureKey, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';
import {sanitizeEmailHtml} from '../app/utils/sanitizeHtml';
import type {RichTextEditorFlushResult} from '../app/components/compose/RichTextEditor';
const RichTextEditor = lazy(() =>
  import('../app/components/compose/RichTextEditor').then((m) => ({default: m.RichTextEditor})),
);

interface Signature {
  id: string;
  account_id?: string;
  name: string;
  body_html: string;
  body_text?: string;
  is_default: boolean;
}

/** The plain-text alternative the backend stores next to the HTML (`CreateSignatureRequest`). */
export function signatureBodyText(html: string): string {
  const doc = new DOMParser().parseFromString(sanitizeEmailHtml(html), "text/html");
  for (const br of doc.querySelectorAll("br")) br.replaceWith("\n");
  for (const block of doc.querySelectorAll("p, div, li, tr, h1, h2, h3, h4, h5, h6")) block.append("\n");
  return (doc.body.textContent ?? "").replace(/\n{3,}/g, "\n\n").trim();
}

export function MailSignaturesPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const {t} = useTranslation();
  const confirm = useConfirm();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const [signatures, setSignatures] = useState<Signature[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<Signature[]>>({status: 'loading'});
  const [editingSig, setEditingSig] = useState<Partial<Signature> | null>(null);
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const editorFlushRef = useRef<(() => RichTextEditorFlushResult) | null>(null);
  const sanitizedHtmlCacheRef = useRef<Map<string, string>>(new Map());

  const sanitizedSignatures = useMemo(() => {
    const prevCache = sanitizedHtmlCacheRef.current;
    const nextCache = new Map<string, string>();
    const items = signatures.map((sig) => {
      const raw = sig.body_html ?? '';
      let sanitized = prevCache.get(raw);
      if (sanitized === undefined) {
        sanitized = sanitizeEmailHtml(raw);
      }
      nextCache.set(raw, sanitized);
      return {sig, sanitizedHtml: sanitized};
    });
    sanitizedHtmlCacheRef.current = nextCache;
    return items;
  }, [signatures]);

  const editingPreviewHtml = useMemo(
    () => (editingSig?.body_html ? sanitizeEmailHtml(editingSig.body_html) : ''),
    [editingSig?.body_html],
  );


  useEffect(() => {
    // StrictMode mounts, unmounts and mounts again; a ref set false by the first cleanup must come back.
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;

    };
  }, []);

  const hasLoadedRef = useRef(false);

  const loadSignatures = useCallback(async () => {
    // Only the first load replaces the pane with a spinner; later reloads
    // (after edits or change events) refresh in place.
    if (!hasLoadedRef.current) setModelState({status: 'loading'});
    try {
      const {ok, resultJson, error} = await handler.mailListSignatures(null);
      if (!mountedRef.current) return;
      if (ok) {
        const next = JSON.parse(resultJson) as Signature[];
        hasLoadedRef.current = true;
        setSignatures(next);
        setModelState(createMailSettingsContentState(next));
      } else {
        setModelState(classifyMailSettingsFailure(error, t('mailSettings.signatures.loadFailed'), t('mailSettings.common.serviceUnavailable')));
      }
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: t('mailSettings.signatures.loadFailed')});
    }
  }, [handler, t]);

  useEffect(() => {
    void loadSignatures();
  }, [loadSignatures]);

  useEffect(() => {
    const listenerId = router.onMailSignaturesChanged.addListener(() => {
      void loadSignatures();
    });
    return () => {
      router.removeListener(listenerId);
    };
  }, [router, loadSignatures]);

  const saveSignature = async () => {
    if (saving) return;
    const flushed = editorFlushRef.current?.();
    const rawBodyHtml = flushed ? flushed.html : editingSig?.body_html;
    if (!editingSig?.name || !rawBodyHtml) {
      setError(t('mailSettings.signatures.fillRequired'));
      return;
    }
    const bodyHtml = sanitizeEmailHtml(rawBodyHtml);
    const request = {
      ...(editingSig.id ? {id: editingSig.id} : {}),
      account_id: editingSig.account_id ?? null,
      name: editingSig.name,
      body_html: bodyHtml,
      body_text: signatureBodyText(bodyHtml),
      is_default: editingSig.is_default ?? false,
    };
    setSaving(true);
    try {
      const {ok, error: err} = await handler.mailUpsertSignature(JSON.stringify(request));
      if (!mountedRef.current) return;
      if (ok) {
        setEditingSig(null);
        setError('');
        void loadSignatures();
      } else {
        setError(t(mailSettingsFailureKey(err, 'mailSettings.signatures.saveFailed')));
      }
    } catch {
      if (mountedRef.current) setError(t('mailSettings.signatures.saveFailed'));
    } finally {
      if (mountedRef.current) setSaving(false);
    }
  };

  const deleteSignature = async (sig: Signature) => {
    if (!(await confirm({title: t('mailSettings.signatures.deleteConfirmTitle', {name: sig.name}), message: t('mailSettings.rules.cannotUndo'), confirmLabel: t('mailSettings.signatures.deleteSignature'), danger: true}))) return;
    const {ok} = await handler.mailDeleteSignature(sig.id);
    if (ok) {
      setError('');
      void loadSignatures();
    } else {
      setError(t('mailSettings.signatures.deleteFailed'));
    }
  };

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />{t('mailSettings.signatures.loading')}</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground"><span>{modelState.message}</span><Button type="button" size="sm" variant="outline" onClick={() => { void loadSignatures(); }}>{t('mailSettings.common.retry')}</Button></div>
      ) : (
        <div className="space-y-6">
          <SectionCard
            title={t('mailSettings.signatures.title')}
            description={t('mailSettings.signatures.description')}
            action={
              <Button onClick={() => setEditingSig({name: '', body_html: '', is_default: false})}>
                <Plus className="mr-2 size-4" /> {t('mailSettings.signatures.addSignature')}
              </Button>
            }
          >
            {error && <p className="p-4 text-sm text-destructive">{error}</p>}

            <div className="divide-y divide-border">
              {sanitizedSignatures.map(({sig, sanitizedHtml}) => (
                <div key={sig.id} className="flex items-center justify-between p-4">
                  <div>
                    <h4 className="font-semibold text-sm">{sig.name} {sig.is_default && <span className="text-xs text-primary font-normal">{t('mailSettings.signatures.defaultSuffix')}</span>}</h4>
                    <div className="mt-1 text-xs text-muted-foreground" dangerouslySetInnerHTML={{__html: sanitizedHtml}} />
                  </div>
                  <div className="flex gap-2">
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.signatures.editNamed', {name: sig.name})} onClick={() => setEditingSig(sig)}>
                      <Edit2 className="size-3.5" aria-hidden="true" />
                    </Button>
                    <Button variant="outline" size="sm" aria-label={t('mailSettings.signatures.deleteNamed', {name: sig.name})} className="text-destructive hover:bg-destructive/10" onClick={() => deleteSignature(sig)}>
                      <Trash2 className="size-3.5" aria-hidden="true" />
                    </Button>
                  </div>
                </div>
              ))}
              {signatures.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">{t('mailSettings.signatures.empty')}</p>
              )}
            </div>
          </SectionCard>

          {editingSig && (
            <SectionCard title={editingSig.id ? t('mailSettings.signatures.editSignature') : t('mailSettings.signatures.newSignature')}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label htmlFor="signature-name" className="text-xs font-medium">{t('mailSettings.signatures.name')}</label>
                  <Input id="signature-name" value={editingSig.name || ''} onChange={(e) => setEditingSig({...editingSig, name: e.target.value})} placeholder={t('mailSettings.signatures.namePlaceholder')} />
                </div>
                <div className="grid gap-2">
                  <span id="signature-body-label" className="text-xs font-medium">{t('mailSettings.signatures.htmlContent')}</span>
                  {/* The same rich text editor as compose: formatting, links and line breaks, no raw HTML. */}
                  <div role="group" aria-labelledby="signature-body-label" className="rounded-md border border-border bg-background">
                    <Suspense fallback={<div className="min-h-[200px] animate-pulse bg-muted/30" />}>
                      <RichTextEditor
                        key={editingSig.id ?? 'new'}
                        content={editingSig.body_html || ''}
                        onChange={(html) => setEditingSig((current) => current ? {...current, body_html: html} : current)}
                        flushRef={editorFlushRef}
                        placeholder={t('mailSettings.signatures.htmlPlaceholder')}
                        ariaLabel={t('mailSettings.signatures.htmlContent')}
                      />
                    </Suspense>
                  </div>
                </div>
                {editingPreviewHtml ? (
                  <div className="grid gap-2">
                    <span id="signature-preview-label" className="text-xs font-medium">{t('mailSettings.signatures.preview')}</span>
                    <div
                      aria-labelledby="signature-preview-label"
                      className="rounded-md border border-border bg-muted/30 p-3 text-sm"
                      dangerouslySetInnerHTML={{__html: editingPreviewHtml}}
                    />
                  </div>
                ) : null}
                <div className="flex items-center gap-2">
                  <input type="checkbox" checked={editingSig.is_default || false} onChange={(e) => setEditingSig({...editingSig, is_default: e.target.checked})} id="is-default-sig" className="rounded border-border bg-background" />
                  <label htmlFor="is-default-sig" className="text-xs font-medium select-none pointer-coarse:flex pointer-coarse:min-h-11 pointer-coarse:items-center">{t('mailSettings.signatures.setDefault')}</label>
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" disabled={saving} onClick={() => { setEditingSig(null); setError(''); }}>{t('common.cancel')}</Button>
                  <Button disabled={saving || !editingSig.name?.trim() || !editingSig.body_html} onClick={() => { void saveSignature(); }}>
                    {saving ? <Loader2 className="animate-spin" aria-hidden="true" /> : null}
                    {t('common.save')}
                  </Button>
                </div>
              </div>
            </SectionCard>
          )}
        </div>
      )}
      </div>
    </PaneShell>
  );
}
