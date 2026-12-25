import { Github } from "lucide-react";
import { DownloadMenu } from "@/components/DownloadMenu";
import { ProductFilm } from "@/components/landing/ProductFilm";
import { GITHUB_REPO_URL } from "@/lib/links";
import type { LandingLocale } from "@/lib/locale";

const metaLink = "inline-flex min-h-11 items-center underline decoration-ink/40 underline-offset-4 transition-colors hover:decoration-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus";

/** The film is the hero. It takes all the height the first screen has left after the title row. */
export function Hero({ basePath, locale }: { readonly basePath: string; readonly locale: LandingLocale }) {
  return (
    <div className="mx-auto max-w-[max(40rem,calc((100svh-13rem)*16/9))] px-3 pb-12 pt-20 sm:px-4 sm:pb-16 sm:pt-[5.5rem]">
      <ProductFilm basePath={basePath} locale={locale} />
      <div className="mt-6 flex flex-col gap-x-12 gap-y-5 px-1 lg:flex-row lg:items-start lg:justify-between">
        <h1 className="section-title text-ink">{locale.hero.title}{locale.code === "en" && " "}{locale.hero.titleEnd}</h1>
        <div className="shrink-0 lg:flex lg:flex-col lg:items-end">
          <div className="flex flex-wrap items-center gap-x-5 gap-y-3">
            <DownloadMenu variant="hero" locale={locale} placement="top" />
            <a href={GITHUB_REPO_URL} target="_blank" rel="noreferrer" className="inline-flex h-12 items-center gap-2 whitespace-nowrap rounded-full px-1 text-[15px] font-medium text-ink underline-offset-4 hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus">
              <Github aria-hidden="true" className="h-5 w-5" />
              {locale.hero.github}
            </a>
          </div>
          <p className="mt-1 text-[13px] leading-relaxed text-ink-soft">
            {locale.hero.license}{" "}
            <a href={`${GITHUB_REPO_URL}/blob/main/LICENSE`} target="_blank" rel="noreferrer" className={metaLink}>Ferryx License</a>
            {" · "}
            <a href={`${basePath}docs/facts/`} className={metaLink}>{locale.hero.facts}</a>
          </p>
        </div>
      </div>
    </div>
  );
}
