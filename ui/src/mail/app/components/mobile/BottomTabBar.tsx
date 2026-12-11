import { Inbox, PenLine, Search, Settings } from "lucide-react";
import i18next from "i18next";
import { useTranslation } from "react-i18next";

import { cn } from "../../lib/utils";

type MobileTab = "inbox" | "search" | "compose" | "settings";

interface BottomTabBarProps {
  activeTab: MobileTab;
  onTabChange: (tab: MobileTab) => void;
  unreadCount?: number;
}

const TAB_ITEMS = [
  { id: "inbox", labelKey: "sidebar.inbox", icon: Inbox },
  { id: "search", labelKey: "common.search", icon: Search },
  { id: "compose", labelKey: "compose.composeTitle", icon: PenLine },
  { id: "settings", labelKey: "sidebar.settings", icon: Settings },
] satisfies Array<{ id: MobileTab; labelKey: string; icon: typeof Inbox }>;

export function formatBadgeCount(count: number) {
  return count > 99 ? "99+" : String(count);
}

export function resolveMailBadgePresentation(count: number) {
  const text = formatBadgeCount(count);
  return {
    text,
    accessibleName: i18next.t("mobile.unreadBadge", { count, text }),
  };
}

export function BottomTabBar({
  activeTab,
  onTabChange,
  unreadCount = 0,
}: BottomTabBarProps) {
  const { t } = useTranslation();
  return (
    <nav
      aria-label={t("mobile.navigation")}
      className="fixed inset-x-0 bottom-0 z-40 border-t border-border bg-background/95 backdrop-blur md:hidden"
      style={{
        paddingBottom: "env(safe-area-inset-bottom)",
        paddingLeft: "env(safe-area-inset-left)",
        paddingRight: "env(safe-area-inset-right)",
      }}
    >
      <div className="grid min-h-14 grid-cols-4">
        {TAB_ITEMS.map((tab) => {
          const Icon = tab.icon;
          const isActive = activeTab === tab.id;
          const showBadge = tab.id === "inbox" && unreadCount > 0;
          const badge = showBadge ? resolveMailBadgePresentation(unreadCount) : null;

          return (
            <button
              key={tab.id}
              type="button"
              aria-current={isActive ? "page" : undefined}
              aria-label={badge?.accessibleName ?? t(tab.labelKey)}
              className={cn(
                "mail-pressable flex min-h-14 w-full flex-col items-center justify-center gap-1 px-2 pt-2 text-[11px] leading-none",
                isActive ? "text-primary" : "text-muted-foreground hover:text-foreground",
              )}
              onClick={() => onTabChange(tab.id)}
            >
              <span className="relative flex h-5 w-5 items-center justify-center">
                <Icon className="h-5 w-5" strokeWidth={2} />
                {showBadge ? (
                  <span className="absolute -right-3 -top-1 inline-flex min-w-4 items-center justify-center rounded-full bg-destructive px-1 text-[10px] font-semibold text-destructive-foreground">
                    {badge?.text}
                  </span>
                ) : null}
              </span>
              <span>{t(tab.labelKey)}</span>
            </button>
          );
        })}
      </div>
    </nav>
  );
}
