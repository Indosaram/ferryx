// The mail servers of an account as a form holds them, and as the engine takes them.
import type { ProviderId, ServerConfig } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import type { Wire } from "../data";

export type ServerForm = {
  imapHost: string;
  imapPort: string;
  imapEncryption: Wire.Encryption;
  smtpHost: string;
  smtpPort: string;
  smtpEncryption: Wire.Encryption;
};

export const NO_SERVERS: ServerForm = { imapHost: "", imapPort: "993", imapEncryption: "Tls", smtpHost: "", smtpPort: "587", smtpEncryption: "StartTls" };

export const formOf = (config: ServerConfig | null): ServerForm => (config ? { ...config, imapPort: String(config.imapPort), smtpPort: String(config.smtpPort) } : NO_SERVERS);

export const formOfWire = (servers: Wire.Servers): ServerForm => ({
  imapHost: servers.imap_host,
  imapPort: String(servers.imap_port),
  imapEncryption: servers.imap_encryption,
  smtpHost: servers.smtp_host,
  smtpPort: String(servers.smtp_port),
  smtpEncryption: servers.smtp_encryption,
});

const portOf = (text: string): number => (/^\d+$/.test(text.trim()) ? Number(text) : NaN);

export const wireOf = (form: ServerForm): Wire.Servers => ({
  imap_host: form.imapHost.trim(),
  imap_port: portOf(form.imapPort),
  imap_encryption: form.imapEncryption,
  smtp_host: form.smtpHost.trim(),
  smtp_port: portOf(form.smtpPort),
  smtp_encryption: form.smtpEncryption,
});

/** What keeps these servers from being used at all. */
export function serverProblem(form: ServerForm): "missing" | "badPort" | null {
  if (!form.imapHost.trim() || !form.smtpHost.trim()) return "missing";
  return [form.imapPort, form.smtpPort].map(portOf).every((port) => port >= 1 && port <= 65_535) ? null : "badPort";
}

export const isAddress = (email: string): boolean => /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email.trim());

export type { ProviderId };
