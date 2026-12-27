// Copyright 2026 Maho Browser. All rights reserved.

import {useRef, useState} from 'react';

import {MAIL_ERROR_CODES} from '../../app/mail_errors';
import {getSmartDefaults, hasMailPreset, isLoopbackHost} from './mail_onboarding_config';
import type {MailServerEncryption, ProviderId, ServerConfig} from './mail_onboarding_config';

export type DiscoveredSettings = {
  readonly imap_host: string;
  readonly imap_port: number;
  readonly imap_encryption: MailServerEncryption;
  readonly smtp_host: string;
  readonly smtp_port: number;
  readonly smtp_encryption: MailServerEncryption;
  readonly username: string | null;
  readonly redirected_to: string | null;
};

export type MailDiscovery =
  | ({readonly status: 'found'} & DiscoveredSettings)
  | {readonly status: 'manual'; readonly refused: boolean};

export type CertificateProbeRequest = {
  readonly imap_host: string;
  readonly imap_port: number;
  readonly imap_encryption: MailServerEncryption;
  readonly smtp_host: string;
  readonly smtp_port: number;
  readonly smtp_encryption: MailServerEncryption;
};

export type MailServerFields = {
  readonly imapHost: string;
  readonly imapPortText: string;
  readonly imapEncryption: MailServerEncryption;
  readonly smtpHost: string;
  readonly smtpPortText: string;
  readonly smtpEncryption: MailServerEncryption;
};

type DiscoveryState = {
  readonly domain: string;
  readonly status: 'searching' | 'found' | 'confirmed' | 'manual';
  readonly settings?: DiscoveredSettings;
  readonly refused?: boolean;
};

type CertificateState = {
  readonly key: string;
  readonly status: 'loading' | 'shown' | 'confirmed' | 'failed' | 'changed';
  readonly fingerprint?: string;
};

export function mailServerKey(servers: MailServerFields): string {
  return JSON.stringify([
    servers.imapHost.trim(), servers.imapPortText.trim(), servers.imapEncryption,
    servers.smtpHost.trim(), servers.smtpPortText.trim(), servers.smtpEncryption,
  ]);
}

type Options = {
  readonly email: string;
  readonly provider?: ProviderId | null;
  readonly servers: MailServerFields;
  readonly serverTouched?: boolean;
  readonly probe: (request: CertificateProbeRequest) => Promise<{readonly fingerprint: string}>;
  readonly discover?: (email: string) => Promise<MailDiscovery>;
  /** Fills the server fields; `null` empties them. */
  readonly apply?: (config: ServerConfig | null, username: string | null) => void;
  /** The pin an existing account already stores for these servers. */
  readonly savedPin?: {readonly key: string; readonly fingerprint: string};
};

/**
 * What has to be confirmed before a password may be sent: servers that discovery proposed,
 * and the certificate of a mail server on this device.
 */
export function useMailServerTrust(options: Options) {
  const {email, servers, serverTouched = false, savedPin} = options;
  const [discovery, setDiscovery] = useState<DiscoveryState | null>(null);
  const [certificate, setCertificate] = useState<CertificateState | null>(null);
  const search = useRef(0);
  // A search resolves after later renders, so it fills the fields through the newest `apply`.
  const applyRef = useRef(options.apply);
  applyRef.current = options.apply;
  const domain = email.trim().split('@')[1]?.toLowerCase() ?? '';
  const key = mailServerKey(servers);

  const certificateRequired = isLoopbackHost(servers.imapHost) && isLoopbackHost(servers.smtpHost)
    && servers.imapEncryption !== 'None' && servers.smtpEncryption !== 'None';
  const current = certificate?.key === key ? certificate : null;
  const saved = !current && savedPin?.key === key ? savedPin.fingerprint : undefined;
  const pin = certificateRequired
    ? (current?.status === 'confirmed' ? current.fingerprint : saved)
    : undefined;
  const discoveryBlocks = discovery !== null && (discovery.domain === domain
    ? discovery.status === 'searching' || discovery.status === 'found'
    : !serverTouched);

  const clearDiscovery = () => {
    search.current += 1;
    setDiscovery(null);
  };

  const onEmailBlur = () => {
    if (!email.includes('@') || serverTouched) return;
    if (hasMailPreset(email, options.provider)) {
      clearDiscovery();
      options.apply?.(getSmartDefaults(email, options.provider), null);
      return;
    }
    if (!options.discover || !domain.includes('.') || discovery?.domain === domain) return;
    const attempt = ++search.current;
    options.apply?.(null, null);
    setDiscovery({domain, status: 'searching'});
    void options.discover(email.trim())
      .catch((): MailDiscovery => ({status: 'manual', refused: false}))
      .then((result) => {
        if (attempt !== search.current) return;
        if (result.status !== 'found') {
          setDiscovery({domain, status: 'manual', refused: result.refused});
          return;
        }
        applyRef.current?.({
          imapHost: result.imap_host, imapPort: result.imap_port, imapEncryption: result.imap_encryption,
          smtpHost: result.smtp_host, smtpPort: result.smtp_port, smtpEncryption: result.smtp_encryption,
        }, result.username);
        setDiscovery({domain, status: 'found', settings: result});
      });
  };

  const showCertificate = async () => {
    setCertificate({key, status: 'loading'});
    try {
      const {fingerprint} = await options.probe({
        imap_host: servers.imapHost.trim(),
        imap_port: Number(servers.imapPortText),
        imap_encryption: servers.imapEncryption,
        smtp_host: servers.smtpHost.trim(),
        smtp_port: Number(servers.smtpPortText),
        smtp_encryption: servers.smtpEncryption,
      });
      setCertificate(state => state?.key === key ? {key, status: 'shown', fingerprint} : state);
    } catch {
      setCertificate(state => state?.key === key ? {key, status: 'failed'} : state);
    }
  };

  return {
    pin,
    blocked: discoveryBlocks || (certificateRequired && pin === undefined),
    discovery,
    certificate: certificateRequired ? {status: current?.status ?? (saved ? 'confirmed' : 'idle'), fingerprint: current?.fingerprint ?? saved} : null,
    onEmailBlur,
    showCertificate,
    confirmCertificate: () => setCertificate(state => state?.status === 'shown' ? {...state, status: 'confirmed'} : state),
    confirmDiscovery: () => setDiscovery(state => state?.status === 'found' ? {...state, status: 'confirmed'} : state),
    /** The user typed server settings, so discovery no longer speaks for them. */
    onServersTouched: clearDiscovery,
    /** Withdraws the pin when a failure says the certificate is no longer the confirmed one. */
    noteFailure: (failure: string): boolean => {
      if (!failure.includes(MAIL_ERROR_CODES.certificateChanged)) return false;
      setCertificate({key, status: 'changed'});
      return true;
    },
    reset: () => {
      clearDiscovery();
      setCertificate(null);
    },
  };
}

export type MailServerTrust = ReturnType<typeof useMailServerTrust>;
