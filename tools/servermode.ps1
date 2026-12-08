# Server mode for this machine (Windows).
#   .\servermode.ps1 on [quota=500G] [device=100G] [allow=trusted|anyone]
#   .\servermode.ps1 off | status | watch [seconds]
param([string]$Cmd = "", [Parameter(ValueFromRemainingArguments)]$Rest)
$dir = Join-Path $env:APPDATA "app.lantern.desktop"
$port = 7981; if (Test-Path "$dir\host.port") { $port = [int](Get-Content "$dir\host.port") }
$url = "http://127.0.0.1:$port/server/stats"; $mark = "$dir\server-mode.enabled"
function Mb($n) { foreach ($u in "B","KB","MB","GB","TB") { if ($n -lt 1024 -or $u -eq "TB") { return ("{0:N1} {1}" -f $n,$u) }; $n /= 1024 } }
function Show($d) {
  $q = $d.quotaBytes
  "LANTern server  $($d.name)   up $([TimeSpan]::FromSeconds($d.uptimeSecs))   allow: $($d.allow)"
  "  clients linked : $($d.clientsConnected)   $($d.clients -join ', ')"
  "  watching now   : $($d.viewersNow)   shares running: $($d.sharesRunning)   pushes open: $($d.pushesOpen)"
  "  in  (backups)  : $(Mb $d.inPerSec)/s   total $(Mb $d.bytesIn)   files $($d.filesReceived)"
  "  out (served)   : $(Mb $d.outPerSec)/s   total $(Mb $d.bytesOut)"
  "  stored         : $(Mb $d.storedBytes)" + $(if ($q) { " of $(Mb $q)" } else { " (no quota)" })
  foreach ($v in ($d.devices | Select-Object -First 8)) { "    {0,-18} {1,10}  {2} files" -f $(if ($v.name) { $v.name } else { $v.id }), (Mb $v.pushedBytes), $v.files }
}
switch ($Cmd) {
  "on"  { New-Item -ItemType Directory -Force $dir | Out-Null; Set-Content $mark ($Rest -join "`n"); "server mode ON ($mark)" }
  "off" { Remove-Item $mark -ErrorAction SilentlyContinue; "server mode OFF" }
  "status" { if (Test-Path $mark) { "on"; Get-Content $mark } else { "off" }
             try { Show (Invoke-RestMethod $url) } catch { "(LANTern is not answering on port $port)" } }
  "watch" { $n = if ($Rest) { [int]$Rest[0] } else { 2 }
            while ($true) { Clear-Host; try { Show (Invoke-RestMethod $url) } catch { "no answer from $url (server mode off, or LANTern not running)" }; Start-Sleep $n } }
  default { Get-Content $PSCommandPath -TotalCount 4 }
}
