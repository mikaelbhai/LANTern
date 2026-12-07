import React from 'react';
import {
  Gamepad2,
  PhoneIncoming,
  PhoneMissed,
  PhoneOutgoing,
  Phone,
  Users,
  Video,
} from 'lucide-react';
import { Avatar } from '../components/Avatar';
import { ScreenHeader } from '../components/ScreenHeader';
import { Badge, Button, Empty, IconButton, Modal, SectionTitle } from '../components/ui';
import { useStore } from '../lib/store';
import { cn, exactTime, formatDuration, relativeTime, isRemote } from '../lib/utils';
import { useNow } from '../lib/hooks';
import { RemoteControl } from '../components/RemoteControl';
import { WakeList } from '../components/WakeList';
import { api } from '../lib/bridge';

export function Calls() {
  const log = useStore((s) => s.callLog);
  const peers = useStore((s) => s.peers);
  const startCall = useStore((s) => s.startCall);
  const [controlling, setControlling] = React.useState<string | null>(null);
  const now = useNow();
  const [groupOpen, setGroupOpen] = React.useState(false);

  const peerList = Object.values(peers);

  return (
    <div className="h-full flex flex-col relative">
      <ScreenHeader
        icon={<Phone size={15} />}
        title="Calls"
        actions={
          <>
            <Button
              size="xs"
              variant="primary"
              icon={<Users size={12} />}
              onClick={() => setGroupOpen(true)}
              disabled={!peerList.length}
              className="hidden md:inline-flex"
            >
              New group call
            </Button>
            <IconButton
              label="New group call"
              className="md:hidden"
              disabled={!peerList.length}
              onClick={() => setGroupOpen(true)}
            >
              <Users size={18} />
            </IconButton>
          </>
        }
      />

      <div className="flex-1 min-h-0 flex">
        <div className="w-[300px] shrink-0 border-r border-edge scroll-y p-3 hidden md:block">
          <SectionTitle>Quick dial</SectionTitle>
          {peerList.length === 0 ? (
            <p className="text-xs text-muted">No peers online.</p>
          ) : (
            <ul className="space-y-1">
              {peerList.map((p) => (
                <li
                  key={p.id}
                  className="flex items-center gap-2.5 px-2 h-11 rounded-input hover:bg-raised/60 group"
                >
                  <Avatar
                    name={p.name}
                    color={p.color}
                    emoji={p.emoji}
                    src={p.avatar}
                    size={28}
                    status={p.status}
                    remote={isRemote(p)}
                  />
                  <span className="text-xs truncate flex-1">{p.name}</span>
                  <div className="flex gap-0.5 opacity-0 group-hover:opacity-100 transition-opacity">
                    <IconButton
                      label="Voice call"
                      size="sm"
                      onClick={() => startCall('voice', [p.id])}
                    >
                      <Phone size={13} />
                    </IconButton>
                    <IconButton
                      label="Video call"
                      size="sm"
                      onClick={() => startCall('video', [p.id])}
                    >
                      <Video size={13} />
                    </IconButton>
                    {/* Needs no call. You are looking at their screen and not
                        at this one, which is the whole point of a pad. */}
                    <IconButton
                      label={`Control ${p.name}`}
                      size="sm"
                      onClick={() => {
                        const target = p.deviceId || p.id;
                        void api.control.request(target).catch(() => {});
                        setControlling(target);
                      }}
                    >
                      <Gamepad2 size={13} />
                    </IconButton>
                  </div>
                </li>
              ))}
            </ul>
          )}
          <WakeList />
        </div>

        <div className="flex-1 min-w-0 scroll-y">
          {log.length === 0 ? (
            <Empty
              icon={<Phone size={20} />}
              title="No calls yet"
              hint="Calls with the people on your network show up here. They go straight between devices - up to 16 on voice, 8 cameras on video."
            />
          ) : (
            <ul className="divide-y divide-edge">
              {log.map((c) => {
                const first = peers[c.peers[0]];
                const Icon =
                  c.outcome === 'missed'
                    ? PhoneMissed
                    : c.kind === 'video'
                      ? Video
                      : PhoneOutgoing;
                return (
                  <li
                    key={c.id}
                    className="flex items-center gap-3 px-4 h-14 hover:bg-raised/40 group"
                  >
                    <Avatar
                      name={first?.name ?? 'Peer'}
                      color={first?.color}
                      emoji={first?.emoji}
                      size={32}
                    />
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <span className="text-xs font-medium truncate">
                          {c.peers.length > 1
                            ? `${first?.name ?? 'Peer'} +${c.peers.length - 1}`
                            : (first?.name ?? 'Unknown peer')}
                        </span>
                        {c.outcome === 'missed' && <Badge tone="danger">Missed</Badge>}
                      </div>
                      <div className="flex items-center gap-2 text-2xs text-muted mt-0.5">
                        <Icon
                          size={10}
                          className={c.outcome === 'missed' ? 'text-danger' : 'text-cyan'}
                        />
                        <span className="capitalize">{c.kind}</span>
                        <span>·</span>
                        <span title={exactTime(c.startedAt)}>
                          {relativeTime(c.startedAt, now)}
                        </span>
                        {c.outcome === 'completed' && (
                          <>
                            <span>·</span>
                            <span className="font-mono">{formatDuration(c.durationMs)}</span>
                          </>
                        )}
                      </div>
                    </div>
                    <div className="flex gap-1 opacity-0 group-hover:opacity-100 transition-opacity">
                      <IconButton
                        label="Call back"
                        onClick={() => startCall(c.kind, c.peers.filter((id) => peers[id]))}
                      >
                        {c.kind === 'video' ? <Video size={14} /> : <Phone size={14} />}
                      </IconButton>
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </div>

      <GroupCallModal open={groupOpen} onClose={() => setGroupOpen(false)} />

      {/*
        Over the screen rather than beside it. Somebody holding a pad is
        holding the phone sideways and looking at a television, and the rest
        of this screen is not what they are using.
      */}
      {controlling && (
        <div className="absolute inset-0 z-[150] bg-base">
          <RemoteControl peerId={controlling} onClose={() => setControlling(null)} />
        </div>
      )}
    </div>
  );
}

function GroupCallModal({ open, onClose }: { open: boolean; onClose: () => void }) {
  const peers = useStore((s) => s.peers);
  const startCall = useStore((s) => s.startCall);
  const [selected, setSelected] = React.useState<string[]>([]);
  const [kind, setKind] = React.useState<'voice' | 'video'>('voice');

  const limit = kind === 'voice' ? 16 : 8;
  const overLimit = selected.length > limit;

  React.useEffect(() => {
    if (open) setSelected([]);
  }, [open]);

  return (
    <Modal
      open={open}
      onClose={onClose}
      title="New group call"
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button
            variant="primary"
            disabled={!selected.length || overLimit}
            onClick={() => {
              startCall(kind, selected);
              onClose();
            }}
          >
            Start {kind} call
          </Button>
        </>
      }
    >
      <div className="space-y-4">
        <div className="flex gap-2">
          <Button
            full
            variant={kind === 'voice' ? 'primary' : 'outline'}
            icon={<Phone size={13} />}
            onClick={() => setKind('voice')}
          >
            Voice · up to 16
          </Button>
          <Button
            full
            variant={kind === 'video' ? 'primary' : 'outline'}
            icon={<Video size={13} />}
            onClick={() => setKind('video')}
          >
            Video · up to 8
          </Button>
        </div>

        <div className="space-y-1.5">
          <div className="flex items-center justify-between">
            <span className="label">Participants</span>
            <span className={cn('text-2xs', overLimit ? 'text-danger' : 'text-muted')}>
              {selected.length} / {limit}
            </span>
          </div>
          <div className="grid gap-1.5 [grid-template-columns:repeat(auto-fill,minmax(140px,1fr))]">
            {Object.values(peers).map((p) => {
              const on = selected.includes(p.id);
              return (
                <button
                  key={p.id}
                  onClick={() =>
                    setSelected(on ? selected.filter((x) => x !== p.id) : [...selected, p.id])
                  }
                  className={cn(
                    'flex items-center gap-2 px-2 h-9 rounded-input border transition-colors',
                    on
                      ? 'border-gold/50 bg-gold/10 shadow-glow'
                      : 'border-edge bg-raised hover:border-edge-strong',
                  )}
                >
                  <Avatar name={p.name} color={p.color} emoji={p.emoji} src={p.avatar} size={20} />
                  <span className="text-xs truncate">{p.name}</span>
                </button>
              );
            })}
          </div>
        </div>
      </div>
    </Modal>
  );
}
