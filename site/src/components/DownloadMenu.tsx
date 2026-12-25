import { useState, useEffect, useRef, useCallback } from 'react';
import { Download, ChevronDown, ExternalLink, Sparkles } from 'lucide-react';
import { PLATFORMS, detectUserPlatform, GITHUB_RELEASE_LATEST, type PlatformId, type DownloadAsset } from '@/lib/downloads';
import { PlatformIcon } from '@/components/ui/PlatformIcons';
import { cn } from '@/lib/utils';
import { getLocale, type LandingLocale } from '@/lib/locale';

export interface DownloadMenuProps {
  variant?: 'hero' | 'navbar' | 'compact';
  className?: string;
  /** Which side of the trigger the panel opens on. */
  placement?: 'bottom' | 'top';
  locale?: LandingLocale;
}

export function DownloadMenu({ variant = 'hero', className, placement = 'bottom', locale = getLocale('en', '/') }: DownloadMenuProps) {
  const [detectedPlatform, setDetectedPlatform] = useState<PlatformId>('macos');
  const [isOpen, setIsOpen] = useState(false);
  // Open but playing its exit: still mounted, already reported as collapsed.
  const [isClosing, setIsClosing] = useState(false);
  const [maxPanelHeight, setMaxPanelHeight] = useState<number>();
  const menuRef = useRef<HTMLDivElement>(null);
  const expanded = isOpen && !isClosing;

  const openMenu = useCallback(() => {
    setIsClosing(false);
    setIsOpen(true);
  }, []);
  // Reduced motion has no exit animation (motion-reduce:animate-none), so no animationend
  // would ever unmount the panel: close it at once instead.
  const closeMenu = useCallback(() => {
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
      setIsClosing(false);
      setIsOpen(false);
    } else {
      setIsClosing(true);
    }
  }, []);
  const toggleMenu = () => (expanded ? closeMenu() : openMenu());

  useEffect(() => {
    setDetectedPlatform(detectUserPlatform());
  }, []);

  // top-full anchoring means the panel's own offset decides how much room is left,
  // so measure the trigger instead of capping against the raw viewport height.
  useEffect(() => {
    if (!isOpen) return;
    const fit = () => {
      const trigger = menuRef.current?.getBoundingClientRect();
      if (trigger) setMaxPanelHeight(Math.max(240, (placement === 'top' ? trigger.top : window.innerHeight - trigger.bottom) - 24));
    };
    fit();
    window.addEventListener('resize', fit);
    window.addEventListener('scroll', fit, { passive: true });
    return () => {
      window.removeEventListener('resize', fit);
      window.removeEventListener('scroll', fit);
    };
  }, [isOpen, placement]);

  useEffect(() => {
    function handleClickOutside(event: MouseEvent) {
      if (menuRef.current && !menuRef.current.contains(event.target as Node)) {
        closeMenu();
      }
    }
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === 'Escape') {
        closeMenu();
        menuRef.current?.querySelector<HTMLButtonElement>('button[aria-expanded]')?.focus();
      }
    }
    if (isOpen) {
      document.addEventListener('mousedown', handleClickOutside);
      document.addEventListener('keydown', handleKeyDown);
    }
    return () => {
      document.removeEventListener('mousedown', handleClickOutside);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [isOpen, closeMenu]);

  const currentPlatformConfig = PLATFORMS[detectedPlatform];
  const primaryAsset = currentPlatformConfig.defaultAsset;

  return (
    <div ref={menuRef} className={cn('relative inline-flex items-center', className)}>
      {variant === 'hero' ? (
        <div className="inline-flex items-stretch rounded-full bg-action text-bay-paper hover:bg-action-hover transition-colors">
          <a
            href={primaryAsset.url}
            data-ferryx-location="hero_primary"
            className="inline-flex items-center gap-2.5 px-6 h-12 text-[15px] font-medium text-bay-paper rounded-l-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-paper"
          >
            <PlatformIcon platform={detectedPlatform} className="h-5 w-5" />
            <span>{locale.code === 'en' ? `Download for ${currentPlatformConfig.name}` : `下载 ${currentPlatformConfig.name} 版`}</span>
            <span className="hidden sm:inline-block text-xs font-mono font-normal">
              {primaryAsset.fileType}
            </span>
          </a>
          <button
            type="button"
            onClick={toggleMenu}
            aria-label={locale.download.select}
            aria-expanded={expanded}
            className="inline-flex items-center px-3.5 border-l border-bay-paper/25 text-bay-paper rounded-r-full transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-paper"
          >
            <ChevronDown className={cn('h-4 w-4 transition-transform motion-reduce:transition-none', expanded && 'rotate-180')} />
          </button>
        </div>
      ) : variant === 'navbar' ? (
        <div className="inline-flex items-center rounded-full bg-action text-bay-paper hover:bg-action-hover transition-colors">
          <a
            href={primaryAsset.url}
            data-ferryx-location="navbar_primary"
            className="inline-flex h-11 items-center gap-1.5 px-3 text-xs font-medium text-bay-paper rounded-l-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-paper"
          >
            <Download className="h-3.5 w-3.5" />
            <span>{locale.code === 'en' ? 'Download' : '下载'}</span>
          </a>
          <button
            type="button"
            onClick={toggleMenu}
            aria-label={locale.download.platform}
            aria-expanded={expanded}
            className="inline-flex h-11 min-w-[40px] items-center justify-center px-2.5 border-l border-bay-paper/25 text-bay-paper rounded-r-full transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-paper"
          >
            <ChevronDown className={cn('h-3.5 w-3.5 transition-transform motion-reduce:transition-none', expanded && 'rotate-180')} />
          </button>
        </div>
      ) : (
        <button
          type="button"
          onClick={toggleMenu}
          aria-expanded={expanded}
          className="inline-flex items-center gap-2 px-4 py-2 text-sm font-medium text-ink bg-surface border border-line rounded-lg hover:border-line-strong hover:bg-page-raised transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-paper"
        >
          <Download className="h-4 w-4" />
          <span>{locale.download.all}</span>
          <ChevronDown className={cn('h-3.5 w-3.5 transition-transform motion-reduce:transition-none', expanded && 'rotate-180')} />
        </button>
      )}

      {isOpen && (
        <div
          data-ferryx-location="download_menu"
          onAnimationEnd={(event) => {
            if (isClosing && event.target === event.currentTarget) {
              setIsClosing(false);
              setIsOpen(false);
            }
          }}
          className={cn(
            // The panel is a fixed 20/24rem by design, but at 320px that is the whole viewport:
            // right-anchored in the navbar it used to start at x=-29. Capping the width against
            // the viewport keeps a gutter on both sides at any width without moving the anchor.
            'absolute z-50 w-80 sm:w-96 max-w-[calc(100vw-2rem)] rounded-2xl border border-line bg-surface p-3 shadow-menu text-left flex flex-col motion-reduce:animate-none',
            placement === 'top' ? 'bottom-full mb-2' : 'top-full mt-2',
            isClosing ? 'pointer-events-none animate-menu-out' : 'animate-menu-in',
            // transform-origin sits on the edge the panel hangs from, so it grows out of its trigger.
            variant === 'navbar'
              ? 'right-0 origin-top-right'
              : placement === 'top'
                ? 'left-0 origin-bottom-left sm:left-auto sm:right-0 sm:origin-bottom-right'
                : 'left-0 origin-top-left'
          )}
          style={maxPanelHeight ? { maxHeight: `${maxPanelHeight}px` } : undefined}
        >
          <div className="px-2 py-1.5 border-b border-line mb-2 flex items-center justify-between">
            <span className="text-[12px] font-medium text-ink-faint">
              {locale.download.label}
            </span>
            {/* Releases are calendar-versioned and published often, so the label names the
                channel these links resolve against rather than a number that goes stale. */}
            <span className="text-[12px] text-ink-faint font-mono">{locale.nav.release}</span>
          </div>

          <div className="space-y-3 min-h-0 flex-1 overflow-y-auto pr-1">
            {(Object.keys(PLATFORMS) as PlatformId[]).map((platformKey) => {
              const platform = PLATFORMS[platformKey];
              const isCurrent = detectedPlatform === platformKey;

              return (
                <div key={platform.id} className="space-y-1.5">
                  <div className="flex items-center justify-between px-2 text-xs font-semibold text-ink">
                    <div className="flex items-center gap-1.5">
                      <PlatformIcon platform={platform.id} className="h-3.5 w-3.5 text-ink-soft" />
                      <span>{platform.name}</span>
                    </div>
                    {isCurrent && (
                      <span className="text-[12px] px-1.5 py-0.5 text-ink-soft bg-page border border-line rounded">
                        {locale.download.detected}
                      </span>
                    )}
                  </div>

                  <div className="grid gap-1">
                    {platform.assets.map((asset: DownloadAsset) => (
                      <a
                        key={asset.id}
                        href={asset.url}
                        onClick={closeMenu}
                        className={cn(
                          'group flex items-center justify-between p-2 rounded-xl text-xs transition-colors',
                          asset.recommended
                            ? 'bg-ink text-page hover:bg-ink-hover'
                            : 'hover:bg-page text-ink'
                        )}
                      >
                        <div className="flex flex-col gap-0.5">
                          <div className="flex items-center gap-1.5">
                            <span className={cn('font-medium', asset.recommended ? 'text-page' : 'text-ink')}>
                              {locale.code === 'en' ? asset.name : asset.id === 'macos-universal' ? '通用 DMG (.dmg)' : asset.id === 'windows-store' ? 'Microsoft Store（已签名）' : asset.id === 'windows-installer' ? 'Windows 安装程序 (.exe)' : asset.id === 'linux-deb' ? 'Debian 软件包 (.deb)' : asset.name}
                            </span>
                            {asset.recommended && (
                              <Sparkles className="h-3 w-3 text-page/70 inline" />
                            )}
                          </div>
                          <span className={cn('text-[12px] font-mono', asset.recommended ? 'text-page/80' : 'text-ink-faint')}>
                            {locale.code === 'zh-cn' && asset.id === 'macos-universal' ? 'Apple Silicon + Intel（通用二进制）' : locale.code === 'zh-cn' && asset.id === 'windows-store' ? 'x64 · MSIX（自动更新）' : locale.code === 'zh-cn' && asset.id === 'linux-appimage' ? '通用 x86_64' : asset.architecture}
                          </span>
                        </div>
                        <div className="flex items-center gap-1">
                          <span className={cn('px-1.5 py-0.5 text-[12px] font-mono rounded border', asset.recommended ? 'bg-page/15 text-page border-page/20' : 'border-line bg-page text-ink-soft')}>
                            {asset.fileType}
                          </span>
                          <Download className={cn('h-3.5 w-3.5', asset.recommended ? 'text-page/70 group-hover:text-page' : 'text-ink-faint group-hover:text-ink')} />
                        </div>
                      </a>
                    ))}
                  </div>
                </div>
              );
            })}
          </div>

          <div className="mt-3 pt-2 border-t border-line flex items-center justify-end px-2 text-[12px] text-ink-faint">
            <a
              href={GITHUB_RELEASE_LATEST}
              target="_blank"
              rel="noreferrer"
              className="hover:text-ink flex items-center gap-1 transition-colors"
            >
              <ExternalLink className="h-3 w-3" />
              {locale.download.allReleases}
            </a>
          </div>
        </div>
      )}
    </div>
  );
}
