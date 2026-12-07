export type OS = 'windows' | 'linux' | 'macos' | 'android' | 'unknown';

export type ConnLayer = 'direct' | 'routed' | 'upnp' | 'relayed' | 'manual';

export type NatType = 'open' | 'moderate' | 'strict' | 'double' | 'unknown';

export type PeerStatus = 'available' | 'busy' | 'in-game' | 'dnd' | 'offline';

/**
 * Where a peer sits relative to this device's NAT.
 *
 * `local`    — same subnet, found by mDNS.
 * `upstream` — on the network our router's WAN side belongs to (the outer LAN
 *              in a double-NAT setup). We can reach out to them; they cannot
 *              reach in unless a mapping is published.
 * `downstream` — behind a NAT of their own, below us. They reached out to us.
 */
export type PeerScope = 'local' | 'upstream' | 'downstream';

/** Which side opened the session — the side that can always initiate. */
export type Initiator = 'us' | 'them';

export interface Peer {
  /**
   * Which of *our* addresses reaches this peer, from the signalling socket.
   *
   * Only meaningful with a live link, and only interesting when this machine
   * has more than one interface — which is when it matters most.
   */
  localAddress?: string;
  id: string;
  /** Stable across address changes — the thing that makes a peer one peer. */
  deviceId: string;
  /** What to call them: their own name, where they have set one. */
  name: string;
  /**
   * The machine's name.
   *
   * Worth showing alongside rather than instead — one person can be at three
   * devices, and "Mikael" on its own does not say which.
   */
  deviceName?: string;
  color: string;
  emoji: string;
  /** Their picture, if they have sent one. See `profile_send` in Rust. */
  avatar?: string;
  os: OS;
  ip: string;
  /** Every address this device is known to answer on. */
  addresses: string[];
  port: number;
  layer: ConnLayer;
  latencyMs: number;
  lossPct: number;
  status: PeerStatus;
  statusMessage?: string;
  lastSeen: number;
  trusted: boolean;
  scope: PeerScope;
  /** Which side opened the session that carries this peer's traffic. */
  initiatedBy: Initiator;
  /**
   * Serving files with nobody signed in: its library can be read, but there is
   * no app there to chat with or call.
   */
  hostOnly?: boolean;
  /** "tv" for LANTV; empty for a phone or computer, or anything too old to say. */
  form?: string;
}

/**
 * Arranging a screen mirror between a phone and a television.
 *
 * The phone offers; the television accepts with the port it is listening on
 * and a one-time token the phone must present on that connection, or declines.
 * Either side stops. `from` is stamped on arrival by the native side.
 */
export type MirrorPayload =
  | { op: 'offer'; name: string }
  | { op: 'accept'; port: number; token: string }
  | { op: 'decline'; reason?: string }
  | { op: 'stop' };

export interface Profile {
  id: string;
  name: string;
  color: string;
  emoji: string;
  statusMessage: string;
  deviceNickname: string;
  /**
   * A picture, as an inline data URL.
   *
   * Inline rather than a path: it is sent to peers over the signalling link,
   * and a path means nothing on the other machine. Scaled to a 128px square
   * before it is stored, because the link it travels over is the same one
   * carrying chat and call signalling.
   */
  avatar?: string;
}

export type RoomKind = 'dm' | 'group' | 'broadcast';

export interface Room {
  id: string;
  kind: RoomKind;
  name: string;
  members: string[];
  createdAt: number;
  pinned: string[];
  unread: number;
  lastReadAt: number;
  muted?: boolean;
}

export type Attachment = {
  id: string;
  name: string;
  size: number;
  mime: string;
  kind: 'image' | 'video' | 'audio' | 'file';
  /**
   * A small preview embedded straight in the chat envelope.
   *
   * Only for what came from clipboard paste, which has no real path to
   * publish from. Anything picked from disk has a real file behind it and
   * travels as a proper transfer instead — see `transferId`.
   */
  dataUrl?: string;
  /** The sender's own copy, meaningful only on the sending device. */
  localPath?: string;
  /**
   * The real transfer this attachment rides on.
   *
   * Set the moment the message is sent, on both sides: the sender's own
   * upload and the receiver's matching download share this id, because the
   * native side mints it once and the offer carries it across. Look this up
   * in `state.transfers` for live progress, and once it lands, for where the
   * file actually is.
   */
  transferId?: string;
};

export interface VoiceClip {
  durationMs: number;
  peaks: number[];
  dataUrl?: string;
}

export interface Message {
  id: string;
  roomId: string;
  authorId: string;
  body: string;
  ts: number;
  editedAt?: number;
  deleted?: boolean;
  replyTo?: string;
  threadRoot?: string;
  /**
   * The name of whoever originally sent this, when it arrived by forwarding.
   *
   * Just the name, not a link back to the source message — there is no server
   * to resolve that against later, and the room the original lived in may not
   * even be one this device is still a member of.
   */
  forwardedFrom?: { name: string };
  reactions: Record<string, string[]>;
  attachments: Attachment[];
  voice?: VoiceClip;
  sticker?: string;
  gif?: string;
  mentions: string[];
  deliveredTo: string[];
  seenBy: string[];
  scheduledFor?: number;
  pending?: boolean;
  /**
   * Nobody was reachable when this was sent. Shown as "Not sent" with a way to
   * try again, and sent again by itself when the person it was for comes back.
   */
  failed?: boolean;
  system?: boolean;
}

export type TransferState =
  | 'queued'
  | 'active'
  | 'paused'
  | 'done'
  | 'failed'
  | 'cancelled';

export interface Transfer {
  id: string;
  name: string;
  size: number;
  sent: number;
  peerId: string;
  direction: 'in' | 'out';
  state: TransferState;
  speedBps: number;
  startedAt: number;
  finishedAt?: number;
  mime: string;
  localPath?: string;
  expiresAt?: number;
  bundleId?: string;
  /**
   * Sent as part of a chat message rather than offered on its own.
   *
   * The chat bubble is the prompt for one of these — a modal on top of a
   * message you can already see arriving would ask the same question twice.
   */
  viaChat?: boolean;
}

export type CallKind = 'voice' | 'video';

export interface CallParticipant {
  peerId: string;
  /**
   * Who this is, captured when the call started.
   *
   * Not looked up live: a peer can drop out of the discovered list during a
   * call — a missed mDNS announcement is enough — and the call screen should
   * not start calling them "Unknown peer" mid-conversation.
   */
  name?: string;
  muted: boolean;
  camOn: boolean;
  speaking: boolean;
  volume: number;
  handRaised: boolean;
  handRaisedAt?: number;
  talkMs: number;
  sharing: boolean;
}

export interface CallSession {
  id: string;
  kind: CallKind;
  roomId?: string;
  participants: CallParticipant[];
  startedAt: number;
  state: 'ringing' | 'connecting' | 'active' | 'held' | 'ended';
  incomingFrom?: string;
  layout: 'grid' | 'spotlight';
  spotlightId?: string;
  recording: boolean;
  lowBandwidth: boolean;
  pip: boolean;
  screenShare?: { byPeerId: string; source: string; audio: boolean; fps: number };
}

export interface CallLogEntry {
  id: string;
  kind: CallKind;
  peers: string[];
  startedAt: number;
  durationMs: number;
  outcome: 'completed' | 'missed' | 'declined';
}

/**
 * The network our router's WAN interface sits on — the outer LAN when this
 * device is behind a second router. Absent when there is only one NAT.
 */
/**
 * One WAN link on the router.
 *
 * Dual-WAN setups balance or fail over between uplinks, each with its own
 * external address, so a mapping must exist on every one.
 */
export interface WanLink {
  externalIp: string;
  service: string;
  published: boolean;
}

export interface UpstreamInfo {
  /** Our router's address on the outer network. */
  routerWanIp: string;
  /**
   * False while `routerWanIp` is still the neighbouring-subnet estimate.
   *
   * The difference is worth showing: an estimated network is a guess about
   * someone's house, and presenting it as fact sends people looking for a LAN
   * that is not there.
   */
  wanConfirmed: boolean;
  /** A private WAN address is what "there is a LAN above this one" means. */
  wanIsPrivate: boolean;
  /** The outer network in CIDR form, e.g. "192.168.0.0/24". */
  subnet: string;
  /** The outer network's own gateway (usually the ISP box). */
  gateway: string;
  /** True once an outbound probe has reached something up there. */
  reachable: boolean;
  /** A mapping is open on our router, so upstream devices can initiate to us. */
  published: boolean;
  /** How the hole was opened — automatically, or by the user on the router. */
  publishedVia: 'upnp' | 'manual' | null;
  /** The address upstream devices should use to reach us, once published. */
  publishedAddress: string | null;
  lastScanAt: number | null;
  hostsScanned: number;
  /** Every uplink the router exposes. One entry on an ordinary router. */
  wans: WanLink[];
}

/** What the Tailscale app on this computer says about the tailnet. */
export interface TailscaleDevice {
  name: string;
  dnsName: string;
  os: string;
  address: string;
  online: boolean;
  /** Answered on LANTern's port, or is linked already. */
  lantern: boolean;
}
export interface TailscaleSummary {
  installed: boolean;
  running: boolean;
  find: boolean;
  devices: TailscaleDevice[];
}

export interface NetInfo {
  ip: string;
  subnet: string;
  gateway: string;
  nat: NatType;
  upnpAvailable: boolean;
  /**
   * Every usable IPv4 interface, each with its own mask.
   *
   * Per interface rather than one mask for the machine: Ethernet on a /24 and
   * Wi-Fi on a /16 give different answers to "is that peer on my network",
   * and a single mask gets one of them wrong.
   */
  interfaces: {
    name: string;
    ip: string;
    kind: 'ethernet' | 'wifi' | 'other';
    mask: string;
    cidr: string;
  }[];
  port: number;
  stunPort: number;
  relayHub: boolean;
  relayBytes: number;
  /** Pairs of this device's own interfaces that share a subnet. */
  sameSubnet: { a: string; b: string }[];
  upstream: UpstreamInfo | null;
  /** Port the built-in static HTTP server listens on for published folders. */
  hostPort: number;
}

export interface PortMapping {
  id: string;
  external: number;
  internal: number;
  proto: 'TCP' | 'UDP';
  description: string;
  expiresAt?: number;
}

export interface DiagStep {
  layer: ConnLayer;
  ok: boolean;
  detail: string;
  rttMs?: number;
}

/**
 * How a published folder is served.
 *
 * `files` — a browsable index, for handing a directory to someone.
 * `site`  — static hosting: `/` serves index.html, paths map to files.
 * `app`   — as `site`, but unknown paths fall back to index.html so a
 *           client-side router owns them.
 * `media` — a video library: files are streamed with HTTP range requests so
 *           viewers can seek, and they surface in every peer's Theatre.
 */
export type ShareMode = 'files' | 'site' | 'app' | 'media';

export interface Share {
  id: string;
  name: string;
  /** Absolute path of the folder or file being published. */
  path: string;
  /** URL path segment, e.g. "docs" in http://192.168.1.17:7981/docs */
  slug: string;
  mode: ShareMode;
  running: boolean;
  /** Serve to anyone on the LAN, or only peers who entered the phrase. */
  requirePhrase: boolean;
  phrase?: string;
  /** Let visitors upload into the folder. */
  allowUpload: boolean;
  /**
   * The highest tier of restriction: everyone is refused unless named.
   *
   * Separate from `audience` because they are separate facts. Unlisted with
   * nobody named shows nobody, not everybody.
   */
  unlisted?: boolean;
  /** Which devices an unlisted folder is for. Ignored while it is listed. */
  audience?: string[];
  fileCount: number;
  totalBytes: number;
  createdAt: number;
  requests: number;
  bytesServed: number;
  activeViewers: number;
  lastRequestAt: number | null;
}

/** A single playable title in the shared video library. */
export interface MediaItem {
  id: string;
  title: string;
  /** The share publishing this file, and the path within it. */
  shareId: string;
  relPath: string;
  /** Peer publishing it; absent when it is our own. */
  peerId?: string;
  durationSec: number;
  sizeBytes: number;
  /** Poster art is derived from the title when no artwork file sits alongside. */
  posterUrl?: string;
  year?: number;
  kind: 'film' | 'episode' | 'clip';
  /** Series grouping for episodes. */
  series?: string;
  season?: number;
  episode?: number;
  synopsis?: string;
  genres: string[];
  addedAt: number;
  /** Playback position in seconds; drives Continue watching. */
  progressSec: number;
  /** When progress was last saved for this title. Absent if never watched. */
  watchedAt?: number;
  /** Direct URL on the publishing device's host server. */
  streamUrl: string;
  /**
   * Resolution and dynamic range read from the filename, e.g. "4K DV".
   * Absent when the name advertises nothing — there is no way to know without
   * decoding the file.
   */
  quality?: string;
  /** Subtitle files found beside the video. SubRip is converted on serve. */
  subtitles?: { label: string; lang: string; url: string }[];
  /**
   * The language this title was last watched in, or the viewer's usual choice
   * when it has not been opened before. Empty means subtitles were off.
   */
  subtitleLang?: string;
  /** As above, for audio. Empty means the file's own default track. */
  audioLang?: string;
  /**
   * Audio tracks inside the file, when there is more than one.
   *
   * Selecting one re-serves the file with that track chosen: a webview cannot
   * switch between muxed tracks itself, so the switch happens on the device
   * holding the file.
   */
  audioTracks?: { label: string; lang: string; codec: string; default: boolean }[];
  /**
   * Whether the device holding the file can switch its audio track (it needs
   * ffmpeg to re-cut the stream). Absent from an older host, which never said.
   */
  canSwitchAudio?: boolean;
  /**
   * The lowest age this title is meant for, or absent when nobody has said.
   *
   * On our own titles it is the host's rating where they gave one and the
   * guess read from the filename otherwise. On a peer's, it is whatever the
   * device holding the file says — the only device entitled to say.
   */
  minAge?: number;
  /**
   * Whether that number is the host's word rather than a guess at the name.
   *
   * The same label means two different things, and only one of them is worth
   * offering to clear.
   */
  ratedByHost?: boolean;
  /** Restricted above the watching device's allowance: listed, not served. */
  locked?: boolean;
  /**
   * What a rating is stored against — the path on the serving device.
   *
   * A library id is rebuilt on every scan; this is not, and it is what the
   * server has in hand at the moment it has to decide.
   */
  streamPath?: string;
}

/**
 * A synchronised viewing session.
 *
 * One device is the host and owns the clock; everyone else follows it. Only
 * the host's transport controls move the party, which avoids the tug-of-war
 * that happens when every viewer can seek.
 */
export interface WatchParty {
  id: string;
  itemId: string;
  hostId: string;
  members: string[];
  playing: boolean;
  positionSec: number;
  /** When the host last broadcast, so followers can allow for latency. */
  updatedAt: number;
}

/** One entry in a directory being staged for sending. */
export interface StagedEntry {
  /** Path relative to the chosen folder root, e.g. "img/logo.png". */
  relPath: string;
  name: string;
  size: number;
  mime: string;
}

/**
 * The games on offer.
 *
 * The solitaires are on their way out: a LAN application is a strange place to
 * put a game you play alone while everyone else watches. They stay until the
 * multiplayer ones that replace them are finished.
 */
export type GameKind =
  | 'chess'
  | 'connect4'
  | 'sequence'
  | 'crossy'
  | 'dots'
  | 'deal'
  | 'uno'
  | 'klondike'
  | 'freecell'
  | 'spider'
  | 'pyramid';

/** How far one player has got, in a race. */
export interface GameProgress {
  peerId: string;
  /** 0–1. What that means is the game's business: foundations, runs, pairs. */
  completion: number;
  moves: number;
  elapsedMs: number;
  finished: boolean;
  finishedAt?: number;
}

/**
 * A shared game across devices.
 *
 * Solitaire becomes multiplayer by dealing every player the identical hand and
 * racing — which is why the seed is part of the session rather than each
 * client's own choice.
 */
export interface GameSession {
  id: string;
  game: GameKind;
  /** Shared deal, so everyone plays the same hand. */
  seed: number;
  hostId: string;
  players: string[];
  startedAt: number;
  progress: Record<string, GameProgress>;
  /** Set once someone finishes. */
  winnerId?: string;
  /**
   * Who has asked to be dealt into the next match.
   *
   * A match already running cannot take anybody new: hands are dealt, turns
   * are in order, and a board is half full. Somebody who arrives late queues
   * for the next one instead of being turned away.
   */
  waiting?: string[];
  /** What the next match will be. The same game again unless changed. */
  nextGame?: GameKind;
  /**
   * Who has actually said yes, as opposed to who was invited.
   *
   * A turn-based game waits for whoever is to move, so a seat held by
   * somebody who never answered is a game that never continues.
   */
  joined?: string[];
  /** Whether the host has started it. An invitation is not a game. */
  started?: boolean;
}

export interface GameInvite {
  id: string;
  from: string;
  to: string;
  game: GameKind;
  createdAt: number;
  state: 'pending' | 'accepted' | 'declined';
}

export interface ActiveGame {
  id: string;
  game: GameKind;
  players: string[];
  startedAt: number;
  spectators: string[];
}

export interface ActivityItem {
  id: string;
  kind: 'transfer' | 'call' | 'message' | 'peer' | 'game';
  text: string;
  ts: number;
  peerId?: string;
}

/** Who is asking to drive this machine, who holds it, and who may always. */
export interface ControlStatus {
  /** Device id waiting on an answer, if the question is on screen. */
  pending: string | null;
  /** Device id currently driving this machine. */
  holder: string | null;
  /** Device ids that never have to ask again. */
  allowed: string[];
  /** Whether this device can be driven at all. False everywhere but Windows. */
  supported: boolean;
}

/** Who may watch what, as decided by the device holding the files. */
export interface RatingsStatus {
  /** Devices the host has given an explicit allowance. */
  devices: { deviceId: string; name: string; maxAge: number }[];
  /** What a device nobody has set is allowed. */
  defaultAge: number;
  /** How many titles the host has rated by hand. */
  overrides: number;
}

/** What this machine knows about the wireless networks around it. */
export interface WifiStatus {
  /** False on Android, which decides this itself and asks the person. */
  supported: boolean;
  /** The network it is on, or null if it is on none. */
  current: string | null;
  /** Networks it has saved. The only ones that can be chosen. */
  saved: string[];
  /** The one it rejoins at startup, or null if it does not. */
  chosen: string | null;
}

/** A device this machine has written down, and whether it can be woken. */
export interface Wakeable {
  deviceId: string;
  mac: string;
  /**
   * What its owner is called, remembered from the last time it was seen.
   *
   * Remembered rather than read from the live peer, because a peer exists
   * only while it is awake and this list is for the ones that are not. The
   * hardware address is never a name - see `wakeable` in commands.rs.
   */
  name: string;
  /** What the machine calls itself, when it has said. */
  deviceName?: string;
  os?: OS;
  online: boolean;
  /**
   * Whether a magic packet could reach it.
   *
   * False for phones, which do not answer one at all. Nothing acknowledges a
   * wake packet either, so a button offered here that cannot work is
   * indistinguishable from one that failed.
   */
  wakeable?: boolean;
  /**
   * Paired with this device. Its address was announced by the device itself
   * rather than read from an ARP table, which is the only way a phone ever
   * learns one.
   */
  paired?: boolean;
}

/** How this computer is set up to be woken - see `WakeThisPc`. */
export interface WakeStatus {
  /** Windows only for now; elsewhere nothing is checked or changed. */
  supported: boolean;
  adapter: string;
  mac: string;
  wired: boolean;
  /** The adapter's own "Wake on Magic Packet". Null when it could not be read. */
  magicPacket: boolean | null;
  /** Whether Windows lets that adapter wake the machine. */
  deviceMayWake: boolean | null;
  /** A "shut down" with this on is a hibernate, which some cards do not wake from. */
  fastStartup: boolean | null;
  /** Paired devices connected now, which hold this address. */
  sharedWith: number;
}

/**
 * Files staged for a device that is not here, to go out the moment it is.
 *
 * Keyed by `deviceId` rather than `peer.id` — a peer id belongs to one
 * session on one link, and the whole point of this is to survive the device
 * being gone when it was made and somebody else's session id when it is back.
 */
export interface PendingSend {
  deviceId: string;
  /** Who this was queued for, remembered the same way `Wakeable.name` is. */
  name: string;
  paths: string[];
  queuedAt: number;
}
