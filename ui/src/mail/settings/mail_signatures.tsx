// Copyright 2026 Maho Browser. All rights reserved.

import {useCallback, useEffect, useRef, useState} from 'react';
import { useConfirm } from '../app/components/ui/ConfirmDialog';
import {Plus, Trash2, Edit2, Loader2} from 'lucide-react';
import {Button} from '../common/ui/button';
import {Input} from '../common/ui/input';
import {PaneShell, SectionCard} from './shell';
import {classifyMailSettingsFailure, createMailSettingsContentState, type MailSettingsState} from './mail_settings_state';
import type {PaneDefinition} from './models';
import type {MahoSettingsStore} from './store';

interface Signature {
  id: string;
  account_id?: string;
  name: string;
  content_html: string;
  is_default: boolean;
}

export function MailSignaturesPane({pane, store}: {pane: PaneDefinition; store: MahoSettingsStore}) {
  const confirm = useConfirm();
  const handler = store.getHandler();
  const router = store.getCallbackRouter();
  const mountedRef = useRef(true);
  const [signatures, setSignatures] = useState<Signature[]>([]);
  const [modelState, setModelState] = useState<MailSettingsState<Signature[]>>({status: 'loading'});
  const [editingSig, setEditingSig] = useState<Partial<Signature> | null>(null);
  const [error, setError] = useState('');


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
      const {ok, resultJson} = await handler.mailListSignatures(null);
      if (!mountedRef.current) return;
      if (ok) {
        const next = JSON.parse(resultJson) as Signature[];
        hasLoadedRef.current = true;
        setSignatures(next);
        setModelState(createMailSettingsContentState(next));
      } else {
        setModelState(classifyMailSettingsFailure(resultJson, 'Failed to load signatures'));
      }
    } catch {
      if (!mountedRef.current) return;
      setModelState({status: 'error', message: 'Failed to load signatures'});
    }
  }, [handler]);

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
    if (!editingSig?.name || !editingSig?.content_html) {
      setError('Please fill in both name and content.');
      return;
    }
    const {ok, error: err} = await handler.mailUpsertSignature(JSON.stringify(editingSig));
    if (ok) {
      setEditingSig(null);
      setError('');
      void loadSignatures();
    } else {
      setError(err || 'Failed to save signature');
    }
  };

  const deleteSignature = async (sig: Signature) => {
    if (!(await confirm({title: `Delete the signature "${sig.name}"?`, message: "This can't be undone.", confirmLabel: 'Delete signature', danger: true}))) return;
    const {ok} = await handler.mailDeleteSignature(sig.id);
    if (ok) {
      setError('');
      void loadSignatures();
    } else {
      setError('Failed to delete signature');
    }
  };

  return (
    <PaneShell pane={pane}>
      <div data-mail-settings-state={modelState.status}>
      {modelState.status === 'loading' ? (
        <p className="py-4 text-center text-sm text-muted-foreground"><Loader2 className="mr-2 inline size-4 animate-spin" />Loading signatures...</p>
      ) : modelState.status === 'unavailable' || modelState.status === 'error' ? (
        <div className="flex flex-wrap items-center justify-between gap-3 p-4 text-sm text-muted-foreground"><span>{modelState.message}</span><Button type="button" size="sm" variant="outline" onClick={() => { void loadSignatures(); }}>Retry</Button></div>
      ) : (
        <div className="space-y-6">
          <SectionCard
            title="Email Signatures"
            description="Manage your email signatures."
            action={
              <Button onClick={() => setEditingSig({name: '', content_html: '', is_default: false})}>
                <Plus className="mr-2 size-4" /> Add Signature
              </Button>
            }
          >
            {error && <p className="p-4 text-sm text-destructive">{error}</p>}

            <div className="divide-y divide-border">
              {signatures.map((sig) => (
                <div key={sig.id} className="flex items-center justify-between p-4">
                  <div>
                    <h4 className="font-semibold text-sm">{sig.name} {sig.is_default && <span className="text-xs text-primary font-normal">(Default)</span>}</h4>
                    <div className="mt-1 text-xs text-muted-foreground" dangerouslySetInnerHTML={{__html: sig.content_html}} />
                  </div>
                  <div className="flex gap-2">
                    <Button variant="outline" size="sm" aria-label={`Edit signature ${sig.name}`} onClick={() => setEditingSig(sig)}>
                      <Edit2 className="size-3.5" aria-hidden="true" />
                    </Button>
                    <Button variant="outline" size="sm" aria-label={`Delete signature ${sig.name}`} className="text-destructive hover:bg-destructive/10" onClick={() => deleteSignature(sig)}>
                      <Trash2 className="size-3.5" aria-hidden="true" />
                    </Button>
                  </div>
                </div>
              ))}
              {signatures.length === 0 && (
                <p className="p-4 text-center text-sm text-muted-foreground">No signatures found.</p>
              )}
            </div>
          </SectionCard>

          {editingSig && (
            <SectionCard title={editingSig.id ? 'Edit Signature' : 'New Signature'}>
              <div className="space-y-4 p-4">
                <div className="grid gap-2">
                  <label className="text-xs font-medium">Signature Name</label>
                  <Input value={editingSig.name || ''} onChange={(e) => setEditingSig({...editingSig, name: e.target.value})} placeholder="Standard Signature" />
                </div>
                <div className="grid gap-2">
                  <label className="text-xs font-medium">Signature HTML Content</label>
                  <Input value={editingSig.content_html || ''} onChange={(e) => setEditingSig({...editingSig, content_html: e.target.value})} placeholder="Regards,<br><b>John Doe</b>" />
                </div>
                <div className="flex items-center gap-2">
                  <input type="checkbox" checked={editingSig.is_default || false} onChange={(e) => setEditingSig({...editingSig, is_default: e.target.checked})} id="is-default-sig" className="rounded border-border bg-background" />
                  <label htmlFor="is-default-sig" className="text-xs font-medium select-none pointer-coarse:flex pointer-coarse:min-h-11 pointer-coarse:items-center">Set as default signature</label>
                </div>
                <div className="flex gap-2 justify-end">
                  <Button variant="outline" onClick={() => { setEditingSig(null); setError(''); }}>Cancel</Button>
                  <Button onClick={saveSignature}>Save</Button>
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
