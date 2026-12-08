/**
 * Offers to back this device's Theatre up to a peer that runs server mode.
 *
 * Server mode is off unless someone switched it on at that machine, so most
 * networks will never show this bar: a peer is probed once, and only one that
 * answers is listed. The server decides who may push (trusted devices), so a
 * refusal comes back as text and is shown as it is.
 */
import React from 'react';
import { HardDriveUpload } from 'lucide-react';

import { Button } from '../../components/ui';
import { api, on } from '../../lib/bridge';
import { useStore } from '../../lib/store';
import { formatBytes } from '../../lib/utils';

interface Progress {
  peer: string;
  stage: 'running' | 'done' | 'error' | 'stopped';
  file?: string;
  filesDone?: number;
  filesTotal?: number;
  bytesDone?: number;
  bytesTotal?: number;
  error?: string;
}

export function ServerBackup() {
  const peers = useStore((s) => s.peers);
  const online = React.useMemo(
    () => Object.values(peers).filter((p) => p.status !== 'offline'),
    [peers],
  );
  const [servers, setServers] = React.useState<string[]>([]);
  const [progress, setProgress] = React.useState<Progress | null>(null);

  React.useEffect(() => {
    let alive = true;
    (async () => {
      const found: string[] = [];
      for (const p of online) {
        if (await api.media.serverProbe(p.id)) found.push(p.id);
      }
      if (alive) setServers(found);
    })();
    return () => {
      alive = false;
    };
  }, [online.map((p) => p.id).join(',')]);

  React.useEffect(() => on('server:backup', (p) => setProgress(p as Progress)), []);

  if (!servers.length) return null;
  const running = progress?.stage === 'running';

  return (
    <div className="shrink-0 border-b border-edge px-4 py-2.5 flex flex-col gap-2">
      {servers.map((id) => {
        const peer = peers[id];
        const mine = progress?.peer === id ? progress : null;
        return (
          <div key={id} className="flex items-center gap-3">
            <HardDriveUpload size={16} className="text-muted" />
            <div className="flex-1 min-w-0 text-sm">
              <div className="truncate">Server: {peer?.name ?? id}</div>
              {mine && (
                <div className="text-2xs text-muted truncate">
                  {mine.stage === 'running' &&
                    `${mine.filesDone}/${mine.filesTotal} · ${formatBytes(mine.bytesDone ?? 0)} of ${formatBytes(
                      mine.bytesTotal ?? 0,
                    )} · ${mine.file}`}
                  {mine.stage === 'done' && 'Backed up.'}
                  {mine.stage === 'stopped' && 'Stopped; it carries on from where it was next time.'}
                  {mine.stage === 'error' && `Stopped: ${mine.error}`}
                </div>
              )}
            </div>
            {running && mine ? (
              <Button size="sm" onClick={() => api.media.backupStop()}>Stop</Button>
            ) : (
              <Button size="sm" disabled={running} onClick={() => api.media.backupStart(id)}>
                Back up my Theatre
              </Button>
            )}
          </div>
        );
      })}
    </div>
  );
}
