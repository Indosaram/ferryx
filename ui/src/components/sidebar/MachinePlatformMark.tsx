import { Laptop, Monitor, Server, Terminal } from "lucide-react";

import { cn } from "../../lib/cn";
import type { HostPlatform } from "../../lib/platform";

export function MachinePlatformMark({ platform, className }: { readonly platform?: HostPlatform | null; readonly className?: string }) {
  const resolved: HostPlatform = platform === "macos" || platform === "windows" || platform === "linux" ? platform : "unknown";
  const Icon = resolved === "macos" ? Laptop : resolved === "windows" ? Monitor : resolved === "linux" ? Terminal : Server;
  return <Icon aria-hidden="true" data-platform={resolved} className={cn("shrink-0", className)} />;
}
