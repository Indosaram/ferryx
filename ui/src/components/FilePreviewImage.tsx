import {
  Check,
  Copy,
  ExternalLink,
  Grid2x2,
  Maximize2,
  Minus,
  Plus,
  RefreshCw,
  RotateCcw,
  RotateCw,
  Scan,
  X,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type {
  CSSProperties,
  KeyboardEvent as ReactKeyboardEvent,
  MouseEvent as ReactMouseEvent,
  PointerEvent as ReactPointerEvent,
  ReactNode,
  SyntheticEvent,
} from "react";

import { isTauri } from "@tauri-apps/api/core";
import { IconButton } from "./ui/IconButton";
import { toast } from "./ui/sonner";
import { cn } from "../lib/cn";
import { copyPreviewImageToClipboard, formatPreviewBytes, rasterizeElementToPngBase64 } from "../lib/filePreviewExtras";
import { FILE_PREVIEW_ZOOM } from "../lib/filePreviewTypes";
import type { FilePreviewImageProps } from "../lib/filePreviewTypes";
import { toastError } from "../lib/toastError";
import { tr } from "../mail/app/i18n/language";

/**
 * Bounded read-only image viewport.
 *
 * Displays only a capability URL the backend already admitted, with an
 * allowlisted raster/SVG MIME type rendered via `<img>` (never an active
 * document). Supports cursor-anchored wheel/pinch zoom, macOS WebKit trackpad
 * gestures, multi-touch pinch, double-click zoom toggle, drag panning, 90-deg
 * rotation, checkerboard transparency toggle, clipboard image copy, and full
 * zoom/pan parity inside the expanded lightbox.
 */

const IMAGE_MEDIA_TYPES: readonly string[] = [
  "image/png",
  "image/jpeg",
  "image/gif",
  "image/webp",
  "image/bmp",
  "image/x-icon",
  "image/vnd.microsoft.icon",
  "image/svg+xml",
];

const TRANSPARENCY_CAPABLE_TYPES = new Set([
  "image/png",
  "image/gif",
  "image/webp",
  "image/x-icon",
  "image/vnd.microsoft.icon",
  "image/svg+xml",
]);

const ZOOM_MIN_PCT = Math.round(FILE_PREVIEW_ZOOM.min * 100);
const ZOOM_MAX_PCT = Math.round(FILE_PREVIEW_ZOOM.max * 100);
const ZOOM_STEP_PCT = Math.round(FILE_PREVIEW_ZOOM.step * 100);

type ViewState = {
  readonly mode: "fit" | "zoom";
  readonly zoom: number;
  readonly pan: { readonly x: number; readonly y: number };
};

type Natural = { readonly width: number; readonly height: number };

const INITIAL_VIEW: ViewState = { mode: "fit", zoom: 100, pan: { x: 0, y: 0 } };

function clampZoom(percent: number): number {
  return Math.min(ZOOM_MAX_PCT, Math.max(ZOOM_MIN_PCT, Math.round(percent)));
}

function normalizeWheelDelta(event: WheelEvent, viewportHeight: number): number {
  let delta = event.deltaY;
  if (event.deltaMode === 1) delta *= 16;
  else if (event.deltaMode === 2) delta *= Math.max(100, viewportHeight);
  return Math.max(-600, Math.min(600, delta));
}

const CHECKERBOARD_STYLE: CSSProperties = {
  backgroundImage:
    "linear-gradient(45deg, rgb(128 128 128 / 0.16) 25%, transparent 25%), " +
    "linear-gradient(-45deg, rgb(128 128 128 / 0.16) 25%, transparent 25%), " +
    "linear-gradient(45deg, transparent 75%, rgb(128 128 128 / 0.16) 75%), " +
    "linear-gradient(-45deg, transparent 75%, rgb(128 128 128 / 0.16) 75%)",
  backgroundSize: "16px 16px",
  backgroundPosition: "0 0, 0 8px, 8px -8px, -8px 0",
};

type SafariGestureEvent = Event & {
  readonly scale?: number;
  readonly clientX?: number;
  readonly clientY?: number;
};

export function FilePreviewImage({
  payload,
  generation,
  onReload,
  onExternalOpen,
  onFailure,
}: FilePreviewImageProps) {
  const [view, setView] = useState<ViewState>(INITIAL_VIEW);
  const [rotation, setRotation] = useState(0);
  const [checkerboard, setCheckerboard] = useState(() =>
    typeof payload.mediaType === "string" && TRANSPARENCY_CAPABLE_TYPES.has(payload.mediaType),
  );
  const [natural, setNatural] = useState<Natural | null>(null);
  const [status, setStatus] = useState<"loading" | "ready" | "error">("loading");
  const [isExpanded, setIsExpanded] = useState(false);
  const [copiedImage, setCopiedImage] = useState(false);

  const viewRef = useRef(view);
  viewRef.current = view;
  const statusRef = useRef(status);
  statusRef.current = status;
  const naturalRef = useRef(natural);
  naturalRef.current = natural;
  const rotationRef = useRef(rotation);
  rotationRef.current = rotation;

  const dragRef = useRef<{ pointerId: number; startX: number; startY: number; panX: number; panY: number } | null>(null);
  const didDragRef = useRef(false);
  const activePointersRef = useRef<Map<number, { x: number; y: number }>>(new Map());
  const pinchRef = useRef<{
    startDist: number;
    startZoom: number;
    startPanX: number;
    startPanY: number;
    startMidX: number;
    startMidY: number;
  } | null>(null);
  const safariGestureBaseZoomRef = useRef<number | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const reportedRef = useRef<string | null>(null);
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const lightboxViewportRef = useRef<HTMLDivElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const expandButtonRef = useRef<HTMLButtonElement | null>(null);
  const closeButtonRef = useRef<HTMLButtonElement | null>(null);

  const mediaUrl = payload.mediaUrl;
  const supported =
    payload.kind === "image" &&
    typeof mediaUrl === "string" &&
    mediaUrl.length > 0 &&
    typeof payload.mediaType === "string" &&
    IMAGE_MEDIA_TYPES.includes(payload.mediaType);

  /** Element identity: a new request is a new DOM element, never a reused one. */
  const requestKey = `${generation}::${payload.handle}`;

  const failureRef = useRef(onFailure);
  failureRef.current = onFailure;

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  // A replacement preview is a new view: fit, unpanned, unrotated, not yet loaded.
  useEffect(() => {
    setView(INITIAL_VIEW);
    setRotation(0);
    setCheckerboard(typeof payload.mediaType === "string" && TRANSPARENCY_CAPABLE_TYPES.has(payload.mediaType));
    setNatural(null);
    setStatus("loading");
    setIsExpanded(false);
    setCopiedImage(false);
    dragRef.current = null;
    activePointersRef.current.clear();
    pinchRef.current = null;
  }, [requestKey, payload.mediaType]);

  // Metadata the renderer cannot display is reported once per request, and no
  // `img` element is ever created for it.
  useEffect(() => {
    if (supported || reportedRef.current === requestKey) return;
    reportedRef.current = requestKey;
    failureRef.current({
      reason: "UnsupportedFormat",
      message: tr(
        "This file cannot be displayed as an image in the preview.",
        "이 파일은 미리보기에서 이미지로 표시할 수 없습니다.",
      ),
      details: {
        reason: "UnsupportedFormat",
        displayName: payload.displayName,
        byteLength: payload.byteLength,
      },
    });
  }, [supported, requestKey, payload.displayName, payload.byteLength]);

  const handleLoad = useCallback((event: SyntheticEvent<HTMLImageElement>) => {
    const img = event.currentTarget;
    setNatural({ width: img.naturalWidth, height: img.naturalHeight });
    setStatus("ready");
  }, []);

  const handleError = useCallback(() => {
    setStatus("error");
    failureRef.current({
      reason: null,
      message: tr(
        "The image could not be displayed. It may be corrupt, or the preview may no longer be valid.",
        "이미지를 표시하지 못했습니다. 파일이 손상되었거나 미리보기가 만료되었을 수 있습니다.",
      ),
      details: null,
    });
  }, []);

  /**
   * The percentage Fit is actually drawing at, so the first zoom step continues
   * from what the user sees. Fit never upscales (max-w/max-h-full), hence the
   * 100 cap; an unmeasured viewport falls back to 100.
   */
  const fitPercentFor = useCallback((host: HTMLDivElement | null): number => {
    const nat = naturalRef.current;
    if (!nat || !host || nat.width <= 0 || nat.height <= 0) return 100;
    const vw = host.clientWidth;
    const vh = host.clientHeight;
    if (vw <= 0 || vh <= 0) return 100;
    const rotated = ((rotationRef.current % 180) + 180) % 180 === 90;
    const effW = rotated ? nat.height : nat.width;
    const effH = rotated ? nat.width : nat.height;
    return Math.max(1, Math.round(Math.min(100, Math.min(vw / effW, vh / effH) * 100)));
  }, []);

  const fitPercent = useCallback(() => {
    return fitPercentFor(isExpanded ? lightboxViewportRef.current : viewportRef.current);
  }, [fitPercentFor, isExpanded]);

  const setZoomPercent = useCallback((next: number) => {
    setView((current) => ({ mode: "zoom", zoom: clampZoom(next), pan: current.pan }));
  }, []);

  /** Zooms to `nextZoom` keeping the point `(clientX, clientY)` stationary inside `host`. */
  const zoomAtPoint = useCallback(
    (nextZoomRaw: number, clientX: number, clientY: number, host: HTMLDivElement | null) => {
      const nextZoom = clampZoom(nextZoomRaw);
      setView((current) => {
        const oldZoom = current.mode === "zoom" ? current.zoom : fitPercentFor(host);
        if (!host || oldZoom <= 0) {
          return { mode: "zoom", zoom: nextZoom, pan: current.pan };
        }
        const rect = host.getBoundingClientRect();
        if (rect.width <= 0 || rect.height <= 0) {
          return { mode: "zoom", zoom: nextZoom, pan: current.pan };
        }
        const ratio = nextZoom / oldZoom;
        const dx = clientX - (rect.left + rect.width / 2);
        const dy = clientY - (rect.top + rect.height / 2);
        const nextPanX = Math.round(dx - (dx - current.pan.x) * ratio);
        const nextPanY = Math.round(dy - (dy - current.pan.y) * ratio);
        return { mode: "zoom", zoom: nextZoom, pan: { x: nextPanX, y: nextPanY } };
      });
    },
    [fitPercentFor],
  );

  const resetView = useCallback(() => {
    setView(INITIAL_VIEW);
    setRotation(0);
  }, []);

  const rotateBy = useCallback((deltaDeg: number) => {
    setRotation((deg) => (((deg + deltaDeg) % 360) + 360) % 360);
  }, []);

  const handleCopyImage = useCallback(async () => {
    if (statusRef.current !== "ready") return;
    try {
      const rot = ((rotationRef.current % 360) + 360) % 360;
      const canUseDirectHandle =
        isTauri() &&
        rot === 0 &&
        (payload.mediaType === "image/png" || payload.mediaType === "image/jpeg");
      const pngBase64 = canUseDirectHandle
        ? null
        : imgRef.current
          ? rasterizeElementToPngBase64(imgRef.current, rot)
          : null;
      const ok = await copyPreviewImageToClipboard({
        handle: canUseDirectHandle ? payload.handle : null,
        pngBase64,
      });
      if (!ok) {
        toast.error(tr("Could not copy image to clipboard.", "이미지를 클립보드에 복사하지 못했습니다."));
        return;
      }
      setCopiedImage(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopiedImage(false), 1500);
    } catch (error) {
      toastError(error, tr("Could not copy image to clipboard.", "이미지를 클립보드에 복사하지 못했습니다."));
    }
  }, [payload.handle, payload.mediaType]);

  // Attach non-passive wheel and Safari/WKWebView trackpad gesture listeners to active viewport.
  const bindViewportGestures = useCallback(
    (host: HTMLDivElement | null) => {
      if (!host) return undefined;

      const onWheel = (event: WheelEvent) => {
        if (statusRef.current !== "ready") return;
        event.preventDefault();
        event.stopPropagation();

        const current = viewRef.current;
        const rect = host.getBoundingClientRect();

        // Two-finger trackpad panning (clearly horizontal non-pinch scroll while zoomed;
        // avoids macOS trackpad ±1px deltaX jitter during vertical zoom scrolls).
        if (
          !event.ctrlKey &&
          !event.metaKey &&
          current.mode === "zoom" &&
          Math.abs(event.deltaX) > Math.abs(event.deltaY) &&
          Math.abs(event.deltaX) >= 2
        ) {
          setView((prev) => ({
            ...prev,
            pan: { x: Math.round(prev.pan.x - event.deltaX), y: Math.round(prev.pan.y - event.deltaY) },
          }));
          return;
        }

        const delta = normalizeWheelDelta(event, rect.height);
        if (delta === 0) return;

        const baseZoom = current.mode === "zoom" ? current.zoom : fitPercentFor(host);
        const sensitivity = event.ctrlKey ? 0.01 : 0.0022;
        const rawNext = baseZoom * Math.exp(-delta * sensitivity);
        // Ensure a single wheel tick always moves at least 1 percentage point.
        const nextZoom =
          Math.round(rawNext) === baseZoom
            ? baseZoom + (delta < 0 ? 1 : -1)
            : rawNext;
        zoomAtPoint(nextZoom, event.clientX, event.clientY, host);
      };

      const onGestureStart = (rawEvent: Event) => {
        if (statusRef.current !== "ready") return;
        rawEvent.preventDefault();
        const current = viewRef.current;
        safariGestureBaseZoomRef.current = current.mode === "zoom" ? current.zoom : fitPercentFor(host);
      };

      const onGestureChange = (rawEvent: Event) => {
        if (statusRef.current !== "ready") return;
        const event = rawEvent as SafariGestureEvent;
        event.preventDefault();
        const base = safariGestureBaseZoomRef.current;
        const scale = typeof event.scale === "number" && Number.isFinite(event.scale) ? event.scale : null;
        if (base === null || scale === null || scale <= 0) return;
        const rect = host.getBoundingClientRect();
        const cx = typeof event.clientX === "number" ? event.clientX : rect.left + rect.width / 2;
        const cy = typeof event.clientY === "number" ? event.clientY : rect.top + rect.height / 2;
        zoomAtPoint(base * scale, cx, cy, host);
      };

      const onGestureEnd = () => {
        safariGestureBaseZoomRef.current = null;
      };

      host.addEventListener("wheel", onWheel, { passive: false });
      host.addEventListener("gesturestart", onGestureStart, { passive: false } as AddEventListenerOptions);
      host.addEventListener("gesturechange", onGestureChange, { passive: false } as AddEventListenerOptions);
      host.addEventListener("gestureend", onGestureEnd);
      return () => {
        host.removeEventListener("wheel", onWheel);
        host.removeEventListener("gesturestart", onGestureStart);
        host.removeEventListener("gesturechange", onGestureChange);
        host.removeEventListener("gestureend", onGestureEnd);
      };
    },
    [fitPercentFor, zoomAtPoint],
  );

  useEffect(() => bindViewportGestures(viewportRef.current), [bindViewportGestures, supported, requestKey]);
  useEffect(
    () => (isExpanded ? bindViewportGestures(lightboxViewportRef.current) : undefined),
    [bindViewportGestures, isExpanded],
  );

  const handlePointerDown = useCallback(
    (event: ReactPointerEvent<HTMLDivElement>) => {
      if (statusRef.current !== "ready" || event.button !== 0) return;
      event.currentTarget.setPointerCapture?.(event.pointerId);
      activePointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });

      if (activePointersRef.current.size === 2) {
        // Begin 2-finger touch pinch zoom.
        dragRef.current = null;
        const [a, b] = [...activePointersRef.current.values()];
        const dist = Math.hypot(b.x - a.x, b.y - a.y);
        const current = viewRef.current;
        pinchRef.current = {
          startDist: Math.max(1, dist),
          startZoom: current.mode === "zoom" ? current.zoom : fitPercentFor(event.currentTarget),
          startPanX: current.pan.x,
          startPanY: current.pan.y,
          startMidX: (a.x + b.x) / 2,
          startMidY: (a.y + b.y) / 2,
        };
        return;
      }

      if (activePointersRef.current.size === 1) {
        pinchRef.current = null;
        didDragRef.current = false;
        const current = viewRef.current;
        dragRef.current = {
          pointerId: event.pointerId,
          startX: event.clientX,
          startY: event.clientY,
          panX: current.pan.x,
          panY: current.pan.y,
        };
      }
    },
    [fitPercentFor],
  );

  const handlePointerMove = useCallback((event: ReactPointerEvent<HTMLDivElement>) => {
    if (activePointersRef.current.has(event.pointerId)) {
      activePointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
    }

    const pinch = pinchRef.current;
    if (pinch && activePointersRef.current.size === 2) {
      const [a, b] = [...activePointersRef.current.values()];
      const dist = Math.max(1, Math.hypot(b.x - a.x, b.y - a.y));
      const midX = (a.x + b.x) / 2;
      const midY = (a.y + b.y) / 2;
      const nextZoom = clampZoom(pinch.startZoom * (dist / pinch.startDist));
      setView({
        mode: "zoom",
        zoom: nextZoom,
        pan: {
          x: Math.round(pinch.startPanX + (midX - pinch.startMidX)),
          y: Math.round(pinch.startPanY + (midY - pinch.startMidY)),
        },
      });
      return;
    }

    const drag = dragRef.current;
    if (!drag || drag.pointerId !== event.pointerId) return;
    const dx = event.clientX - drag.startX;
    const dy = event.clientY - drag.startY;
    if (Math.hypot(dx, dy) > 4) didDragRef.current = true;
    const x = drag.panX + dx;
    const y = drag.panY + dy;
    setView((current) => ({ ...current, pan: { x, y } }));
  }, []);

  const endDrag = useCallback((event: ReactPointerEvent<HTMLDivElement>) => {
    activePointersRef.current.delete(event.pointerId);
    if (activePointersRef.current.size < 2) {
      pinchRef.current = null;
    }
    const drag = dragRef.current;
    if (drag && drag.pointerId === event.pointerId) {
      dragRef.current = null;
    }
    if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
  }, []);

  const handleDoubleClick = useCallback(
    (event: ReactMouseEvent<HTMLDivElement>) => {
      if (statusRef.current !== "ready") return;
      const current = viewRef.current;
      const fit = fitPercentFor(event.currentTarget);
      if (current.mode === "zoom" && current.zoom > fit) {
        setView(INITIAL_VIEW);
      } else {
        const targetZoom = clampZoom(Math.max(100, fit * 2));
        zoomAtPoint(targetZoom, event.clientX, event.clientY, event.currentTarget);
      }
    },
    [fitPercentFor, zoomAtPoint],
  );

  const handleViewportKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (statusRef.current !== "ready") return;
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "c") {
        const sel = window.getSelection?.()?.toString() ?? "";
        if (!sel) {
          event.preventDefault();
          void handleCopyImage();
        }
        return;
      }
      if (event.altKey) return;
      if (event.key === "+" || event.key === "=") {
        event.preventDefault();
        const current = viewRef.current;
        setZoomPercent((current.mode === "zoom" ? current.zoom : fitPercent()) + ZOOM_STEP_PCT);
      } else if (event.key === "-" || event.key === "_") {
        event.preventDefault();
        const current = viewRef.current;
        setZoomPercent((current.mode === "zoom" ? current.zoom : fitPercent()) - ZOOM_STEP_PCT);
      } else if (!event.metaKey && !event.ctrlKey && event.key === "0") {
        event.preventDefault();
        setView(INITIAL_VIEW);
      } else if (!event.metaKey && !event.ctrlKey && event.key === "1") {
        event.preventDefault();
        setView({ mode: "zoom", zoom: 100, pan: { x: 0, y: 0 } });
      } else if (!event.metaKey && !event.ctrlKey && event.key === "r") {
        event.preventDefault();
        rotateBy(90);
      } else if (!event.metaKey && !event.ctrlKey && event.key === "R") {
        event.preventDefault();
        rotateBy(-90);
      }
    },
    [fitPercent, handleCopyImage, rotateBy, setZoomPercent],
  );

  const openExpanded = useCallback(() => {
    if (status === "ready") {
      setIsExpanded(true);
    }
  }, [status]);

  const closeExpanded = useCallback(() => {
    setIsExpanded(false);
    expandButtonRef.current?.focus();
  }, []);

  useEffect(() => {
    if (isExpanded) closeButtonRef.current?.focus();
  }, [isExpanded]);

  // Escape is handled on the lightbox itself and stops there, so it closes only
  // the lightbox and never also reaches the modal's own Escape handling.
  const handleLightboxKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      if (event.key === "Escape") {
        event.stopPropagation();
        event.preventDefault();
        closeExpanded();
        return;
      }
      handleViewportKeyDown(event);
    },
    [closeExpanded, handleViewportKeyDown],
  );

  if (!supported) {
    return (
      <div
        data-testid="file-preview-image-unsupported"
        className="flex h-full w-full flex-col items-center justify-center gap-3 bg-background p-6 text-center"
      >
        <p className="text-sm font-medium text-foreground">
          {tr("This image format cannot be previewed", "이 이미지 형식은 미리 볼 수 없습니다")}
        </p>
        <p className="max-w-sm text-xs text-muted-foreground">
          {tr(
            `${payload.displayName} (${formatPreviewBytes(payload.byteLength)}) is not one of the supported PNG, JPEG, GIF or WebP images. Open it externally to view it.`,
            `${payload.displayName} (${formatPreviewBytes(payload.byteLength)}) 파일은 지원하는 PNG, JPEG, GIF, WebP 이미지 형식이 아닙니다. 외부 앱으로 열어 확인하세요.`,
          )}
        </p>
        <div className="flex items-center gap-2">
          <ActionButton label="Open externally" icon={<ExternalLink className="size-3.5" />} onClick={onExternalOpen} />
          <ActionButton label="Reload file" icon={<RefreshCw className="size-3.5" />} onClick={onReload} />
        </div>
      </div>
    );
  }

  const zoomed = view.mode === "zoom";
  const panned = view.pan.x !== 0 || view.pan.y !== 0;
  const imageWidth = zoomed && natural ? `${(natural.width * view.zoom) / 100}px` : undefined;

  const transformParts: string[] = [];
  if (panned) transformParts.push(`translate(${view.pan.x}px, ${view.pan.y}px)`);
  if (rotation !== 0) transformParts.push(`rotate(${rotation}deg)`);
  const canvasStyle: CSSProperties | undefined =
    transformParts.length > 0 ? { transform: transformParts.join(" ") } : undefined;

  const renderControls = (inLightbox: boolean) => (
    <div
      className={cn(
        "flex h-9 shrink-0 items-center gap-1.5 px-2",
        inLightbox
          ? "rounded-lg border border-border/60 bg-popover/95 text-popover-foreground shadow-lg"
          : "border-t border-border bg-card",
      )}
    >
      <span
        data-testid={inLightbox ? "file-preview-image-lightbox-zoom" : "file-preview-image-zoom"}
        className="min-w-10 font-mono text-[11px] tabular-nums text-muted-foreground"
      >
        {zoomed ? `${view.zoom}%` : "Fit"}
      </span>
      {natural ? (
        <span
          data-testid={inLightbox ? undefined : "file-preview-image-dimensions"}
          className="hidden sm:inline font-mono text-[11px] tabular-nums text-muted-foreground/70"
        >
          {natural.width} &#215; {natural.height}
        </span>
      ) : null}
      {payload.byteLength > 0 ? (
        <span className="hidden md:inline font-mono text-[11px] text-muted-foreground/60">
          · {formatPreviewBytes(payload.byteLength)}
        </span>
      ) : null}
      {rotation !== 0 ? (
        <span
          data-testid={inLightbox ? undefined : "file-preview-image-rotation"}
          className="font-mono text-[11px] text-muted-foreground/80"
        >
          {rotation}°
        </span>
      ) : null}
      <span className="flex-1" />
      <IconButton
        label="Zoom out"
        size="sm"
        disabled={status !== "ready" || (zoomed && view.zoom <= ZOOM_MIN_PCT)}
        onClick={() => setZoomPercent((zoomed ? view.zoom : fitPercent()) - ZOOM_STEP_PCT)}
      >
        <Minus className="size-3.5" />
      </IconButton>
      <IconButton
        label="Zoom in"
        size="sm"
        disabled={status !== "ready" || (zoomed && view.zoom >= ZOOM_MAX_PCT)}
        onClick={() => setZoomPercent((zoomed ? view.zoom : fitPercent()) + ZOOM_STEP_PCT)}
      >
        <Plus className="size-3.5" />
      </IconButton>
      <IconButton
        label="Fit"
        size="sm"
        disabled={status !== "ready" || (!zoomed && !panned)}
        onClick={() => setView(INITIAL_VIEW)}
      >
        <Maximize2 className="size-3.5" />
      </IconButton>
      <IconButton
        label="Actual size"
        size="sm"
        disabled={status !== "ready"}
        onClick={() => setView({ mode: "zoom", zoom: 100, pan: { x: 0, y: 0 } })}
      >
        <Scan className="size-3.5" />
      </IconButton>
      <IconButton
        label="Rotate 90°"
        data-testid={inLightbox ? undefined : "file-preview-image-rotate"}
        size="sm"
        disabled={status !== "ready"}
        onClick={() => rotateBy(90)}
      >
        <RotateCw className="size-3.5" />
      </IconButton>
      <IconButton
        label="Toggle checkerboard background"
        data-testid={inLightbox ? undefined : "file-preview-image-checkerboard"}
        aria-pressed={checkerboard}
        size="sm"
        className={checkerboard ? "bg-accent text-foreground" : undefined}
        onClick={() => setCheckerboard((prev) => !prev)}
      >
        <Grid2x2 className="size-3.5" />
      </IconButton>
      <IconButton
        label={copiedImage ? "Image copied" : "Copy image"}
        data-testid={inLightbox ? undefined : "file-preview-image-copy"}
        size="sm"
        disabled={status !== "ready"}
        onClick={() => void handleCopyImage()}
      >
        {copiedImage ? <Check className="size-3.5 text-status-success" /> : <Copy className="size-3.5" />}
      </IconButton>
      {!inLightbox ? (
        <button
          ref={expandButtonRef}
          type="button"
          aria-label="Expand image"
          title="Expand image"
          data-testid="file-preview-image-expand"
          disabled={status !== "ready"}
          onClick={openExpanded}
          className={cn(
            "inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors",
            "hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            "disabled:pointer-events-none disabled:opacity-40",
          )}
        >
          <Maximize2 className="size-3.5" />
        </button>
      ) : null}
      <IconButton label="Reset view" size="sm" onClick={resetView}>
        <RotateCcw className="size-3.5" />
      </IconButton>
    </div>
  );

  return (
    <div data-testid="file-preview-image" className="flex h-full min-h-0 w-full flex-col bg-background">
      <div
        ref={viewportRef}
        data-testid="file-preview-image-viewport"
        data-checkerboard={checkerboard ? "true" : "false"}
        role="group"
        tabIndex={0}
        aria-label={`${payload.displayName} image viewport`}
        style={checkerboard ? CHECKERBOARD_STYLE : undefined}
        className={cn(
          "relative flex min-h-0 flex-1 items-center justify-center overflow-hidden outline-none",
          status === "ready" ? "cursor-grab touch-none active:cursor-grabbing" : null,
        )}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onDoubleClick={handleDoubleClick}
        onKeyDown={handleViewportKeyDown}
      >
        <div
          data-testid="file-preview-image-canvas"
          className={cn(
            "flex items-center justify-center will-change-transform",
            zoomed ? "shrink-0" : "max-h-full max-w-full",
          )}
          style={canvasStyle}
        >
          <img
            ref={imgRef}
            key={requestKey}
            src={mediaUrl ?? undefined}
            crossOrigin="anonymous"
            alt={payload.displayName}
            draggable={false}
            decoding="async"
            onLoad={handleLoad}
            onError={handleError}
            className={cn(
              "select-none",
              zoomed ? "shrink-0 max-h-none max-w-none" : "max-h-full max-w-full object-contain",
            )}
            style={imageWidth ? { width: imageWidth, height: "auto" } : undefined}
          />
        </div>
      </div>

      {renderControls(false)}

      {isExpanded && mediaUrl ? (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="Expanded image"
          data-testid="file-preview-image-lightbox"
          className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-black/85 p-4"
          onKeyDown={handleLightboxKeyDown}
          onClick={(event) => {
            if (event.target === event.currentTarget) {
              closeExpanded();
            }
          }}
        >
          <button
            ref={closeButtonRef}
            type="button"
            aria-label="Close expanded image"
            data-testid="file-preview-image-lightbox-close"
            onClick={closeExpanded}
            className={cn(
              "absolute right-4 top-4 z-10 flex size-8 items-center justify-center rounded-md",
              "bg-black/60 text-white transition-colors hover:bg-black/90",
              "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white",
            )}
          >
            <X className="size-4" />
          </button>
          <div
            ref={lightboxViewportRef}
            data-testid="file-preview-image-lightbox-viewport"
            tabIndex={0}
            style={checkerboard ? CHECKERBOARD_STYLE : undefined}
            className="relative flex min-h-0 w-full flex-1 cursor-grab touch-none items-center justify-center overflow-hidden outline-none active:cursor-grabbing"
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={endDrag}
            onPointerCancel={endDrag}
            onDoubleClick={handleDoubleClick}
            onClick={(event) => {
              if (didDragRef.current) {
                didDragRef.current = false;
                return;
              }
              if (event.target === event.currentTarget && !panned && !zoomed) {
                closeExpanded();
              }
            }}
          >
            <div
              data-testid="file-preview-image-lightbox-canvas"
              className={cn(
                "flex items-center justify-center will-change-transform",
                zoomed ? "shrink-0" : "max-h-full max-w-full",
              )}
              style={canvasStyle}
            >
              <img
                src={mediaUrl}
                crossOrigin="anonymous"
                alt={payload.displayName}
                draggable={false}
                className={cn(
                  "select-none",
                  zoomed ? "shrink-0 max-h-none max-w-none" : "max-h-full max-w-full object-contain",
                )}
                style={imageWidth ? { width: imageWidth, height: "auto" } : undefined}
              />
            </div>
          </div>
          <div className="mt-3 z-10" onClick={(event) => event.stopPropagation()}>
            {renderControls(true)}
          </div>
        </div>
      ) : null}
    </div>
  );
}

function ActionButton({
  label,
  icon,
  onClick,
}: {
  label: string;
  icon: ReactNode;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "flex items-center gap-1.5 rounded-md border border-border px-2.5 py-1 text-xs text-foreground",
        "hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
      )}
    >
      {icon}
      <span>{label}</span>
    </button>
  );
}
