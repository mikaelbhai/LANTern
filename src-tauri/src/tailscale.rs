//! Finding LANTern devices on the user's tailnet.
//!
//! mDNS is multicast and a tailnet carries none, so a device across one is never
//! discovered the way a neighbour is. But the Tailscale app already on this
//! computer knows every device on the tailnet and which are online, and will say
//! so to anyone on the machine: `tailscale status --json`. That is read here - no
//! account, no key, no connection to Tailscale's servers, and nothing added to the
//! tailnet (LANTern does not join it; it is only reached through the Tailscale app
//! that is already there).
//!
//! Each online device is asked, on LANTern's own port, whether it is running
//! LANTern. One that answers is written down (`signaling::remember_upstream`) like
//! an address somebody typed: it is dialled now, again at every start, and passed on
//! to the phones linked to this machine, which have no way to read the tailnet
//! themselves.
//!
//! Desktop only. A phone cannot read another app's state, and learns these
//! addresses from the computer instead.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::state::AppState;

/// What the Tailscale app says about the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tailnet {
    /// Whether Tailscale is connected ("Running"), as opposed to stopped or logged out.
    pub running: bool,
    pub peers: Vec<TailPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailPeer {
    pub name: String,
    /// The MagicDNS name, without its trailing dot.
    pub dns_name: String,
    pub os: String,
    pub ips: Vec<IpAddr>,
    pub online: bool,
}

/// Reads `tailscale status --json`.
///
/// Tolerant by design: the output is Tailscale's, it grows fields between
/// releases, and anything missing is treated as absent rather than as a failure.
/// `None` is only for text that is not the status at all.
pub fn parse_status(json: &str) -> Option<Tailnet> {
    let doc: Value = serde_json::from_str(json).ok()?;
    let running = doc.get("BackendState").and_then(Value::as_str) == Some("Running");
    let own: Vec<IpAddr> = ips_of(doc.get("Self"));

    let mut peers = Vec::new();
    if let Some(map) = doc.get("Peer").and_then(Value::as_object) {
        for entry in map.values() {
            let ips = ips_of(Some(entry));
            // Without an address there is nothing to dial; the machine itself is not a peer.
            if ips.is_empty() || ips.iter().any(|ip| own.contains(ip)) {
                continue;
            }
            let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
            peers.push(TailPeer {
                name: text("HostName"),
                dns_name: text("DNSName").trim_end_matches('.').to_string(),
                os: text("OS"),
                ips,
                online: entry.get("Online").and_then(Value::as_bool).unwrap_or(false),
            });
        }
    }
    peers.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Some(Tailnet { running, peers })
}

fn ips_of(node: Option<&Value>) -> Vec<IpAddr> {
    node.and_then(|n| n.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|v| v.as_str()?.parse().ok()).collect())
        .unwrap_or_default()
}

/// The address to dial for a device: its IPv4 if it has one (what the rest of the
/// application is built around), else its first.
pub fn dial_address(peer: &TailPeer) -> Option<IpAddr> {
    peer.ips.iter().find(|ip| ip.is_ipv4()).or_else(|| peer.ips.first()).copied()
}

/// Where the Tailscale command line is, if it is installed.
fn cli() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        None
    }
    #[cfg(not(target_os = "android"))]
    {
        let fixed: &[&str] = if cfg!(windows) {
            &[r"C:\Program Files\Tailscale\tailscale.exe", r"C:\Program Files (x86)\Tailscale\tailscale.exe"]
        } else if cfg!(target_os = "macos") {
            &["/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/usr/local/bin/tailscale", "/opt/homebrew/bin/tailscale"]
        } else {
            &["/usr/bin/tailscale", "/usr/local/bin/tailscale"]
        };
        fixed.iter().map(PathBuf::from).find(|p| p.exists())
    }
}

/// Asks the Tailscale app, giving up after a few seconds.
async fn read() -> Option<Tailnet> {
    let program = cli()?;
    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(program);
    // A GUI process has no console, so Windows opens one for a child that wants
    // a terminal: it flashed a black window once a minute.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(["status", "--json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(4), cmd.output()).await.ok()?.ok()?;
    parse_status(&String::from_utf8_lossy(&output.stdout))
}

/* --------------------------------------------------------------- the setting */

const SETTING: &str = "tailscale_find";

/// Whether to look. On unless somebody turned it off.
pub fn find_enabled(state: &AppState) -> bool {
    state.with(|s| {
        s.db.as_ref()
            .and_then(|db| {
                db.query_row("SELECT value FROM preferences WHERE key = ?1", [SETTING], |r| r.get::<_, String>(0)).ok()
            })
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

pub fn set_find_enabled(state: &AppState, on: bool) {
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
                rusqlite::params![SETTING, if on { "1" } else { "0" }],
            );
        }
    });
}

/* ------------------------------------------------------------------- looking */

/// What the last look found, for the Network screen.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// The Tailscale app was found on this computer.
    pub installed: bool,
    pub running: bool,
    pub find: bool,
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub name: String,
    pub dns_name: String,
    pub os: String,
    pub address: String,
    pub online: bool,
    /// Answered on LANTern's port, or is linked already.
    pub lantern: bool,
}

fn latest() -> &'static Mutex<Summary> {
    static LATEST: OnceLock<Mutex<Summary>> = OnceLock::new();
    LATEST.get_or_init(|| Mutex::new(Summary::default()))
}

pub fn summary() -> Summary {
    latest().lock().expect("tailscale summary poisoned").clone()
}

/// Whether something answers on `address:port`.
async fn answers(address: IpAddr, port: u16) -> bool {
    tokio::time::timeout(Duration::from_millis(1500), tokio::net::TcpStream::connect((address, port)))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}

/// One look: who is on the tailnet, who of them runs LANTern, and write those down.
pub async fn look(state: &AppState) -> Summary {
    let find = find_enabled(state);
    let installed = cli().is_some();
    let Some(tailnet) = (if installed { read().await } else { None }) else {
        let out = Summary { installed, running: false, find, devices: Vec::new() };
        *latest().lock().expect("tailscale summary poisoned") = out.clone();
        return out;
    };

    let (port, linked): (u16, Vec<String>) = state.with(|s| {
        (
            s.net.port,
            s.peers
                .values()
                .filter(|p| s.links.has(&p.device_id))
                .flat_map(|p| p.addresses.iter().cloned())
                .collect(),
        )
    });

    // At most sixteen at once: a tailnet can have hundreds of devices, and a timeout
    // on each of them in turn is minutes.
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
    let mut jobs = Vec::new();
    for peer in tailnet.peers.iter().filter(|_| tailnet.running) {
        let Some(address) = dial_address(peer) else { continue };
        let already = linked.iter().any(|a| a == &address.to_string());
        let (online, gate) = (peer.online, gate.clone());
        jobs.push(tokio::spawn(async move {
            if already {
                return (address, true, false);
            }
            if !online {
                return (address, false, false);
            }
            let _permit = gate.acquire().await;
            let up = answers(address, port).await;
            (address, up, up)
        }));
    }

    let mut results = std::collections::HashMap::new();
    for job in jobs {
        if let Ok((address, lantern, fresh)) = job.await {
            // Written down only when looking is on: otherwise this is just a status line.
            if fresh && find {
                crate::signaling::remember_upstream(state, &address.to_string(), port);
            }
            results.insert(address, lantern);
        }
    }

    let devices = tailnet
        .peers
        .iter()
        .filter_map(|p| {
            let address = dial_address(p)?;
            Some(Device {
                name: p.name.clone(),
                dns_name: p.dns_name.clone(),
                os: p.os.clone(),
                address: address.to_string(),
                online: p.online,
                lantern: results.get(&address).copied().unwrap_or(false),
            })
        })
        .collect();
    let out = Summary { installed, running: tailnet.running, find, devices };
    *latest().lock().expect("tailscale summary poisoned") = out.clone();
    out
}

/// Looks once a minute, for as long as the application runs. Desktop only.
pub fn watch(app: tauri::AppHandle, state: AppState) {
    #[cfg(target_os = "android")]
    {
        let _ = (app, state);
    }
    #[cfg(not(target_os = "android"))]
    tauri::async_runtime::spawn(async move {
        use tauri::Emitter;
        // A moment after start, once discovery and the first links have had their turn.
        tokio::time::sleep(Duration::from_secs(8)).await;
        loop {
            // With looking off nothing touches the tailnet: not even the status command.
            let on = find_enabled(&state);
            let out = if on || cli().is_some() && summary().devices.is_empty() {
                look(&state).await
            } else {
                summary()
            };
            let _ = app.emit("tailscale:changed", &out);
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape `tailscale status --json` has, trimmed to what is read, with the
    /// device names and addresses of a real tailnet changed.
    const STATUS: &str = r#"{
      "Version": "1.96.2", "BackendState": "Running", "MagicDNSSuffix": "tail1234.ts.net",
      "TailscaleIPs": ["100.64.0.7", "fd7a:115c:a1e0::7"],
      "Self": { "HostName": "Desk-PC", "DNSName": "desk-pc.tail1234.ts.net.", "OS": "windows",
                "TailscaleIPs": ["100.64.0.7", "fd7a:115c:a1e0::7"], "Online": true },
      "Peer": {
        "nodekey:aaa": { "HostName": "Pixel 9a", "DNSName": "pixel-9a.tail1234.ts.net.", "OS": "android",
                         "TailscaleIPs": ["100.64.0.20", "fd7a:115c:a1e0::20"], "Online": true, "ExitNode": false },
        "nodekey:bbb": { "HostName": "gateway", "DNSName": "gateway.tail1234.ts.net.", "OS": "linux",
                         "TailscaleIPs": ["100.64.0.30"], "Online": true, "ExitNodeOption": true, "PrimaryRoutes": ["192.168.67.0/24"] },
        "nodekey:ccc": { "HostName": "Old Tablet", "DNSName": "old-tablet.tail1234.ts.net.", "OS": "android",
                         "TailscaleIPs": ["100.64.0.40"], "Online": false },
        "nodekey:ddd": { "HostName": "ipv6-only", "DNSName": "ipv6-only.tail1234.ts.net.", "OS": "linux",
                         "TailscaleIPs": ["fd7a:115c:a1e0::50"], "Online": true },
        "nodekey:eee": { "HostName": "no-address", "DNSName": "x.tail1234.ts.net.", "OS": "linux", "Online": true }
      }
    }"#;

    #[test]
    fn the_real_status_shape_is_read() {
        let tailnet = parse_status(STATUS).unwrap();
        assert!(tailnet.running);
        let names: Vec<&str> = tailnet.peers.iter().map(|p| p.name.as_str()).collect();
        // Sorted by name, case aside; the device with no address is not there to dial.
        assert_eq!(names, vec!["gateway", "ipv6-only", "Old Tablet", "Pixel 9a"]);
        let pixel = &tailnet.peers[3];
        assert_eq!(pixel.dns_name, "pixel-9a.tail1234.ts.net");
        assert_eq!(pixel.os, "android");
        assert!(pixel.online);
        assert_eq!(pixel.ips.len(), 2);
        assert!(!tailnet.peers[2].online, "an offline device is read as offline");
    }

    #[test]
    fn this_machine_is_not_one_of_its_own_peers() {
        // Some versions list the node itself among the peers.
        let with_self = STATUS.replace(
            r#""Peer": {"#,
            r#""Peer": { "nodekey:self": { "HostName": "Desk-PC", "TailscaleIPs": ["100.64.0.7"], "Online": true },"#,
        );
        let tailnet = parse_status(&with_self).unwrap();
        assert!(tailnet.peers.iter().all(|p| p.name != "Desk-PC"));
    }

    #[test]
    fn a_stopped_tailscale_is_not_running_and_garbage_is_not_status() {
        let stopped = STATUS.replace("\"Running\"", "\"Stopped\"");
        assert!(!parse_status(&stopped).unwrap().running);
        assert!(parse_status("").is_none());
        assert!(parse_status("Tailscale is stopped.").is_none());
        // Valid JSON with nothing in it: running unknown means not running, no peers.
        let empty = parse_status("{}").unwrap();
        assert!(!empty.running);
        assert!(empty.peers.is_empty());
    }

    #[test]
    fn the_address_to_dial_is_the_ipv4_when_there_is_one() {
        let tailnet = parse_status(STATUS).unwrap();
        let by = |n: &str| tailnet.peers.iter().find(|p| p.name == n).unwrap();
        assert_eq!(dial_address(by("Pixel 9a")).unwrap().to_string(), "100.64.0.20");
        assert_eq!(dial_address(by("ipv6-only")).unwrap().to_string(), "fd7a:115c:a1e0::50");
    }

    #[test]
    fn looking_is_on_until_it_is_turned_off() {
        let state = AppState::new();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        state.with(|s| s.db = Some(conn));
        assert!(find_enabled(&state), "default on");
        set_find_enabled(&state, false);
        assert!(!find_enabled(&state));
        set_find_enabled(&state, true);
        assert!(find_enabled(&state));
    }

    /// Against the Tailscale app on this machine. Needs it installed and connected.
    #[tokio::test]
    #[ignore]
    async fn the_live_tailnet_is_read() {
        let tailnet = read().await.expect("tailscale status");
        for p in &tailnet.peers {
            let up = match dial_address(p) { Some(a) if p.online => answers(a, 7979).await, _ => false };
            println!("{:14} {:8} online={} lantern={}  {:?}", p.name, p.os, p.online, up, dial_address(p));
        }
        assert!(tailnet.running);
    }
}
