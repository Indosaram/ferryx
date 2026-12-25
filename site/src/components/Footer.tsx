import { Github } from "lucide-react";
import { DownloadMenu } from "@/components/DownloadMenu";
import { DiscordIcon } from "@/components/ui/PlatformIcons";
import { DISCORD_INVITE_URL } from "@/lib/links";
// Rendered at 24 CSS px. Shares the navbar's 96px asset so the landing page never fetches
// the 806 KB 1024x1024 original, which Starlight still uses for its own logo slot.
import ferryxIcon from "@/assets/ferryx-icon-96.png";
import type { LandingLocale } from "@/lib/locale";

const iconSrc = typeof ferryxIcon === 'object' && ferryxIcon !== null && 'src' in ferryxIcon ? (ferryxIcon as { src: string }).src : String(ferryxIcon);

export function Footer({ basePath, locale }: { readonly basePath: string; readonly locale: LandingLocale }) {
  return (
    <footer className="band-ink bg-page text-[13px] text-ink-faint">
      <div className="relative overflow-hidden">
        <img src={`${basePath}plates/surf.webp`} alt="" width={1600} height={900} loading="lazy" decoding="async" className="absolute inset-0 h-full w-full object-cover object-[50%_70%]" />
        <div className="relative mx-auto flex min-h-[38rem] max-w-7xl flex-col items-start justify-end px-4 pb-14 pt-40 sm:min-h-[46rem] sm:px-8 sm:pb-20">
          <div className="w-full rounded-xl bg-page p-6 sm:flex sm:items-center sm:justify-between sm:rounded-[20px] sm:p-10">
            <h2 className="display text-[clamp(2rem,5vw,4.5rem)] text-ink">{locale.footer.closing}</h2>
            <DownloadMenu variant="hero" locale={locale} placement="top" className="mt-6 sm:mt-0" />
          </div>
        </div>
      </div>
      <div className="mx-auto max-w-7xl px-4 py-12 sm:px-8 flex flex-col sm:flex-row items-center justify-between gap-6">
        <div className="flex items-center space-x-3">
          <picture className="block h-6 w-6 shrink-0">
            <source srcSet={`${basePath}ferryx-icon-64.avif`} type="image/avif" />
            <source srcSet={`${basePath}ferryx-icon-64.webp`} type="image/webp" />
            <img src={iconSrc} alt="Ferryx" width={24} height={24} className="h-6 w-6 rounded-md" />
          </picture>
          <span className="font-medium text-ink tracking-tight">Ferryx</span>
          <span className="h-4 w-px bg-line-strong" aria-hidden="true" />
          <span>{locale.footer.tagline}</span>
        </div>

        <div className="flex flex-wrap items-center justify-center gap-x-4 gap-y-1">
          <a
            href="https://github.com/Indosaram/ferryx"
            target="_blank"
            rel="noreferrer"
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center gap-1 px-1 hover:text-ink transition-colors"
          >
            <Github className="h-3.5 w-3.5" />
            GitHub
          </a>
          <a
            href={DISCORD_INVITE_URL}
            target="_blank"
            rel="noreferrer"
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center gap-1 px-1 hover:text-ink transition-colors"
          >
            <DiscordIcon className="h-3.5 w-3.5" />
            Discord
          </a>
          <a href={`${locale.basePath}#features`} className="inline-flex min-h-11 min-w-[40px] items-center justify-center px-1 hover:text-ink transition-colors">{locale.footer.features}</a>
          <a
            href={`${basePath}docs/architecture/`}
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center px-1 hover:text-ink transition-colors"
          >
            {locale.footer.architecture}
          </a>
          <a
            href={`${basePath}use-cases/parallel-ai-agents/`}
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center px-1 hover:text-ink transition-colors"
          >
            {locale.footer.useCases}
          </a>
          <a
            href={`${basePath}compare/`}
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center px-1 hover:text-ink transition-colors"
          >
            {locale.footer.compare}
          </a>
          <a
            href={`${basePath}privacy/`}
            className="inline-flex min-h-11 min-w-[40px] items-center justify-center px-1 text-ink-soft hover:text-ink transition-colors whitespace-nowrap"
          >
            {locale.footer.privacy}
          </a>
        </div>

        <div>
          <p>© {new Date().getFullYear()} {locale.footer.copyright}</p>
        </div>
      </div>
    </footer>
  );
}

