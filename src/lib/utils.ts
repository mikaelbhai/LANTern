import type { Message, Transfer } from './types';

export function cn(...parts: unknown[]): string {
  return parts.filter((p): p is string => typeof p === 'string' && p.length > 0).join(' ');
}

/**
 * Whether a message can be forwarded right now.
 *
 * A deleted message has nothing left to send. A disk-backed attachment whose
 * transfer has not finished has no local file behind it yet on this device -
 * offering Forward for it would either send nothing or send a half file, and
 * neither is something to do silently, so the action is disabled instead.
 */
export function canForwardMessage(message: Message, transfers: Record<string, Transfer>): boolean {
  if (message.deleted) return false;
  return message.attachments.every((a) => !a.transferId || transfers[a.transferId]?.state === 'done');
}

export const uid = (): string =>
  Date.now().toString(36) + Math.random().toString(36).slice(2, 9);

export const clamp = (v: number, lo: number, hi: number) =>
  Math.min(hi, Math.max(lo, v));

export function formatBytes(n: number, digits = 1): string {
  if (!Number.isFinite(n) || n <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.min(units.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
  const v = n / 1024 ** i;
  return `${v.toFixed(i === 0 ? 0 : digits)} ${units[i]}`;
}

export function formatSpeed(bps: number): string {
  return `${formatBytes(bps)}/s`;
}

export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (x: number) => String(x).padStart(2, '0');
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

export function formatEta(bytesLeft: number, bps: number): string {
  if (bps <= 0) return '—';
  return formatDuration((bytesLeft / bps) * 1000);
}

export function relativeTime(ts: number, now = Date.now()): string {
  const d = Math.floor((now - ts) / 1000);
  if (d < 5) return 'now';
  if (d < 60) return `${d}s ago`;
  if (d < 3600) return `${Math.floor(d / 60)}m ago`;
  if (d < 86400) return `${Math.floor(d / 3600)}h ago`;
  if (d < 604800) return `${Math.floor(d / 86400)}d ago`;
  return new Date(ts).toLocaleDateString();
}

/**
 * The right-hand timestamp on a list row.
 *
 * Not `relativeTime`: "4h ago" beside every row turns a list into arithmetic.
 * A list wants the same answer a phone's message list gives - a clock time
 * today, a word for the last week, a date beyond that.
 */
export function whenLabel(ts: number, now = Date.now()): string {
  if (!ts) return '';
  const age = now - ts;
  if (age < 60_000) return 'now';

  const d = new Date(ts);
  const today = new Date(now);
  const sameDay = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
  if (sameDay(d, today)) return clockTime(ts);

  const yesterday = new Date(now);
  yesterday.setDate(today.getDate() - 1);
  if (sameDay(d, yesterday)) return 'Yesterday';

  if (age < 7 * 86_400_000) return d.toLocaleDateString([], { weekday: 'short' });
  return d.toLocaleDateString([], { day: 'numeric', month: 'numeric', year: '2-digit' });
}

export function clockTime(ts: number): string {
  return new Date(ts).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}

export function exactTime(ts: number): string {
  return new Date(ts).toLocaleString([], {
    weekday: 'short',
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}

export function dayLabel(ts: number): string {
  const d = new Date(ts);
  const today = new Date();
  const yest = new Date();
  yest.setDate(today.getDate() - 1);
  const same = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  if (same(d, today)) return 'Today';
  if (same(d, yest)) return 'Yesterday';
  return d.toLocaleDateString([], {
    weekday: 'long',
    month: 'long',
    day: 'numeric',
    ...(d.getFullYear() !== today.getFullYear() ? { year: 'numeric' } : {}),
  });
}

export function dayKey(ts: number): string {
  const d = new Date(ts);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

/** Deterministic 32-bit hash — used for seeded deals and colour picking. */
export function hashCode(s: string): number {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

/** Mulberry32 — small, fast, seedable PRNG for reproducible card deals. */
export function seededRandom(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export function shuffle<T>(arr: T[], rnd: () => number = Math.random): T[] {
  const out = [...arr];
  for (let i = out.length - 1; i > 0; i--) {
    const j = Math.floor(rnd() * (i + 1));
    [out[i], out[j]] = [out[j], out[i]];
  }
  return out;
}

export function mimeKind(mime: string, name = ''): 'image' | 'video' | 'audio' | 'file' {
  if (mime.startsWith('image/')) return 'image';
  if (mime.startsWith('video/')) return 'video';
  if (mime.startsWith('audio/')) return 'audio';
  const ext = name.split('.').pop()?.toLowerCase() ?? '';
  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'svg', 'avif'].includes(ext)) return 'image';
  if (['mp4', 'webm', 'mkv', 'mov'].includes(ext)) return 'video';
  if (['mp3', 'wav', 'ogg', 'flac', 'm4a'].includes(ext)) return 'audio';
  return 'file';
}

/** An address on a tailnet: Tailscale's 100.64.0.0/10, or its IPv6 range fd7a:115c:a1e0::/48. */
export function isTailnetAddress(address?: string | null): boolean {
  if (!address) return false;
  const v4 = address.match(/^100.(d{1,3}).d{1,3}.d{1,3}$/);
  if (v4) return Number(v4[1]) >= 64 && Number(v4[1]) <= 127;
  return address.toLowerCase().startsWith('fd7a:115c:a1e0:');
}

/**
 * Whether the link to a peer goes over a tailnet rather than a network both are on.
 *
 * The address this device reaches them from says it plainly: a 100.x one is the
 * tunnel's. With no live link to read that from, a peer known only by tailnet
 * addresses is remote all the same.
 */
export function isRemote(peer?: { localAddress?: string; ip?: string; addresses?: string[] } | null): boolean {
  if (!peer) return false;
  if (peer.localAddress) return isTailnetAddress(peer.localAddress);
  const known = peer.addresses?.length ? peer.addresses : peer.ip ? [peer.ip] : [];
  return known.length > 0 && known.every(isTailnetAddress);
}

export function osLabel(os: string): string {
  return (
    { windows: 'Windows', linux: 'Linux', macos: 'macOS', android: 'Android' }[os] ??
    'Unknown'
  );
}

export function osGlyph(os: string): string {
  return { windows: '🪟', linux: '🐧', macos: '🍎', android: '🤖' }[os] ?? '💻';
}

export function initials(name: string): string {
  const parts = name.trim().split(/[\s\-_.]+/).filter(Boolean);
  if (!parts.length) return '?';
  if (parts.length === 1) return parts[0].slice(0, 2).toUpperCase();
  return (parts[0][0] + parts[1][0]).toUpperCase();
}

export function download(filename: string, content: string, mime = 'text/plain') {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export async function fileToDataUrl(file: File | Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result as string);
    r.onerror = reject;
    r.readAsDataURL(file);
  });
}

/**
 * A picture, cropped to a square and scaled down, as a PNG data URL.
 *
 * For a profile picture: it travels inline in the profile-info envelope sent
 * to every peer (see `profile_send`'s own `MAX_AVATAR_BYTES` backstop in
 * commands.rs, which this is the frontend half of), on the same link as
 * chat and call signalling — a multi-megabyte phone photo sent as-is would
 * stall every message behind it. Cropped to the centre square rather than
 * squashed, so a portrait photo does not come out looking stretched.
 */
export async function squareImageDataUrl(file: File | Blob, size = 128): Promise<string> {
  const url = URL.createObjectURL(file);
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image();
      el.onload = () => resolve(el);
      el.onerror = () => reject(new Error('could not read that image'));
      el.src = url;
    });

    const side = Math.min(img.naturalWidth, img.naturalHeight);
    const sx = (img.naturalWidth - side) / 2;
    const sy = (img.naturalHeight - side) / 2;

    const canvas = document.createElement('canvas');
    canvas.width = size;
    canvas.height = size;
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('could not resize that image');
    ctx.drawImage(img, sx, sy, side, side, 0, 0, size, size);

    return canvas.toDataURL('image/png');
  } finally {
    URL.revokeObjectURL(url);
  }
}
