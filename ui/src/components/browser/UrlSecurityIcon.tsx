// The address bar's connection marker, shared by the classic toolbar and the Maho contents header.
// Schemes other than http(s) (about:, file:, data:) get no marker: no connection to describe.

import { Lock, LockOpen, TriangleAlert } from "lucide-react";

import { useCertificateOverridden } from "../../lib/browserCertificateOverrides";

type UrlSecurity = { label: string; Icon: typeof Lock };

/** The connection state of `url` in tab `browserId`, or null when it names no connection. */
export function useUrlSecurity(url: string, browserId: string | undefined): UrlSecurity | null {
  const overridden = useCertificateOverridden(browserId);
  if (url.startsWith("https://")) {
    return overridden
      ? { label: "Not secure (certificate error)", Icon: TriangleAlert }
      : { label: "Secure connection", Icon: Lock };
  }
  return url.startsWith("http://") ? { label: "Not secure", Icon: LockOpen } : null;
}

export function UrlSecurityIcon({ url, browserId, className }: { url: string; browserId: string | undefined; className?: string }) {
  const security = useUrlSecurity(url, browserId);
  if (!security) return null;
  const { label, Icon } = security;
  return (
    <span role="img" aria-label={label} title={label} className="inline-flex shrink-0">
      <Icon aria-hidden="true" className={className} />
    </span>
  );
}
