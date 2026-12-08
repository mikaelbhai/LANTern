import type { MediaItem } from './types';

/**
 * Groups the library into series and sagas.
 *
 * Two things get folded together: episodes that share a series name (seasons
 * within them), and films whose titles differ only by a sequel marker —
 * "Northern Lantern" and "Northern Lantern II" belong on one shelf. Grouping is
 * deliberately conservative: a single title never forms a collection on its
 * own, because a wrong merge is far more annoying than a missed one.
 *
 * Every decision here can be overridden by the user, and overrides win.
 */

export type CollectionKind = 'series' | 'saga';

export interface Collection {
  /** Stable key derived from the grouping, or the user's chosen key. */
  key: string;
  title: string;
  kind: CollectionKind;
  items: MediaItem[];
  /** Episodes bucketed by season, for series. */
  seasons: { season: number; items: MediaItem[] }[];
}

export interface Grouping {
  collections: Collection[];
  /** Titles that belong to no collection. */
  singles: MediaItem[];
}

export interface Overrides {
  /** Item id → collection key the user filed it under. */
  itemToKey: Record<string, string>;
  /** Collection key → display title the user chose. */
  titles: Record<string, string>;
  /** Item ids the user explicitly pulled out of any collection. */
  detached: string[];
  /**
   * Collection keys, in an order somebody once dragged them into.
   *
   * No longer read: shelves of series and collections are alphabetical and stay
   * that way, because a show jumping to the front of the shelf on a stray drag
   * was never something anybody wanted. Kept in the stored shape so older saved
   * data still loads.
   */
  order: string[];
  /**
   * Collection key -> the titles in it, in the order the host put them.
   *
   * Only for groups the host made by hand (see `authoredKeys`); a season is
   * never reordered, it is what the filenames say. Titles added later, and any
   * not named here, follow in the order they would have had.
   */
  memberOrder?: Record<string, string[]>;
}

/** The collection keys a person created, as opposed to ones worked out from filenames. */
export function authoredKeys(overrides: Overrides): Set<string> {
  return new Set(Object.values(overrides.itemToKey));
}

export const emptyOverrides = (): Overrides => ({
  itemToKey: {},
  titles: {},
  detached: [],
  order: [],
  memberOrder: {},
});

const ROMAN: Record<string, number> = {
  i: 1, ii: 2, iii: 3, iv: 4, v: 5,
  vi: 6, vii: 7, viii: 8, ix: 9, x: 10,
};

/**
 * Splits a film title into the part that identifies the saga and its ordinal.
 *
 * Only trailing markers count. A leading number is part of the name ("2001"),
 * and a four-digit trailing number is a year, not a sequel.
 */
export function splitSequel(title: string): { base: string; ordinal: number | null } {
  const trimmed = title.trim();

  const patterns: RegExp[] = [
    /^(.*?)[\s:–-]+(?:part|chapter|vol\.?|volume|book)\s+([0-9]{1,2}|[ivx]{1,4})$/i,
    /^(.*?)\s+([0-9]{1,2})$/,
    /^(.*?)\s+([ivx]{1,4})$/i,
  ];

  for (const pattern of patterns) {
    const match = trimmed.match(pattern);
    if (!match) continue;

    const base = match[1].trim();
    const raw = match[2].toLowerCase();
    // A bare "2001" is a year or part of the name, not a second instalment.
    if (/^\d+$/.test(raw) && raw.length >= 3) continue;
    if (base.length < 2) continue;

    const ordinal = /^\d+$/.test(raw) ? parseInt(raw, 10) : (ROMAN[raw] ?? null);
    if (ordinal === null || ordinal < 2 || ordinal > 30) continue;

    return { base, ordinal };
  }

  return { base: trimmed, ordinal: null };
}

/**
 * Story order for the sagas whose files say nothing about it.
 *
 * "Harry Potter And The Goblet Of Fire" has no year and no number in its name,
 * so a saga of them fell back to the alphabet - Goblet first, Sorcerer's Stone
 * last. Nothing in a filename knows where a film sits in its story, so the
 * well-known ones are written down: each franchise is the words every one of its
 * titles shares, and each film is a pattern, in the order the story runs.
 * Anything not listed keeps the number, year, then alphabet rule below.
 */
const STORY: { franchise: RegExp; order: RegExp[] }[] = [
  {
    franchise: /harry potter/,
    order: [
      /sorcerer|philosopher/,
      /chamber of secrets/,
      /prisoner of azkaban/,
      /goblet of fire/,
      /order of the phoenix/,
      /half blood prince/,
      /deathly hallows.*(part 1|part i|pt 1)/,
      /deathly hallows.*(part 2|part ii|pt 2)/,
    ],
  },
  {
    franchise: /lord of the rings/,
    order: [/fellowship/, /two towers/, /return of the king/],
  },
  {
    franchise: /the hobbit/,
    order: [/unexpected journey/, /desolation of smaug/, /battle of the five armies/],
  },
  {
    franchise: /star wars/,
    order: [
      /phantom menace/,
      /attack of the clones/,
      /revenge of the sith/,
      /new hope/,
      /empire strikes back/,
      /return of the jedi/,
      /force awakens/,
      /last jedi/,
      /rise of skywalker/,
    ],
  },
];

/** Where a film sits in its story, with the franchise it belongs to, if it is a known one. */
function storyPlace(title: string): { franchise: number; at: number } | null {
  const plain = title.toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();
  for (let f = 0; f < STORY.length; f++) {
    if (!STORY[f].franchise.test(plain)) continue;
    const at = STORY[f].order.findIndex((p) => p.test(plain));
    return at < 0 ? null : { franchise: f, at };
  }
  return null;
}

const normalise = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();

export const seriesKey = (name: string) => `series:${normalise(name)}`;
export const sagaKey = (base: string) => `saga:${normalise(base)}`;

/** Builds the shelves the Theatre displays. */
export function groupLibrary(items: MediaItem[], overrides: Overrides): Grouping {
  const buckets = new Map<string, MediaItem[]>();
  const detached = new Set(overrides.detached);
  const loose: MediaItem[] = [];

  for (const item of items) {
    const forced = overrides.itemToKey[item.id];
    if (forced) {
      buckets.set(forced, [...(buckets.get(forced) ?? []), item]);
      continue;
    }
    if (detached.has(item.id)) {
      loose.push(item);
      continue;
    }
    if (item.series) {
      const key = seriesKey(item.series);
      buckets.set(key, [...(buckets.get(key) ?? []), item]);
      continue;
    }
    loose.push(item);
  }

  // Films that share a sequel base become a saga, but only in company.
  const byBase = new Map<string, MediaItem[]>();
  for (const item of loose) {
    const { base } = splitSequel(item.title);
    const key = sagaKey(base);
    byBase.set(key, [...(byBase.get(key) ?? []), item]);
  }

  const singles: MediaItem[] = [];
  for (const [key, group] of byBase) {
    if (group.length >= 2) {
      buckets.set(key, [...(buckets.get(key) ?? []), ...group]);
    } else {
      singles.push(...group);
    }
  }

  const collections: Collection[] = [];
  for (const [key, group] of buckets) {
    if (!group.length) continue;
    const kind: CollectionKind = key.startsWith('series:') ? 'series' : 'saga';

    const sorted = [...group].sort((a, b) => {
      if (kind === 'series') {
        return (a.season ?? 0) - (b.season ?? 0) || (a.episode ?? 0) - (b.episode ?? 0);
      }
      // The story first, where it is known, and only between films of one story.
      const pa = storyPlace(a.title);
      const pb = storyPlace(b.title);
      if (pa && pb && pa.franchise === pb.franchise && pa.at !== pb.at) return pa.at - pb.at;
      const oa = splitSequel(a.title).ordinal;
      const ob = splitSequel(b.title).ordinal;
      // An explicit sequel marker beats everything else when both titles
      // have one - "Part 3" belongs before "Part 10" even on the rare film
      // shot out of story order. Otherwise fall back to release year, which
      // is what a saga's actual order means when its titles don't carry
      // numbers at all: "Avengers: Endgame" sorted before "Avengers:
      // Infinity War" because nothing here read past the alphabet, and nine
      // times out of ten a saga's naming has nothing to do with the order
      // it was released in.
      if (oa !== null && ob !== null && oa !== ob) return oa - ob;
      if (a.year && b.year && a.year !== b.year) return a.year - b.year;
      if (oa !== null && ob !== null) return oa - ob;
      return a.title.localeCompare(b.title);
    });

    // A group made by hand can be put in the host's own order. Seasons never.
    const chosen = overrides.memberOrder?.[key];
    if (chosen?.length && kind === 'saga') {
      const rank = new Map(chosen.map((id, i) => [id, i]));
      sorted.sort((a, b) => {
        const ra = rank.get(a.id);
        const rb = rank.get(b.id);
        if (ra !== undefined && rb !== undefined) return ra - rb;
        if (ra !== undefined) return -1;
        if (rb !== undefined) return 1;
        return 0;
      });
    }

    const seasonMap = new Map<number, MediaItem[]>();
    for (const item of sorted) {
      const season = item.season ?? 1;
      seasonMap.set(season, [...(seasonMap.get(season) ?? []), item]);
    }

    collections.push({
      key,
      kind,
      title:
        overrides.titles[key] ??
        (kind === 'series'
          ? (sorted.find((i) => i.series)?.series ?? sorted[0].title)
          : splitSequel(sorted[0].title).base),
      items: sorted,
      seasons: [...seasonMap.entries()]
        .sort((a, b) => a[0] - b[0])
        .map(([season, list]) => ({ season, items: list })),
    });
  }

  // A collection that ended up with one title is not a collection - unless a
  // person made it. The two-title rule exists to stop the *automatic* pass
  // inventing a saga out of a lone film; applied to a deliberate choice it
  // silently deleted the category the moment you created it, because a new
  // one necessarily starts with a single title in it.
  const authored = new Set<string>([
    ...Object.values(overrides.itemToKey),
    ...Object.keys(overrides.titles),
  ]);

  const kept: Collection[] = [];
  for (const c of collections) {
    if (c.items.length >= 2 || authored.has(c.key)) kept.push(c);
    else singles.push(...c.items);
  }

  // Alphabetical, always. Shelves of collections used to be draggable and a
  // saved drag order is deliberately ignored now; see `Overrides.order`.
  kept.sort((a, b) => a.title.localeCompare(b.title));
  singles.sort((a, b) => b.addedAt - a.addedAt);

  return { collections: kept, singles };
}

/** Summary line for a collection card. */
export function describeCollection(c: Collection): string {
  if (c.kind === 'series') {
    const seasons = c.seasons.length;
    return seasons > 1
      ? `${seasons} seasons · ${c.items.length} episodes`
      : `${c.items.length} episodes`;
  }
  return `${c.items.length} films`;
}

/**
 * Follows a file that was moved to another folder.
 *
 * An item's id is the share and the path inside it, so moving a film from
 * `Iron Man/x.mkv` to `Movies/Iron Man/x.mkv` gives it a new id, and every choice
 * filed under the old one - which collection it is in, that it was pulled out of
 * one, where it sits in a hand-made group - pointed at nothing. Worse, publishing
 * keeps only choices about titles that exist, so the next publish wrote that loss
 * to the database as well.
 *
 * A choice whose title is gone is carried over to the one title in the same share
 * with the same file name. Only that: two files of one name, or none, leave it
 * alone, because a choice about a drive that is merely unplugged must wait for
 * it and never be handed to something else.
 *
 * Returns the same object when nothing moved, so it is safe to call whenever the
 * library changes.
 */
export function rekeyMoved(overrides: Overrides, items: MediaItem[]): Overrides {
  const own = items.filter((i) => !i.peerId && i.relPath);
  if (!own.length) return overrides;

  const present = new Set(own.map((i) => i.id));
  const shares = new Set(own.map((i) => i.id.split(':')[0]));
  const base = (path: string) => path.split('/').pop() ?? path;

  const byName = new Map<string, string[]>();
  for (const item of own) {
    const name = `${item.id.split(':')[0]}:${base(item.relPath as string)}`;
    byName.set(name, [...(byName.get(name) ?? []), item.id]);
  }

  const moved = new Map<string, string>();
  const successor = (id: string): string => {
    if (present.has(id)) return id;
    const known = moved.get(id);
    if (known) return known;
    const colon = id.indexOf(':');
    if (colon < 0 || !shares.has(id.slice(0, colon))) return id;
    const found = byName.get(`${id.slice(0, colon)}:${base(id.slice(colon + 1))}`);
    if (found?.length !== 1) return id;
    moved.set(id, found[0]);
    return found[0];
  };

  const itemToKey: Record<string, string> = {};
  for (const [id, key] of Object.entries(overrides.itemToKey)) itemToKey[successor(id)] = key;
  const detached = [...new Set(overrides.detached.map(successor))];
  const memberOrder: Record<string, string[]> = {};
  for (const [key, ids] of Object.entries(overrides.memberOrder ?? {})) {
    memberOrder[key] = [...new Set(ids.map(successor))];
  }

  return moved.size ? { ...overrides, itemToKey, detached, memberOrder } : overrides;
}
