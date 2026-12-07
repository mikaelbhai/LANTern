/**
 * Browser-only stand-in for the Rust backend.
 *
 * Lets the full UI be developed and demoed with `npm run dev` alone. Under
 * Tauri this module is never imported.
 */
import { emit } from './bridge';
import type {
  ConnLayer,
  DiagStep,
  Initiator,
  NetInfo,
  OS,
  Peer,
  MediaItem,
  PeerScope,
  PortMapping,
  GameSession,
  Share,
  Transfer,
  WatchParty,
} from './types';
import { uid } from './utils';

const rnd = (a: number, b: number) => a + Math.random() * (b - a);

/** Small stable hash, so a given opponent always races at the same pace. */
const hashish = (s: string) => {
  let h = 0;
  for (const ch of s) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  return h;
};
const pick = <T,>(xs: T[]): T => xs[Math.floor(Math.random() * xs.length)];

const SEED: Array<Partial<Peer> & { name: string; os: OS }> = [
  // Some of these have set a name and some have not, which is the case worth
  // rehearsing: where they have not, the machine's name stands in and showing
  // it twice would be noise.
  { name: 'Nadia', deviceName: 'nadia-mbp', os: 'macos', color: '#39D9C8', emoji: '🦊', layer: 'direct', ip: '192.168.1.24' },
  { name: 'Ravi', deviceName: 'RAVI-DESKTOP', os: 'windows', color: '#F5A623', emoji: '🎧', layer: 'direct', ip: '192.168.1.31' },
  { name: 'Studio-PC', os: 'linux', color: '#9B8CFF', emoji: '🖥', layer: 'upnp', ip: '10.0.4.12' },
  { name: 'Tomas', deviceName: 'Pixel-9a', os: 'android', color: '#E05C5C', emoji: '🚀', layer: 'relayed', ip: '10.0.4.88' },
  { name: 'Workshop', os: 'linux', color: '#7BD88F', emoji: '🔧', layer: 'routed', ip: '192.168.5.9' },
];

/** Devices sitting on the outer LAN, found only by probing outward. */
const UPSTREAM_SEED: Array<Partial<Peer> & { name: string; os: OS }> = [
  { name: 'Living-room TV', os: 'linux', color: '#5BA9F5', emoji: '📺', ip: '192.168.0.14' },
  { name: 'Anja', os: 'android', color: '#FF8FC7', emoji: '🌵', ip: '192.168.0.37' },
  { name: 'Office-NAS', os: 'linux', color: '#7BD88F', emoji: '🗄', ip: '192.168.0.52' },
];


/**
 * Titles standing in for a real media folder. Durations and sizes are
 * plausible so the Theatre's layout and progress maths are exercised properly.
 */
const MEDIA_SEED: Array<
  Omit<MediaItem, 'id' | 'shareId' | 'streamUrl' | 'addedAt' | 'progressSec'>
> = [
  {
    title: 'The Quiet Harbour',
    relPath: 'films/the-quiet-harbour.mp4',
    durationSec: 6720,
    sizeBytes: 4_182_302_720,
    year: 2023,
    kind: 'film',
    genres: ['Drama', 'Slow cinema'],
    synopsis:
      'A lighthouse keeper counts the ships that never come in, and the winter that finally does.',
  },
  {
    title: 'Copper Signal',
    relPath: 'films/copper-signal.mp4',
    durationSec: 5940,
    sizeBytes: 3_508_170_752,
    year: 2021,
    kind: 'film',
    genres: ['Thriller', 'Tech'],
    synopsis:
      'Two engineers discover their city\u2019s emergency network has been answering calls nobody placed.',
  },
  {
    title: 'Northern Lantern',
    relPath: 'films/northern-lantern.mp4',
    durationSec: 7500,
    sizeBytes: 5_912_797_184,
    year: 2024,
    kind: 'film',
    genres: ['Adventure'],
    synopsis: 'A winter crossing of the archipelago, filmed entirely by lamplight.',
  },
  {
    title: 'Subnet',
    relPath: 'series/subnet/s01e01.mp4',
    durationSec: 2760,
    sizeBytes: 1_509_949_440,
    year: 2022,
    kind: 'episode',
    series: 'Subnet',
    season: 1,
    episode: 1,
    genres: ['Sci-fi'],
    synopsis: 'The building gets its own network. The building starts making decisions.',
  },
  {
    title: 'Subnet',
    relPath: 'series/subnet/s01e02.mp4',
    durationSec: 2820,
    sizeBytes: 1_556_925_644,
    year: 2022,
    kind: 'episode',
    series: 'Subnet',
    season: 1,
    episode: 2,
    genres: ['Sci-fi'],
    synopsis: 'Floor seven goes dark, and the lift starts skipping it.',
  },
  {
    title: 'Subnet',
    relPath: 'series/subnet/s01e03.mp4',
    durationSec: 2700,
    sizeBytes: 1_476_395_008,
    year: 2022,
    kind: 'episode',
    series: 'Subnet',
    season: 1,
    episode: 3,
    genres: ['Sci-fi'],
    synopsis: 'Someone answers the intercom from a flat that was never let.',
  },
  {
    title: 'Grain & Gravel',
    relPath: 'films/grain-and-gravel.mp4',
    durationSec: 5280,
    sizeBytes: 2_899_102_924,
    year: 2019,
    kind: 'film',
    genres: ['Documentary'],
    synopsis: 'Three quarries, four seasons, and the people who move the mountain.',
  },
  {
    title: 'Ember Season',
    relPath: 'films/ember-season.mp4',
    durationSec: 6300,
    sizeBytes: 3_972_844_748,
    year: 2020,
    kind: 'film',
    genres: ['Drama'],
    synopsis: 'A family runs a fire lookout for one last summer.',
  },
  {
    title: 'Workshop Notes',
    relPath: 'clips/workshop-notes.mp4',
    durationSec: 640,
    sizeBytes: 268_435_456,
    kind: 'clip',
    genres: ['How-to'],
    synopsis: 'Fifteen minutes on sharpening, filmed on a phone propped against a tin.',
  },
  {
    title: 'Rooftop Timelapse',
    relPath: 'clips/rooftop-timelapse.mp4',
    durationSec: 214,
    sizeBytes: 96_468_992,
    kind: 'clip',
    genres: ['Short'],
    synopsis: 'Nine hours of weather over the harbour, compressed to three minutes.',
  },
];

let startupWifi: string | null = null;
let ratingDefault = 12;
// The owner key, as the preview shows it. A device other than the one the
// preview stands in for can be asked from the console: __simOwnerIncoming().
const simOwner = {
  asked: false,
  outgoing: null as string | null,
  incoming: null as { deviceId: string; name: string; fingerprint: string; pin: string | null } | null,
  enrolled: null as { name: string; fingerprint: string; enrolledAt: number } | null,
  machines: [] as { deviceId: string; name: string; seenAt: number; online: boolean }[],
};
const simAdmin = {
  defaultAge: 12,
  folders: [
    { id: 'f1', name: 'Movies', slug: 'movies', unlisted: false, audience: [] as string[], running: true },
    { id: 'f2', name: 'Home videos', slug: 'home', unlisted: true, audience: ['someone'], running: true },
  ],
  titles: [
    ['Arrival', 13, true], ['Blade Runner', 17, true], ['Coco', 7, false], ['Dune', 13, false],
    ['Heat', 17, true], ['Inside Out', null, false], ['Jaws', 13, false], ['Se7en', 18, true],
  ].map(([title, minAge, hidden], i) => ({
    streamPath: '/movies/' + title + '.mkv',
    title: title as string,
    relPath: title + '.mkv',
    minAge: minAge as number | null,
    ratedByHost: minAge !== null && i % 2 === 0,
    hidden: hidden as boolean,
    shareId: 'f1',
  })),
};
if (typeof window !== 'undefined') {
  (window as any).__simOwnerIncoming = () => {
    simOwner.incoming = { deviceId: 'sim-key', name: 'Mikael Pixel', fingerprint: 'amber tiger velvet orbit lunar quill', pin: null };
    emit('owner:requested', { deviceId: 'sim-key', name: 'Mikael Pixel', fingerprint: simOwner.incoming.fingerprint });
  };
}
// Whether the simulated PC is set to serve from start-up.
let simBootHost = false;
const ratingAges: { deviceId: string; name: string; maxAge: number }[] = [
  { deviceId: 'peer-nadia', name: 'Nadia', maxAge: 18 },
  { deviceId: 'peer-tomas', name: 'Tomas', maxAge: 7 },
];
let media: MediaItem[] = [];
let party: WatchParty | null = null;
let session: GameSession | null = null;
let opponentTimer: number | undefined;

let peers: Peer[] = [];
let net: NetInfo = {
  ip: '192.168.1.17',
  subnet: '255.255.255.0',
  gateway: '192.168.1.1',
  nat: 'double',
  upnpAvailable: true,
  interfaces: [
    { name: 'Ethernet', ip: '192.168.1.17', kind: 'ethernet', mask: '255.255.255.0', cidr: '192.168.1.0/24' },
    { name: 'Wi-Fi', ip: '10.0.4.5', kind: 'wifi', mask: '255.255.255.0', cidr: '10.0.4.0/24' },
  ],
  port: 7979,
  stunPort: 7980,
  relayHub: false,
  relayBytes: 0,
  sameSubnet: [],
  hostPort: 7981,
  upstream: {
    routerWanIp: '192.168.0.23',
    // The simulator pretends the router answered, so the panel shows the
    // confirmed styling rather than the estimate styling.
    wanConfirmed: true,
    wanIsPrivate: true,
    subnet: '192.168.0.0/24',
    gateway: '192.168.0.1',
    reachable: false,
    published: false,
    publishedVia: null,
    publishedAddress: null,
    lastScanAt: null,
    hostsScanned: 0,
    // Two uplinks, so the multi-WAN path is exercised in the preview.
    wans: [
      { externalIp: '203.0.113.14', service: 'WANIPConnection:1', published: false },
      { externalIp: '198.51.100.7', service: 'WANIPConnection:2', published: false },
    ],
  },
};

let mappings: PortMapping[] = [
  { id: uid(), external: 7979, internal: 7979, proto: 'UDP', description: 'LANTern signaling' },
  { id: uid(), external: 7979, internal: 7979, proto: 'TCP', description: 'LANTern signaling' },
];

const transfers = new Map<string, Transfer>();
/** Original item ids synced to a local copy, for media_synced_ids. */
const syncedIds = new Set<string>();
let simStartedAt: number | undefined;
// Devices the simulated user has unlinked, so the list can be seen emptying.
const simCompanionsUnlinked = new Set<string>();
let shares: Share[] = [];
let started = false;

function makePeer(
  s: Partial<Peer> & { name: string; os: OS },
  scope: PeerScope = 'local',
  initiatedBy: Initiator = 'us',
): Peer {
  const layer = (s.layer ?? 'direct') as ConnLayer;
  const id = uid();
  return {
    id,
    deviceId: id,
    name: s.name,
    deviceName: s.deviceName,
    color: s.color ?? '#F5A623',
    emoji: s.emoji ?? '🏮',
    os: s.os,
    ip: s.ip ?? '192.168.1.50',
    addresses: [s.ip ?? '192.168.1.50'],
    port: 7979,
    layer,
    latencyMs: Math.round(layer === 'direct' ? rnd(0.4, 3) : layer === 'relayed' ? rnd(18, 42) : rnd(4, 14)),
    lossPct: layer === 'relayed' ? +rnd(0, 1.4).toFixed(1) : 0,
    status: 'available',
    lastSeen: Date.now(),
    trusted: true,
    scope,
    initiatedBy,
  };
}

export function start() {
  if (started) return;
  started = true;

  // Peers trickle in the way real mDNS discovery does.
  SEED.forEach((s, i) => {
    setTimeout(() => {
      const p = makePeer(s);
      peers.push(p);
      emit('peer:joined', p);
    }, 300 + i * 550);
  });

  setInterval(() => {
    peers.forEach((p) => {
      const base = p.layer === 'direct' ? 1.4 : p.layer === 'relayed' ? 28 : 9;
      p.latencyMs = Math.max(0.3, +(base + rnd(-base * 0.4, base * 0.6)).toFixed(1));
      p.lastSeen = Date.now();
      emit('peer:updated', p);
    });
    if (net.relayHub) {
      net.relayBytes += Math.round(rnd(40_000, 260_000));
      emit('net:changed', net);
    }
  }, 2600);

  // Occasional inbound chatter so presence/typing UI has something to show.
  setInterval(() => {
    if (!peers.length || Math.random() > 0.35) return;
    const p = pick(peers);
    emit('typing', { peerId: p.id });
  }, 9000);

  // Peers browsing whatever folders are currently published.
  setInterval(() => {
    const live = shares.filter((s) => s.running);
    if (!live.length) return;
    let touched = false;
    for (const share of live) {
      if (Math.random() > 0.45) continue;
      const hits = Math.ceil(rnd(1, 5));
      share.requests += hits;
      share.bytesServed += Math.round(rnd(18_000, 900_000) * hits);
      share.lastRequestAt = Date.now();
      share.activeViewers = Math.max(
        0,
        Math.min(peers.length, share.activeViewers + (Math.random() > 0.6 ? 1 : -1)),
      );
      touched = true;
    }
    if (touched) emit('host:changed', shares.map((s) => ({ ...s })));
  }, 3200);
}

export async function handle(cmd: string, args: any): Promise<any> {
  await new Promise((r) => setTimeout(r, 20));
  switch (cmd) {
    case 'start_services':
      return null;

    case 'host_os':
      return navigator.userAgent.includes('Win')
        ? 'windows'
        : navigator.userAgent.includes('Mac')
          ? 'macos'
          : navigator.userAgent.includes('Android')
            ? 'android'
            : 'linux';

    case 'net_info':
      return { ...net };

    case 'net_set_relay_hub':
      net.relayHub = args.on;
      emit('net:changed', net);
      return null;

    case 'net_set_port':
      net.port = args.port;
      emit('net:changed', net);
      return null;

    // Falling through to the switch's `default: return null` here is what
    // the browser sim used to do — silently, since nothing else in this
    // file names the command. NetworkStrip and NetworkPrivacy both then
    // handed that null straight to a `.filter`/`.map` with no guard,
    // which is a real crash in the shipped Rust command too if it ever
    // errors past its own `.catch`, but showed up first here because this
    // was the one path with no fallback profile at all.
    case 'net_connection_profiles':
      return net.interfaces.map((i) => ({
        alias: i.name,
        category: 'private',
        blocksPeers: false,
      }));

    case 'net_set_private':
      return null;

    case 'battery_unrestricted':
      return true;

    case 'battery_request_unrestricted':
      return null;

    case 'tailscale_status':
      return { installed: false, running: false, find: true, devices: [] };
    case 'tailscale_set_find':
      return { installed: false, running: false, find: !!args.on, devices: [] };

    case 'net_add_manual_peer': {
      const p = makePeer({
        name: `${args.ip}`,
        os: 'unknown',
        ip: args.ip,
        layer: 'manual',
      });
      p.port = args.port;
      peers.push(p);
      emit('peer:joined', p);
      return p;
    }

    case 'net_add_by_phrase': {
      const p = makePeer({ name: 'Paired device', os: 'unknown', layer: 'manual' });
      peers.push(p);
      emit('peer:joined', p);
      return p;
    }

    case 'net_diagnose': {
      const peer = peers.find((p) => p.id === args.peerId);
      const layer = peer?.layer ?? 'relayed';
      const order: ConnLayer[] = ['direct', 'routed', 'upnp', 'relayed', 'manual'];
      const target = order.indexOf(layer);
      const detailFail: Record<string, string> = {
        direct: 'mDNS query timed out — peer is not on this subnet',
        routed: 'ICE host candidates unreachable across subnet boundary',
        upnp: 'Gateway returned no AddPortMapping response',
        relayed: 'No reachable relay hub volunteered',
        manual: 'No manual address on file',
      };
      const steps: DiagStep[] = [];
      for (let i = 0; i < order.length; i++) {
        const l = order[i];
        if (i < target) {
          steps.push({ layer: l, ok: false, detail: detailFail[l] });
        } else if (i === target) {
          steps.push({
            layer: l,
            ok: true,
            detail: 'Connection established',
            rttMs: peer?.latencyMs ?? 12,
          });
          break;
        }
      }
      return steps;
    }

    case 'net_invite':
      return {
        phrase: 'amber lantern quiet river copper signal',
        payload: `lantern://connect?ip=${net.ip}&port=${net.port}&fp=8f2a41c9`,
      };

    /**
     * Probe the outer LAN. Traffic outward through our own router is allowed,
     * so a sweep finds upstream peers even though they cannot reach in to us.
     */
    case 'net_scan_upstream': {
      if (!net.upstream) return [];
      const found: Peer[] = [];
      const known = new Set(peers.map((p) => p.ip));

      for (const seed of UPSTREAM_SEED) {
        if (known.has(seed.ip!)) continue;
        const p = makePeer({ ...seed, layer: 'routed' }, 'upstream', 'us');
        p.latencyMs = +rnd(3, 11).toFixed(1);
        found.push(p);
        peers.push(p);
      }

      net.upstream = {
        ...net.upstream,
        reachable: true,
        lastScanAt: Date.now(),
        hostsScanned: 254,
      };

      // Results arrive as the sweep progresses rather than all at once.
      found.forEach((p, i) => setTimeout(() => emit('peer:joined', p), 400 + i * 500));
      setTimeout(() => emit('net:changed', net), 300);
      return found;
    }

    /**
     * Open a mapping on our own router so upstream devices can initiate to us,
     * which is the direction a double NAT otherwise blocks outright.
     */
    case 'net_publish_upstream': {
      if (!net.upstream) return null;
      const on = args.on as boolean;
      const address = `${net.upstream.routerWanIp}:${net.port}`;

      if (on) {
        mappings.push({
          id: uid(),
          external: net.port,
          internal: net.port,
          proto: 'TCP',
          description: 'LANTern upstream reachability',
        });
      } else {
        mappings = mappings.filter(
          (m) => m.description !== 'LANTern upstream reachability',
        );
      }

      net.upstream = {
        ...net.upstream,
        published: on,
        publishedVia: on ? 'upnp' : null,
        publishedAddress: on ? address : null,
        wans: net.upstream.wans.map((w) => ({ ...w, published: on })),
      };
      emit('net:changed', net);
      return net.upstream;
    }

    case 'net_publish_upstream_manual': {
      if (!net.upstream) return null;
      const on = args.on as boolean;
      net.upstream = {
        ...net.upstream,
        published: on,
        publishedVia: on ? 'manual' : null,
        publishedAddress: on ? `${net.upstream.routerWanIp}:${net.port}` : null,
      };
      emit('net:changed', net);
      return net.upstream;
    }


    /* ------------------------------------------------------------ games */

    case 'game_start': {
      session = {
        id: uid(),
        game: args.game,
        seed: args.seed,
        hostId: 'me',
        players: ['me', ...args.peerIds],
        startedAt: Date.now(),
        progress: {},
      };

      // Give the opponents a plausible pace so the race panel has something to
      // show while there is no real peer on the other end.
      clearInterval(opponentTimer);
      const started = Date.now();
      opponentTimer = window.setInterval(() => {
        if (!session) return;
        for (const peerId of session.players.filter((p) => p !== 'me')) {
          const previous = session.progress[peerId];
          if (previous?.finished) continue;
          const pace = 0.006 + (hashish(peerId) % 5) * 0.0018;
          const completion = Math.min(1, (previous?.completion ?? 0) + pace);
          session.progress[peerId] = {
            peerId,
            completion,
            moves: Math.round(completion * 180),
            elapsedMs: Date.now() - started,
            finished: completion >= 1,
            finishedAt: completion >= 1 ? Date.now() : undefined,
          };
          if (completion >= 1 && !session.winnerId) session.winnerId = peerId;
        }
        emit('game:session', { ...session, progress: { ...session.progress } });
      }, 1000);

      emit('game:session', { ...session });
      return { ...session };
    }

    case 'game_report': {
      if (!session || session.id !== args.sessionId) return null;
      session.progress['me'] = {
        peerId: 'me',
        completion: args.completion,
        moves: args.moves,
        elapsedMs: args.elapsedMs,
        finished: args.finished,
        finishedAt: args.finished ? Date.now() : undefined,
      };
      if (args.finished && !session.winnerId) session.winnerId = 'me';
      emit('game:session', { ...session, progress: { ...session.progress } });
      return { ...session };
    }

    case 'game_lobby': {
      if (!session || session.id !== args.sessionId) return null;
      session.waiting = args.waiting ?? [];
      session.nextGame = args.nextGame ?? undefined;
      emit('game:session', { ...session });
      return { ...session };
    }

    case 'game_leave':
      clearInterval(opponentTimer);
      session = null;
      emit('game:session', null);
      return null;

    /* ----------------------------------------------------------- party */

    case 'party_start': {
      party = {
        id: uid(),
        itemId: args.itemId,
        hostId: 'me',
        members: args.memberIds,
        playing: true,
        positionSec: 0,
        updatedAt: Date.now(),
      };
      emit('party:changed', { ...party });
      return { ...party };
    }

    case 'party_sync': {
      if (party && party.id === args.partyId) {
        party.playing = args.playing;
        party.positionSec = args.positionSec;
        party.updatedAt = Date.now();
        emit('party:changed', { ...party });
      }
      return null;
    }

    case 'party_leave':
      party = null;
      emit('party:changed', null);
      return null;

    /* ---------------------------------------------------------- system */

    // A browser has no tray; the UI reads this to hide those settings.
    case 'tray_supported':
      return false;

    case 'window_hide_to_tray':
    case 'window_show':
      return null;

    case 'autostart_get':
      return false;

    case 'autostart_set':
      return args.enabled;

    /* -------------------------------------------------------- maturity */

    case 'ratings_status':
      return {
        devices: ratingAges,
        defaultAge: ratingDefault,
        overrides: 0,
      };

    case 'ratings_set_device': {
      const found = ratingAges.find((d) => d.deviceId === args.deviceId);
      if (found) found.maxAge = args.maxAge;
      else ratingAges.push({ deviceId: args.deviceId, name: 'Device', maxAge: args.maxAge });
      return null;
    }

    // ---- the owner key (preview only: a build without it never calls these)
    case 'owner_status':
      return {
        available: true,
        identity: simOwner.asked ? { fingerprint: 'amber tiger velvet orbit lunar quill' } : null,
        enrolled: simOwner.enrolled,
        incoming: simOwner.incoming,
        outgoing: simOwner.outgoing,
        proven: simOwner.enrolled ? ['sim-key'] : [],
        machines: simOwner.machines,
      };
    case 'owner_identity':
      simOwner.asked = true;
      return { fingerprint: 'amber tiger velvet orbit lunar quill' };
    case 'owner_request': {
      simOwner.asked = true;
      simOwner.outgoing = args.peerId;
      const target = peers.find((p) => p.deviceId === args.peerId || p.id === args.peerId);
      setTimeout(() => emit('owner:ready', { deviceId: args.peerId, name: target?.name ?? 'Device' }), 700);
      return null;
    }
    case 'owner_allow':
      if (simOwner.incoming) simOwner.incoming = { ...simOwner.incoming, pin: '482913' };
      return '482913';
    case 'owner_deny':
      simOwner.incoming = null;
      return null;
    case 'owner_confirm': {
      const target = peers.find((p) => p.deviceId === simOwner.outgoing || p.id === simOwner.outgoing);
      const ok = args.pin === '482913';
      if (ok && simOwner.outgoing) {
        simOwner.machines = [
          { deviceId: simOwner.outgoing, name: target?.name ?? 'Device', seenAt: Date.now(), online: true },
          ...simOwner.machines.filter((m) => m.deviceId !== simOwner.outgoing),
        ];
        simOwner.outgoing = null;
      }
      setTimeout(
        () => emit('owner:result', { deviceId: target?.deviceId, accepted: ok, name: target?.name }),
        200,
      );
      return null;
    }
    case 'owner_unenrol':
      simOwner.enrolled = null;
      return null;
    case 'owner_forget_machine':
      simOwner.machines = simOwner.machines.filter((m) => m.deviceId !== args.deviceId);
      return null;
    case 'admin_call': {
      const a = args.args ?? {};
      switch (args.op) {
        case 'library.list':
          return {
            total: simAdmin.titles.length,
            offset: a.offset ?? 0,
            titles: simAdmin.titles.slice(a.offset ?? 0, (a.offset ?? 0) + (a.limit ?? 300)),
            folders: simAdmin.folders,
            devices: [],
            defaultAge: simAdmin.defaultAge,
          };
        case 'hide.titles':
          for (const t of simAdmin.titles) if (a.paths.includes(t.streamPath)) t.hidden = a.hidden;
          return { changed: a.paths.length };
        case 'rating.titles':
          for (const t of simAdmin.titles) {
            if (a.paths.includes(t.streamPath)) {
              t.minAge = a.minAge;
              t.ratedByHost = a.minAge != null;
            }
          }
          return { changed: a.paths.length };
        case 'rating.default':
          simAdmin.defaultAge = a.maxAge;
          return null;
        case 'audience.share':
          for (const f of simAdmin.folders) if (f.id === a.shareId) f.unlisted = a.unlisted;
          return null;
        default:
          throw new Error('unknown operation ' + args.op);
      }
    }

    case 'ratings_set_default':
      ratingDefault = args.maxAge;
      return null;

    case 'ratings_set_title':
      return null;

    /* ----------------------------------------------------------- wi-fi */

    case 'wifi_status':
      return {
        supported: true,
        current: 'Kitchen 5G',
        saved: ['Kitchen 5G', 'Attic', 'Phone hotspot'],
        chosen: startupWifi,
      };

    case 'wifi_set_startup':
      startupWifi = args.ssid ?? null;
      return null;

    case 'wifi_connect':
      return null;

    /* --------------------------------------------------------- theatre */

    case 'media_list':
    case 'media_scan': {
      // `?sim_empty=<seconds>` answers with nothing for that long, as a device
      // does that has only just started and has found nobody: the way to look at
      // the "looking" and "nothing found" screens without a television.
      if (typeof location !== 'undefined') {
        const wait = Number(new URLSearchParams(location.search).get('sim_empty'));
        simStartedAt ??= Date.now();
        if (wait > 0 && Date.now() - simStartedAt < wait * 1000) return [];
      }
      if (!media.length) media = buildLibrary();
      return media.map((m) => ({ ...m }));
    }

    case 'media_set_progress': {
      const item = media.find((m) => m.id === args.id);
      if (item) {
        item.progressSec = args.progressSec;
        item.watchedAt = Date.now();
      }
      emit('media:changed', media.map((m) => ({ ...m })));
      return null;
    }

    case 'media_sync_start': {
      const original = media.find((m) => m.id === args.itemId);
      const t: Transfer = {
        id: uid(),
        name: `${original?.title ?? 'Video'}.mkv`,
        size: args.size || original?.sizeBytes || 0,
        sent: 0,
        peerId: original?.peerId ?? '',
        direction: 'in',
        state: 'active',
        speedBps: 0,
        startedAt: Date.now(),
        mime: 'video/x-matroska',
      };
      transfers.set(t.id, t);
      driveTransfer(t.id);

      // Real sync rescans the synced share once the bytes land, which is
      // what makes the copy show up in Theatre — mirrored here so the sim
      // exercises the same "it just appears" behaviour.
      const syncedId = `synced:${args.itemId}`;
      const watchForDone = () => {
        const cur = transfers.get(t.id);
        if (!cur) return;
        if (cur.state !== 'done') {
          setTimeout(watchForDone, 300);
          return;
        }
        syncedIds.add(args.itemId);
        if (original && !media.some((m) => m.id === syncedId)) {
          media.push({ ...original, id: syncedId, peerId: undefined, shareId: 'lantern-synced' });
        }
        emit('media:changed', media.map((m) => ({ ...m })));
      };
      setTimeout(watchForDone, 300);
      return t.id;
    }

    case 'media_synced_ids':
      return [...syncedIds];

    case 'media_sync_remove': {
      const had = syncedIds.delete(args.id);
      media = media.filter((m) => m.id !== `synced:${args.id}`);
      emit('media:changed', media.map((m) => ({ ...m })));
      return had;
    }

    case 'media_sync_remove_local': {
      const before = media.length;
      media = media.filter((m) => m.relPath !== args.relPath || !m.id.startsWith('synced:'));
      emit('media:changed', media.map((m) => ({ ...m })));
      return media.length < before;
    }

    /* --------------------------------------------------------- audience */
    //
    // Unhandled here, each of these resolved as `null` — which is what a
    // real backend never sends, but is exactly what this switch's own
    // `default` falls back to. Audience.tsx treats every one of them as an
    // array or an object the moment it stops loading, with nothing here to
    // ever tell it loading had finished a different way: `npm run dev`
    // crashed solid, every time, on Settings > Privacy or a share's
    // audience panel, which is the one thing this fallback promises not to
    // do — "the whole UI is exercisable without the Rust toolchain."

    case 'peers_trusted':
      return [];

    case 'profile_request':
      return true;

    // Updating from the television: nothing on the network, nothing to fetch.
    case 'update_scan_local':
      return [];
    case 'update_download_lan':
      return '/sim/installer.apk';

    // Start-up hosting: the switch and its Windows prompt, minus the prompt.
    case 'host_boot_status':
      return { supported: true, registered: simBootHost };
    case 'host_boot_set':
      simBootHost = !!args?.enabled;
      return simBootHost;

    // Companions: one linked device, so the "My devices" list and its storage
    // browser can be exercised without a second machine. A small fake disk,
    // answered the way the real thing answers - asynchronously, as an event.
    case 'wake_status':
      return {
        supported: true,
        adapter: 'Ethernet',
        mac: '74:56:3c:8d:cf:30',
        wired: true,
        magicPacket: true,
        deviceMayWake: true,
        fastStartup: true,
        sharedWith: 1,
      };
    case 'wake_enable':
      return null;
    case 'wakeable':
      return [
        {
          deviceId: 'sim-sleeping-pc',
          mac: '74:56:3c:8d:cf:30',
          name: 'Studio-PC',
          deviceName: 'Studio-PC',
          os: 'windows',
          online: false,
          wakeable: true,
          paired: true,
        },
      ];
    case 'wake_device':
      return 2;
    case 'peers_companions': {
      const first = peers[0];
      return first && !simCompanionsUnlinked.has(first.deviceId)
        ? [{ deviceId: first.deviceId, name: first.name, companionAt: Date.now() - 3 * 86400_000 }]
        : [];
    }
    case 'progress_sync_status': {
      const first = peers[0];
      return {
        devices: first && !simCompanionsUnlinked.has(first.deviceId)
          ? [{ deviceId: first.deviceId, syncedAt: Date.now() - 3 * 60_000, rows: 14, linked: true }]
          : [],
        held: 14,
      };
    }
    case 'progress_sync_now':
      return 3;
    case 'peers_set_companion': {
      if (!args.companion) simCompanionsUnlinked.add(String(args.deviceId));
      return null;
    }
    case 'companion_browse': {
      const path = (args.path as string | null) ?? null;
      const dir = (name: string, p: string) => ({ name, path: p, isDir: true, size: 0, modified: 0 });
      const file = (name: string, p: string, size: number) => ({ name, path: p, isDir: false, size, modified: Date.now() });
      const disk: Record<string, unknown[]> = {
        '': [dir('C:\\', 'C:\\'), dir('D:\\', 'D:\\')],
        'C:\\': [dir('Users', 'C:\\Users'), file('pagefile.sys', 'C:\\pagefile.sys', 4_294_967_296)],
        'C:\\Users': [dir('Mikael', 'C:\\Users\\Mikael')],
        'C:\\Users\\Mikael': [dir('Documents', 'C:\\Users\\Mikael\\Documents'), file('notes.txt', 'C:\\Users\\Mikael\\notes.txt', 2048)],
        'C:\\Users\\Mikael\\Documents': [file('report.pdf', 'C:\\Users\\Mikael\\Documents\\report.pdf', 1_240_000)],
        'D:\\': [file('backup.zip', 'D:\\backup.zip', 734_003_200)],
      };
      const entries = disk[path ?? ''];
      setTimeout(
        () =>
          emit('companion:browsed', {
            requestId: args.requestId,
            path,
            entries: entries ?? [],
            error: entries ? null : 'that folder cannot be read',
          }),
        250,
      );
      return null;
    }
    case 'companion_fetch':
      return null;

    case 'peers_blocked':
      return [];

    case 'rating_pins':
      return [];

    case 'ratings_approvals':
      return [];

    /* ------------------------------------------------------- hosting */

    case 'host_list':
      return shares.map((s) => ({ ...s }));

    case 'host_create': {
      const share: Share = {
        id: uid(),
        name: args.name,
        path: args.path,
        slug: args.slug,
        mode: args.mode,
        running: true,
        requirePhrase: args.requirePhrase,
        phrase: args.requirePhrase ? 'copper signal quiet river' : undefined,
        allowUpload: args.allowUpload,
        fileCount: args.fileCount,
        totalBytes: args.totalBytes,
        createdAt: Date.now(),
        requests: 0,
        bytesServed: 0,
        activeViewers: 0,
        lastRequestAt: null,
      };
      shares.push(share);
      emit('host:changed', shares.map((s) => ({ ...s })));
      return { ...share };
    }

    case 'host_set_running': {
      const share = shares.find((s) => s.id === args.id);
      if (!share) return null;
      share.running = args.running;
      if (!args.running) share.activeViewers = 0;
      emit('host:changed', shares.map((s) => ({ ...s })));
      return { ...share };
    }

    case 'host_update': {
      const share = shares.find((s) => s.id === args.id);
      if (!share) return null;
      Object.assign(share, args.patch);
      emit('host:changed', shares.map((s) => ({ ...s })));
      return { ...share };
    }

    case 'host_remove':
      shares = shares.filter((s) => s.id !== args.id);
      emit('host:changed', shares.map((s) => ({ ...s })));
      return null;

    case 'host_rescan':
      return null;

    // A browser cannot read a real directory, so nothing is reported and the
    // UI keeps whatever the file picker staged.
    case 'host_probe':
      return {
        exists: false,
        fileCount: 0,
        totalBytes: 0,
        hasIndexHtml: false,
        videoCount: 0,
      };

    case 'host_open':
      window.open(args.url, '_blank', 'noopener');
      return null;

    case 'net_upnp_list':
      return [...mappings];

    case 'net_upnp_open': {
      const m: PortMapping = {
        id: uid(),
        external: args.internal,
        internal: args.internal,
        proto: args.proto,
        description: 'LANTern manual',
      };
      mappings.push(m);
      return m;
    }

    case 'net_upnp_close':
      mappings = mappings.filter((m) => m.id !== args.id);
      return null;

    case 'peers_list':
      return [...peers];

    case 'peers_ping': {
      const p = peers.find((x) => x.id === args.peerId);
      return p?.latencyMs ?? 999;
    }

    case 'peers_trust': {
      const p = peers.find((x) => x.id === args.peerId);
      if (p) p.trusted = args.trusted;
      return null;
    }

    case 'chat_send': {
      // The preview's people answer the way real ones now do: an acknowledgement
      // when it arrives and another when it has been read.
      const members: string[] = args.memberIds ?? [];
      const id = args.payload?.id;
      if (id) {
        members.forEach((m) => {
          setTimeout(() => emit('message:received', { from: m, ack: { ids: [id], status: 'delivered' } }), 420);
          setTimeout(() => emit('message:received', { from: m, ack: { ids: [id], status: 'seen' } }), 2100);
        });
      }
      return members.length;
    }

    case 'chat_ack':
      return true;

    case 'chat_typing':
      return null;

    case 'chat_react':
      return null;

    case 'files_offer': {
      const out: Transfer[] = args.files.map((f: any) => ({
        id: uid(),
        name: f.name,
        size: f.size,
        sent: 0,
        peerId: args.peerId,
        direction: 'out' as const,
        state: 'active' as const,
        speedBps: 0,
        startedAt: Date.now(),
        mime: f.mime,
      }));
      out.forEach((t) => {
        transfers.set(t.id, t);
        driveTransfer(t.id);
      });
      return out;
    }

    case 'files_pause': {
      const t = transfers.get(args.id);
      if (t && t.state === 'active') {
        t.state = 'paused';
        t.speedBps = 0;
        // As the real command does: the screen learns of it from this.
        emit('transfer:progress', { ...t });
      }
      return null;
    }

    case 'files_resume': {
      const t = transfers.get(args.id);
      if (t && t.state === 'paused') {
        t.state = 'active';
        driveTransfer(t.id);
      }
      return null;
    }

    case 'files_cancel': {
      const t = transfers.get(args.id);
      if (t) {
        t.state = 'cancelled';
        emit('transfer:progress', { ...t });
      }
      return null;
    }

    case 'files_reveal':
    case 'files_open':
      return null;

    default:
      return null;
  }
}


/**
 * Assembles the library the way the real scanner will: each media share on the
 * network contributes its files, addressed at the publishing device's host port.
 */
function buildLibrary(): MediaItem[] {
  const owners = [
    { peerId: undefined as string | undefined, ip: net.ip, shareId: 'local-media' },
    ...peers.slice(0, 2).map((p, i) => ({
      peerId: p.id,
      ip: p.ip,
      shareId: `share-${i}`,
    })),
  ];

  return MEDIA_SEED.map((seed, i) => {
    const owner = owners[i % owners.length];
    return {
      ...seed,
      id: `media-${i}`,
      shareId: owner.shareId,
      peerId: owner.peerId,
      // `?sim_stream=<url>` points every title at one real file, so the players can
      // be driven against something that plays: the simulator's own addresses
      // lead nowhere. Development only; nothing reads it in the app.
      streamUrl:
        (typeof location !== 'undefined' && new URLSearchParams(location.search).get('sim_stream')) ||
        `http://${owner.ip}:${net.hostPort}/theatre/${seed.relPath}`,
      addedAt: Date.now() - i * 86_400_000,
      // A couple of part-watched titles so Continue watching is populated.
      progressSec: i === 1 ? 2140 : i === 3 ? 900 : 0,
      // i === 3 watched longer ago than i === 1, so "latest watched" sorting
      // has something other than insertion order to prove it works.
      watchedAt: i === 1 ? Date.now() - 3_600_000 : i === 3 ? Date.now() - 172_800_000 : undefined,
    };
  });
}

function driveTransfer(id: string) {
  const tick = () => {
    const t = transfers.get(id);
    if (!t || t.state !== 'active') return;
    // LAN speeds: roughly 20–90 MB/s, jittered.
    const bps = rnd(20, 90) * 1024 * 1024;
    t.speedBps = bps;
    t.sent = Math.min(t.size, t.sent + bps * 0.25);
    if (t.sent >= t.size) {
      t.state = 'done';
      t.finishedAt = Date.now();
      t.speedBps = 0;
      emit('transfer:progress', { ...t });
      return;
    }
    emit('transfer:progress', { ...t });
    setTimeout(tick, 250);
  };
  setTimeout(tick, 250);
}
