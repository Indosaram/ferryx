import { useLayoutEffect, useState, type ReactNode } from "react";
import { MailSourceContext } from "./app/pane_scope";
import { setMailTransport, type MailTransport } from "./shellTransport";

/**
 * Binds the mail UI below to one source's transport for exactly as long as it is mounted. Callers
 * give it `key={source}`, so switching sources rebuilds the view instead of redirecting a live one,
 * and nothing outside this subtree (a paired computer connecting, a token rotating) can change which
 * store a mounted screen writes to.
 */
export function MailSourceProvider({ source, transport, children }: {
  readonly source: string;
  readonly transport: MailTransport;
  readonly children: ReactNode;
}) {
  const [bound, setBound] = useState(false);
  // Child effects run before parent effects, so the children are mounted only once this is bound.
  useLayoutEffect(() => {
    setMailTransport(transport);
    setBound(true);
    return () => setMailTransport(null);
  }, [transport]);
  return <MailSourceContext.Provider value={source}>{bound ? children : null}</MailSourceContext.Provider>;
}
