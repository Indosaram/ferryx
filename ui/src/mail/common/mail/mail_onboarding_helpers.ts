// Copyright 2026 Maho Browser. All rights reserved.

import {parseMailServerPort} from './mail_onboarding_api';
import type {MailServerEncryption} from './mail_onboarding_config';

export type CredentialPorts = {
  readonly imap: number;
  readonly smtp: number;
};

export type CredentialPortParseResult =
  | {readonly ok: true; readonly ports: CredentialPorts}
  | {readonly ok: false};

export type MailCredentialsRequestInput = {
  readonly mode: 'test' | 'add';
  readonly email: string;
  readonly username?: string;
  readonly displayName: string;
  readonly password: string;
  readonly imapHost: string;
  readonly imapPort: number;
  readonly imapEncryption: MailServerEncryption;
  readonly smtpHost: string;
  readonly smtpPort: number;
  readonly smtpEncryption: MailServerEncryption;
  /** Confirmed certificate of a loopback server. */
  readonly tlsPinSha256?: string;
};

export function buildMailCredentialsRequestJson(input: MailCredentialsRequestInput): string {
  const email = input.email.trim();
  const username = input.username?.trim() || email;
  if (input.mode === 'test') {
    return JSON.stringify({
      imap_host: input.imapHost.trim(),
      imap_port: input.imapPort,
      imap_encryption: input.imapEncryption,
      username,
      auth_type: 'password',
      password: input.password,
      tls_pin_sha256: input.tlsPinSha256,
    });
  }

  return JSON.stringify({
    email,
    display_name: input.displayName.trim() || email,
    auth_type: 'password',
    imap_host: input.imapHost.trim(),
    imap_port: input.imapPort,
    imap_encryption: input.imapEncryption,
    smtp_host: input.smtpHost.trim(),
    smtp_port: input.smtpPort,
    smtp_encryption: input.smtpEncryption,
    username,
    password: input.password,
    tls_pin_sha256: input.tlsPinSha256,
  });
}

export function parseMailCredentialPorts(
  imapPortText: string,
  smtpPortText: string,
  includeSmtp: boolean,
): CredentialPortParseResult {
  const imap = parseMailServerPort(imapPortText);
  const smtp = parseMailServerPort(smtpPortText);
  if (!imap.ok || (includeSmtp && !smtp.ok)) return {ok: false};
  return {
    ok: true,
    ports: {
      imap: imap.value,
      smtp: smtp.ok ? smtp.value : 587,
    },
  };
}

export function deriveDisplayNameFromEmail(email: string): string {
  const localPart = email.split('@')[0] ?? '';
  return localPart.charAt(0).toUpperCase() + localPart.slice(1);
}
