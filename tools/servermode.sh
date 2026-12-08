#!/bin/sh
# Server mode for this machine (Linux / macOS). Needs curl and python3.
#   servermode.sh on [quota=500G] [device=100G] [allow=trusted|anyone]
#   servermode.sh off | status | watch [seconds]
# "on" writes the marker file the app looks for; nothing in LANTern can write it.
case "$(uname)" in
  Darwin) DIR="$HOME/Library/Application Support/app.lantern.desktop" ;;
  *)      DIR="${XDG_DATA_HOME:-$HOME/.local/share}/app.lantern.desktop" ;;
esac
PORT=7981; [ -f "$DIR/host.port" ] && PORT=$(cat "$DIR/host.port")
URL="http://127.0.0.1:$PORT/server/stats"
MARK="$DIR/server-mode.enabled"

show() {
python3 - "$1" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
def mb(n):
    for u in ("B","KB","MB","GB","TB"):
        if n < 1024 or u == "TB": return f"{n:.1f} {u}" if u != "B" else f"{int(n)} B"
        n /= 1024
def up(s): return f"{s//3600}h{s%3600//60:02d}m{s%60:02d}s"
q = d["quotaBytes"]
print(f"LANTern server  {d['name']}   up {up(d['uptimeSecs'])}   allow: {d['allow']}")
print(f"  clients linked : {d['clientsConnected']}   {', '.join(d['clients'])}")
print(f"  watching now   : {d['viewersNow']}   shares running: {d['sharesRunning']}   pushes open: {d['pushesOpen']}")
print(f"  in  (backups)  : {mb(d['inPerSec'])}/s   total {mb(d['bytesIn'])}   files {d['filesReceived']}")
print(f"  out (served)   : {mb(d['outPerSec'])}/s   total {mb(d['bytesOut'])}")
print(f"  stored         : {mb(d['storedBytes'])}" + (f" of {mb(q)} ({100*d['storedBytes']/q:.0f}%)" if q else " (no quota)"))
for v in d["devices"][:8]:
    print(f"    {v['name'] or v['id'][:12]:<18} {mb(v['pushedBytes']):>10}  {v['files']} files")
PY
}

case "$1" in
  on)
    shift; mkdir -p "$DIR"; : > "$MARK"
    for kv in "$@"; do echo "$kv" >> "$MARK"; done
    echo "server mode ON ($MARK)"; cat "$MARK" ;;
  off) rm -f "$MARK"; echo "server mode OFF" ;;
  status)
    [ -f "$MARK" ] && { echo "on"; cat "$MARK"; } || echo "off"
    out=$(curl -sf "$URL") && show "$out" || echo "(the app/host is not answering on port $PORT)" ;;
  watch)
    n=${2:-2}
    while :; do
      out=$(curl -sf "$URL") || out=""
      printf '\033[H\033[2J'
      if [ -n "$out" ]; then show "$out"; else echo "no answer from $URL (server mode off, or LANTern not running)"; fi
      sleep "$n"
    done ;;
  *) sed -n '2,5p' "$0" ;;
esac
