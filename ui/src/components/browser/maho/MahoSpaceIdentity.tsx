import { BookOpen, Briefcase, Code, Coffee, Globe, GraduationCap, Heart, House, Music, Palette, Rocket, Star } from "lucide-react";
import { isSpaceIdentityIcon, type SpaceIdentityIcon } from "../../../state/browserStore";

const ICONS = { BookOpen, Briefcase, Code, Coffee, Globe, GraduationCap, Heart, House, Music, Palette, Rocket, Star };

export function MahoSpaceIdentity({ icon, fallback }: { icon?: string; fallback?: SpaceIdentityIcon }) {
  const resolved = isSpaceIdentityIcon(icon) ? icon : fallback;
  if (!resolved) return null;
  const Icon = ICONS[resolved];
  return <Icon aria-hidden="true" className="maho-space-identity" />;
}
