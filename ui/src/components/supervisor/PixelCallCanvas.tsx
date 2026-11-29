import { useEffect, useRef } from "react";

const BAYER_4X4 = [
  0 / 16, 8 / 16, 2 / 16, 10 / 16,
  12 / 16, 4 / 16, 14 / 16, 6 / 16,
  3 / 16, 11 / 16, 1 / 16, 9 / 16,
  15 / 16, 7 / 16, 13 / 16, 5 / 16,
];

const SPEAKING_RAMP = ["#111a2e", "#1c315e", "#2650a8", "#346bf1", "#60a5fa", "#dbeafe"];

function clamp(value: number, low = 0, high = 1): number {
  return Math.min(high, Math.max(low, value));
}

function gauss(x: number, mean: number, spread: number): number {
  return Math.exp(-(((x - mean) / spread) ** 2));
}

export function drawSpeakingPixelFrame(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  dpr: number,
  nowSec: number,
): void {
  const step = 5;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, width, height);

  const cx = width * 0.5;
  const cy = height * 0.5;
  const rad = Math.min(width, height) * 0.44;
  const bp = (nowSec % 0.92) / 0.92;
  const beat = Math.max(gauss(bp, 0.1, 0.055), 0.78 * gauss(bp, 0.28, 0.048));
  const ringRadius = ((bp - 0.06 + 1) % 1) * 1.35;

  const cols = Math.floor(width / step);
  const rows = Math.floor(height / step);
  const hasPath2D = typeof Path2D !== "undefined";
  const buckets = hasPath2D ? SPEAKING_RAMP.map(() => new Path2D()) : null;
  const bgDots = hasPath2D ? new Path2D() : null;

  for (let gy = 0; gy < rows; gy += 1) {
    const y = gy * step + step * 0.5;
    const ny = (y - cy) / rad;
    for (let gx = 0; gx < cols; gx += 1) {
      const x = gx * step + step * 0.5;
      const nx = (x - cx) / rad;
      const dist = Math.hypot(nx, ny);
      const u = cols > 0 ? gx / cols : 0;

      const voice =
        0.32 + 0.3 * Math.abs(Math.sin(nowSec * 6.4 + u * 9.5) * Math.cos(nowSec * 3.1 - u * 4.2));
      const band =
        Math.exp(-((Math.abs(ny) / (0.14 + voice * 0.65)) ** 2.4)) *
        Math.exp(-(((u - 0.5) / 0.4) ** 2));
      const ring = gauss(dist, ringRadius, 0.11) * Math.max(0, 1 - ringRadius * 0.82) * 0.68;
      const core = Math.exp(-((dist / (0.34 + 0.16 * beat)) ** 2) * 2.0) * 0.82;
      const edge = clamp(1 - Math.hypot((x - cx) / (width * 0.52), (y - cy) / (height * 0.52)) ** 2.4);
      const v = Math.max(band * 0.95, ring, core) * edge;

      const bayer = BAYER_4X4[(gy & 3) * 4 + (gx & 3)] ?? 0;
      if (v < 0.055) {
        if (((gx + gy) & 1) === 0 && edge > 0.12) {
          if (bgDots) bgDots.rect(Math.floor(x - 1), Math.floor(y - 1), 2, 2);
          else {
            ctx.fillStyle = "#16191e";
            ctx.fillRect(Math.floor(x - 1), Math.floor(y - 1), 2, 2);
          }
        }
        continue;
      }

      const dithered = clamp(v + (bayer - 0.5) * 0.24);
      const level = Math.min(SPEAKING_RAMP.length - 1, Math.floor(dithered * SPEAKING_RAMP.length));
      const size = level >= 4 ? 3.5 : level >= 2 ? 3 : 2;
      const half = size * 0.5;
      if (buckets) {
        buckets[level]?.rect(Math.round(x - half), Math.round(y - half), size, size);
      } else {
        ctx.fillStyle = SPEAKING_RAMP[level] ?? SPEAKING_RAMP[0];
        ctx.fillRect(Math.round(x - half), Math.round(y - half), size, size);
      }
    }
  }

  if (bgDots && buckets) {
    ctx.fillStyle = "#16191e";
    ctx.fill(bgDots);
    for (let i = 0; i < SPEAKING_RAMP.length; i += 1) {
      ctx.fillStyle = SPEAKING_RAMP[i] ?? SPEAKING_RAMP[0];
      const bucket = buckets[i];
      if (bucket) ctx.fill(bucket);
    }
  }
}

export function PixelCallCanvas({ className }: { readonly className?: string }) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    let ctx: CanvasRenderingContext2D | null = null;
    try {
      ctx = canvas.getContext("2d");
    } catch {
      return;
    }
    if (!ctx) return;

    const reducedMotion =
      typeof window !== "undefined" &&
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches;

    let width = 320;
    let height = 220;
    let dpr = 1;

    const resize = () => {
      const rect = canvas.getBoundingClientRect();
      width = Math.max(200, Math.round(rect.width || 320));
      height = Math.max(160, Math.round(rect.height || 220));
      dpr = Math.min(2, window.devicePixelRatio || 1);
      canvas.width = Math.round(width * dpr);
      canvas.height = Math.round(height * dpr);
    };

    resize();
    window.addEventListener("resize", resize, { passive: true });

    if (reducedMotion) {
      drawSpeakingPixelFrame(ctx, width, height, dpr, 0.12);
      return () => {
        window.removeEventListener("resize", resize);
      };
    }

    let rafId = 0;
    const start = performance.now();
    const tick = (now: number) => {
      if (!ctx) return;
      drawSpeakingPixelFrame(ctx, width, height, dpr, (now - start) / 1000);
      rafId = window.requestAnimationFrame(tick);
    };
    rafId = window.requestAnimationFrame(tick);

    return () => {
      window.cancelAnimationFrame(rafId);
      window.removeEventListener("resize", resize);
    };
  }, []);

  return <canvas ref={canvasRef} data-testid="voice-call-pixel-canvas" className={className} />;
}
