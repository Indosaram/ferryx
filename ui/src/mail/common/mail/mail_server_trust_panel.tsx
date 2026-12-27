// Copyright 2026 Maho Browser. All rights reserved.

import {Button} from '../ui/button';
import type {MailOnboardingStringLookup} from './mail_onboarding_api';
import type {MailServerTrust} from './use_mail_server_trust';

type Props = {
  readonly trust: MailServerTrust;
  readonly copy: MailOnboardingStringLookup;
};

export function MailServerTrustPanel({trust, copy}: Props) {
  const {discovery, certificate} = trust;
  const settings = discovery?.settings;
  return (
    <>
      {discovery?.status === 'searching' && (
        <p role="status" className="text-xs text-muted-foreground">{copy('onboarding.discoverySearching', 'Looking up the server settings...')}</p>
      )}
      {discovery?.status === 'manual' && (
        <p role="status" className="text-xs text-muted-foreground">
          {discovery.refused
            ? copy('onboarding.discoveryRefused', 'This domain answered with an unsafe redirect. Enter the server settings yourself.')
            : copy('onboarding.discoveryNotFound', 'No server settings were found. Enter them yourself.')}
        </p>
      )}
      {settings && (
        <div className="space-y-2 rounded-lg border border-border px-3 py-2 text-xs text-foreground">
          <p className="font-semibold">{copy('onboarding.discoveryTitle', 'Servers found for this address')}</p>
          <p className="break-all">IMAP {settings.imap_host}:{settings.imap_port} ({settings.imap_encryption})</p>
          <p className="break-all">SMTP {settings.smtp_host}:{settings.smtp_port} ({settings.smtp_encryption})</p>
          {settings.redirected_to && (
            <p role="alert" className="text-destructive">{copy('onboarding.discoveryRedirected', 'These settings came from another domain: {{domain}}', {domain: settings.redirected_to})}</p>
          )}
          {discovery.status === 'found' && (
            <Button type="button" variant="outline" size="sm" onClick={trust.confirmDiscovery}>
              {copy('onboarding.discoveryConfirm', 'Use these servers')}
            </Button>
          )}
        </div>
      )}
      {certificate && (
        <div className="space-y-2 rounded-lg border border-border px-3 py-2 text-xs text-foreground">
          <p className="font-semibold">{copy('onboarding.certificateTitle', 'Certificate of the mail server on this computer')}</p>
          <p className="text-muted-foreground">{copy('onboarding.certificateHint', 'Compare the fingerprint with the certificate Proton Mail Bridge shows, then confirm it.')}</p>
          {certificate.status === 'changed' && (
            <p role="alert" className="text-destructive">{copy('onboarding.certificateChanged', 'The certificate changed. Nothing was sent. Check it and confirm the new one.')}</p>
          )}
          {certificate.status === 'failed' && (
            <p role="alert" className="text-destructive">{copy('onboarding.certificateFailed', 'Could not read the certificate. Check that Bridge is running and the ports are right.')}</p>
          )}
          {certificate.fingerprint && <p className="break-all font-mono">SHA-256 {certificate.fingerprint}</p>}
          {certificate.status === 'confirmed' && <p role="status">{copy('onboarding.certificateConfirmed', 'Certificate confirmed.')}</p>}
          <div className="flex gap-2">
            <Button type="button" variant="outline" size="sm" disabled={certificate.status === 'loading'} onClick={() => { void trust.showCertificate(); }}>
              {copy('onboarding.certificateShow', 'Show certificate')}
            </Button>
            {certificate.status === 'shown' && (
              <Button type="button" size="sm" onClick={trust.confirmCertificate}>
                {copy('onboarding.certificateConfirm', 'Trust this certificate')}
              </Button>
            )}
          </div>
        </div>
      )}
    </>
  );
}
