import { useRef, useState } from "react";

import { getSmartDefaults, hasMailPreset, isLoopbackHost, type ProviderId } from "../../../../../ui/src/mail/common/mail/mail_onboarding_config";
import { type MailSource, mailError, type Wire } from "../data";
import { formOf, formOfWire, type ServerForm, wireOf } from "./servers";

type Found = Extract<Wire.Discovery, { status: "found" }>;
type Discovery = { domain: string } & ({ status: "searching" } | { status: "manual"; refused: boolean } | { status: "found" | "confirmed"; settings: Found });
type Certificate = { key: string; fingerprint?: string; status: "reading" | "shown" | "confirmed" | "failed" | "changed" };

const keyOf = (servers: ServerForm) => JSON.stringify(wireOf(servers));
const domainOf = (email: string) => email.trim().split("@")[1]?.toLowerCase() ?? "";

export type ServerTrustOptions = {
  source: MailSource;
  email: string;
  provider?: ProviderId;
  servers: ServerForm;
  /** The person typed server settings. */
  touched: boolean;
  /** Fills the fields with what is known or was found. */
  apply(servers: ServerForm, username: string | null): void;
  /** The certificate that an account already accepts for its servers. */
  saved?: { servers: ServerForm; fingerprint: string };
};

export type ServerTrust = ReturnType<typeof useServerTrust>;

/**
 * What the person has to confirm before a password leaves the phone: servers that were looked up
 * for the address, and the certificate of a mail server on the device itself.
 */
export function useServerTrust(options: ServerTrustOptions) {
  const { source, email, provider, servers, touched, saved } = options;
  const [discovery, setDiscovery] = useState<Discovery | null>(null);
  const [certificate, setCertificate] = useState<Certificate | null>(null);
  const search = useRef(0);
  // A search ends after later renders.
  const apply = useRef(options.apply);
  apply.current = options.apply;
  const domain = domainOf(email);
  const key = keyOf(servers);
  const latestDomain = useRef(domain);
  latestDomain.current = domain;

  const needsCertificate = (isLoopbackHost(servers.imapHost) && servers.imapEncryption !== "None") || (isLoopbackHost(servers.smtpHost) && servers.smtpEncryption !== "None");
  const current = certificate?.key === key ? certificate : null;
  const accepted = !current && saved && keyOf(saved.servers) === key ? saved.fingerprint : undefined;
  const pin = needsCertificate ? (current?.status === "confirmed" ? current.fingerprint : accepted) : undefined;
  const unconfirmed = discovery !== null && (discovery.domain === domain ? discovery.status === "searching" || discovery.status === "found" : !touched);

  function forgetDiscovery() {
    search.current += 1;
    setDiscovery(null);
  }

  async function lookUp() {
    if (!email.includes("@") || touched) return;
    if (hasMailPreset(email, provider)) {
      forgetDiscovery();
      return apply.current(formOf(getSmartDefaults(email, provider)), null);
    }
    if (!domain.includes(".") || discovery?.domain === domain) return;
    const mine = ++search.current;
    apply.current(formOf(null), null);
    setDiscovery({ domain, status: "searching" });
    const found = await source.call("DiscoverMailSettings", email.trim()).catch((): Wire.Discovery => ({ status: "manual", refused: false }));
    if (mine !== search.current) return;
    // The address is of another domain by now, which is looked up when the field is left.
    if (latestDomain.current !== domain) return setDiscovery(null);
    if (found.status === "manual") return setDiscovery({ domain, status: "manual", refused: found.refused });
    apply.current(formOfWire(found), found.username);
    setDiscovery({ domain, status: "found", settings: found });
  }

  async function readCertificate() {
    const settle = (next: Omit<Certificate, "key">) => setCertificate((now) => (now?.key === key ? { key, ...next } : now));
    setCertificate({ key, status: "reading" });
    try {
      settle({ status: "shown", fingerprint: (await source.call("ProbeServerCertificate", wireOf(servers))).fingerprint });
    } catch {
      settle({ status: "failed" });
    }
  }

  return {
    pin,
    blocked: unconfirmed || (needsCertificate && pin === undefined),
    discovery,
    certificate: needsCertificate ? { status: current?.status ?? (accepted ? "confirmed" : "unread"), fingerprint: current?.fingerprint ?? accepted } : null,
    lookUp,
    readCertificate,
    confirmServers: () => setDiscovery((now) => (now?.status === "found" ? { ...now, status: "confirmed" } : now)),
    confirmCertificate: () => setCertificate((now) => (now?.status === "shown" ? { ...now, status: "confirmed" } : now)),
    /** What was looked up no longer speaks for the fields. */
    typed: forgetDiscovery,
    /** True when the failure says that the certificate is another one now, which then has to be confirmed. */
    certificateChanged(error: unknown): boolean {
      if (!needsCertificate) return false;
      const { code, message } = mailError(error);
      // The engine names the reason inside the message of a failed connection.
      if (!`${code} ${message}`.includes("MAIL_CERTIFICATE_CHANGED")) return false;
      setCertificate({ key, status: "changed" });
      return true;
    },
  };
}
