import { useTranslation } from "react-i18next";
import { inkOn } from "../../account_display";
import { getInitials } from "./utils";

export interface AvatarProps {
  name: string;
  email?: string;
  size?: "sm" | "md" | "lg" | "xl";
  className?: string;
  isVip?: boolean;
}

/** Avatar fills with their hex value, so the initials get whichever ink keeps contrast on them. */
const AVATAR_COLORS: readonly { className: string; hex: string }[] = [
  { className: "bg-blue-600", hex: "#2563eb" },
  { className: "bg-emerald-600", hex: "#059669" },
  { className: "bg-violet-600", hex: "#7c3aed" },
  { className: "bg-amber-600", hex: "#d97706" },
  { className: "bg-rose-600", hex: "#e11d48" },
  { className: "bg-cyan-600", hex: "#0891b2" },
  { className: "bg-indigo-600", hex: "#4f46e5" },
  { className: "bg-pink-600", hex: "#db2777" },
];

function hashColor(key: string): { className: string; hex: string } {
  let hash = 0;
  for (let i = 0; i < key.length; i++) {
    hash = key.charCodeAt(i) + ((hash << 5) - hash);
  }
  return AVATAR_COLORS[Math.abs(hash) % AVATAR_COLORS.length];
}

/** The initials' ink on an avatar fill: white fails contrast on the light fills (amber, cyan, emerald). */
export function avatarInkClass(hex: string): "text-white" | "text-black" {
  return inkOn(hex) === "#000000" ? "text-black" : "text-white";
}

export function Avatar({ name, email, size = "md", className = "", isVip }: AvatarProps) {
  const { t } = useTranslation();
  const sizes: Record<string, string> = {
    sm: "h-6 w-6 text-[10px]",
    md: "h-8 w-8 text-xs",
    lg: "h-10 w-10 text-sm",
    xl: "h-16 w-16 text-lg",
  };

  const addressKey = (email?.trim() || name).trim().toLowerCase();
  const color = hashColor(addressKey);

  return (
    <div className={`relative inline-flex items-center justify-center rounded-full font-medium ${avatarInkClass(color.hex)} ${color.className} ${sizes[size] ?? sizes.md} ${className}`}>
      {getInitials(name)}
      {isVip && (
        <span
          role="img"
          aria-label={t("app.views.vip")}
          title={t("app.views.vip")}
          className="absolute -right-1 -top-1 flex h-3.5 w-3.5 items-center justify-center rounded-full bg-status-warning-solid text-[9px] font-bold leading-none text-black ring-1 ring-background"
        >
          ★
        </span>
      )}
    </div>
  );
}
