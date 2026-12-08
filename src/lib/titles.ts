import type { MediaItem } from './types';

/** A title stored on this device by Sync, rather than one streamed from somewhere. */
export const isSyncedCopy = (item: MediaItem): boolean =>
  (!!item.streamUrl && item.streamUrl.includes('/lantern-synced/')) || item.id.startsWith('synced:');

/**
 * What a title is wherever it is kept; the same rule as `media::title_key`.
 *
 * Progress and ratings follow this, so it is deliberately loose: it has to
 * match the same film under two file names.
 */
export const titleKeyOf = (item: MediaItem): string => {
  const plain = (item.series ?? item.title).toLowerCase().replace(/[^\p{L}\p{N}]/gu, '');
  return item.season != null && item.episode != null
    ? `${plain}|s${item.season}e${item.episode}`
    : plain;
};

/**
 * The same, tightened for deciding that two entries are one title.
 *
 * `titleKeyOf` of an unnumbered episode is just its series, so two different
 * specials of one show - a different film each, both "Series Name" - looked
 * like the same entry and one of them vanished from the shelf. Without a
 * season and episode, the title has to match as well.
 */
const sameTitleKey = (item: MediaItem): string => {
  const key = titleKeyOf(item);
  if (item.series && (item.season == null || item.episode == null)) {
    return `${key}|${item.title.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '')}`;
  }
  return key;
};

/** The same cut, not another film that shares a name. Unknown lengths are given the benefit of the doubt. */
const sameCut = (a: MediaItem, b: MediaItem): boolean =>
  !a.durationSec || !b.durationSec || Math.abs(a.durationSec - b.durationSec) <= 30;

/**
 * Which copy stands for a title when several devices have it. Lower wins.
 *
 *  0  this device's own file: nothing to stream, and the only one that can be
 *     rated, moved, or opened in File Explorer from here.
 *  1  a peer's original: it carries the tick that removes a synced copy.
 *  2  a copy Sync stored here: it takes over the moment the original goes.
 */
const rank = (i: MediaItem): number => (isSyncedCopy(i) ? 2 : i.peerId ? 1 : 0);

/**
 * One entry per title, however many devices are publishing it.
 *
 * Coraline on this computer and on HotPot's was two cards, twice in Continue
 * watching and twice in Watch again, each a tick-box away from the other. The
 * earlier rule only hid a synced copy beside its original, so a film that two
 * people simply both own - the ordinary case on a shared network - was listed
 * once per owner.
 *
 * The copy kept is the one nearest to this device (see `rank`); the others go
 * only if they are the same cut, so a director's cut and the theatrical one
 * stay apart. Within one rank the earlier entry wins, which keeps the order
 * the list came in. Progress follows the title rather than the entry, so
 * nothing is lost by showing one.
 */
export function oneOfEach(list: MediaItem[]): MediaItem[] {
  const kept = new Map<string, MediaItem[]>();
  const keep = new Set<MediaItem>();

  // Best copy first; the sort is stable, so ties keep the incoming order.
  const ranked = list.map((item, at) => ({ item, at })).sort((a, b) => rank(a.item) - rank(b.item) || a.at - b.at);
  for (const { item } of ranked) {
    const key = sameTitleKey(item);
    const held = kept.get(key) ?? [];
    if (held.some((h) => sameCut(h, item))) continue;
    kept.set(key, [...held, item]);
    keep.add(item);
  }

  return list.filter((i) => keep.has(i));
}
