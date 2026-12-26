import { useState } from "react";
import { ArrowRight, Check, Copy, Folder, Laptop, Server } from "lucide-react";
import { MobileStage } from "@/components/landing/MobileStage";
import { PersistenceStage } from "@/components/landing/PersistenceStage";
import { SlackStage } from "@/components/landing/SlackStage";
import { WorkbenchStage } from "@/components/landing/WorkbenchStage";
import type { LandingLocale } from "@/lib/locale";

const INSTALL_COMMAND = "curl -fsSL https://relay.ferryx.dev/install.sh | bash";
const MACHINES = [
  { name: "MacBook Pro", remote: false, projects: ["website"] },
  { name: "build-server", remote: true, projects: ["api", "worker"] },
];
const wrap = "mx-auto max-w-7xl px-4 sm:px-8";
const body = "text-[17px] leading-relaxed text-ink-soft";

function MoreLink({ href, external, children }: { href: string; external?: boolean; children: React.ReactNode }) {
  return (
    <a
      href={href}
      {...(external ? { target: "_blank", rel: "noopener noreferrer" } : {})}
      className="group inline-flex min-h-11 items-center gap-2 text-[15px] font-medium text-ink underline-offset-4 hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus"
    >
      {children}
      <ArrowRight aria-hidden="true" className="h-4 w-4 transition-transform duration-150 group-hover:translate-x-0.5 motion-reduce:transition-none" />
    </a>
  );
}

function Workbench({ locale }: { locale: LandingLocale }) {
  const t = locale.features.workbench;
  return (
    <section aria-labelledby="workbench-title" className="bg-page-raised py-24 sm:py-36">
      <div className={wrap}>
        <div className="grid gap-x-16 gap-y-6 lg:grid-cols-12 lg:items-end">
          <h2 id="workbench-title" className="section-title whitespace-pre-line text-ink lg:col-span-7">{t.title}</h2>
          <p className={`lg:col-span-5 ${body}`}>{t.description}</p>
        </div>
        <div className="mt-12"><WorkbenchStage locale={locale} /></div>
        <dl className="mt-12 grid gap-x-12 gap-y-8 sm:grid-cols-2 lg:grid-cols-4">
          {t.points.map((point) => (
            <div key={point.name}>
              <dt className="text-[17px] font-semibold tracking-[-0.015em] text-ink">{point.name}</dt>
              <dd className={`mt-2 ${body}`}>{point.text}</dd>
            </div>
          ))}
        </dl>
      </div>
    </section>
  );
}

function Remote({ locale }: { locale: LandingLocale }) {
  const t = locale.features.remote;
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(INSTALL_COMMAND);
    } catch {
      // Clipboard permission can be denied; the command stays selectable on the page.
      return;
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 2000);
  };
  return (
    <section aria-labelledby="remote-title" className="bg-page py-24 text-ink sm:py-36">
      <div className={wrap}>
        <h2 id="remote-title" className="section-title">{t.title}</h2>
        <p className={`mt-5 max-w-2xl ${body}`}>{t.description}</p>
        <div className="mt-12 grid items-center gap-5 lg:grid-cols-[6fr_auto_5fr]">
          <div>
            <p className="mb-3 text-[15px] font-medium">{t.onServer}</p>
            <div className="band-ink overflow-hidden rounded-xl border border-line-strong bg-page text-ink">
              <p className="flex h-10 items-center gap-2 border-b border-line px-4 font-mono text-[12px] text-ink-faint"><Server aria-hidden="true" className="h-4 w-4" />root@build-server</p>
              <div className="p-5 sm:p-6">
                <p className="font-mono text-[15px] leading-relaxed"><span aria-hidden="true" className="select-none text-status-success">$ </span><code className="select-all break-all">{INSTALL_COMMAND}</code></p>
                <button type="button" onClick={copy} className="keycap mt-6 inline-flex h-12 min-w-[13rem] items-center justify-center gap-2 rounded-xl bg-bay-key px-5 text-[15px] font-medium text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus">
                  {copied ? <Check aria-hidden="true" className="h-4 w-4" /> : <Copy aria-hidden="true" className="h-4 w-4" />}
                  <span aria-live="polite">{copied ? t.copied : t.copy}</span>
                </button>
              </div>
            </div>
          </div>
          <ArrowRight aria-hidden="true" className="mx-auto h-7 w-7 rotate-90 text-ink-faint lg:rotate-0" />
          <div>
            <p className="mb-3 text-[15px] font-medium">{t.inFerryx}</p>
            <div className="band-ink rounded-xl border border-line-strong bg-page p-3 text-[15px] text-ink">
              {MACHINES.map((machine) => (
                <div key={machine.name} className={`rounded-lg px-3 py-3 ${machine.remote ? "bg-bay-row" : ""}`}>
                  <p className="flex items-center gap-2.5 font-medium">
                    {machine.remote ? <Server aria-hidden="true" className="h-4 w-4" /> : <Laptop aria-hidden="true" className="h-4 w-4" />}
                    {machine.name}
                    {machine.remote && <span className="ml-auto flex items-center gap-2 text-[13px] font-normal text-ink-soft"><i aria-hidden="true" className="h-2 w-2 rounded-full bg-status-success" />{t.connected}</span>}
                  </p>
                  {machine.projects.map((project) => <p key={project} className="mt-2 flex items-center gap-2.5 pl-6 text-ink-soft"><Folder aria-hidden="true" className="h-4 w-4" />{project}</p>)}
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}

function Supervisor({ locale, basePath }: { locale: LandingLocale; basePath: string }) {
  const t = locale.features.supervisor;
  return (
    <section aria-labelledby="supervisor-title" className="bg-page-raised py-24 sm:py-36">
      <div className={`${wrap} grid items-center gap-x-16 gap-y-12 lg:grid-cols-12`}>
        <div className="lg:col-span-4">
          <h2 id="supervisor-title" className="section-title text-ink">{t.title}</h2>
          <p className={`mt-5 ${body}`}>{t.description}</p>
        </div>
        <div className="lg:col-span-8"><SlackStage basePath={basePath} locale={locale} /></div>
      </div>
    </section>
  );
}

function Mobile({ locale }: { locale: LandingLocale }) {
  const t = locale.features.mobile;
  return (
    <section id="mobile" aria-labelledby="mobile-title" className="bg-page py-24 text-ink sm:py-36">
      <div className={wrap}>
        <div className="grid items-center gap-x-16 gap-y-12 lg:grid-cols-12">
          <div className="lg:col-span-5">
            <h2 id="mobile-title" className="section-title whitespace-pre-line text-ink">{t.title}</h2>
            <p className={`mt-5 ${body}`}>{t.description}</p>
            <div className="mt-4">
              <MoreLink href={t.linkHref} external>{t.link}</MoreLink>
            </div>
          </div>
          <div className="lg:col-span-7">
            <MobileStage locale={locale} />
          </div>
        </div>
        <dl className="mt-14 grid gap-x-12 gap-y-8 sm:grid-cols-2 lg:grid-cols-4">
          {t.points.map((point) => (
            <div key={point.name}>
              <dt className="text-[17px] font-semibold tracking-[-0.015em] text-ink">{point.name}</dt>
              <dd className={`mt-2 ${body}`}>{point.text}</dd>
            </div>
          ))}
        </dl>
      </div>
    </section>
  );
}

export function Features({ locale, basePath }: { locale: LandingLocale; basePath: string }) {
  const { persistence } = locale.features;
  return (
    <div id="features">
      <Workbench locale={locale} />
      <section aria-labelledby="persistence-title" className="band-ink bg-page py-24 text-ink sm:py-36">
        <div className={wrap}>
          <h2 id="persistence-title" className="section-title whitespace-pre-line">{persistence.title}</h2>
          <div className="mt-12 grid gap-x-16 gap-y-10 lg:grid-cols-12">
            <div className="lg:col-span-4">
              <p className={body}>{persistence.description}</p>
              <div className="mt-4"><MoreLink href={`${basePath}docs/reliability/`}>{persistence.link}</MoreLink></div>
            </div>
            <div className="lg:col-span-8"><PersistenceStage basePath={basePath} locale={locale} /></div>
          </div>
        </div>
      </section>
      <Remote locale={locale} />
      <Supervisor locale={locale} basePath={basePath} />
      <Mobile locale={locale} />
    </div>
  );
}
