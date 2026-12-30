/**
 * Email tracker blocking utilities
 * Detects and strips tracking pixels and other tracking elements from email HTML
 */

export interface TrackerBlockResult {
  html: string;
  trackersBlocked: number;
  trackerDomains: string[];
}

// Known tracker domains list (~50 common ones)
export const KNOWN_TRACKER_DOMAINS: string[] = [
  // Email marketing
  'mailchimp.com', 'list-manage.com', 'mandrillapp.com',
  'sendgrid.net', 'sendgrid.com',
  'hubspot.com', 'hsforms.com', 'hs-analytics.net', 'hubapi.com',
  'mailgun.org', 'mailgun.com',
  'constantcontact.com', 'ctctcdn.com',
  'campaignmonitor.com', 'createsend.com',
  'getresponse.com',
  'klaviyo.com',
  'brevo.com', 'sendinblue.com',
  'activecampaign.com',
  'drip.com',
  'convertkit.com',
  'mailerlite.com',
  'aweber.com',
  'infusionsoft.com', 'keap.com',
  'emma.com', 'myemma.com',
  // Analytics / tracking
  'doubleclick.net',
  'google-analytics.com', 'googletagmanager.com',
  'facebook.com', 'facebook.net',
  'linkedin.com', 'licdn.com',
  'twitter.com', 't.co',
  'mixpanel.com',
  'segment.com', 'segment.io',
  'amplitude.com',
  'intercom.io',
  'drift.com',
  'hotjar.com',
  'fullstory.com',
  'heap.io', 'heapanalytics.com',
  // Email tracking services
  'returnpath.net',
  'litmus.com',
  'emailtracking.com',
  'yesware.com',
  'streak.com',
  'bananatag.com',
  'cirrusinsight.com',
  'getnotify.com',
  'mailtrack.io',
  'snov.io',
];

// Pre-indexed Set for O(labels) suffix lookup instead of O(KNOWN_TRACKER_DOMAINS.length) scans.
const KNOWN_TRACKER_DOMAIN_SET = new Set<string>(KNOWN_TRACKER_DOMAINS);

// 1x1 SVG data URI used as replacement for tracking images
const TRANSPARENT_PIXEL_SVG = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='1' height='1'/%3E";

// Single combined regex for tracking patterns in URL paths
const TRACKING_PATH_RE = /\/(?:track|open[?.]|pixel|beacon|wf\/open|t\.gif|o\.gif)/i;

/**
 * Fast HTTP(S) URL host + path/query extraction that avoids allocating `new URL()`
 * twice per resource on standard URLs, falling back to `new URL()` for edge cases
 * (userinfo `@`, IPv6 `[...]`, etc.).
 */
function parseHttpUrlParts(trimmed: string): { domain: string | null; pathAndQuery: string } | null {
  let schemeLen = 0;
  if (trimmed.length >= 8) {
    const prefix = trimmed.slice(0, 8).toLowerCase();
    if (prefix === 'https://') {
      schemeLen = 8;
    } else if (prefix.startsWith('http://')) {
      schemeLen = 7;
    }
  } else if (trimmed.length >= 7 && trimmed.slice(0, 7).toLowerCase() === 'http://') {
    schemeLen = 7;
  }
  if (schemeLen === 0) return null;

  const rest = trimmed.slice(schemeLen);
  let authorityEnd = rest.length;
  for (let i = 0; i < rest.length; i++) {
    const ch = rest.charCodeAt(i);
    if (ch === 47 /* / */ || ch === 63 /* ? */ || ch === 35 /* # */) {
      authorityEnd = i;
      break;
    }
  }
  const authority = rest.slice(0, authorityEnd);
  if (!authority || authority.includes('@') || authority.includes('[') || authority.includes(' ')) {
    try {
      const urlObj = new URL(trimmed);
      return {
        domain: urlObj.hostname.toLowerCase(),
        pathAndQuery: urlObj.pathname + urlObj.search,
      };
    } catch {
      return { domain: null, pathAndQuery: '' };
    }
  }

  const colonIdx = authority.indexOf(':');
  const host = (colonIdx >= 0 ? authority.slice(0, colonIdx) : authority).toLowerCase();
  if (!host) return { domain: null, pathAndQuery: '' };

  let pathAndQuery = '';
  if (authorityEnd < rest.length) {
    const hashIdx = rest.indexOf('#', authorityEnd);
    pathAndQuery = hashIdx >= 0 ? rest.slice(authorityEnd, hashIdx) : rest.slice(authorityEnd);
  }
  return { domain: host, pathAndQuery };
}

/**
 * Check if a domain matches any known tracker domain in O(dot-labels) via Set suffix lookup.
 */
export function isKnownTrackerDomain(domain: string): boolean {
  const lowerDomain = domain.toLowerCase();
  if (KNOWN_TRACKER_DOMAIN_SET.has(lowerDomain)) return true;
  let dot = lowerDomain.indexOf('.');
  while (dot !== -1) {
    if (KNOWN_TRACKER_DOMAIN_SET.has(lowerDomain.slice(dot + 1))) return true;
    dot = lowerDomain.indexOf('.', dot + 1);
  }
  return false;
}

/**
 * Check if an image element is a 1x1 tracking pixel
 */
function isOneByOnePixel(
  widthAttr: string | undefined,
  heightAttr: string | undefined,
  styleAttr: string | undefined,
): boolean {
  // Check width/height attributes
  if (widthAttr && heightAttr) {
    const w = widthAttr.trim();
    const h = heightAttr.trim();
    if ((w === '1' && h === '1') || (w === '0' && h === '0') ||
        (w === '"1"' && h === '"1"') || (w === "'1'" && h === "'1'") ||
        (w === '"0"' && h === '"0"') || (w === "'0'" && h === "'0'")) {
      return true;
    }
  }

  // Check inline styles for width:1px/height:1px or width:0/height:0
  if (styleAttr) {
    const style = styleAttr.toLowerCase();
    const hasOnePxWidth = /width\s*:\s*1px/.test(style);
    const hasOnePxHeight = /height\s*:\s*1px/.test(style);
    const hasZeroWidth = /width\s*:\s*0(?:px)?/.test(style);
    const hasZeroHeight = /height\s*:\s*0(?:px)?/.test(style);

    if ((hasOnePxWidth && hasOnePxHeight) || (hasZeroWidth && hasZeroHeight)) {
      return true;
    }
  }

  return false;
}

/**
 * Check if an image element has hidden styles
 */
function isHiddenImage(styleAttr: string | undefined): boolean {
  if (!styleAttr) return false;

  const style = styleAttr.toLowerCase();
  const isDisplayNone = /display\s*:\s*none/.test(style);
  const isVisibilityHidden = /visibility\s*:\s*hidden/.test(style);
  const isOpacityZero = /opacity\s*:\s*0(?:[;\s]|$)/.test(style);
  const isPositionAbsolute = /position\s*:\s*absolute/.test(style);
  const hasZeroOrOneDimensions = /width\s*:\s*(?:0|1)px?/.test(style) && /height\s*:\s*(?:0|1)px?/.test(style);

  return isDisplayNone || isVisibilityHidden || isOpacityZero ||
         (isPositionAbsolute && hasZeroOrOneDimensions);
}

export interface BlockExternalResourcesOptions {
  blockImages?: boolean;
  blockTrackers?: boolean;
}

export interface BlockExternalResourcesInDocResult {
  trackersBlocked: number;
  trackerDomains: string[];
  imagesBlocked: number;
}

/**
 * Mutates an already-parsed Document in place to block external resources / trackers.
 * Used by `prepareSanitizedIframeDocument` / `prepareIframeHtml` to avoid a redundant DOMParser + outerHTML round-trip.
 */
export function blockExternalResourcesInDocument(
  doc: Document,
  options: BlockExternalResourcesOptions = { blockImages: true, blockTrackers: true },
): BlockExternalResourcesInDocResult {
  let trackersBlockedCount = 0;
  let imagesBlockedCount = 0;
  const trackerDomainsSet = new Set<string>();

  const blockImages = options.blockImages ?? false;
  const blockTrackers = options.blockTrackers ?? false;

  function shouldBlockUrl(
    url: string | null | undefined,
    isImage: boolean = false,
  ): { block: boolean; isTracker: boolean; domain: string | null } {
    if (!url) return { block: false, isTracker: false, domain: null };
    const trimmed = url.trim();
    const parsed = parseHttpUrlParts(trimmed);
    if (!parsed) {
      return { block: false, isTracker: false, domain: null };
    }
    const { domain, pathAndQuery } = parsed;
    let isTracker = false;
    if (blockTrackers) {
      if (domain && isKnownTrackerDomain(domain)) {
        isTracker = true;
      } else if (pathAndQuery && TRACKING_PATH_RE.test(pathAndQuery)) {
        isTracker = true;
      }
    }

    // Non-image external resources (<link>, <audio>, <video src>, <embed>, <object>, <iframe>, form action, etc.)
    // are default-BLOCKED regardless of tracker-list membership.
    // Image handling stays governed by user settings (blockImages / blockTrackers).
    const block = !isImage || isTracker || blockImages;
    return { block, isTracker, domain };
  }

  function processStyleString(style: string): { newStyle: string; blocked: boolean; isTracker: boolean; domains: string[] } {
    const hasParen = style.indexOf("(") !== -1;
    const hasAt = style.indexOf("@") !== -1;
    if (!hasParen && !hasAt) {
      return { newStyle: style, blocked: false, isTracker: false, domains: [] };
    }
    let blocked = false;
    let isTracker = false;
    const domains: string[] = [];
    let newStyle = style;

    if (hasParen) {
      newStyle = newStyle.replace(/url\(\s*(['"]?)([^)]*)\1\s*\)/gi, (match, _quote, url) => {
        const check = shouldBlockUrl(url, true);
        if (check.block) {
          blocked = true;
          if (check.isTracker) {
            isTracker = true;
            if (check.domain) domains.push(check.domain);
          }
          return "none";
        }
        return match;
      });
    }

    if (hasAt) {
      newStyle = newStyle.replace(
        /@import\s+(['"])([^'"]+)\1(\s*[^;]*)?;?/gi,
        (match, _quote, url) => {
          const check = shouldBlockUrl(url, false);
          if (check.block) {
            blocked = true;
            if (check.isTracker) {
              isTracker = true;
              if (check.domain) domains.push(check.domain);
            }
            return "";
          }
          return match;
        },
      );
    }

    return { newStyle, blocked, isTracker, domains };
  }

  function recordBlock(check: { isTracker: boolean; domain: string | null }): void {
    if (check.isTracker) {
      trackersBlockedCount++;
      if (check.domain) trackerDomainsSet.add(check.domain);
    } else {
      imagesBlockedCount++;
    }
  }

  function blockUrlAttribute(
    el: Element,
    attributes: readonly string[],
    isImage: boolean = false,
  ): void {
    for (const attr of attributes) {
      const value = el.getAttribute(attr);
      if (!value) continue;
      const check = shouldBlockUrl(value, isImage);
      if (check.block) {
        el.removeAttribute(attr);
        recordBlock(check);
      }
    }
  }

  const elements = doc.getElementsByTagName("*");
  for (let i = 0; i < elements.length; i++) {
    const el = elements[i];
    const tagName = el.tagName.toLowerCase();

    const styleAttr = el.getAttribute("style");
    if (styleAttr) {
      const { newStyle, blocked, isTracker, domains } = processStyleString(styleAttr);
      if (blocked) {
        el.setAttribute("style", newStyle);
        if (isTracker) {
          trackersBlockedCount++;
          domains.forEach(d => trackerDomainsSet.add(d));
        } else {
          imagesBlockedCount++;
        }
      }
    }

    if (tagName === "style") {
      const cssText = el.textContent ?? "";
      const { newStyle, blocked, isTracker, domains } = processStyleString(cssText);
      if (blocked) {
        el.textContent = newStyle;
        if (isTracker) {
          trackersBlockedCount++;
          domains.forEach(d => trackerDomainsSet.add(d));
        } else {
          imagesBlockedCount++;
        }
      }
    }

    if (tagName === "img") {
      const w = el.getAttribute("width") || undefined;
      const h = el.getAttribute("height") || undefined;
      const style = el.getAttribute("style") || undefined;
      const src = el.getAttribute("src");
      const srcset = el.getAttribute("srcset");

      let isPixelTracker = false;
      if (blockTrackers) {
        if (isOneByOnePixel(w, h, style) || isHiddenImage(style)) {
          isPixelTracker = true;
        }
      }

      if (src) {
        const check = shouldBlockUrl(src, true);
        if (check.block || isPixelTracker) {
          el.setAttribute("src", TRANSPARENT_PIXEL_SVG);
          if (check.isTracker || isPixelTracker) {
            trackersBlockedCount++;
            if (check.domain) trackerDomainsSet.add(check.domain);
          } else {
            imagesBlockedCount++;
          }
        }
      } else if (isPixelTracker) {
        el.setAttribute("src", TRANSPARENT_PIXEL_SVG);
        trackersBlockedCount++;
      }

      if (srcset) {
        const parts = srcset.split(",");
        let modifiedSrcset = false;
        const newParts = parts.map(part => {
          const match = part.trim().match(/^(\S+)(.*)$/);
          if (match) {
            const url = match[1];
            const descriptor = match[2];
            const check = shouldBlockUrl(url, true);
            if (check.block || isPixelTracker) {
              if (check.isTracker || isPixelTracker) {
                trackersBlockedCount++;
                if (check.domain) trackerDomainsSet.add(check.domain);
              } else {
                imagesBlockedCount++;
              }
              modifiedSrcset = true;
              return `${TRANSPARENT_PIXEL_SVG}${descriptor}`;
            }
          }
          return part;
        });
        if (modifiedSrcset) {
          el.setAttribute("srcset", newParts.join(", "));
        }
      }
    } else if (tagName === "source") {
      const srcset = el.getAttribute("srcset");
      if (srcset) {
        const parts = srcset.split(",");
        let modifiedSrcset = false;
        const newParts = parts.map(part => {
          const match = part.trim().match(/^(\S+)(.*)$/);
          if (match) {
            const url = match[1];
            const descriptor = match[2];
            const check = shouldBlockUrl(url, true);
            if (check.block) {
              if (check.isTracker) {
                trackersBlockedCount++;
                if (check.domain) trackerDomainsSet.add(check.domain);
              } else {
                imagesBlockedCount++;
              }
              modifiedSrcset = true;
              return `${TRANSPARENT_PIXEL_SVG}${descriptor}`;
            }
          }
          return part;
        });
        if (modifiedSrcset) {
          el.setAttribute("srcset", newParts.join(", "));
        }
      }
      blockUrlAttribute(el, ["src"], false);
    } else if (tagName === "video") {
      const poster = el.getAttribute("poster");
      if (poster) {
        const check = shouldBlockUrl(poster, true);
        if (check.block) {
          el.setAttribute("poster", TRANSPARENT_PIXEL_SVG);
          if (check.isTracker) {
            trackersBlockedCount++;
            if (check.domain) trackerDomainsSet.add(check.domain);
          } else {
            imagesBlockedCount++;
          }
        }
      }
      blockUrlAttribute(el, ["src"], false);
    } else if (tagName === "input") {
      if (el.getAttribute("type") === "image") {
        const src = el.getAttribute("src");
        if (src) {
          const check = shouldBlockUrl(src, true);
          if (check.block) {
            el.setAttribute("src", TRANSPARENT_PIXEL_SVG);
            if (check.isTracker) {
              trackersBlockedCount++;
              if (check.domain) trackerDomainsSet.add(check.domain);
            } else {
              imagesBlockedCount++;
            }
          }
        }
      }
    } else if (tagName === "object") {
      blockUrlAttribute(el, ["data"], false);
    } else if (tagName === "image") {
      const href = el.getAttribute("href") || el.getAttribute("xlink:href");
      if (href) {
        const check = shouldBlockUrl(href, true);
        if (check.block) {
          el.setAttribute("href", TRANSPARENT_PIXEL_SVG);
          el.removeAttribute("xlink:href");
          if (check.isTracker) {
            trackersBlockedCount++;
            if (check.domain) trackerDomainsSet.add(check.domain);
          } else {
            imagesBlockedCount++;
          }
        }
      }
    } else if (tagName === "iframe" || tagName === "embed" || tagName === "audio") {
      blockUrlAttribute(el, ["src"], false);
    } else if (tagName === "link") {
      blockUrlAttribute(el, ["href"], false);
    } else if (tagName === "use" || tagName === "feimage") {
      blockUrlAttribute(el, ["href", "xlink:href"], false);
    } else if (tagName === "form") {
      blockUrlAttribute(el, ["action"], false);
    }
  }

  return {
    trackersBlocked: trackersBlockedCount,
    trackerDomains: Array.from(trackerDomainsSet),
    imagesBlocked: imagesBlockedCount,
  };
}

export const blockExternalResourcesInDoc = blockExternalResourcesInDocument;

export function blockExternalResources(
  html: string,
  options: BlockExternalResourcesOptions = { blockImages: true, blockTrackers: true },
): {
  html: string;
  trackersBlocked: number;
  trackerDomains: string[];
  imagesBlocked: number;
} {
  const parser = new DOMParser();
  const doc = parser.parseFromString(html, "text/html");
  const result = blockExternalResourcesInDocument(doc, options);

  const hasHtmlTag = /<html/i.test(html);
  const hasBodyTag = /<body/i.test(html);

  let finalHtml = "";
  if (hasHtmlTag) {
    finalHtml = "<!DOCTYPE html>\n" + doc.documentElement.outerHTML;
  } else if (hasBodyTag) {
    finalHtml = doc.body.outerHTML;
  } else {
    finalHtml = doc.body.innerHTML;
  }

  return {
    html: finalHtml,
    trackersBlocked: result.trackersBlocked,
    trackerDomains: result.trackerDomains,
    imagesBlocked: result.imagesBlocked,
  };
}

export function stripTrackers(html: string): TrackerBlockResult {
  const result = blockExternalResources(html, { blockImages: false, blockTrackers: true });
  return {
    html: result.html,
    trackersBlocked: result.trackersBlocked,
    trackerDomains: result.trackerDomains
  };
}
