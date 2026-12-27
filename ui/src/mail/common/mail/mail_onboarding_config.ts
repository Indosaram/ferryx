// Copyright 2026 Maho Browser. All rights reserved.

import type {MailOnboardingStringKey} from './mail_onboarding_api';

export type SetupStep = 'provider' | 'oauth' | 'credentials' | 'translation' | 'success';
export type OAuthProviderId = 'gmail' | 'outlook';
export type ProviderId =
  | OAuthProviderId
  | 'yahoo'
  | 'icloud'
  | 'fastmail'
  | 'zoho'
  | 'aol'
  | 'gmx'
  | 'yandex'
  | 'naver'
  | 'daum'
  | 'kakao'
  | 'proton'
  | 'other';
export type MailServerEncryption = 'Tls' | 'StartTls' | 'None';

export type ServerConfig = {
  readonly imapHost: string;
  readonly imapPort: number;
  readonly imapEncryption: MailServerEncryption;
  readonly smtpHost: string;
  readonly smtpPort: number;
  readonly smtpEncryption: MailServerEncryption;
};

export type ProviderOption = {
  readonly id: ProviderId;
  readonly nameKey: MailOnboardingStringKey;
  readonly nameFallback: string;
  readonly descriptionKey: MailOnboardingStringKey;
  readonly descriptionFallback: string;
};

export type ProviderSetupGuide = {
  readonly titleKey: MailOnboardingStringKey;
  readonly titleFallback: string;
  readonly steps: readonly (readonly [MailOnboardingStringKey, string])[];
};

/** Proton Mail Bridge's local listener; the same for every address it serves, custom domains included. */
const PROTON_BRIDGE: ServerConfig = {imapHost: '127.0.0.1', imapPort: 1143, imapEncryption: 'StartTls', smtpHost: '127.0.0.1', smtpPort: 1025, smtpEncryption: 'StartTls'};
const PROTON_DOMAINS: readonly string[] = ['proton.me', 'protonmail.com', 'pm.me'];

const SMART_DEFAULTS: Record<string, ServerConfig> = {
  'gmail.com': {imapHost: 'imap.gmail.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.gmail.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'outlook.com': {imapHost: 'outlook.office365.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.office365.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'hotmail.com': {imapHost: 'outlook.office365.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.office365.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'yahoo.com': {imapHost: 'imap.mail.yahoo.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.mail.yahoo.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'icloud.com': {imapHost: 'imap.mail.me.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.mail.me.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'me.com': {imapHost: 'imap.mail.me.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.mail.me.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'fastmail.com': {imapHost: 'imap.fastmail.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.fastmail.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'zoho.com': {imapHost: 'imap.zoho.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.zoho.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'aol.com': {imapHost: 'imap.aol.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.aol.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'gmx.com': {imapHost: 'imap.gmx.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'mail.gmx.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'yandex.com': {imapHost: 'imap.yandex.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.yandex.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'yandex.ru': {imapHost: 'imap.yandex.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.yandex.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'naver.com': {imapHost: 'imap.naver.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.naver.com', smtpPort: 587, smtpEncryption: 'StartTls'},
  'daum.net': {imapHost: 'imap.daum.net', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.daum.net', smtpPort: 465, smtpEncryption: 'Tls'},
  'hanmail.net': {imapHost: 'imap.daum.net', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.daum.net', smtpPort: 465, smtpEncryption: 'Tls'},
  'kakao.com': {imapHost: 'imap.kakao.com', imapPort: 993, imapEncryption: 'Tls', smtpHost: 'smtp.kakao.com', smtpPort: 465, smtpEncryption: 'Tls'},
};

export const PROVIDERS = [
  {id: 'gmail', nameKey: 'onboarding.providerGmail', nameFallback: 'Gmail', descriptionKey: 'onboarding.providerGmailDesc', descriptionFallback: 'Sign in with Google'},
  {id: 'outlook', nameKey: 'onboarding.providerOutlook', nameFallback: 'Outlook', descriptionKey: 'onboarding.providerOutlookDesc', descriptionFallback: 'Sign in with Microsoft'},
  {id: 'yahoo', nameKey: 'onboarding.providerYahoo', nameFallback: 'Yahoo Mail', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'icloud', nameKey: 'onboarding.providerIcloud', nameFallback: 'iCloud Mail', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'fastmail', nameKey: 'onboarding.providerFastmail', nameFallback: 'Fastmail', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'zoho', nameKey: 'onboarding.providerZoho', nameFallback: 'Zoho Mail', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'aol', nameKey: 'onboarding.providerAol', nameFallback: 'AOL', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'gmx', nameKey: 'onboarding.providerGmx', nameFallback: 'GMX', descriptionKey: 'onboarding.providerGmxDesc', descriptionFallback: 'Free email service'},
  {id: 'yandex', nameKey: 'onboarding.providerYandex', nameFallback: 'Yandex', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'naver', nameKey: 'onboarding.providerNaver', nameFallback: 'Naver', descriptionKey: 'onboarding.providerNaverDesc', descriptionFallback: 'Enable IMAP and use an app password'},
  {id: 'daum', nameKey: 'onboarding.providerDaum', nameFallback: 'Daum', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'kakao', nameKey: 'onboarding.providerKakao', nameFallback: 'Kakao', descriptionKey: 'onboarding.providerAppPasswordDesc', descriptionFallback: 'App password required'},
  {id: 'proton', nameKey: 'onboarding.providerProton', nameFallback: 'Proton Mail', descriptionKey: 'onboarding.providerProtonDesc', descriptionFallback: 'Requires Proton Mail Bridge on desktop'},
  {id: 'other', nameKey: 'onboarding.providerOther', nameFallback: 'Other', descriptionKey: 'onboarding.providerOtherDesc', descriptionFallback: 'IMAP/SMTP manual setup'},
] as const satisfies readonly ProviderOption[];

export const PRIMARY_PROVIDER_IDS = ['gmail', 'outlook', 'yahoo', 'icloud', 'other'] as const satisfies readonly ProviderId[];

export const PROVIDER_SETUP_GUIDES: Partial<Record<ProviderId, ProviderSetupGuide>> = {
  naver: {
    titleKey: 'onboarding.naverGuideTitle',
    titleFallback: 'Naver Mail Setup',
    steps: [
      ['onboarding.naverGuideStep1', 'Log in to Naver Mail (mail.naver.com)'],
      ['onboarding.naverGuideStep2', 'Go to Settings → POP3/IMAP'],
      ['onboarding.naverGuideStep3', 'Enable IMAP/SMTP access'],
      ['onboarding.naverGuideStep4', 'Set up 2-step verification in Naver account settings'],
      ['onboarding.naverGuideStep5', 'Generate an app password and use it below'],
    ],
  },
  yahoo: {
    titleKey: 'onboarding.yahooGuideTitle',
    titleFallback: 'Yahoo Mail Setup',
    steps: [
      ['onboarding.yahooGuideStep1', 'Enable 2-step verification in Yahoo account security'],
      ['onboarding.yahooGuideStep2', 'Generate an app password (Account Info → Security → App passwords)'],
      ['onboarding.yahooGuideStep3', 'Use the app password below instead of your regular password'],
    ],
  },
  icloud: {
    titleKey: 'onboarding.icloudGuideTitle',
    titleFallback: 'iCloud Mail Setup',
    steps: [
      ['onboarding.icloudGuideStep1', 'Enable 2-factor authentication for your Apple ID'],
      ['onboarding.icloudGuideStep2', 'Go to appleid.apple.com → Sign-In and Security → App-Specific Passwords'],
      ['onboarding.icloudGuideStep3', 'Generate an app password and use it below'],
    ],
  },
  daum: {
    titleKey: 'onboarding.daumGuideTitle',
    titleFallback: 'Daum Mail Setup',
    steps: [
      ['onboarding.daumGuideStep1', 'Enable IMAP/POP3 in Daum Mail settings'],
      ['onboarding.daumGuideStep2', 'Enable 2-step verification in your Kakao Account'],
      ['onboarding.daumGuideStep3', 'Generate an app password in Kakao Account security settings and use it below'],
    ],
  },
  kakao: {
    titleKey: 'onboarding.kakaoGuideTitle',
    titleFallback: 'Kakao Mail Setup',
    steps: [
      ['onboarding.kakaoGuideStep1', 'Enable IMAP/POP3 in Kakao Mail settings'],
      ['onboarding.kakaoGuideStep2', 'Enable 2-step verification in your Kakao Account'],
      ['onboarding.kakaoGuideStep3', 'Generate an app password in Kakao Account security settings and use it below'],
    ],
  },
  proton: {
    titleKey: 'onboarding.protonGuideTitle',
    titleFallback: 'Proton Mail Bridge Setup',
    steps: [
      ['onboarding.protonGuideStep1', 'Install and sign in to Proton Mail Bridge on this computer'],
      ['onboarding.protonGuideStep2', 'Copy the IMAP/SMTP host, port, and Bridge password from Proton Mail Bridge'],
      ['onboarding.protonGuideStep3', 'Enter those Bridge credentials below (127.0.0.1)'],
    ],
  },
};

function emailDomain(email: string): string | undefined {
  return email.trim().split('@')[1]?.toLowerCase();
}

/** Proton needs Bridge on the same computer, whether picked by name or typed as a Proton address. */
export function isProtonUnsupportedOnPhone(provider: ProviderId | null | undefined, email: string, isPhone: boolean): boolean {
  return isPhone && (provider === 'proton' || PROTON_DOMAINS.includes(emailDomain(email) ?? ''));
}

export function getSmartDefaults(email: string, provider?: ProviderId | null): ServerConfig | null {
  const domain = emailDomain(email);
  if (!domain) return null;
  if (provider === 'proton' || PROTON_DOMAINS.includes(domain)) return PROTON_BRIDGE;

  const defaults = SMART_DEFAULTS[domain];
  if (defaults) return defaults;

  return {
    imapHost: `imap.${domain}`,
    imapPort: 993,
    imapEncryption: 'Tls',
    smtpHost: `smtp.${domain}`,
    smtpPort: 587,
    smtpEncryption: 'StartTls',
  };
}

/** Whether the table above knows the servers; other domains are looked up and confirmed. */
export function hasMailPreset(email: string, provider?: ProviderId | null): boolean {
  const domain = emailDomain(email);
  if (!domain) return false;
  return provider === 'proton' || PROTON_DOMAINS.includes(domain) || Object.prototype.hasOwnProperty.call(SMART_DEFAULTS, domain);
}

/** Mirrors the backend: only these hosts may carry a pinned certificate. */
export function isLoopbackHost(host: string): boolean {
  const name = host.trim().replace(/^\[(.*)\]$/, '$1').toLowerCase();
  return name === 'localhost' || name === '::1' || /^127(\.\d{1,3}){3}$/.test(name);
}

export function isOAuthProvider(provider: ProviderId): provider is OAuthProviderId {
  return provider === 'gmail' || provider === 'outlook';
}

export function isPrimaryProviderId(provider: ProviderId): boolean {
  return PRIMARY_PROVIDER_IDS.some(primaryProvider => primaryProvider === provider);
}

export function isMailServerEncryption(value: string): value is MailServerEncryption {
  return value === 'Tls' || value === 'StartTls' || value === 'None';
}
