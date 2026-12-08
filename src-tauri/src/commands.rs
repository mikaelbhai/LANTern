//! Tauri command surface. Mirrors `src/lib/bridge.ts` one-to-one.

use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, State};

use crate::model::{
    now_ms, ConnLayer, DiagStep, Initiator, Invite, NetInfo, Peer, PeerScope, PeerStatus,
    GameProgress, GameSession, PortMapping, Share, ShareMode, UpstreamInfo, WanLink,
    WatchParty,
};
use crate::state::AppState;
use crate::signaling::{self, Envelope};
use crate::{discovery, hosting, identity, media, net, shares, stun, upnp};

type Res<T> = Result<T, String>;

fn uid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/* ------------------------------------------------------------- lifecycle */

/// Called by the frontend once it is ready. Services are already running by
/// then — this only reports the current network snapshot.
#[tauri::command]
pub async fn start_services(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    boot(app, (*state).clone());
    Ok(())
}

/// Brings up every background service.
///
/// This runs from `setup()` rather than waiting for the frontend to call in.
/// The app is meant to sit in the tray and stay reachable, and a window that is
/// hidden — or whose WebView failed to load — must not mean a device that
/// silently answers nothing. Guarded so it only ever happens once.
/// What the crash hook wrote down last time, if there was a last time.
///
/// Read once, at startup, and gone the moment it is read — see
/// `crashlog::last_crash`. This is the only thing standing between "LANTern
/// keeps stopping" with nothing behind it and a person being able to say
/// what actually happened, the way this session had to be pulled off a
/// device by hand with a debugger attached because nothing else recorded it.
#[tauri::command]
pub fn debug_last_crash() -> Option<String> {
    crate::crashlog::last_crash()
}

/// One line from the webview - an uncaught error, an unhandled rejection, or
/// a breadcrumb the frontend chose to record - kept where a reload cannot
/// take it with it. See `clientlog.rs`.
#[tauri::command]
pub fn debug_log(level: String, message: String) {
    crate::clientlog::append(&level, &message);
}

/// The rolling window itself, for exporting or reading back.
#[tauri::command]
pub fn debug_client_log() -> String {
    crate::clientlog::read()
}

pub fn boot(app: AppHandle, state: AppState) {
    let already = state.with(|s| std::mem::replace(&mut s.services_started, true));
    if already {
        let info = state.with(|s| s.net.clone());
        let _ = app.emit("net:changed", &info);
        return;
    }
    let state = &state;

    // Before the snapshot, not after it. If this machine is meant to rejoin a
    // network at startup, every line below reads an address that does not
    // exist yet — and the app would come up bound to nothing, on a device
    // nobody is sitting at to notice. Nearly always this is one query and no
    // delay, because the machine is already on the right network.
    //
    // Not the instance directory: which network a machine is on is a fact
    // about the machine, and a second instance started for testing shares it.
    #[cfg(desktop)]
    if let Ok(dir) = app.path().app_data_dir() {
        match crate::wifi::ensure(&dir) {
            crate::wifi::Joined::Connected(ssid) => println!("joined {ssid} at startup"),
            crate::wifi::Joined::Failed(ssid, why) => eprintln!("could not join {ssid}: {why}"),
            _ => {}
        }
    }

    // Snapshot the local network before anything binds to it.
    let ip = net::primary_ip();
    let mask = net::netmask_for(&ip);
    let gateway = net::gateway_for(&ip, &mask);
    let ifaces = net::interfaces();
    // Two cards on *different* networks is the double-NAT signal. Two on the
    // same one is a fault, and counting cards conflated them.
    let multi_homed = net::spans_two_networks(&ifaces);
    let clashes = net::same_subnet_clashes(&ifaces);

    // Running a second instance on one machine is how peer-to-peer gets tested
    // without a second machine. An offset shifts every port, and a suffix gives
    // the instance its own data directory — and therefore its own identity.
    let offset: u16 = std::env::var("LANTERN_PORT_OFFSET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let instance_suffix = std::env::var("LANTERN_INSTANCE").unwrap_or_default();

    let (port, stun_port, host_port, device_name) = state.with(|s| {
        s.net.ip = ip.clone();
        s.net.subnet = mask.clone();
        s.net.gateway = gateway.clone();
        s.net.interfaces = ifaces;
        s.net.same_subnet = clashes;
        s.net.nat = net::detect_nat(&ip, &gateway, multi_homed);
        s.net.upstream = net::upstream_for(&ip, &gateway);
        s.net.upnp_available = false;

        s.net.port += offset;
        s.net.stun_port += offset;
        s.net.host_port += offset;

        let name = if instance_suffix.is_empty() {
            hostname()
        } else {
            format!("{}-{}", hostname(), instance_suffix)
        };
        (s.net.port, s.net.stun_port, s.net.host_port, name)
    });

    // Local history store and stable identity. A failure here is not fatal —
    // the app still runs, it just forgets things between launches.
    match app.path().app_data_dir() {
        Ok(dir) => {
            // A named instance gets its own directory, so it mints its own
            // device id rather than colliding with the primary one.
            let dir = if instance_suffix.is_empty() {
                dir
            } else {
                dir.join(format!("instance-{instance_suffix}"))
            };
            let id = identity::load_or_create(&dir);
            state.with(|s| {
                s.device_id = id;
                s.instance = device_name.clone();
            });
            state.with(|s| s.thumb_dir = Some(dir.join("thumbnails")));
            // So ffmpeg's location can be shared with the background host, which
            // cannot see this user's PATH; asked for once now to write it down.
            crate::audiotrack::set_data_dir(&dir);
            std::thread::spawn(|| {
                let _ = crate::audiotrack::ffmpeg_path();
            });
            match crate::db::open(&dir) {
                Ok(conn) => {
                    // Blocks are read before anything can connect, so a device
                    // blocked in a previous session cannot slip a link in
                    // during startup.
                    let mut blocked = std::collections::HashSet::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id FROM blocked") {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            blocked.extend(rows.flatten());
                        }
                    }
                    // Standing permission to drive this machine, and the
                    // addresses of devices that may be asleep. Both are read
                    // before anything can connect, for the same reason blocks
                    // are: a decision made last week has to be in force before
                    // the first packet arrives, not shortly after it.
                    let mut allowed = Vec::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id FROM control_allowed") {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            allowed.extend(rows.flatten());
                        }
                    }
                    // What was sent and received last time, so the Files list and
                    // the chat bubbles that point at those transfers still
                    // know where each file went.
                    let history = crate::transfers::load_history(&conn);
                    let mut macs = std::collections::HashMap::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id, mac FROM device_macs") {
                        if let Ok(rows) =
                            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        {
                            // A row can be here with no address at all - see
                            // `remember_macs` - and an empty string is not a
                            // hardware address worth caching.
                            macs.extend(rows.flatten().filter(|(_, mac)| !mac.is_empty()));
                        }
                    }
                    // Who may watch what, read before the server can answer
                    // anything. A restriction that is not yet loaded is a
                    // restriction that is not in force.
                    let mut trusted = std::collections::HashSet::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id FROM trusted") {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            trusted.extend(rows.flatten());
                        }
                    }
                    let mut companions = std::collections::HashSet::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id FROM companions") {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            companions.extend(rows.flatten());
                        }
                    }
                    // Approvals that have already lapsed are dropped on the
                    // way in rather than carried around and skipped forever.
                    let mut approvals = std::collections::HashMap::new();
                    if let Ok(mut stmt) =
                        conn.prepare("SELECT device_id, stream_path, expires_at FROM approvals")
                    {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((
                                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                                r.get::<_, i64>(2)? as u64,
                            ))
                        }) {
                            let now = crate::model::now_ms();
                            approvals.extend(rows.flatten().filter(|(_, expires)| {
                                *expires == crate::rating::NEVER_EXPIRES || *expires > now
                            }));
                        }
                    }
                    let mut device_ages = std::collections::HashMap::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT device_id, max_age FROM device_ages")
                    {
                        if let Ok(rows) = stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u8)))
                        {
                            device_ages.extend(rows.flatten());
                        }
                    }
                    let mut title_ages = std::collections::HashMap::new();
                    if let Ok(mut stmt) =
                        conn.prepare("SELECT stream_path, min_age FROM title_ages")
                    {
                        if let Ok(rows) = stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u8)))
                        {
                            title_ages.extend(rows.flatten());
                        }
                    }
                    let mut hidden = std::collections::HashSet::new();
                    if let Ok(mut stmt) = conn.prepare("SELECT stream_path FROM hidden_titles") {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            hidden.extend(rows.flatten());
                        }
                    }
                    state.with(|s| {
                        s.hidden = hidden;
                        s.blocked = blocked;
                        s.trusted = trusted;
                        s.companions = companions;
                        s.approvals = approvals;
                        s.control.load_allowed(allowed);
                        s.macs = macs;
                        s.transfers.extend(history);
                        s.device_ages = device_ages;
                        s.title_ages = title_ages;
                        s.db = Some(conn);
                    });
                    crate::ownerkey::set_dir(&state, &dir);
                    crate::server::init(&dir);
                    crate::ownerkey::load(&state);
                }
                Err(e) => eprintln!("history store unavailable: {e}"),
            }
        }
        Err(e) => eprintln!("no app data directory: {e}"),
    }

    // The installer folder, before the host server starts reading it.
    load_installers(&state);
    crate::guest::load_setting(&state);

    /*
     * Tell this LAN what networks we can reach, shortly after starting.
     *
     * Delayed because there are no links yet at this point - the reconciler
     * dials on a five-second cycle - and an announcement sent to nobody is
     * not retried. Ten seconds is two of its passes.
     */
    {
        let state = (*state).clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            crate::signaling::announce_upstreams(&state);
        });
    }

    // Bring previously published folders back, still running, and keep them
    // current as their contents change.
    {
        let restored = shares::restore(&state);
        if !restored.is_empty() {
            let all = state.with(|s| {
                s.shares = restored;
                s.shares.clone()
            });
            let _ = app.emit("host:changed", &all);
        }
        crate::server::prepare(&state);
        shares::watch(app.clone(), (*state).clone());
    }

    // Static host server for published folders.
    //
    // The detached host is stopped first, and here rather than once the app has
    // finished starting: only one process can hold this port, and a bind while
    // it is still held fails outright. Stopping it later was the bug — by the
    // time the host died the app's own server had already given up, and the
    // window went on showing folders live at a port nothing answered on.
    {
        stop_host_service(&app);
        spawn_share_server(&app, &state, host_port);
    }

    // Peer transport. This is what carries chat, presence and call setup —
    // without it the app discovers peers but can say nothing to them.
    {
        let links = state.with(|s| s.links.clone());
        let listener_app = app.clone();
        let listener_state = (*state).clone();
        let listener_links = links.clone();
        tauri::async_runtime::spawn(async move {
            let reporter = listener_app.clone();
            if let Err(e) =
                signaling::serve(listener_app, listener_state, listener_links, port).await
            {
                // The peer listener is the app. If it cannot bind, every other
                // symptom - no peers, calls that will not start, files that
                // never arrive - is downstream of this one line.
                let _ = reporter.emit(
                    "service:failed",
                    serde_json::json!({
                        "service": "signalling",
                        "port": port,
                        "detail": e.to_string(),
                    }),
                );
                eprintln!("peer listener stopped: {e}");
            }
        });
        signaling::reconcile(app.clone(), (*state).clone(), links);
        // Devices on the user's tailnet, read from the Tailscale app on this computer.
        crate::tailscale::watch(app.clone(), (*state).clone());

        // The net under pushing: every few minutes, ask each paired device what
        // it has, in case a push was lost or the link was down when it was sent.
        {
            let app = app.clone();
            let state = (*state).clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                loop {
                    let taken = crate::historysync::sync_now(&state).await;
                    if taken > 0 {
                        crate::library::spawn_refresh(&app, &state);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(10 * 60)).await;
                }
            });
        }
    }

    // Local STUN, so ICE never has to leave the LAN.
    tauri::async_runtime::spawn(async move {
        if let Err(e) = stun::serve(stun_port).await {
            eprintln!("stun server stopped: {e}");
        }
    });

    // mDNS presence, announced on every address this device holds so peers on
    // any of its networks can find it.
    let (device_id, addresses) = state.with(|s| {
        (
            s.device_id.clone(),
            s.net.interfaces.iter().map(|i| i.ip.clone()).collect::<Vec<_>>(),
        )
    });
    // Empty until the frontend says who is here; the announcement is redone
    // the moment it does.
    let who = state.with(|s| s.display_name.clone());
    match discovery::start(
        app.clone(),
        (*state).clone(),
        &device_id,
        &device_name,
        &who,
        &addresses,
        port,
    ) {
        // The daemon must outlive this call or the service is withdrawn at once.
        Ok(daemon) => state.with(|s| s.daemon = Some(daemon)),
        Err(e) => eprintln!("mDNS unavailable: {e}"),
    }

    watch_network(app.clone(), (*state).clone());

    // Probe the router for UPnP. This runs detached because an unresponsive
    // gateway would otherwise hold up startup for the full SSDP timeout.
    {
        let app = app.clone();
        let owned = (*state).clone();
        let local_ip = ip.clone();
        tauri::async_runtime::spawn(async move {
            let gateways = upnp::discover_all(std::time::Duration::from_secs(4)).await;
            if gateways.is_empty() {
                return;
            }

            // Ask each uplink for its own external address.
            let mut links = Vec::new();
            for gateway in &gateways {
                if let Some(external_ip) = upnp::external_ip(gateway).await {
                    links.push(WanLink {
                        external_ip,
                        service: gateway.service_type.clone(),
                        published: false,
                    });
                }
            }

            let info = owned.with(|s| {
                s.net.upnp_available = true;
                if let Some(up) = s.net.upstream.as_mut() {
                    if let Some(first) = links.first() {
                        // The router knows its real WAN address; prefer it over
                        // the guess derived from the local subnet. The network
                        // it sits on has to be recomputed with it, or the panel
                        // would show a confirmed address inside an invented
                        // subnet.
                        up.router_wan_ip = first.external_ip.clone();
                        up.wan_confirmed = true;
                        up.wan_is_private = net::is_private_addr(&first.external_ip);
                        up.subnet = net::cidr_for(&first.external_ip, "255.255.255.0");
                        up.gateway = if up.wan_is_private {
                            // The upstream router's own address is not
                            // discoverable from here; .1 on its network is the
                            // convention, and it is labelled as an estimate.
                            first
                                .external_ip
                                .rsplit_once('.')
                                .map(|(prefix, _)| format!("{prefix}.1"))
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                    }
                    up.wans = links.clone();
                }
                s.gateways = gateways;
                s.net.clone()
            });
            let _ = local_ip;
            let _ = app.emit("net:changed", &info);
        });
    }

    let info = state.with(|s| s.net.clone());
    let _ = app.emit("net:changed", &info);
}

/// Follows this device between networks.
///
/// Switching Wi-Fi, unplugging Ethernet or a DHCP renewal all change the
/// address peers must reach us on — and the address baked into every stream
/// URL we have published. Polling is used rather than OS change notifications
/// because the three desktop platforms expose them very differently, and a few
/// seconds of lag is imperceptible here.
fn watch_network(app: AppHandle, state: AppState) {
    tauri::async_runtime::spawn(async move {
        let mut known: Vec<String> =
            state.with(|s| s.net.interfaces.iter().map(|i| i.ip.clone()).collect());

        loop {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;

            // Peers that have gone quiet are dropped here, because a device
            // that moved networks never withdraws its old advertisement.
            discovery::reap(&app, &state, 45_000);

            let interfaces = net::interfaces();
            let mut current: Vec<String> = interfaces.iter().map(|i| i.ip.clone()).collect();
            current.sort();

            let mut previous = known.clone();
            previous.sort();
            if current == previous {
                continue;
            }
            known = current.clone();

            let ip = net::primary_ip();
            let mask = net::netmask_for(&ip);
            let gateway = net::gateway_for(&ip, &mask);
            let multi_homed = net::spans_two_networks(&interfaces);
            let clashes = net::same_subnet_clashes(&interfaces);

            let (info, device_id, instance, port, daemon) = state.with(|s| {
                s.net.ip = ip.clone();
                s.net.subnet = mask.clone();
                s.net.gateway = gateway.clone();
                s.net.interfaces = interfaces.clone();
                s.net.same_subnet = clashes.clone();
                s.net.nat = net::detect_nat(&ip, &gateway, multi_homed);
                s.net.upstream = net::upstream_for(&ip, &gateway);
                (
                    s.net.clone(),
                    s.device_id.clone(),
                    s.instance.clone(),
                    s.net.port,
                    s.daemon.clone(),
                )
            });

            if let Some(daemon) = daemon {
                let who = state.with(|s| s.display_name.clone());
                discovery::reannounce(&daemon, &device_id, &instance, &who, &current, port);
            }

            // Published stream URLs embed our address, so the library has to be
            // rebuilt or every title would point at where we used to be.
            let items = media::refresh(&state);

            let _ = app.emit("net:changed", &info);
            let _ = app.emit("media:changed", &items);

            // Paired devices hold the address this machine can be woken by, and
            // a new network means a new one.
            announce_wake_address_to_paired(&state);
        }
    });
}

/// What this device calls itself on the network.
///
/// Android sets neither COMPUTERNAME nor HOSTNAME, so the old fallback made
/// every phone announce itself as the literal "lantern" - indistinguishable
/// from any other, and useless in a peer list. MainActivity puts the device's
/// own name in LANTERN_DEVICE_NAME before the Rust layer boots.
fn hostname() -> String {
    ["LANTERN_DEVICE_NAME", "COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "lantern".into())
}

#[tauri::command]
pub fn host_os() -> String {
    std::env::consts::OS.to_string()
}

/// Sends call audio to the earpiece, or back out to the loudspeaker.
///
/// A voice call with no picture is held against the ear; a video call is held
/// away and looked at. Only a phone has anywhere else to send it, so this does
/// nothing on a desktop and says so by returning false.
#[tauri::command]
pub fn call_audio_earpiece(earpiece: bool) -> bool {
    crate::callaudio::set_earpiece(earpiece)
}

/// Hands the audio stack back when the call ends.
#[tauri::command]
pub fn call_audio_reset() {
    crate::callaudio::reset();
}

/// Whether Android's battery optimizer currently leaves this process alone.
/// Always true on desktop, which has no such optimizer to be exempt from.
#[tauri::command]
pub fn battery_unrestricted() -> bool {
    crate::battery::unrestricted()
}

/// Opens the system dialogue that grants the exemption.
#[tauri::command]
pub fn battery_request_unrestricted() {
    crate::battery::request_unrestricted();
}

/// Tells the window layer that a film is on screen, or is no longer.
///
/// Only Android acts on it, where leaving the app mid-film puts the whole
/// application in a floating window - it has no way to pop out the video
/// alone. Everywhere else the player has a button for that and this does
/// nothing.
#[tauri::command]
pub fn pip_set_playing(playing: bool) {
    crate::pip::set_playing(playing);
}

/// What this device is called by everything that names devices.
///
/// The window had no way to ask. It had a profile id - minted in the browser,
/// meaningful only on this machine - and used that wherever it needed to say
/// "me", including where it was comparing against a list of *device* ids that
/// peers had been seated under. The two never match, so a device could be
/// dealt into a game and not know it was playing.
#[tauri::command]
pub fn identity_device_id(state: State<'_, AppState>) -> String {
    state.with(|s| s.device_id.clone())
}

/* ------------------------------------------------------------------ net */

#[tauri::command]
pub fn net_info(state: State<'_, AppState>) -> NetInfo {
    state.with(|s| s.net.clone())
}

#[tauri::command]
pub fn net_set_relay_hub(app: AppHandle, state: State<'_, AppState>, on: bool) {
    let info = state.with(|s| {
        s.net.relay_hub = on;
        s.net.clone()
    });
    let _ = app.emit("net:changed", &info);
}

#[tauri::command]
pub fn net_set_port(app: AppHandle, state: State<'_, AppState>, port: u16) {
    let info = state.with(|s| {
        s.net.port = port;
        s.net.clone()
    });
    let _ = app.emit("net:changed", &info);
}

#[tauri::command]
pub fn net_add_manual_peer(
    app: AppHandle,
    state: State<'_, AppState>,
    ip: String,
    port: u16,
) -> Peer {
    let id = uid();
    let peer = Peer {
        id: id.clone(),
        device_id: id,
        name: ip.clone(),
        // Reached by address rather than found by name, so this is all we know
        // of it until it announces itself.
        device_name: ip.clone(),
        color: "#F5A623".into(),
        emoji: "🏮".into(),
        os: "unknown".into(),
        addresses: vec![ip.clone()],
        ip,
        port,
        layer: ConnLayer::Manual,
        latency_ms: 0.0,
        loss_pct: 0.0,
        status: PeerStatus::Available,
        status_message: None,
        last_seen: now_ms(),
        // Typed in by hand is not the same as vouched for. Trust is granted
        // once, deliberately, and is the thing files come through on.
        trusted: false,
        scope: PeerScope::Local,
        initiated_by: Initiator::Us,
        // Filled in when a link is established; unknown until then.
        local_address: String::new(),
        host_only: false,
        form: String::new(),
    };
    state.with(|s| s.peers.insert(peer.id.clone(), peer.clone()));
    let _ = app.emit("peer:joined", &peer);

    /*
     * Written down, and told to everybody on this LAN.
     *
     * An address typed in by hand used to live in memory on the one machine
     * somebody typed it into: gone at the next restart, and unknown to every
     * other device in the building. Both are why reaching a network through a
     * router was a thing you did once per device, forever.
     *
     * Now it survives a restart and travels: whoever is linked to this
     * machine on its own LAN writes it down too, passes it on in turn, and a
     * device that arrives next month hears it from whoever is already here.
     * One person types it once per network.
     *
     * Private addresses only — see `dialable` in signaling.rs.
     */
    // `remember_typed` rather than `remember_upstream`: what was typed may be a
    // name (a MagicDNS name on a tailnet), which this device keeps and does not
    // pass on, and a Tailscale address, which it does.
    if crate::signaling::remember_typed(&state, &peer.ip, peer.port) {
        crate::signaling::announce_upstreams(&state);
    }

    peer
}

/// Adds a peer from a six-word pairing phrase.
///
/// The phrase is not a token to be looked up anywhere — it encodes the address
/// and port directly, so this decodes it and adds the peer exactly as typing
/// the address by hand would. A phrase that does not decode adds nothing
/// rather than dialling somewhere arbitrary, which is what it used to do.
#[tauri::command]
pub fn net_add_by_phrase(
    app: AppHandle,
    state: State<'_, AppState>,
    phrase: String,
) -> Result<Peer, String> {
    let (ip, port) = crate::phrase::decode(&phrase)
        .ok_or_else(|| "That is not a valid pairing phrase.".to_string())?;
    Ok(net_add_manual_peer(app, state, ip, port))
}

/// Re-announces this device and re-dials every peer we know of.
///
/// mDNS is multicast, and multicast is the first thing a network drops when it
/// is busy, roaming between access points, or run by a router that filters it.
/// When that happens the peer list can be wrong for as long as the next
/// announcement takes. This is the manual way to say "look again now" rather
/// than waiting it out.
///
/// Returns the number of peers known once the sweep has been kicked off.
#[tauri::command]
pub async fn net_refresh(app: AppHandle, state: State<'_, AppState>) -> Res<usize> {
    let owned = (*state).clone();

    // Announce ourselves again, so peers that missed us get another chance.
    let (daemon, device_id, instance, addresses, announce_port) = owned.with(|s| {
        (
            s.daemon.clone(),
            s.device_id.clone(),
            s.instance.clone(),
            s.net.interfaces.iter().map(|i| i.ip.clone()).collect::<Vec<_>>(),
            s.net.port,
        )
    });
    if let Some(daemon) = daemon {
        let who = owned.with(|s| s.display_name.clone());
        discovery::reannounce(&daemon, &device_id, &instance, &who, &addresses, announce_port);
    }

    // Re-dial everything we know that has no live link.
    let (links, targets, port) = owned.with(|s| {
        (
            s.links.clone(),
            s.peers.values().cloned().collect::<Vec<_>>(),
            s.net.port,
        )
    });

    for peer in targets {
        if links.has(&peer.device_id) {
            continue;
        }
        let mut addresses = peer.addresses.clone();
        if !peer.ip.is_empty() && !addresses.contains(&peer.ip) {
            addresses.push(peer.ip.clone());
        }
        let peer_port = if peer.port == 0 { port } else { peer.port };
        for address in addresses {
            let app = app.clone();
            let state = owned.clone();
            let links = links.clone();
            tauri::async_runtime::spawn(async move {
                let _ = signaling::dial(app, state, links, address, peer_port).await;
            });
        }
    }

    let known = owned.with(|s| s.peers.len());
    let info = owned.with(|s| s.net.clone());
    let _ = app.emit("net:changed", &info);
    Ok(known)
}

/// Probes each connectivity layer for real and reports what it measured.
///
/// Every line this returns is the result of an attempt that was actually made.
/// A diagnostic that names a cause it never tested is worse than no diagnostic
/// at all: it sends you to the router when the problem is a host firewall, or
/// to the firewall when the address it tried simply no longer belongs to
/// anyone. Where a layer cannot be tested, it says so rather than guessing.
#[tauri::command]
pub async fn net_diagnose(state: State<'_, AppState>, peer_id: String) -> Res<Vec<DiagStep>> {
    let snapshot = state.with(|s| {
        s.peers.get(&peer_id).cloned().map(|p| {
            (
                p,
                s.net.clone(),
                s.mappings.clone(),
                s.links.clone(),
                s.gateways.len(),
            )
        })
    });
    let Some((peer, info, mappings, links, gateways)) = snapshot else {
        return Ok(vec![DiagStep {
            layer: ConnLayer::Manual,
            ok: false,
            detail: "Peer is no longer known — it may have gone offline mid-test".into(),
            rtt_ms: None,
        }]);
    };

    let timeout = std::time::Duration::from_millis(1200);
    let port = if peer.port == 0 { info.port } else { peer.port };

    // Every address this peer is known to answer on. A device on two networks
    // has several, and which one works is exactly what this test is for.
    let mut addresses = peer.addresses.clone();
    if !peer.ip.is_empty() && !addresses.contains(&peer.ip) {
        addresses.push(peer.ip.clone());
    }
    addresses.retain(|a| !a.is_empty() && a != "0.0.0.0");

    // Split by whether each address shares a subnet with one of our own.
    let mine: Vec<(String, String)> = info
        .interfaces
        .iter()
        .map(|i| (i.ip.clone(), net::netmask_for(&i.ip)))
        .collect();
    let (on_link, off_link): (Vec<String>, Vec<String>) = addresses
        .iter()
        .cloned()
        .partition(|a| mine.iter().any(|(ip, mask)| net::same_subnet(ip, a, mask)));

    let mut steps: Vec<DiagStep> = Vec::new();
    let mut reached = false;

    /* -- Direct: same broadcast domain, no router involved. */
    if on_link.is_empty() {
        let ours = mine
            .iter()
            .map(|(ip, _)| ip.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        steps.push(DiagStep {
            layer: ConnLayer::Direct,
            ok: false,
            detail: if addresses.is_empty() {
                "No address on file for this peer yet".into()
            } else {
                format!(
                    "None of the peer's addresses ({}) are on a subnet this device is on ({})",
                    addresses.join(", "),
                    if ours.is_empty() { "none".to_string() } else { ours }
                )
            },
            rtt_ms: None,
        });
    } else {
        let mut hit: Option<(String, f64)> = None;
        for addr in &on_link {
            if let Some(rtt) = net::probe_tcp(addr, port, timeout).await {
                hit = Some((addr.clone(), rtt));
                break;
            }
        }
        match hit {
            Some((addr, rtt)) => {
                reached = true;
                steps.push(DiagStep {
                    layer: ConnLayer::Direct,
                    ok: true,
                    detail: format!("TCP {addr}:{port} accepted the connection"),
                    rtt_ms: Some(rtt),
                });
            }
            None => steps.push(DiagStep {
                layer: ConnLayer::Direct,
                ok: false,
                detail: format!(
                    "{} did not answer on port {port} within {} ms. The address is on this subnet, so the peer's host firewall or a stopped LANTern is the usual cause",
                    on_link.join(", "),
                    timeout.as_millis()
                ),
                rtt_ms: None,
            }),
        }
    }

    /* -- Routed: a different subnet, reached through a gateway. */
    if !reached {
        if off_link.is_empty() {
            steps.push(DiagStep {
                layer: ConnLayer::Routed,
                ok: false,
                detail: "No off-subnet address to route to".into(),
                rtt_ms: None,
            });
        } else {
            let mut hit: Option<(String, f64)> = None;
            for addr in &off_link {
                if let Some(rtt) = net::probe_tcp(addr, port, timeout).await {
                    hit = Some((addr.clone(), rtt));
                    break;
                }
            }
            match hit {
                Some((addr, rtt)) => {
                    reached = true;
                    steps.push(DiagStep {
                        layer: ConnLayer::Routed,
                        ok: true,
                        detail: format!(
                            "Reached {addr}:{port} across a subnet boundary{}",
                            if info.gateway.is_empty() {
                                String::new()
                            } else {
                                format!(" via gateway {}", info.gateway)
                            }
                        ),
                        rtt_ms: Some(rtt),
                    });
                }
                None => steps.push(DiagStep {
                    layer: ConnLayer::Routed,
                    ok: false,
                    detail: format!(
                        "{} unreachable on port {port} — no route, or the router between the two subnets is not forwarding",
                        off_link.join(", ")
                    ),
                    rtt_ms: None,
                }),
            }
        }
    }

    /* -- UPnP: whether this device's own inbound path is published. That is
          what a peer behind a further NAT would need to come back in on. */
    if !reached {
        let mapped = mappings.iter().find(|m| m.internal == info.port);
        steps.push(match (mapped, gateways) {
            (Some(m), _) => DiagStep {
                layer: ConnLayer::Upnp,
                ok: true,
                detail: format!(
                    "Gateway is forwarding external {} to {}:{} — inbound path is open",
                    m.external, info.ip, m.internal
                ),
                rtt_ms: None,
            },
            (None, 0) => DiagStep {
                layer: ConnLayer::Upnp,
                ok: false,
                detail: "No UPnP gateway responded to discovery on any WAN link".into(),
                rtt_ms: None,
            },
            (None, n) => DiagStep {
                layer: ConnLayer::Upnp,
                ok: false,
                detail: format!(
                    "{n} gateway(s) found but nothing is forwarding port {} yet — turn on Publish in the Network panel",
                    info.port
                ),
                rtt_ms: None,
            },
        });
    }

    /* -- Relay: a third device forwarding on our behalf. */
    if !reached {
        let others = links
            .connected()
            .into_iter()
            .filter(|id| *id != peer.device_id)
            .count();
        steps.push(DiagStep {
            layer: ConnLayer::Relayed,
            ok: false,
            detail: if info.relay_hub {
                format!(
                    "This device is a relay hub, but relaying needs a third device that can see both ends ({others} other link(s) open)"
                )
            } else if others == 0 {
                "No other device is linked to relay through".into()
            } else {
                format!("{others} other link(s) open, but none volunteered as a relay hub")
            },
            rtt_ms: None,
        });
    }

    /* -- Manual: an address the user entered by hand. */
    if !reached {
        let manual = peer.initiated_by == Initiator::Us;
        steps.push(DiagStep {
            layer: ConnLayer::Manual,
            ok: false,
            detail: if manual {
                format!("Manual address {}:{port} is on file but did not answer", peer.ip)
            } else {
                "No manual address on file — add one under Network → Add peer".into()
            },
            rtt_ms: None,
        });
    }

    // A live session outranks any probe: if messages are already flowing, say so.
    if links.has(&peer.device_id) {
        steps.push(DiagStep {
            layer: peer.layer,
            ok: true,
            detail: "A peer link to this device is open right now".into(),
            rtt_ms: Some(peer.latency_ms),
        });
    }

    Ok(steps)
}

/// Sweeps the network above this one for other LANTern devices.
///
/// mDNS does not cross a router, so a device one hop up is invisible to
/// discovery however well it is working. This dials the app's port across the
/// upstream subnet and reports which addresses answer.
///
/// The previous version set `hosts_scanned = 254` and `reachable = true`
/// without contacting anything, so the screen described a sweep that had not
/// happened. What it reports now is what it did.
#[tauri::command]
pub async fn net_scan_upstream(app: AppHandle, state: State<'_, AppState>) -> Res<Vec<Peer>> {
    let Some((gateway, port)) = state.with(|s| {
        s.net
            .upstream
            .as_ref()
            .map(|up| (up.gateway.clone(), s.net.port))
    }) else {
        return Ok(Vec::new());
    };

    // The /24 the upstream gateway sits on. Anything wider would take minutes
    // and anything narrower would miss most of it.
    let Some(prefix) = gateway.rsplit_once('.').map(|(head, _)| head.to_string()) else {
        return Ok(Vec::new());
    };

    // 254 dials at once would exhaust the socket table on Windows; in batches
    // the whole sweep still finishes in a couple of seconds.
    let timeout = std::time::Duration::from_millis(400);
    let mut answered: Vec<String> = Vec::new();
    let mut scanned = 0u32;

    for chunk in (1..=254u8).collect::<Vec<_>>().chunks(32) {
        let mut batch = tokio::task::JoinSet::new();
        for host in chunk {
            let address = format!("{prefix}.{host}");
            batch.spawn(async move {
                crate::net::probe_tcp(&address, port, timeout)
                    .await
                    .map(|_| address)
            });
        }
        while let Some(joined) = batch.join_next().await {
            scanned += 1;
            if let Ok(Some(address)) = joined {
                answered.push(address);
            }
        }
    }

    let info = state.with(|s| {
        if let Some(up) = s.net.upstream.as_mut() {
            up.reachable = !answered.is_empty();
            up.last_scan_at = Some(now_ms());
            up.hosts_scanned = scanned;
        }
        s.net.clone()
    });
    let _ = app.emit("net:changed", &info);

    // Addresses that answered on the right port are candidates, not peers.
    // Dialling them starts the same handshake a discovered peer goes through,
    // and they appear once they have introduced themselves — this sweep never
    // invents a peer from an open socket.
    let owned = state.inner().clone();
    let links = owned.with(|s| s.links.clone());
    for address in &answered {
        let app = app.clone();
        let state = owned.clone();
        let links = links.clone();
        let address = address.clone();
        tauri::async_runtime::spawn(async move {
            let _ = signaling::dial(app, state, links, address, port).await;
        });
    }

    Ok(state.with(|s| {
        s.peers
            .values()
            .filter(|p| answered.iter().any(|a| p.ip == *a || p.addresses.contains(a)))
            .cloned()
            .collect()
    }))
}

/// Opens (or closes) a mapping on our own router so devices upstream can
/// initiate to this one — the direction a NAT blocks by default.
#[tauri::command]
pub async fn net_publish_upstream(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
) -> Res<Option<UpstreamInfo>> {
    let (gateways, port, ip) =
        state.with(|s| (s.gateways.clone(), s.net.port, s.net.ip.clone()));

    if gateways.is_empty() {
        return Err(
            "No UPnP gateway answered. Forward port 7979 on the router manually instead."
                .into(),
        );
    }

    // Map on every uplink. A dual-WAN router may answer on whichever link it
    // is currently favouring, so mapping only one leaves inbound broken half
    // the time — and in a way that looks intermittent rather than misconfigured.
    let mut mapped: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    for gateway in &gateways {
        let mut ok = true;
        for proto in ["TCP", "UDP"] {
            let outcome = if on {
                // TCP carries signaling; UDP carries media. Both need the hole.
                upnp::add_port_mapping(gateway, port, port, &ip, proto, "LANTern").await
            } else {
                upnp::delete_port_mapping(gateway, port, proto).await
            };
            if let Err(e) = outcome {
                if on {
                    ok = false;
                    failures.push(e);
                }
            }
        }
        if ok && on {
            if let Some(external) = upnp::external_ip(gateway).await {
                mapped.push(external);
            }
        }
    }

    // Every link refusing is a real failure; some succeeding is still useful.
    if on && mapped.is_empty() {
        return Err(failures
            .first()
            .cloned()
            .unwrap_or_else(|| "The router refused the mapping".into()));
    }

    let info = state.with(|s| {
        if let Some(up) = s.net.upstream.as_mut() {
            up.published = on;
            up.published_via = on.then(|| "upnp".to_string());
            up.published_address = on.then(|| format!("{}:{}", up.router_wan_ip, port));
            for wan in up.wans.iter_mut() {
                wan.published = on && mapped.contains(&wan.external_ip);
            }
        }
        if on {
            s.mappings.push(PortMapping {
                id: uid(),
                external: port,
                internal: port,
                proto: "TCP".into(),
                description: "LANTern upstream reachability".into(),
                expires_at: None,
            });
        } else {
            s.mappings
                .retain(|m| m.description != "LANTern upstream reachability");
        }
        s.net.clone()
    });
    let _ = app.emit("net:changed", &info);
    Ok(info.upstream)
}

/// Records a port forward the user configured on the router by hand.
///
/// Nothing is asked of the gateway here — LANTern simply takes the user's word
/// that the hole exists, so the rest of the app can act on it. This is the
/// fallback whenever UPnP is off, which is common on business and ISP routers.
#[tauri::command]
pub fn net_publish_upstream_manual(
    app: AppHandle,
    state: State<'_, AppState>,
    on: bool,
) -> Option<UpstreamInfo> {
    let info = state.with(|s| {
        let port = s.net.port;
        if let Some(up) = s.net.upstream.as_mut() {
            up.published = on;
            up.published_via = on.then(|| "manual".to_string());
            up.published_address = on.then(|| format!("{}:{}", up.router_wan_ip, port));
        }
        s.net.clone()
    });
    let _ = app.emit("net:changed", &info);
    info.upstream
}

#[tauri::command]
pub fn net_invite(state: State<'_, AppState>) -> Invite {
    let (ip, port) = state.with(|s| (s.net.ip.clone(), s.net.port));
    Invite {
        // Derived from this device's own address. It used to be a constant,
        // which meant every device in the world offered the same phrase and
        // none of them could be reached by it.
        phrase: crate::phrase::encode(&ip, port).unwrap_or_default(),
        payload: format!("lantern://connect?ip={ip}&port={port}"),
    }
}

#[tauri::command]
pub fn net_upnp_list(state: State<'_, AppState>) -> Vec<PortMapping> {
    state.with(|s| s.mappings.clone())
}

#[tauri::command]
pub fn net_upnp_open(state: State<'_, AppState>, internal: u16, proto: String) -> PortMapping {
    let mapping = PortMapping {
        id: uid(),
        external: internal,
        internal,
        proto,
        description: "LANTern".into(),
        expires_at: None,
    };
    state.with(|s| s.mappings.push(mapping.clone()));
    mapping
}

#[tauri::command]
pub fn net_upnp_close(state: State<'_, AppState>, id: String) {
    state.with(|s| s.mappings.retain(|m| m.id != id));
}

/* ---------------------------------------------------------------- peers */

#[tauri::command]
pub fn peers_list(state: State<'_, AppState>) -> Vec<Peer> {
    state.with(|s| s.peers.values().cloned().collect())
}

/// Times a real handshake to a peer.
///
/// This used to hand back the latency already on the record, which made the
/// button a no-op dressed as a measurement: pressing it after a peer went away
/// still showed the reading from when it was there. It now dials the peer's
/// own port and reports what the connection actually cost, and writes the
/// figure back so the rest of the UI agrees with it.
///
/// Every known address is tried, not just the current one: a device with both
/// Wi-Fi and Ethernet answers on whichever is up, and the first that responds
/// is the one worth reporting.
#[tauri::command]
pub async fn peers_ping(app: AppHandle, state: State<'_, AppState>, peer_id: String) -> Res<f64> {
    let Some((addresses, port)) = state.with(|s| {
        s.peers.get(&peer_id).map(|p| {
            let mut addresses = p.addresses.clone();
            if !p.ip.is_empty() && !addresses.contains(&p.ip) {
                addresses.insert(0, p.ip.clone());
            }
            (addresses, p.port)
        })
    }) else {
        return Ok(999.0);
    };

    let timeout = std::time::Duration::from_millis(1200);
    let mut best: Option<f64> = None;
    for address in addresses {
        if let Some(ms) = crate::net::probe_tcp(&address, port, timeout).await {
            best = Some(best.map_or(ms, |b: f64| b.min(ms)));
        }
    }

    // A peer that does not answer is unreachable, and saying so is more use
    // than a stale number that looks like a healthy link.
    let latency = best.unwrap_or(999.0);
    state.with(|s| {
        if let Some(p) = s.peers.get_mut(&peer_id) {
            p.latency_ms = latency;
            if best.is_none() {
                p.status = PeerStatus::Offline;
            }
        }
    });

    let peers: Vec<Peer> = state.with(|s| s.peers.values().cloned().collect());
    let _ = app.emit("peers:changed", &peers);

    Ok(latency)
}

/// Marks a device trusted or not, durably — on the live peer record where
/// one exists, and in the `trusted` table either way. Shared by the
/// explicit `peers_trust` command and by a pairing PIN's own native
/// acceptance path (`signaling.rs`), so both write the one true record
/// rather than two copies that could drift.
pub(crate) fn set_trusted(state: &AppState, device_id: &str, trusted: bool) {
    state.with(|s| {
        let name = s
            .peers
            .values()
            .find(|p| p.device_id == device_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();

        for p in s.peers.values_mut() {
            if p.device_id == device_id {
                p.trusted = trusted;
            }
        }

        if trusted {
            s.trusted.insert(device_id.to_string());
        } else {
            s.trusted.remove(device_id);
        }

        // On disk as well as in memory. This used to live only on the peer
        // record - a cache of who has been seen - so trusting somebody lasted
        // until they went quiet, and "auto-accept from trusted peers" could
        // never once have fired.
        if let Some(db) = s.db.as_ref() {
            if trusted {
                let _ = db.execute(
                    "INSERT INTO trusted (device_id, name, trusted_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(device_id) DO UPDATE SET name = ?2",
                    rusqlite::params![device_id, name, crate::model::now_ms()],
                );
            } else {
                let _ = db.execute(
                    "DELETE FROM trusted WHERE device_id = ?1",
                    rusqlite::params![device_id],
                );
            }
        }
    });
}

#[tauri::command]
pub fn peers_trust(app: AppHandle, state: State<'_, AppState>, peer_id: String, trusted: bool) {
    // `peer_id` is a device id everywhere this is called from, but the
    // peer map is keyed by peer id and the two only usually coincide. Set
    // the flag on whichever record answers to it, and keep the durable
    // record under the device id either way.
    let device_id = state.with(|s| {
        s.peers
            .values()
            .find(|p| p.device_id == peer_id || p.id == peer_id)
            .map(|p| p.device_id.clone())
            .unwrap_or_else(|| peer_id.clone())
    });
    set_trusted(&state, &device_id, trusted);

    let peers: Vec<Peer> = state.with(|s| s.peers.values().cloned().collect());
    let _ = app.emit("peers:changed", &peers);
}

/// Whether the owner key is switched on here: the marker file is in the data
/// folder. Nothing in the application can create it - see ownerkey::enabled.
#[tauri::command]
pub fn owner_key_available(state: State<'_, AppState>) -> bool {
    crate::ownerkey::enabled(&state)
}

/// Marks a device as this person's own — a phone or a second PC, not
/// another person's machine merely vouched for. See `companions`'s own
/// comment in state.rs for why this is deliberately not `trusted`.
///
/// Only ever set from a completed pairing (see `PairShowModal`/
/// `PairEnterModal`), never as a side effect of trusting someone: the PIN
/// handshake is what actually establishes "I am standing at both of
/// these," which is the only thing that should grant browsing a whole
/// filesystem.
pub(crate) fn set_companion(state: &AppState, device_id: &str, companion: bool) {
    state.with(|s| {
        let name = s
            .peers
            .values()
            .find(|p| p.device_id == device_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();

        if companion {
            s.companions.insert(device_id.to_string());
        } else {
            s.companions.remove(device_id);
            // Unlinking takes the standing permission to control this machine
            // with it, which `handle_control` granted on the strength of the
            // link: leaving it would keep a device the person just said is no
            // longer theirs able to drive the mouse without a prompt.
            s.control.forget(device_id);
        }

        if let Some(db) = s.db.as_ref() {
            if companion {
                let _ = db.execute(
                    "INSERT INTO companions (device_id, name, companion_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(device_id) DO UPDATE SET name = ?2",
                    rusqlite::params![device_id, name, crate::model::now_ms()],
                );
            } else {
                let _ = db.execute(
                    "DELETE FROM companions WHERE device_id = ?1",
                    rusqlite::params![device_id],
                );
            }
        }
    });
}

#[tauri::command]
pub fn peers_set_companion(state: State<'_, AppState>, device_id: String, companion: bool) {
    set_companion(&state, &device_id, companion);
}

/// Every device marked as this person's own, for the list in Settings.
#[tauri::command]
pub fn peers_companions(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return Vec::new();
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT device_id, name, companion_at FROM companions ORDER BY companion_at DESC",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            let device_id = r.get::<_, String>(0)?;
            let stored = r.get::<_, String>(1)?;
            let name = s
                .peers
                .values()
                .find(|p| p.device_id == device_id)
                .map(|p| p.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or(stored);
            Ok(serde_json::json!({
                "deviceId": device_id,
                "name": name,
                "companionAt": r.get::<_, i64>(2)?,
            }))
        });
        rows.map(|r| r.flatten().collect()).unwrap_or_default()
    })
}

/// Shows a PIN for someone else to type in, confirming this device is the
/// one meant. Cleared by the first match, or after `PAIR_TTL_MS` — a
/// standing PIN nobody has typed yet is a standing offer, and pairing is
/// meant to be looked at and typed by a person at both screens, not that.
const PAIR_TTL_MS: u64 = 3 * 60 * 1000;

#[tauri::command]
pub fn peers_pair_start(state: State<'_, AppState>, companion: Option<bool>) -> String {
    begin_pairing(&state, companion.unwrap_or(false))
}

/// The body of `peers_pair_start`, over the state alone so a test can run it.
pub(crate) fn begin_pairing(state: &AppState, companion: bool) -> String {
    // A UUID's own randomness, reduced to six digits rather than pulling in
    // a `rand` dependency this codebase otherwise has no use for - `uuid`
    // is already here for every token this application hands out.
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let n = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    let pin = format!("{n:06}");
    state.with(|s| {
        s.pending_pair = Some((pin.clone(), crate::model::now_ms() + PAIR_TTL_MS));
        // Whoever is showing the PIN decides whether the device typing it is
        // one of their own - it is their storage that would be opened.
        s.pair_as_companion = companion;
    });
    pin
}

#[tauri::command]
pub fn peers_pair_cancel(state: State<'_, AppState>) {
    state.with(|s| {
        s.pending_pair = None;
        s.pair_as_companion = false;
    });
}

/// The other side of pairing: broadcasts a PIN someone just typed to every
/// linked peer at once, the same shape `rating_unlock_peers` already uses
/// for the same reason — the PIN does not say which device is showing it,
/// only one (if any) will actually be. Silence otherwise; see
/// `signaling.rs`'s native handling of `pairconfirm` for what happens next.
#[tauri::command]
pub fn peers_pair_confirm(
    state: State<'_, AppState>,
    pin: String,
    companion: Option<bool>,
) -> usize {
    let companion = companion.unwrap_or(false);
    let (links, me) = state.with(|s| {
        // Remembered until the answer arrives: the far end replies in a
        // separate message, and this end only links back if it asked to.
        s.pair_confirm_companion = companion;
        (s.links.clone(), s.device_id.clone())
    });
    links.broadcast(&Envelope {
        v: 1,
        from: me,
        kind: "pairconfirm".into(),
        payload: serde_json::json!({ "pin": pin, "companion": companion }),
    })
}

/// Asks a companion for one directory's contents — `path` of `None` for
/// the starting points (`companion::roots`). The answer arrives later, as
/// `companion:browsed`, matched back up by `request_id`; this device has no
/// way to know whether the far end will even answer, since the eligibility
/// check happens entirely on their side.
#[tauri::command]
pub fn companion_browse(
    state: State<'_, AppState>,
    peer_id: String,
    path: Option<String>,
    request_id: String,
) {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "fsbrowse".into(),
            payload: serde_json::json!({ "path": path, "requestId": request_id }),
        },
    );
}

/// Asks a companion to send one file — arrives on this end as an ordinary
/// incoming-file offer, the same as any other transfer.
#[tauri::command]
pub fn companion_fetch(state: State<'_, AppState>, peer_id: String, path: String) {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "fsfetch".into(),
            payload: serde_json::json!({ "path": path }),
        },
    );
}

/// Every device the host has vouched for, for the list beside the blocked one.
///
/// Read from the table rather than from the peer list, for the reason the
/// block list is: somebody trusted who is not on the network right now is
/// still trusted, and a list that hid them would look like it had forgotten.
#[tauri::command]
pub fn peers_trusted(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return Vec::new();
        };
        let Ok(mut stmt) =
            db.prepare("SELECT device_id, name, trusted_at FROM trusted ORDER BY trusted_at DESC")
        else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            let device_id = r.get::<_, String>(0)?;
            let stored = r.get::<_, String>(1)?;
            // Their current name where they are on the network, so a device
            // renamed since it was trusted is still recognisable.
            let name = s
                .peers
                .values()
                .find(|p| p.device_id == device_id)
                .map(|p| p.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or(stored);
            Ok(serde_json::json!({
                "deviceId": device_id,
                "name": name,
                "trustedAt": r.get::<_, i64>(2)?,
            }))
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    })
}

/* ----------------------------------------------------------------- chat */

/// Sends a message to the room's members over their peer links.
///
/// Returns how many peers it actually reached, so the UI can tell the
/// difference between "sent" and "nobody was listening".
#[tauri::command]
pub fn chat_send(
    state: State<'_, AppState>,
    room_id: String,
    payload: serde_json::Value,
    member_ids: Vec<String>,
) -> usize {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    let envelope = Envelope {
        v: 1,
        from: me,
        kind: "chat".into(),
        payload: serde_json::json!({ "roomId": room_id, "message": payload }),
    };

    // Deliver only to the room's members. Broadcasting would put every direct
    // message in front of every device on the network — the recipients would
    // filter it out, but it would still have been sent to them.
    if member_ids.is_empty() {
        return links.broadcast(&envelope);
    }
    member_ids
        .iter()
        .filter(|id| links.send(id, &envelope))
        .count()
}

/// Tells one peer that messages of theirs arrived, or were read.
///
/// The same "chat" envelope as everything else in a conversation, carrying
/// `ack` instead of a message. Targeted, unlike a reaction: a receipt for a
/// direct message is nobody else's business.
#[tauri::command]
pub fn chat_ack(state: State<'_, AppState>, peer_id: String, ids: Vec<String>, status: String) -> bool {
    // Only the two states there are; anything else would be a way to put
    // arbitrary words into another device's message list.
    if status != "delivered" && status != "seen" {
        return false;
    }
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "chat".into(),
            payload: serde_json::json!({ "ack": { "ids": ids, "status": status } }),
        },
    )
}

#[tauri::command]
pub fn chat_typing(state: State<'_, AppState>, room_id: String) {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.broadcast(&Envelope {
        v: 1,
        from: me.clone(),
        kind: "typing".into(),
        payload: serde_json::json!({ "roomId": room_id, "peerId": me }),
    });
}

#[tauri::command]
pub fn chat_react(state: State<'_, AppState>, message_id: String, emoji: String) {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.broadcast(&Envelope {
        v: 1,
        from: me,
        kind: "chat".into(),
        payload: serde_json::json!({ "reaction": { "messageId": message_id, "emoji": emoji } }),
    });
}

/// Which peers currently have a live link.
#[tauri::command]
pub fn peers_linked(state: State<'_, AppState>) -> Vec<String> {
    state.with(|s| s.links.connected())
}

/* ---------------------------------------------------------------- files */

#[tauri::command]
pub fn files_offer(
    app: AppHandle,
    state: State<'_, AppState>,
    peer_id: String,
    paths: Vec<String>,
    via_chat: Option<bool>,
) -> Vec<crate::model::Transfer> {
    let paths = paths.into_iter().map(std::path::PathBuf::from).collect();
    crate::transfers::offer(&app, &state, &peer_id, paths, via_chat.unwrap_or(false))
}

/// Pulls a title from a peer into this device's own synced library -
/// a movie, one episode, or one of many calls a season/collection sync
/// makes, one title at a time.
///
/// Returns the transfer id straight away, generated here rather than in
/// `sync_media`, so the frontend can watch progress on it before the
/// download has even started.
/// Whether a peer is running server mode and so takes backups.
#[tauri::command]
pub async fn server_probe(state: State<'_, AppState>, peer_id: String) -> Res<bool> {
    Ok(crate::server::probe(&state, &peer_id).await)
}

/// Starts pushing this device's published media to a server peer. Progress
/// arrives as `server:backup` events; the answer here is only that it began.
#[tauri::command]
pub fn server_backup_start(app: AppHandle, state: State<'_, AppState>, peer_id: String) {
    let owned = (*state).clone();
    tauri::async_runtime::spawn(async move {
        let _ = crate::server::backup(app, owned, peer_id).await;
    });
}

#[tauri::command]
pub fn server_backup_stop() {
    crate::server::cancel_backup();
}

#[tauri::command]
pub fn media_sync_start(
    app: AppHandle,
    state: State<'_, AppState>,
    item_id: String,
    video_url: String,
    video_rel_path: String,
    size: u64,
    subtitle_urls: Vec<String>,
    min_age: Option<u8>,
) -> String {
    let transfer_id = uid();
    let owned = (*state).clone();
    tauri::async_runtime::spawn(crate::transfers::sync_media(
        app,
        owned,
        transfer_id.clone(),
        item_id,
        video_url,
        video_rel_path,
        size,
        subtitle_urls,
        min_age,
    ));
    transfer_id
}

/// This device's own grouping of its library, handed over by Theatre whenever it
/// changes, so other devices can show the same names and collections.
///
/// Kept in the database as well as in memory: the file server answers for it
/// with no window open.
#[tauri::command]
pub fn media_publish_collections(state: State<'_, AppState>, overrides: serde_json::Value) {
    let text = overrides.to_string();
    state.with(|s| {
        s.collections = Some(overrides);
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES ('collections', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![text],
            );
        }
    });
}

/// What the other devices have published, keyed by device, ready to merge.
#[tauri::command]
pub fn media_peer_collections(state: State<'_, AppState>) -> serde_json::Value {
    state.with(|s| serde_json::to_value(&s.peer_collections).unwrap_or_default())
}

/// Titles that already have a local copy, by their original id.
#[tauri::command]
pub fn media_synced_ids(state: State<'_, AppState>) -> Vec<String> {
    crate::transfers::synced_ids(&state)
}

/// Deletes a synced copy and rescans, so it drops off Theatre's shelf the
/// same moment it drops off disk.
#[tauri::command]
pub fn media_sync_remove(app: AppHandle, state: State<'_, AppState>, id: String) -> bool {
    let removed = crate::transfers::remove_synced(&state, &id);
    if removed {
        let items = media::refresh(&state);
        let _ = app.emit("media:changed", &items);
    }
    removed
}

/// Deletes a synced copy from the card of the copy itself.
///
/// The shelf shows the local copy as a title of its own, with an id from the
/// synced share and nothing that names the title it was pulled from, so it is
/// found by where it lives on disk.
#[tauri::command]
pub fn media_sync_remove_local(app: AppHandle, state: State<'_, AppState>, rel_path: String) -> bool {
    let removed = crate::transfers::remove_synced_copy(&state, &rel_path);
    if removed {
        let items = media::refresh(&state);
        let _ = app.emit("media:changed", &items);
    }
    removed
}

/// Starts (or resumes) pulling a file a peer has offered.
///
/// `dir` is where the person receiving it wants it: a folder they picked for
/// this transfer, or the one they set as their usual. Empty means the
/// platform's downloads folder, which is what happens when nobody has said.
#[tauri::command]
pub fn files_accept(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    dir: Option<String>,
) {
    state.with(|s| {
        s.download_into.insert(id.clone(), dir.clone());
    });
    let owned = (*state).clone();
    tauri::async_runtime::spawn(crate::transfers::accept(app, owned, id));
}

/// Pausing is cooperative — the streaming loop checks this state between
/// chunks, so the partial file on disk stays valid and resuming continues
/// from the byte it reached.
#[tauri::command]
pub fn files_pause(app: AppHandle, state: State<'_, AppState>, id: String) {
    state.with(|s| {
        if let Some(t) = s.transfers.iter_mut().find(|t| t.id == id && t.state == "active") {
            t.state = "paused".into();
        }
    });
    crate::transfers::emit_one(&app, &state, &id);
}

#[tauri::command]
pub fn files_resume(app: AppHandle, state: State<'_, AppState>, id: String) {
    // A sync carries on into its own folder, from its own part file.
    if crate::transfers::is_sync(&id) {
        let owned = (*state).clone();
        tauri::async_runtime::spawn(crate::transfers::resume_sync(app, owned, id));
        return;
    }
    state.with(|s| {
        if let Some(t) = s.transfers.iter_mut().find(|t| t.id == id) {
            t.state = "queued".into();
        }
    });
    let owned = (*state).clone();
    tauri::async_runtime::spawn(crate::transfers::accept(app, owned, id));
}

#[tauri::command]
pub fn files_cancel(app: AppHandle, state: State<'_, AppState>, id: String) {
    // A sync has no other end to tell; it throws away the part it had.
    if crate::transfers::is_sync(&id) {
        crate::transfers::cancel_sync(&app, &state, &id);
        return;
    }
    // Tells the other end too, so a sender stops holding the file open and a
    // receiver stops fetching.
    crate::transfers::cancel_transfer(&app, &state, &id);
}

/// What to do when a received file's name is already taken: ask, keep both,
/// replace, or skip. Pushed from Settings, because the transfer that needs it
/// may start while no window is looking.
#[tauri::command]
pub fn files_set_conflict_policy(policy: String) {
    crate::transfers::set_conflict_policy(&policy);
}

/// The answer to a "this file already exists" question.
#[tauri::command]
pub fn files_resolve_conflict(id: String, choice: String, all: bool) {
    crate::transfers::resolve_conflict(&id, &choice, all);
}

/// Names and sizes for a set of absolute paths.
///
/// The native file dialog returns paths only. The staging list wants to show
/// what is about to be sent, and asking the frontend to guess a size from a
/// path is not something it can do.
#[tauri::command]
pub fn files_stat(paths: Vec<String>) -> Vec<serde_json::Value> {
    paths
        .into_iter()
        .filter_map(|p| {
            let path = std::path::PathBuf::from(&p);
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            Some(serde_json::json!({
                "path": p,
                "name": path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                "size": meta.len(),
            }))
        })
        .collect()
}

/// Every transfer this session knows about.
#[tauri::command]
pub fn files_list(state: State<'_, AppState>) -> Vec<crate::model::Transfer> {
    state.with(|s| s.transfers.clone())
}

#[tauri::command]
pub fn files_reveal(app: AppHandle, path: String) {
    reveal(&app, &path);
}

/// Whether a transfer's saved copy is still where it was put.
///
/// A received file can leave without this app's help - moved, renamed, or
/// deleted by its own expiry - and the transfer record has no way to know
/// until something asks. Cheap enough to check on demand rather than watch
/// for: one stat call, no polling, right before the row that would open it
/// decides whether to offer that at all.
#[tauri::command]
pub fn files_exists(path: String) -> bool {
    std::path::Path::new(&path).is_file()
}

#[tauri::command]
pub fn files_open(app: AppHandle, path: String) {
    use tauri_plugin_opener::OpenerExt;
    let _ = app.opener().open_path(path, None::<&str>);
}

/// Copies a file this device already has to a folder somebody just chose.
///
/// Not a download - the file is already here, sent or received. This is the
/// "actually, put a copy there instead" action from the media/save modal.
#[tauri::command]
pub fn files_save_copy(path: String, dest_dir: String) -> Result<String, String> {
    let target = crate::transfers::save_copy(
        std::path::Path::new(&path),
        std::path::Path::new(&dest_dir),
    )?;
    Ok(target.to_string_lossy().to_string())
}

/// Opens a web address in whatever the system uses for one.
///
/// Separate from `files_open` because a path and a URL are different things to
/// the operating system, and asking it to open `https://...` as a file is a
/// request it cannot satisfy. On the desktop that failed quietly; on Android
/// it did nothing at all, which is how it was noticed.
///
/// Only http and https: this hands a string to the system's launcher, and the
/// schemes it would otherwise accept include ones that run programs.
#[tauri::command]
pub fn open_external(app: AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;

    // reqwest's Url, which is already a dependency, rather than adding the
    // same crate a second time under its own name.
    let parsed = reqwest::Url::parse(&url).map_err(|e| format!("not a usable address: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only web addresses can be opened".into());
    }

    app.opener()
        .open_url(parsed.as_str(), None::<&str>)
        .map_err(|e| format!("nothing could open it: {e}"))
}

fn reveal(app: &AppHandle, path: &str) {
    use tauri_plugin_opener::OpenerExt;
    // Selecting the file is friendlier than opening its folder, where it
    // could be one of thousands.
    if app.opener().reveal_item_in_dir(path).is_ok() {
        return;
    }
    let p = std::path::Path::new(path);
    let dir = p.parent().unwrap_or(p).to_string_lossy().to_string();
    let _ = app.opener().open_path(dir, None::<&str>);
}

/// Remembers which audio and subtitle language a title was being watched in.
///
/// An empty string means "off" for subtitles and "the file's default" for
/// audio; both are real choices worth restoring, so they are stored rather
/// than treated as absent.
#[tauri::command]
pub fn media_set_tracks(
    state: State<'_, AppState>,
    id: String,
    audio_lang: String,
    subtitle_lang: String,
) {
    state.with(|s| {
        for item in s.media.iter_mut() {
            if item.get("id").and_then(|v| v.as_str()) != Some(id.as_str()) {
                continue;
            }
            if let Some(obj) = item.as_object_mut() {
                obj.insert("audioLang".into(), serde_json::Value::from(audio_lang.clone()));
                obj.insert(
                    "subtitleLang".into(),
                    serde_json::Value::from(subtitle_lang.clone()),
                );
            }
        }
    });

    media::save_tracks(&state, &id, Some(&audio_lang), Some(&subtitle_lang));
}

/* ------------------------------------------------ hosting without the app */

/// Binds the hosting port, waiting for it if something else still holds it.
///
/// Returns the reason it could not, or `None` if it served until the process
/// ended. Patience matters here: a detached host that has just been killed
/// does not release its socket the same instant, and a second copy of the app
/// may be part-way through exiting. A refusal in the first few seconds is not
/// an answer yet, and treating it as one leaves nobody serving at all.
/// How long the hosting port is waited for before the wait becomes a failure.
///
/// Long enough for a stopped host to let go of its socket, short enough that a
/// port genuinely taken by something else is reported while somebody is still
/// looking at the screen.
const PATIENCE: Duration = Duration::from_secs(10);

/// Starts the published-folders server and remembers how it went.
///
/// The failure is recorded as well as announced. The announcement happens
/// while the window is still loading, so nothing is listening for it yet — the
/// recorded reason is what the window reads once it arrives.
fn spawn_share_server(app: &AppHandle, state: &AppState, port: u16) {
    let owned = state.clone();
    let reporter = app.clone();
    tauri::async_runtime::spawn(async move {
        let failure = serve_shares(owned.clone(), port, PATIENCE).await;
        owned.with(|s| s.host_error = failure.clone());
        if let Some(detail) = failure {
            // A port that will not bind is the difference between an app that
            // works and one that looks fine and answers nothing.
            let _ = reporter.emit(
                "service:failed",
                serde_json::json!({
                    "service": "hosting",
                    "port": port,
                    "detail": detail,
                }),
            );
            eprintln!("host server stopped: {detail}");
        }
    });
}

async fn serve_shares(state: AppState, port: u16, patience: Duration) -> Option<String> {
    let started = std::time::Instant::now();
    loop {
        match hosting::serve(state.clone(), port).await {
            Ok(()) => return None,
            Err(e) if started.elapsed() < patience => {
                eprintln!("host port {port} busy ({e}); retrying");
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(e) => return Some(e.to_string()),
        }
    }
}


/// Where the detached host records that it is running.
fn host_pid_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    app.path().app_data_dir().ok().map(|d| d.join("host.pid"))
}

/// The `lantern-host` binary that ships beside this one.
///
/// Two places, because the layout differs: in a build tree it sits next to the
/// app binary in `target/release`, and in an installed copy it is a bundled
/// resource. Checking both means the feature works while developing as well as
/// after installing, rather than only in whichever was tested.
fn host_binary(app: &AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    let name = if cfg!(windows) { "lantern-host.exe" } else { "lantern-host" };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(beside) = exe.parent().map(|d| d.join(name)) {
            if beside.exists() {
                return Some(beside);
            }
        }
    }

    // Under host/ outside Windows. As a bare `lantern-host` the resource was
    // copied to target/release/build/lantern-host, which is the directory cargo
    // keeps for the lantern-host package's build script (host/build.rs, added
    // in 1.3.8): the copy failed with EISDIR and neither the macOS nor the
    // Linux build got past it.
    let dir = app.path().resource_dir().ok()?;
    [dir.join("host").join(name), dir.join(name)]
        .into_iter()
        .find(|p| p.exists())
}

/// Stops the detached host, if one is running.
///
/// Called at startup before anything binds: only one process can hold the
/// hosting port, and while the app is open it should be the app. Returns
/// whether one was actually stopped.
pub fn stop_host_service(app: &AppHandle) -> bool {
    // Ask first. A host started at boot runs as SYSTEM, which an ordinary user
    // is not allowed to kill - the taskkill below was refused, the port stayed
    // held, and the app that had just been signed in to served nothing. Asked
    // politely it leaves on its own, taking its announcement with it.
    if let Some(pid_file) = host_pid_file(app) {
        let port = std::fs::read_to_string(pid_file.with_file_name("host.port"))
            .ok()
            .and_then(|t| t.trim().parse::<u16>().ok())
            .unwrap_or(7981);
        if crate::bootstart::ask_host_to_leave(port) {
            let pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok());
            for _ in 0..50 {
                if !pid.map(process_alive).unwrap_or(false) {
                    let _ = std::fs::remove_file(&pid_file);
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    let Some(pid_file) = host_pid_file(app) else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&pid_file) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        let _ = std::fs::remove_file(&pid_file);
        return false;
    };

    #[cfg(windows)]
    let stopped = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    #[cfg(not(windows))]
    let stopped = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let _ = std::fs::remove_file(&pid_file);
    stopped
}

/// Launches the detached host so files stay served after the app closes.
///
/// Detached on purpose: it must outlive the process starting it, which is
/// usually in the middle of quitting. The host waits for the hosting port to
/// come free rather than failing, because this app still holds it for the
/// moment it takes to exit.
pub fn start_host_service(app: &AppHandle, state: &AppState) -> bool {
    use tauri::Manager;

    let Some(binary) = host_binary(app) else {
        return false;
    };
    let Ok(dir) = app.path().app_data_dir() else {
        return false;
    };
    let (port, name, who) =
        state.with(|s| (s.net.host_port, s.instance.clone(), s.display_name.clone()));

    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--data-dir")
        .arg(&dir)
        .arg("--port")
        .arg(port.to_string())
        .arg("--name")
        .arg(&name)
        // Announced, so the library stays listed on everybody else's Theatre
        // after the window closes - which "keep serving" always promised and
        // nothing had been telling the network.
        .arg("--announce")
        .args(if who.trim().is_empty() { vec![] } else { vec!["--who".to_string(), who] })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console, and not a child that dies with this process.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().is_ok()
}

/// Whether LANTern's file server starts with the computer, before anybody signs in.
#[tauri::command]
pub fn host_boot_status() -> serde_json::Value {
    serde_json::json!({
        "supported": cfg!(windows),
        "registered": crate::bootstart::registered(),
    })
}

/// Turns the start-up task on or off. One Windows prompt, which this waits on;
/// takes effect at the next start of the computer.
#[tauri::command]
pub async fn host_boot_set(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<bool, String> {
    use tauri::Manager;
    let binary = host_binary(&app).ok_or("the background host program was not found beside LANTern")?;
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let (port, name, who) =
        state.with(|s| (s.net.host_port, s.instance.clone(), s.display_name.clone()));
    tauri::async_runtime::spawn_blocking(move || {
        crate::bootstart::set(enabled, &binary, &dir, port, &name, &who)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(crate::bootstart::registered())
}

/// Whether files should keep being served after the window closes.
#[tauri::command]
pub fn service_get(state: State<'_, AppState>) -> bool {
    state.with(|s| {
        s.db.as_ref()
            .and_then(|db| {
                db.query_row(
                    "SELECT value FROM preferences WHERE key = 'keep_hosting'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .map(|v| v == "1")
            .unwrap_or(false)
    })
}

/// Turns the detached host on or off.
///
/// Turning it off stops one that is already running, so the setting takes
/// effect now rather than at the next restart.
#[tauri::command]
pub fn service_set(app: AppHandle, state: State<'_, AppState>, enabled: bool) {
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES ('keep_hosting', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![if enabled { "1" } else { "0" }],
            );
        }
    });
    if !enabled {
        stop_host_service(&app);
    }
}

/// Whether a process with this id exists.
///
/// Asked because a host that was killed does not tidy up after itself, so its
/// note saying "I am running" outlives it.
fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return false;
        };
        // With no match tasklist prints an informational line rather than
        // failing, so the exit status says nothing; the id itself does.
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// Whether the detached host is running right now.
///
/// The pid file surviving is not the question. A host stopped with force
/// leaves its note behind, and reading only the note had the window reporting
/// a background server that had not existed since the last restart.
#[tauri::command]
pub fn service_running(app: AppHandle) -> bool {
    let Some(path) = host_pid_file(&app) else {
        return false;
    };
    let alive = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())
        .map(process_alive)
        .unwrap_or(false);
    if !alive {
        let _ = std::fs::remove_file(&path);
    }
    alive
}

/// Why published folders are not being served, when they are not.
///
/// Returns nothing at all when the server is up, which is the ordinary case.
#[tauri::command]
pub fn host_status(state: State<'_, AppState>) -> Option<String> {
    state.with(|s| s.host_error.clone())
}

/// Tries the hosting port again after it would not bind.
///
/// Only when it is actually down: starting a second server beside a working
/// one would bind nothing, then record the working one as broken.
#[tauri::command]
pub fn host_retry(app: AppHandle, state: State<'_, AppState>) -> bool {
    let owned = (*state).clone();
    let Some(port) = owned.with(|s| s.host_error.take().map(|_| s.net.host_port)) else {
        return false;
    };
    stop_host_service(&app);
    spawn_share_server(&app, &owned, port);
    true
}

/* -------------------------------------------- browsing a peer's folders */

/// Everything a peer is publishing.
#[tauri::command]
pub async fn peers_shares(
    state: State<'_, AppState>,
    peer_id: String,
) -> Res<Vec<serde_json::Value>> {
    let owned = (*state).clone();
    Ok(crate::library::peer_shares(&owned, &peer_id).await)
}

/// One directory inside a peer's published folder.
///
/// `path` is relative to the share; empty is its root.
#[tauri::command]
pub async fn peers_browse(
    state: State<'_, AppState>,
    peer_id: String,
    slug: String,
    path: String,
) -> Res<serde_json::Value> {
    let owned = (*state).clone();
    Ok(crate::library::peer_listing(&owned, &peer_id, &slug, &path)
        .await
        .unwrap_or_else(|| serde_json::json!({ "entries": [] })))
}

/* ------------------------------------------------------ who may reach us */

/// Blocks or unblocks a device.
///
/// A block is refused at the signalling link, which every other feature runs
/// over, so it covers messages, calls, file offers and library access
/// together. The peer is dropped from the list and its live link closed, so
/// the effect is immediate rather than "from the next reconnection".
#[tauri::command]
pub fn peers_block(app: AppHandle, state: State<'_, AppState>, peer_id: String, blocked: bool) {
    let device_id = state.with(|s| {
        s.peers
            .get(&peer_id)
            .map(|p| p.device_id.clone())
            .unwrap_or_else(|| peer_id.clone())
    });
    let name = state.with(|s| {
        s.peers
            .get(&peer_id)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    });

    state.with(|s| {
        if blocked {
            s.blocked.insert(device_id.clone());
            s.peers.remove(&peer_id);
            if let Some(db) = s.db.as_ref() {
                let _ = db.execute(
                    "INSERT INTO blocked (device_id, name, blocked_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(device_id) DO UPDATE SET name = ?2",
                    rusqlite::params![device_id, name, crate::model::now_ms() as i64],
                );
            }
        } else {
            s.blocked.remove(&device_id);
            if let Some(db) = s.db.as_ref() {
                let _ = db.execute(
                    "DELETE FROM blocked WHERE device_id = ?1",
                    rusqlite::params![device_id],
                );
            }
        }
    });

    // Close any link it already has, or a block would only apply next time.
    if blocked {
        let links = state.with(|s| s.links.clone());
        links.drop_link(&device_id);
    }

    let peers: Vec<Peer> = state.with(|s| s.peers.values().cloned().collect());
    let _ = app.emit("peers:changed", &peers);
}

/// Every device currently refused, for the list in Settings.
#[tauri::command]
pub fn peers_blocked(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return Vec::new();
        };
        let Ok(mut stmt) = db.prepare("SELECT device_id, name, blocked_at FROM blocked ORDER BY blocked_at DESC")
        else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "deviceId": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "blockedAt": r.get::<_, i64>(2)?,
            }))
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    })
}

/* ------------------------------------------------- network reachability */

/// One network this device is attached to, and whether Windows trusts it.
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfile {
    pub alias: String,
    /// "Private", "Public" or "DomainAuthenticated".
    pub category: String,
    /// True when peers on this network cannot reach us because of it.
    pub blocks_peers: bool,
}

/// Runs a PowerShell snippet and returns its output.
///
/// Windows-only by nature: this is asking a question only Windows can answer.
#[cfg(windows)]
fn powershell(script: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// The networks this device is on, and whether any of them is blocking peers.
///
/// A "Public" network in Windows means "do not let anything in", and the
/// firewall rules LANTern installs are scoped to Private. The result is a
/// device that can reach out — so discovery, messages and calls all work —
/// while every attempt by a peer to open a connection to it is dropped.
/// Nothing in the app fails loudly; a phone simply shows an empty library.
///
/// This is the check behind offering to change it.
#[tauri::command]
pub fn net_connection_profiles() -> Vec<ConnectionProfile> {
    #[cfg(windows)]
    {
        // One line per adapter: alias, then category.
        let script = "Get-NetConnectionProfile | ForEach-Object { \"$($_.InterfaceAlias)`t$($_.NetworkCategory)\" }";
        let Some(text) = powershell(script) else {
            return Vec::new();
        };

        return text
            .lines()
            .filter_map(|line| {
                let (alias, category) = line.trim_end().split_once('\t')?;
                if alias.is_empty() {
                    return None;
                }
                Some(ConnectionProfile {
                    alias: alias.to_string(),
                    category: category.to_string(),
                    blocks_peers: category.eq_ignore_ascii_case("Public"),
                })
            })
            .collect();
    }

    #[cfg(not(windows))]
    Vec::new()
}

/// Asks Windows to treat one network as Private.
///
/// This is a change to the machine's firewall posture, so it is never done
/// quietly: the command is run elevated, which means Windows shows its own
/// consent prompt naming the action, and the user can refuse it there. LANTern
/// only ever offers — it cannot make the change on its own.
///
/// Private is the correct setting for a home or office network, and the one
/// Windows itself asks about when a network is first joined. It is what makes
/// a machine reachable by the other devices on it, which is the whole point of
/// this application.
#[tauri::command]
pub fn net_set_private(alias: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Only an adapter Windows itself just named. The alias reaches a shell,
        // so it is matched against the live list rather than trusted, and a
        // name that is not on it is refused outright.
        let known = net_connection_profiles();
        if !known.iter().any(|p| p.alias == alias) {
            return Err("no such network on this device".into());
        }
        if alias.contains(['\'', '"', '`', ';', '&', '|', '$', '\n', '\r']) {
            return Err("that network name cannot be used safely".into());
        }

        use std::os::windows::process::CommandExt;
        use std::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        // -Verb RunAs is the elevation prompt. Without it the call fails with
        // access denied, because changing a network's category is an
        // administrative action.
        let inner = format!(
            "Set-NetConnectionProfile -InterfaceAlias '{alias}' -NetworkCategory Private"
        );
        let script = format!(
            "Start-Process powershell -Verb RunAs -WindowStyle Hidden -Wait \
             -ArgumentList '-NoProfile','-NonInteractive','-Command',\"{inner}\""
        );

        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("could not ask Windows: {e}"))?;

        if !status.success() {
            return Err("Windows refused, or the prompt was dismissed.".into());
        }
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let _ = alias;
        Err("Only Windows has network profiles.".into())
    }
}

/* --------------------------------------------------------------- updates */

/// Where a downloaded installer is kept until it is run.
///
/// Under the app's own data directory rather than Downloads: this is a file
/// the app fetched and is about to execute, and it should not be sitting in a
/// shared folder where something else could swap it first.
fn update_dir(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("no cache directory: {e}"))?
        .join("updates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {dir:?}: {e}"))?;
    Ok(dir)
}

/// The only hosts an update may come from.
///
/// Checked on the final URL as well as the first, because a redirect is how a
/// release asset is actually served and a redirect is also how somebody would
/// send this somewhere else.
fn is_github(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "https")
        && matches!(
            url.host_str(),
            Some("api.github.com")
                | Some("github.com")
                | Some("objects.githubusercontent.com")
                | Some("release-assets.githubusercontent.com")
        )
}

/// Checks a name is a plain filename and nothing else.
///
/// A release asset is a filename; anything with a separator in it is refused
/// rather than cleaned up, because there is no honest reason for one to be
/// there and a cleaned-up path is a path somebody chose.
fn is_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\', '\0'])
        && !name.contains("..")
        && name.len() <= 128
}

/// Fetches an update to `dest`, hashing it on the way past.
///
/// Free of the window handle so it can be exercised against the real releases
/// rather than only by pressing the button — see the tests at the foot of this
/// file. Progress goes to the caller; the command turns that into an event.
pub async fn fetch_update(
    url: &str,
    dest: &std::path::Path,
    expected: Option<&str>,
    on_progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    fetch_update_from(url, dest, expected, false, on_progress).await
}

/// Whether an address is a device on this network: a private IPv4 on a plain
/// `http` URL, asking for `/get/<one filename>` and nothing else.
///
/// Narrow on purpose. This is the one place the app will fetch an installer
/// over plain HTTP, so it may only ever be from a machine in the house and only
/// from the folder that machine offers installers in. Android will still refuse
/// the package unless it was signed with the same key as the one it replaces.
fn is_lan_installer(url: &reqwest::Url) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let Ok(ip) = host.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    if !(ip.is_private() || ip.is_link_local() || ip.is_loopback()) {
        return false;
    }
    let mut parts = url.path().trim_start_matches('/').split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some("get"), Some(name), None) if is_plain_filename(name)
    )
}

/// `fetch_update`, from a source of the caller's choosing: the project's
/// releases, or a device on this network.
pub async fn fetch_update_from(
    url: &str,
    dest: &std::path::Path,
    expected: Option<&str>,
    lan: bool,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    use futures_util::StreamExt;
    use sha2::{Digest, Sha256};
    use std::io::Write;

    let parsed = reqwest::Url::parse(url).map_err(|e| format!("not a usable address: {e}"))?;
    let allowed = |u: &reqwest::Url| if lan { is_lan_installer(u) } else { is_github(u) };
    if !allowed(&parsed) {
        return Err(if lan {
            "that is not an installer offered by a device on this network".into()
        } else {
            "updates only come from the project's own releases".into()
        });
    }

    let client = reqwest::Client::builder()
        .user_agent(concat!("LANTern/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("could not start the download: {e}"))?;

    let response = client
        .get(parsed)
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .map_err(|e| format!("could not reach GitHub: {e}"))?;

    // Wherever the redirects ended up has to be somewhere we would have gone.
    if !allowed(response.url()) {
        return Err("the download was redirected somewhere it should not go".into());
    }
    if !response.status().is_success() {
        return Err(format!("GitHub answered {}", response.status()));
    }

    let total = response.content_length().unwrap_or(0);
    let mut file =
        std::fs::File::create(dest).map_err(|e| format!("could not write {dest:?}: {e}"))?;

    let mut hasher = Sha256::new();
    let mut done: u64 = 0;
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("the download stopped: {e}"))?;
        hasher.update(&chunk);
        file.write_all(&chunk)
            .map_err(|e| format!("could not write {dest:?}: {e}"))?;
        done += chunk.len() as u64;
        on_progress(done, total);
    }
    file.flush().map_err(|e| format!("could not finish writing: {e}"))?;
    drop(file);

    // Checked before anything is allowed to run it, and the file is removed
    // rather than left on disk where a later press might pick it up.
    if let Some(want) = expected.filter(|w| !w.is_empty()) {
        let got = format!("{:x}", hasher.finalize());
        if !got.eq_ignore_ascii_case(want.trim_start_matches("sha256:")) {
            let _ = std::fs::remove_file(dest);
            return Err(
                "the download does not match the published checksum. It was not saved.".into(),
            );
        }
    }

    Ok(())
}

/// Fetches an update and writes it to disk, without it passing through the UI.
///
/// The installer used to be fetched by the webview, held in memory there,
/// hashed there, and then handed back down through the IPC to be written. That
/// is a forty megabyte file crossing the boundary twice and sitting in a
/// phone's javascript heap in between, and the handing-back stopped working on
/// Android - which is how this came to be looked at.
///
/// Now the bytes never reach the interface at all. They stream from the socket
/// to the file, hashed on the way past, and what comes back is a path.
#[tauri::command]
pub async fn update_download(
    app: AppHandle,
    url: String,
    name: String,
    expected: Option<String>,
) -> Result<String, String> {
    if !is_plain_filename(&name) {
        return Err("refusing an update file with a suspicious name".into());
    }

    let dir = update_dir(&app)?;
    let path = dir.join(&name);

    // Every earlier attempt left its installer behind - three of them, eighty
    // megabytes, on a phone - because nothing ever deleted one. The staging
    // directory holds exactly the update being fetched and nothing else: an
    // older one is of no use to anybody, and the one place it could be picked
    // up from again is here.
    prune_staged(&dir, &name);

    let emitter = app.clone();
    fetch_update(&url, &path, expected.as_deref(), move |done, total| {
        let _ = emitter.emit(
            "update:progress",
            serde_json::json!({ "done": done, "total": total }),
        );
    })
    .await?;

    Ok(path.to_string_lossy().to_string())
}

/// What the other devices on this network offer to install, for `platform`.
///
/// Each device that is serving is asked for its `/installers.json`, all at
/// once and with a short patience: most have nothing to say, and a television
/// should not wait on the ones that are asleep. Answers come back as
/// `{ peer, name, size, url }`; the caller decides which version is newest.
#[tauri::command]
pub async fn update_scan_local(
    state: State<'_, AppState>,
    platform: String,
) -> Result<Vec<serde_json::Value>, String> {
    let ids: Vec<(String, String)> = state.with(|s| {
        s.peers.values().map(|p| (p.id.clone(), p.name.clone())).collect()
    });
    let state: AppState = (*state).clone();
    let mut asks = tokio::task::JoinSet::new();
    for (id, name) in ids {
        let state = state.clone();
        let platform = platform.clone();
        asks.spawn(async move {
            let (address, port) = crate::library::reachable_address(&state, &id).await?;
            let body = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                crate::library::get(&address, port, "/installers.json"),
            )
            .await
            .ok()?
            .ok()?;
            let list: Vec<serde_json::Value> = serde_json::from_str(&body).ok()?;
            let found: Vec<serde_json::Value> = list
                .into_iter()
                .filter(|i| i["platform"].as_str() == Some(platform.as_str()))
                .filter_map(|i| {
                    let file = i["name"].as_str()?.to_string();
                    let size = i["size"].as_u64().unwrap_or(0);
                    Some(serde_json::json!({
                        "peer": name,
                        "name": file,
                        "size": size,
                        "url": format!("http://{address}:{port}/get/{file}"),
                    }))
                })
                .collect();
            Some(found)
        });
    }
    let mut out = Vec::new();
    while let Some(done) = asks.join_next().await {
        if let Ok(Some(mut found)) = done {
            out.append(&mut found);
        }
    }
    Ok(out)
}

/// `update_download`, from a device on this network instead of from GitHub.
///
/// The address has to be a private one asking for `/get/<filename>`
/// (`is_lan_installer`), and a checksum is checked if the caller has one - it
/// has, when the same release is also published online.
#[tauri::command]
pub async fn update_download_lan(
    app: AppHandle,
    url: String,
    name: String,
    expected: Option<String>,
) -> Result<String, String> {
    if !is_plain_filename(&name) {
        return Err("refusing an update file with a suspicious name".into());
    }
    let dir = update_dir(&app)?;
    let path = dir.join(&name);
    prune_staged(&dir, &name);

    let emitter = app.clone();
    fetch_update_from(&url, &path, expected.as_deref(), true, move |done, total| {
        let _ = emitter.emit("update:progress", serde_json::json!({ "done": done, "total": total }));
    })
    .await?;
    Ok(path.to_string_lossy().to_string())
}

/// Clears out everything in the staging directory except `keep`.
///
/// Failures are ignored on purpose. A file that will not delete is a reason to
/// leave a little rubbish behind, not a reason to refuse an update.
pub(crate) fn prune_staged(dir: &std::path::Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == std::ffi::OsStr::new(keep) {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Hands the installer to the operating system.
///
/// LANTern does not install anything itself. On Windows this launches the
/// setup program, which asks its own questions; on Android it opens the
/// package installer, which asks for permission and shows what is being
/// replaced. The running app then quits out of the way where it needs to.
#[tauri::command]
pub fn update_launch(app: AppHandle, path: String) -> Result<(), String> {
    // Only a file this app staged is eligible. A path from anywhere else is a
    // request to run an arbitrary program, which this command is not for.
    let staged = update_dir(&app)?;
    let target = std::path::PathBuf::from(&path);
    let ok = target
        .canonicalize()
        .ok()
        .zip(staged.canonicalize().ok())
        .map(|(t, dir)| t.starts_with(dir))
        .unwrap_or(false);
    if !ok {
        return Err("that file was not staged by the updater".into());
    }

    // Windows can do the whole thing without asking anything further.
    //
    // The setup program is an NSIS one, which installs without a window when
    // given /S. Left to open normally it puts a wizard in front of somebody
    // who has already said what they want by pressing update, and every page
    // of that wizard is a chance to abandon halfway.
    //
    // The relaunch is driven from here rather than left to the installer,
    // because whether it relaunches is the installer's business and this is
    // the one part that has to be certain: an update that finishes with the
    // application closed looks exactly like an update that crashed it.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let exe = std::env::current_exe()
            .map_err(|e| format!("could not find this application: {e}"))?;

        // The pause is for this process to finish going: the installer cannot
        // replace an executable that is still running, and asking it to would
        // put a "close LANTern first" box on screen — which is precisely the
        // question this is meant to stop being asked.
        let script = format!(
            r#"timeout /t 3 /nobreak >nul & "{}" /S & start "" "{}""#,
            target.display(),
            exe.display(),
        );

        std::process::Command::new("cmd")
            .raw_arg("/C")
            .raw_arg(&script)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("could not start the installer: {e}"))?;

        // Out of the way, so the files it is about to replace are not held.
        app.exit(0);
        return Ok(());
    }

    // Android's package installer is a separate process and cannot read a
    // path inside this app at all, so the file is handed over as a content
    // URI instead of a filename. What it does with it is its own dialogue.
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        return crate::apkinstall::install(&target);
    }

    // Everywhere else the system opens it: a .dmg is mounted and dragged.
    #[cfg(not(any(windows, target_os = "android")))]
    {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_path(target.to_string_lossy().to_string(), None::<&str>)
            .map_err(|e| format!("could not start the installer: {e}"))
    }
}

/// Whether this device can switch audio tracks.
///
/// The UI asks before offering the control, so a device without ffmpeg
/// explains why rather than presenting a menu that fails on selection.
#[tauri::command]
pub fn media_can_switch_audio() -> bool {
    crate::audiotrack::ffmpeg_path().is_some()
}

/* -------------------------------------------------------------- profile */

/// Stores this device's profile picture.
///
/// Held as PNG bytes and served over the same HTTP server everything else
/// goes through. It deliberately does not travel in the peer handshake: a
/// 500x500 image is a few hundred kilobytes, and the handshake is a single
/// line of JSON on a link that chat, calls and games all share.
/// Opens the operating system's own microphone or camera privacy settings.
///
/// A denied permission is remembered by the webview and never asked about
/// again, so a single mistaken "no" left calls broken with nothing in the
/// application able to undo it — the only way back was to reinstall. This is
/// the way back.
///
/// The addresses are fixed and chosen here rather than passed in: a command
/// that opens whatever URL it is handed is a command that opens anything.
#[tauri::command]
pub fn open_privacy_settings(app: AppHandle, kind: String) -> bool {
    let _ = &app;
    let _ = &kind;

    #[cfg(desktop)]
    {
        use tauri_plugin_opener::OpenerExt;

        let camera = kind == "camera";
        let target = if cfg!(target_os = "windows") {
            if camera {
                "ms-settings:privacy-webcam"
            } else {
                "ms-settings:privacy-microphone"
            }
        } else if cfg!(target_os = "macos") {
            if camera {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera"
            } else {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
        } else {
            // No single answer on Linux; the desktop environment decides.
            return false;
        };

        return app.opener().open_url(target, None::<&str>).is_ok();
    }

    #[allow(unreachable_code)]
    false
}

/// The folder LANTern keeps installers in when it manages them itself.
///
/// Its own folder rather than one somebody picks, because the whole point of
/// the toggle is that nobody has to think about where builds live. Created on
/// demand: a host who never turns the offer on never gets an empty directory
/// in their app data.
fn managed_installers(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("no app data directory: {e}"))?
        .join("installers");
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {dir:?}: {e}"))?;
    Ok(dir)
}

/// Turns the offer on using LANTern's own folder, and reports where it is.
#[tauri::command]
pub fn installers_manage(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let dir = managed_installers(&app)?;
    let shown = dir.to_string_lossy().to_string();
    set_installers(state, shown.clone())?;
    Ok(shown)
}

/// What is already sitting in the managed folder.
///
/// Reported so the screen can say what the network is currently being offered
/// without the host opening a file manager to find out.
#[tauri::command]
pub fn installers_held(app: AppHandle) -> Vec<serde_json::Value> {
    let Ok(dir) = managed_installers(&app) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<serde_json::Value> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| {
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "size": e.metadata().map(|m| m.len()).unwrap_or(0),
            })
        })
        .collect();
    out.sort_by(|a, b| {
        a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or(""))
    });
    out
}

/// Fetches one release asset into the managed folder.
///
/// Reuses `fetch_update`, which is the only thing in this application that
/// makes an outbound request: the host allow-list and the digest check are
/// the reason it exists, and a second downloader beside it would be a second
/// place for those to be got wrong. The frontend has already asked GitHub
/// what a release contains — that call runs in the webview, as the update
/// check does — so what arrives here is a URL that still has to pass the same
/// checks as an update of this machine's own.
///
/// One asset per call, so a failure names the file that failed rather than
/// abandoning four others halfway.
#[tauri::command]
pub async fn installers_fetch(
    app: AppHandle,
    url: String,
    name: String,
    expected: Option<String>,
) -> Result<(), String> {
    if !is_plain_filename(&name) {
        return Err("refusing a file with a suspicious name".into());
    }

    let dir = managed_installers(&app)?;
    let path = dir.join(&name);

    let emitter = app.clone();
    let label = name.clone();
    fetch_update(&url, &path, expected.as_deref(), move |done, total| {
        let _ = emitter.emit(
            "installers:progress",
            serde_json::json!({ "name": label, "done": done, "total": total }),
        );
    })
    .await
}

/// Removes one file from the managed folder.
#[tauri::command]
pub fn installers_remove(app: AppHandle, name: String) -> Result<(), String> {
    if !is_plain_filename(&name) {
        return Err("that is not a name in this folder".into());
    }
    let dir = managed_installers(&app)?;
    std::fs::remove_file(dir.join(&name)).map_err(|e| e.to_string())
}

/// Sets, changes or clears the pass phrase for one rating tier.
///
/// An empty phrase removes it, and with it every unlock anybody earned using
/// it — a tier whose lock has been taken off is not one people are still
/// through.
#[tauri::command]
pub fn rating_pin_set(state: State<'_, AppState>, age: u8, phrase: String) -> Result<(), String> {
    crate::rating::set_pin(&state, age, &phrase)
}

/// Which tiers have a phrase set.
///
/// The tiers, never the phrases. Nothing that can reach this command has any
/// business reading them back, including this application's own screens.
#[tauri::command]
pub fn rating_pins(state: State<'_, AppState>) -> Vec<u8> {
    crate::rating::pinned_tiers(&state)
}

/// Offers a phrase and reports the tier it opened, if any.
#[tauri::command]
pub fn rating_unlock(state: State<'_, AppState>, phrase: String) -> Option<u8> {
    let me = state.with(|s| s.device_id.clone());
    crate::rating::unlock(&state, &me, &phrase)
}

/// The tier this device has typed its way into, if any.
#[tauri::command]
pub fn rating_unlocked(state: State<'_, AppState>) -> Option<u8> {
    let me = state.with(|s| s.device_id.clone());
    crate::rating::unlocked_age(&state, &me)
}

/// Puts the lock back, so the next restricted title asks again.
#[tauri::command]
pub fn rating_relock(state: State<'_, AppState>) {
    let me = state.with(|s| s.device_id.clone());
    crate::rating::relock(&state, &me);
}

/// Tries one phrase against every host this device is currently linked to.
///
/// Fire-and-forget: there is one link per host and each answers in its own
/// time, as its own `pinresult` envelope, which is what `rating:unlocked`
/// events arrive as on the frontend — one per host, not a single combined
/// reply. A phrase belongs to whichever hosts happen to recognise it, which
/// this device cannot know in advance, so it is not asked to guess: it
/// hears back from each one that does.
#[tauri::command]
pub fn rating_unlock_peers(state: State<'_, AppState>, phrase: String) {
    let (links, me, targets) = state.with(|s| {
        (
            s.links.clone(),
            s.device_id.clone(),
            s.links.connected(),
        )
    });
    for peer in targets {
        links.send(
            &peer,
            &crate::signaling::Envelope {
                v: 1,
                from: me.clone(),
                kind: "pinunlock".into(),
                payload: serde_json::json!({ "phrase": phrase.clone() }),
            },
        );
    }
}

/// The folder of installers this machine offers on its landing page.
///
/// Remembered so it survives a restart: a host who set this up once should
/// not have to do it again every time the app opens, and the server that
/// reads it starts before any screen does.
///
/// Empty turns the offer off. The page is what somebody on the network sees
/// when they have not got LANTern, so it is also the only place they can be
/// told where to get it - there is no download site on a network with no way
/// out.
#[tauri::command]
pub fn set_installers(state: State<'_, AppState>, dir: String) -> Result<String, String> {
    let trimmed = dir.trim().to_string();

    if !trimmed.is_empty() {
        let path = std::path::Path::new(&trimmed);
        if !path.is_dir() {
            return Err("that is not a folder".into());
        }
    }

    state.with(|s| {
        s.installers = trimmed.clone();
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES ('installers', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![trimmed],
            );
        }
    });
    Ok(trimmed)
}

/// What is currently being offered, for the screen that sets it.
///
/// Reads through to the table on a miss, because the server starts before any
/// window does and the value has to be in place by then - see
/// `load_installers`, which is what puts it there at startup.
#[tauri::command]
pub fn installers_dir(state: State<'_, AppState>) -> String {
    state.with(|s| s.installers.clone())
}

/// Puts the remembered installer folder back into state at startup.
///
/// The landing page is served by a task that is running before anybody opens
/// a window, so a setting that only arrived when a screen asked for it would
/// leave the offer missing from the page until somebody visited Settings.
pub fn load_installers(state: &AppState) {
    let saved = state.with(|s| {
        s.db.as_ref().and_then(|db| {
            db.query_row(
                "SELECT value FROM preferences WHERE key = 'installers'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
    });
    if let Some(dir) = saved {
        state.with(|s| s.installers = dir);
    }
}

/// Tells the network what this person calls themselves.
///
/// The name lives in the frontend, where it is typed and stored; the
/// announcement lives here. Until these were connected the two never met, and
/// every device on the network advertised its hostname and nothing else — so
/// everybody saw a list of machines rather than a list of people.
///
/// Re-announcing on every change is what makes a rename show up on other
/// screens without anybody restarting anything.
#[tauri::command]
pub fn profile_announce(state: State<'_, AppState>, name: String) {
    let trimmed = name.trim().to_string();
    let changed = state.with(|s| {
        if s.display_name == trimmed {
            return false;
        }
        s.display_name = trimmed.clone();
        true
    });
    if !changed {
        return;
    }

    let (daemon, device_id, instance, addresses, port) = state.with(|s| {
        (
            s.daemon.clone(),
            s.device_id.clone(),
            s.instance.clone(),
            s.net.interfaces.iter().map(|i| i.ip.clone()).collect::<Vec<_>>(),
            s.net.port,
        )
    });
    if let Some(daemon) = daemon {
        discovery::reannounce(&daemon, &device_id, &instance, &trimmed, &addresses, port);
    }
}

#[tauri::command]
pub fn profile_set_avatar(app: AppHandle, state: State<'_, AppState>, png: Vec<u8>) -> Res<()> {
    // A picture that will not fit in memory twice is not a picture.
    if png.len() > 4 * 1024 * 1024 {
        return Err("that image is too large".into());
    }
    let empty = png.is_empty();
    state.with(|s| s.avatar = if empty { None } else { Some(png) });

    if let Ok(dir) = app.path().app_data_dir() {
        let file = dir.join("avatar.png");
        let saved = state.with(|s| s.avatar.clone());
        match saved {
            Some(bytes) => {
                let _ = std::fs::write(&file, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
    }

    // Peers cache by URL, so the version marker is what makes them re-fetch.
    let info = state.with(|s| s.net.clone());
    let _ = app.emit("net:changed", &info);
    Ok(())
}

/// True when this device has a picture set.
#[tauri::command]
pub fn profile_has_avatar(state: State<'_, AppState>) -> bool {
    state.with(|s| s.avatar.is_some())
}

/* ---------------------------------------------------------------- calls */

/// Forwards one WebRTC signalling message to a peer.
///
/// Deliberately opaque: offers, answers and ICE candidates are all just JSON
/// the webview produced and the far webview consumes. Rust has no reason to
/// understand SDP, and parsing it here would only add a second place for the
/// format to go out of date.
///
/// Returns false when there is no live link, so the caller can fail the call
/// immediately instead of waiting for a ring that can never be heard.
#[tauri::command]
pub fn call_signal(
    state: State<'_, AppState>,
    peer_id: String,
    payload: serde_json::Value,
) -> bool {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "signal".into(),
            payload,
        },
    )
}

/// Sends a screen-mirroring message (offer, accept, decline, stop) to a peer.
///
/// Its own kind rather than riding `signal`, which is a call's: a phone that is
/// mirroring is not in a call, and the call screen would have taken the message
/// for one. False when there is no live link to say it on.
#[tauri::command]
pub fn mirror_signal(
    state: State<'_, AppState>,
    peer_id: String,
    payload: serde_json::Value,
) -> bool {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "mirror".into(),
            payload,
        },
    )
}

/// What the Tailscale app on this computer says about the tailnet, and which of its
/// devices run LANTern. Looked at once a minute; this answers from the last look.
#[tauri::command]
pub fn tailscale_status() -> crate::tailscale::Summary {
    crate::tailscale::summary()
}

/// Turns the automatic search of the tailnet on or off, and looks again at once.
#[tauri::command]
pub async fn tailscale_set_find(state: State<'_, AppState>, on: bool) -> Result<crate::tailscale::Summary, String> {
    crate::tailscale::set_find_enabled(&state, on);
    Ok(crate::tailscale::look(&state).await)
}

/* -------------------------------------------------------------- hosting */

#[tauri::command]
pub fn host_list(state: State<'_, AppState>) -> Vec<Share> {
    state.with(|s| s.shares.clone())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub fn host_create(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    path: String,
    slug: String,
    mode: ShareMode,
    require_phrase: bool,
    allow_upload: bool,
    file_count: u64,
    total_bytes: u64,
) -> Share {
    // Trust the filesystem over the caller: the frontend's counts come from a
    // file picker, which may have been filtered or may not know the real tree.
    let scanned = shares::scan_dir(std::path::Path::new(&path));
    let real = scanned.files > 0 || scanned.bytes > 0;

    let share = Share {
        id: uid(),
        name,
        path,
        slug,
        mode,
        running: true,
        require_phrase,
        phrase: require_phrase.then(|| "copper signal quiet river".to_string()),
        allow_upload,
        // Published to everyone, which is what publishing has meant here all
        // along. Narrowing it is a deliberate act afterwards.
        unlisted: false,
        audience: Vec::new(),
        file_count: if real { scanned.files } else { file_count },
        total_bytes: if real { scanned.bytes } else { total_bytes },
        created_at: now_ms(),
        requests: 0,
        bytes_served: 0,
        active_viewers: 0,
        last_request_at: None,
    };

    shares::save(&state, &share);
    let all = state.with(|s| {
        s.shares.push(share.clone());
        s.shares.clone()
    });
    let _ = app.emit("host:changed", &all);

    if share.mode == ShareMode::Media {
        let items = media::refresh(&state);
        let _ = app.emit("media:changed", &items);
    }
    share
}

#[tauri::command]
pub fn host_set_running(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    running: bool,
) -> Option<Share> {
    let (found, all) = state.with(|s| {
        let found = s.shares.iter_mut().find(|sh| sh.id == id).map(|sh| {
            sh.running = running;
            if !running {
                sh.active_viewers = 0;
            }
            sh.clone()
        });
        (found, s.shares.clone())
    });
    if let Some(sh) = found.as_ref() {
        shares::save(&state, sh);
    }
    let _ = app.emit("host:changed", &all);
    found
}

#[tauri::command]
pub fn host_update(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    patch: serde_json::Value,
) -> Option<Share> {
    let (found, all) = state.with(|s| {
        let found = s.shares.iter_mut().find(|sh| sh.id == id).map(|sh| {
            if let Some(v) = patch.get("allowUpload").and_then(|v| v.as_bool()) {
                sh.allow_upload = v;
            }
            if let Some(v) = patch.get("requirePhrase").and_then(|v| v.as_bool()) {
                sh.require_phrase = v;
            }
            if let Some(v) = patch.get("name").and_then(|v| v.as_str()) {
                sh.name = v.to_string();
            }
            sh.clone()
        });
        (found, s.shares.clone())
    });
    if let Some(sh) = found.as_ref() {
        shares::save(&state, sh);
    }
    let _ = app.emit("host:changed", &all);
    found
}

#[tauri::command]
pub fn host_remove(app: AppHandle, state: State<'_, AppState>, id: String) {
    shares::forget(&state, &id);
    let all = state.with(|s| {
        s.shares.retain(|sh| sh.id != id);
        s.shares.clone()
    });
    let _ = app.emit("host:changed", &all);
}

/// Inspects a folder before it is published, so the UI can preselect a
/// sensible serving mode and show real totals rather than the picker's guess.
#[tauri::command]
pub fn host_probe(path: String) -> serde_json::Value {
    let root = std::path::Path::new(&path);
    let stats = shares::scan_dir(root);
    let has_index = root.join("index.html").is_file();
    let videos = shares::count_videos(root);

    serde_json::json!({
        "exists": root.is_dir(),
        "fileCount": stats.files,
        "totalBytes": stats.bytes,
        "hasIndexHtml": has_index,
        "videoCount": videos,
    })
}

/// Rescans a share's folder on demand.
#[tauri::command]
pub fn host_rescan(app: AppHandle, state: State<'_, AppState>, id: String) {
    shares::refresh(&app, &state, &id);
}

#[tauri::command]
pub fn host_open(app: AppHandle, url: String) {
    use tauri_plugin_opener::OpenerExt;
    let _ = app.opener().open_url(url, None::<&str>);
}

/* ----------------------------------------------------------------- games */

#[tauri::command]
pub fn game_start(
    app: AppHandle,
    state: State<'_, AppState>,
    game: String,
    peer_ids: Vec<String>,
    seed: u64,
) -> GameSession {
    let invited = peer_ids.clone();
    let mut players = vec!["me".to_string()];
    players.extend(peer_ids);

    let session = GameSession {
        id: uid(),
        game,
        seed,
        host_id: "me".into(),
        players,
        started_at: now_ms(),
        progress: std::collections::HashMap::new(),
        winner_id: None,
        waiting: Vec::new(),
        next_game: None,
        // The host is in by calling it. Nobody else is, until they say so.
        joined: vec!["me".to_string()],
        started: false,
    };
    state.with(|s| s.session = Some(session.clone()));

    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    let envelope = Envelope {
        v: 1,
        from: me,
        kind: "game".into(),
        payload: serde_json::to_value(&session).unwrap_or_default(),
    };
    // To the people invited, and to nobody else.
    //
    // This was a broadcast, so calling a game put an invitation in front of
    // every device on the network - including the ones that were not asked.
    // An invitation everybody gets is an announcement, and it is not what
    // choosing two names out of a list means.
    for peer in &invited {
        links.send(peer, &envelope);
    }

    let _ = app.emit("game:session", &session);
    session
}

/// Says yes to an invitation, so the host knows somebody is actually there.
///
/// Being invited used to be the same as playing. The table filled with people
/// who had not answered and might never, and a game that waits for a turn
/// waits for one of them forever.
#[tauri::command]
pub fn game_join(state: State<'_, AppState>, session_id: String) -> bool {
    let (links, me, host) = state.with(|s| {
        let host = s
            .session
            .as_ref()
            .filter(|g| g.id == session_id)
            .map(|g| g.host_id.clone());
        (s.links.clone(), s.device_id.clone(), host)
    });
    let Some(host) = host else { return false };

    // The host is the one keeping the list; everybody else finds out when it
    // is sent back round.
    links.send(
        &host,
        &Envelope {
            v: 1,
            from: me,
            kind: "gamejoin".into(),
            payload: serde_json::json!({ "sessionId": session_id }),
        },
    )
}

/// Records that somebody accepted, and tells the table.
///
/// Host only: the list of who is actually here is one thing, kept in one
/// place, or two devices disagree about who they are waiting for.
pub fn game_joined(app: &AppHandle, state: &AppState, session_id: &str, who: &str) {
    let updated = state.with(|s| {
        let session = s.session.as_mut()?;
        if session.id != session_id || session.host_id != "me" {
            return None;
        }
        // Only somebody who was actually asked. An uninvited device saying it
        // has joined is not a seat.
        if !session.players.iter().any(|p| p == who) {
            return None;
        }
        if !session.joined.iter().any(|p| p == who) {
            session.joined.push(who.to_string());
        }
        Some(session.clone())
    });

    if let Some(session) = updated {
        announce(state, &session);
        let _ = app.emit("game:session", &session);
    }
}

/// Starts the match, for everybody at once.
///
/// Host only, and the whole point of the lobby: people are still arriving
/// until somebody says go, and the seats are not worth fixing before then.
#[tauri::command]
pub fn game_begin(app: AppHandle, state: State<'_, AppState>, session_id: String) -> bool {
    let updated = state.with(|s| {
        let session = s.session.as_mut()?;
        if session.id != session_id || session.host_id != "me" {
            return None;
        }
        session.started = true;
        // Whoever is actually here is who is playing. Somebody invited who
        // never answered is not left holding a seat the game waits on.
        session.players.retain(|p| session.joined.iter().any(|j| j == p));
        session.started_at = now_ms();
        Some(session.clone())
    });

    match updated {
        Some(session) => {
            announce(&state, &session);
            let _ = app.emit("game:session", &session);
            true
        }
        None => false,
    }
}

/// Sends the session to everybody holding a seat at it.
fn announce(state: &AppState, session: &GameSession) {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    let envelope = Envelope {
        v: 1,
        from: me,
        kind: "game".into(),
        payload: serde_json::to_value(session).unwrap_or_default(),
    };
    for peer in &session.players {
        if peer != "me" {
            links.send(peer, &envelope);
        }
    }
}

/// Sends one move to everyone else in the game.
///
/// Only the move travels, never the board. Every player applies the same moves
/// in the same order and arrives at the same position, so a game of any size
/// costs a few dozen bytes a turn — and a slow link delays one player's move
/// rather than stalling everybody's screen.
///
/// There is no referee. Turn-based games have a deterministic turn order, so
/// each client can check for itself whether the sender was entitled to move;
/// a move out of turn is dropped by every recipient independently.
#[tauri::command]
pub fn game_move(
    state: State<'_, AppState>,
    session_id: String,
    payload: serde_json::Value,
) -> bool {
    let (links, me, ok) = state.with(|s| {
        let ok = s.session.as_ref().is_some_and(|g| g.id == session_id);
        (s.links.clone(), s.device_id.clone(), ok)
    });
    if !ok {
        return false;
    }

    links.broadcast(&Envelope {
        v: 1,
        from: me,
        kind: "gamemove".into(),
        payload: serde_json::json!({ "sessionId": session_id, "move": payload }),
    });
    true
}

/// Sends something to one player rather than the whole table.
///
/// Card games have hands, and a hand nobody else can see cannot be delivered
/// by broadcasting it. `game_move` is right for a game whose whole position is
/// public — Connect Four, Dots — because every device can derive the same
/// board from the same moves. Do that with cards and every client can read
/// every hand.
///
/// So one device runs the game and tells each player only what they are
/// entitled to see. `channel` says which direction this is going: "state" is
/// the host describing the table to a player, "intent" is a player asking the
/// host to do something.
#[tauri::command]
pub fn game_send(
    state: State<'_, AppState>,
    peer_id: String,
    channel: String,
    payload: serde_json::Value,
) -> bool {
    // Only the two known channels, so this cannot be used to inject arbitrary
    // events into another device's frontend.
    let kind = match channel.as_str() {
        "state" => "gamestate",
        "intent" => "gameintent",
        // Asking to be dealt into the next match, and saying what it should
        // be. Separate from "intent" because it is not a move in the game
        // being played and must not reach the game's own rules.
        "lobby" => "gamelobby",
        _ => return false,
    };

    let (links, me, device_id) = state.with(|s| {
        let device = s
            .peers
            .get(&peer_id)
            .map(|p| p.device_id.clone())
            .unwrap_or_else(|| peer_id.clone());
        (s.links.clone(), s.device_id.clone(), device)
    });

    links.send(
        &device_id,
        &Envelope {
            v: 1,
            from: me,
            kind: kind.into(),
            payload,
        },
    )
}

/// The largest picture a peer will be sent, in bytes of data URL.
///
/// A link carries newline-delimited JSON on the same socket as chat and call
/// signalling, so a peer pasting a 4MB photo in would stall every message
/// behind it. The frontend scales to a 128px square before it gets here; this
/// is the backstop for anything that did not.
const MAX_AVATAR_BYTES: usize = 96 * 1024;

/// Tells one peer what this device looks like.
///
/// Discovery cannot carry it. An mDNS TXT record is a few hundred bytes, so
/// the announcement says a device is there and under what name, and the
/// picture travels over the link that is already open.
#[tauri::command]
pub fn profile_send(
    state: State<'_, AppState>,
    peer_id: String,
    payload: serde_json::Value,
) -> Result<bool, String> {
    if let Some(avatar) = payload.get("avatar").and_then(|v| v.as_str()) {
        if avatar.len() > MAX_AVATAR_BYTES {
            return Err("that picture is too large to send".into());
        }
        // Only an inline image. A remote URL here would make every peer that
        // rendered it fetch something off this machine's say-so, which is an
        // outbound connection this application does not make.
        if !avatar.starts_with("data:image/") {
            return Err("only an image can be sent as a picture".into());
        }
    }

    let (links, me, device_id) = state.with(|s| {
        let device = s
            .peers
            .get(&peer_id)
            .map(|p| p.device_id.clone())
            .unwrap_or_else(|| peer_id.clone());
        (s.links.clone(), s.device_id.clone(), device)
    });

    Ok(links.send(
        &device_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "profile".into(),
            payload,
        },
    ))
}

/// Asks one peer to send its profile - name, colour and picture - to us.
///
/// The pull side of `profile_send`. A push is made once, when a device is found,
/// and is a no-op if the link is not up yet; this is what a device that is
/// missing a face can say whenever it likes, and the answer is an ordinary
/// `profile` message. Carries nothing but the request.
#[tauri::command]
pub fn profile_request(state: State<'_, AppState>, peer_id: String) -> Result<bool, String> {
    let (links, me, device_id) = state.with(|s| {
        let device = s
            .peers
            .get(&peer_id)
            .map(|p| p.device_id.clone())
            .unwrap_or_else(|| peer_id.clone());
        (s.links.clone(), s.device_id.clone(), device)
    });
    Ok(links.send(
        &device_id,
        &Envelope { v: 1, from: me, kind: "profilereq".into(), payload: serde_json::json!({}) },
    ))
}

/// Records this player's progress and reports the race back.
#[tauri::command]
pub fn game_report(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    completion: f64,
    moves: u32,
    elapsed_ms: u64,
    finished: bool,
) -> Option<GameSession> {
    let updated = state.with(|s| {
        let Some(session) = s.session.as_mut() else {
            return None;
        };
        if session.id != session_id {
            return None;
        }
        session.progress.insert(
            "me".into(),
            GameProgress {
                peer_id: "me".into(),
                completion,
                moves,
                elapsed_ms,
                finished,
                finished_at: finished.then(now_ms),
            },
        );
        // First past the post takes it.
        if finished && session.winner_id.is_none() {
            session.winner_id = Some("me".into());
        }
        Some(session.clone())
    });

    if let Some(session) = updated.as_ref() {
        let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
        links.broadcast(&Envelope {
            v: 1,
            from: me,
            kind: "game".into(),
            payload: serde_json::to_value(session).unwrap_or_default(),
        });
        let _ = app.emit("game:session", session);
    }
    updated
}

/// The host recording who is waiting, and what the next match will be.
///
/// The rule about who may be added and when lives in the frontend, where the
/// rest of the lobby does; this writes down what it decided and tells
/// everybody. Anyone but the host asking is ignored, so a peer cannot add
/// itself to a match by saying so loudly.
#[tauri::command]
pub fn game_lobby(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    waiting: Vec<String>,
    next_game: Option<String>,
    players: Option<Vec<String>>,
) -> Option<GameSession> {
    let updated = state.with(|s| {
        let session = s.session.as_mut()?;
        if session.id != session_id || session.host_id != "me" {
            return None;
        }
        session.waiting = waiting;
        session.next_game = next_game;
        // Substituting somebody in rewrites the seats. Only ever the same
        // number of them: this replaces who is sitting where, it does not
        // add a chair to a game already under way.
        if let Some(seats) = players {
            if seats.len() == session.players.len() {
                session.players = seats;
            }
        }
        Some(session.clone())
    });

    if let Some(session) = updated.as_ref() {
        let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
        links.broadcast(&Envelope {
            v: 1,
            from: me,
            kind: "game".into(),
            payload: serde_json::to_value(session).unwrap_or_default(),
        });
        let _ = app.emit("game:session", session);
    }
    updated
}

#[tauri::command]
pub fn game_leave(app: AppHandle, state: State<'_, AppState>, session_id: String) {
    let cleared = state.with(|s| {
        if s.session.as_ref().map(|x| x.id == session_id).unwrap_or(false) {
            s.session = None;
            true
        } else {
            false
        }
    });
    if cleared {
        let _ = app.emit("game:session", serde_json::Value::Null);
    }
}

/* ----------------------------------------------------------------- party */

#[tauri::command]
pub fn party_start(
    app: AppHandle,
    state: State<'_, AppState>,
    item_id: String,
    member_ids: Vec<String>,
) -> WatchParty {
    let party = WatchParty {
        id: uid(),
        item_id,
        host_id: "me".into(),
        members: member_ids,
        playing: true,
        position_sec: 0.0,
        updated_at: now_ms(),
    };
    state.with(|s| s.party = Some(party.clone()));

    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.broadcast(&Envelope {
        v: 1,
        from: me,
        kind: "party".into(),
        payload: serde_json::to_value(&party).unwrap_or_default(),
    });

    let _ = app.emit("party:changed", &party);
    party
}

/// Broadcasts the host's transport state to everyone following along.
#[tauri::command]
pub fn party_sync(
    app: AppHandle,
    state: State<'_, AppState>,
    party_id: String,
    playing: bool,
    position_sec: f64,
) {
    let updated = state.with(|s| {
        let Some(p) = s.party.as_mut() else { return None };
        if p.id != party_id {
            return None;
        }
        p.playing = playing;
        p.position_sec = position_sec;
        p.updated_at = now_ms();
        Some(p.clone())
    });
    if let Some(p) = updated {
        // Tell the followers, then reflect it locally.
        let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
        links.broadcast(&Envelope {
            v: 1,
            from: me,
            kind: "party".into(),
            payload: serde_json::to_value(&p).unwrap_or_default(),
        });
        let _ = app.emit("party:changed", &p);
    }
}

#[tauri::command]
pub fn party_leave(app: AppHandle, state: State<'_, AppState>, party_id: String) {
    let cleared = state.with(|s| {
        if s.party.as_ref().map(|p| p.id == party_id).unwrap_or(false) {
            s.party = None;
            true
        } else {
            false
        }
    });
    if cleared {
        let _ = app.emit("party:changed", serde_json::Value::Null);
    }
}

/* ---------------------------------------------------------------- tray */

#[tauri::command]
pub fn tray_supported() -> bool {
    #[cfg(desktop)]
    {
        crate::tray::TRAY_IS_NATIVE
    }
    #[cfg(not(desktop))]
    {
        false
    }
}

#[tauri::command]
pub fn window_hide_to_tray(_app: AppHandle) {
    #[cfg(desktop)]
    {
        if !crate::tray::TRAY_IS_NATIVE {
            return;
        }
        if let Some(w) = _app.get_webview_window("main") {
            let _ = w.hide();
        }
    }
}

#[tauri::command]
pub fn window_show(_app: AppHandle) {
    #[cfg(desktop)]
    crate::tray::restore(&_app);
}

#[tauri::command]
pub fn autostart_get(_app: AppHandle) -> bool {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        _app.autolaunch().is_enabled().unwrap_or(false)
    }
    // A phone has no login-item concept; the toggle reports off and stays off.
    #[cfg(not(desktop))]
    {
        false
    }
}

#[tauri::command]
pub fn autostart_set(_app: AppHandle, _enabled: bool) -> Res<bool> {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        let manager = _app.autolaunch();
        let result = if _enabled {
            manager.enable()
        } else {
            manager.disable()
        };
        result.map_err(|e| e.to_string())?;
        Ok(manager.is_enabled().unwrap_or(_enabled))
    }
    #[cfg(not(desktop))]
    {
        Ok(false)
    }
}

/* ------------------------------------------------------------- theatre */

#[tauri::command]
pub fn media_list(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    let cached = state.with(|s| s.media.clone());
    if cached.is_empty() {
        // Nothing scanned yet this session — build it now so a freshly opened
        // Theatre is never empty when shares exist.
        let mut built = media::refresh(&state);
        // And what the other devices had the last time they were read, until
        // they answer again; see `media::remembered_library`.
        let remembered = media::remembered_library(&state);
        if !remembered.is_empty() {
            state.with(|s| s.media.extend(remembered.clone()));
            built.extend(remembered);
        }
        built
    } else {
        cached
    }
}

/// Re-reads every media share on the network and rebuilds the library.
///
/// "On the network" was aspirational until now: this rebuilt only local
/// shares, so Theatre showed nothing on a device that published nothing, no
/// matter what its peers were sharing.
#[tauri::command]
pub async fn media_scan(app: AppHandle, state: State<'_, AppState>) -> Res<Vec<serde_json::Value>> {
    crate::library::refresh_all(app, (*state).clone()).await;
    Ok(state.with(|s| s.media.clone()))
}

#[tauri::command]
pub fn media_set_progress(
    state: State<'_, AppState>,
    id: String,
    progress_sec: f64,
    force: Option<bool>,
) {
    let force = force.unwrap_or(false);
    // Before anything on the shelf is touched: the in-memory copy is what the
    // next refresh trusts, so a refused position must not reach it either.
    if !force && media::regresses(&state, &id, progress_sec) {
        media::note_blocked(&state, &id, progress_sec);
        return;
    }
    let (duration, key) = state.with(|s| {
        let mut duration = 0.0;
        let mut key = None;
        for item in s.media.iter() {
            if item.get("id").and_then(|v| v.as_str()) == Some(id.as_str()) {
                duration = item
                    .get("durationSec")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                key = media::title_key(item);
            }
        }
        // Every copy of the title on the shelf, not just the one being played:
        // the network entry and the copy synced onto this device are one
        // title, and the other should not still say it is unwatched.
        for item in s.media.iter_mut() {
            let same_id = item.get("id").and_then(|v| v.as_str()) == Some(id.as_str());
            let same_title = key.is_some()
                && duration > 0.0
                && media::title_key(item) == key
                && (item.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0) - duration).abs()
                    <= media::SAME_LENGTH_SEC;
            if same_id || same_title {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("progressSec".into(), serde_json::Value::from(progress_sec));
                    obj.insert("watchedAt".into(), serde_json::Value::from(crate::model::now_ms() as i64));
                }
            }
        }
        (duration, key)
    });

    // Written through to the database, not just held in memory. Losing your
    // place on restart is the difference between "Continue watching" being a
    // feature and being an empty row.
    if media::save_progress(&state, &id, progress_sec, duration, key.as_deref(), force) {
        // And a few seconds later to the devices that are this person's own.
        crate::historysync::note_saved(&state);
    }
}

/// Which devices this one shares its watch history with, and when each last sent.
#[tauri::command]
pub fn progress_sync_status(state: State<'_, AppState>) -> serde_json::Value {
    crate::historysync::status(&state)
}

/// Asks every paired device for what it has and gives it what this one has,
/// now rather than at the next interval. Returns how many places came in.
#[tauri::command]
pub async fn progress_sync_now(app: AppHandle, state: State<'_, AppState>) -> Result<usize, String> {
    let owned = (*state).clone();
    let taken = crate::historysync::sync_now(&owned).await;
    if taken > 0 {
        crate::library::spawn_refresh(&app, &owned);
    }
    Ok(taken)
}

/// Positions the guard refused, newest first - what to read if a place in a
/// film is ever lost again.
#[tauri::command]
pub fn media_progress_blocked(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else { return Vec::new() };
        let Ok(mut stmt) =
            db.prepare("SELECT at, id, wanted, before FROM progress_blocked ORDER BY at DESC LIMIT 50")
        else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "at": r.get::<_, i64>(0)?, "id": r.get::<_, String>(1)?,
                "wanted": r.get::<_, f64>(2)?, "before": r.get::<_, f64>(3)?,
            }))
        });
        rows.map(|r| r.flatten().collect()).unwrap_or_default()
    })
}

#[cfg(test)]
mod host_port_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// Connecting the way a phone would, to see whether anybody is home.
    async fn answers(port: u16) -> bool {
        tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok()
    }

    /// The whole bug in one test.
    ///
    /// A detached host was holding the port when the app started. The app
    /// tried once, failed, and gave up; the host was stopped a moment later,
    /// and from then on nothing at all was listening while the window happily
    /// showed two folders live. Waiting for the port is what makes the order
    /// of those two events stop mattering.
    #[tokio::test]
    async fn waits_for_a_port_somebody_else_is_holding() {
        let squatter = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = squatter.local_addr().unwrap().port();

        let state = AppState::new();
        let gave_up = Arc::new(AtomicBool::new(false));
        let flag = gave_up.clone();
        let serving = state.clone();
        tokio::spawn(async move {
            let _ = serve_shares(serving, port, Duration::from_secs(10)).await;
            flag.store(true, Ordering::SeqCst);
        });

        // While the port is held, it must still be trying.
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(!gave_up.load(Ordering::SeqCst), "it gave up while the port was busy");

        // The host lets go, as it does when the app stops it.
        drop(squatter);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if answers(port).await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the port came free and nothing took it");
    }

    /// A port that is never coming free has to be reported, not waited on
    /// forever — silence there is the same failure wearing a different hat.
    #[tokio::test]
    async fn a_port_that_never_frees_is_reported() {
        let squatter = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = squatter.local_addr().unwrap().port();

        let why = serve_shares(AppState::new(), port, Duration::from_millis(600)).await;
        assert!(why.is_some(), "a permanently busy port looked like success");
        drop(squatter);
    }

    /// The process this device is definitely running is its own.
    #[test]
    fn a_live_process_is_seen_as_live() {
        assert!(process_alive(std::process::id()), "own process reported dead");
    }

    /// And a note left behind by a dead one is not evidence of anything.
    #[test]
    fn an_impossible_process_is_not() {
        // Ids are recycled, so the guarantee here is only about a value that
        // is not a process id at all.
        assert!(!process_alive(0xFFFF_FFFE));
    }
}

/* ------------------------------------------------------------ remote control */

/// Asks a peer to let this device drive it.
///
/// Nothing happens at the far end beyond a question appearing, unless that
/// device has already been told to always allow this one.
#[tauri::command]
pub fn control_request(state: State<'_, AppState>, peer_id: String) -> Res<()> {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    let sent = links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "control".into(),
            payload: serde_json::json!({ "op": "ask" }),
        },
    );
    if sent {
        Ok(())
    } else {
        Err("that device is not connected".into())
    }
}

/// Answers the question this machine is showing.
///
/// `remember` is the whitelist: it means this device may take control again
/// without asking, including after a restart. It is the most consequential
/// row in the database, so it is only ever written from here - from a person
/// pressing a button on the machine that would be controlled.
#[tauri::command]
pub fn control_answer(
    app: AppHandle,
    state: State<'_, AppState>,
    peer_id: String,
    allow: bool,
    remember: bool,
) -> Res<()> {
    let granted = state.with(|s| s.control.answer(&peer_id, allow, remember));

    if granted && remember {
        state.with(|s| {
            let name = s
                .peers
                .values()
                .find(|p| p.device_id == peer_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            if let Some(db) = s.db.as_ref() {
                let _ = db.execute(
                    "INSERT INTO control_allowed (device_id, name, allowed_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(device_id) DO UPDATE SET name = ?2",
                    rusqlite::params![peer_id, name, crate::model::now_ms() as i64],
                );
            }
        });
    }

    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    let op = if granted { "granted" } else { "denied" };
    // The secret for the screen, and the port it is served on, travel with the
    // grant. This link is authenticated, which is what makes it the right
    // place to hand over a secret.
    let (token, port) = state.with(|s| (s.control.token().to_string(), s.net.host_port));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "control".into(),
            payload: serde_json::json!({ "op": op, "token": token, "port": port }),
        },
    );

    let snapshot = control_snapshot(&state);
    let _ = app.emit("control:changed", snapshot);
    Ok(())
}

/// Ends the session, from either side.
///
/// Releasing whatever the controller was holding is the point. A session cut
/// off mid-keypress would otherwise leave a key down on this machine with
/// nobody able to see why it was behaving oddly.
#[tauri::command]
pub fn control_end(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    let (links, me, holder) = state.with(|s| {
        let holder = s.control.holder().map(str::to_string);
        s.control.revoke();
        #[cfg(target_os = "windows")]
        {
            if let Some(injector) = s.injector.as_mut() {
                injector.release_all();
            }
            s.injector = None;
        }
        (s.links.clone(), s.device_id.clone(), holder)
    });

    if let Some(peer) = holder {
        links.send(
            &peer,
            &Envelope {
                v: 1,
                from: me,
                kind: "control".into(),
                payload: serde_json::json!({ "op": "ended" }),
            },
        );
    }
    let snapshot = control_snapshot(&state);
    let _ = app.emit("control:changed", snapshot);
    Ok(())
}

/// Asks the device being controlled to send its screen over WebRTC.
///
/// Separate from taking control, because the two have different costs. Control
/// is a grant somebody makes once; the good picture needs the operating
/// system's share picker answered at that machine, unless they have turned
/// that off. So it is asked for when wanted rather than bundled in.
#[tauri::command]
pub fn control_ask_screen(state: State<'_, AppState>, peer_id: String) -> Res<()> {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "control".into(),
            payload: serde_json::json!({ "op": "screen" }),
        },
    );
    Ok(())
}

/// Sends a batch of input events to the device being controlled.
///
/// A batch rather than one at a time: a finger produces sixty events a second
/// and each would otherwise be its own message on the link.
#[tauri::command]
pub fn control_send(
    state: State<'_, AppState>,
    peer_id: String,
    events: Vec<serde_json::Value>,
) -> Res<()> {
    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
    links.send(
        &peer_id,
        &Envelope {
            v: 1,
            from: me,
            kind: "input".into(),
            payload: serde_json::json!({ "events": events }),
        },
    );
    Ok(())
}

/// What the window needs to know: who is asking, who holds it, who is listed.
#[tauri::command]
pub fn control_status(state: State<'_, AppState>) -> serde_json::Value {
    control_snapshot(&state)
}

/// The same snapshot, reachable from the link reader.
pub fn control_status_of(state: &AppState) -> serde_json::Value {
    control_snapshot(state)
}

fn control_snapshot(state: &AppState) -> serde_json::Value {
    state.with(|s| {
        serde_json::json!({
            "pending": s.control.pending(),
            "holder": s.control.holder(),
            "allowed": s.control.allowed_ids(),
            // Whether this device can be driven at all. Said plainly, because
            // the alternative is a control that appears to work and does
            // nothing at the far end.
            "supported": cfg!(all(desktop, target_os = "windows")),
        })
    })
}

/// Takes a device off the always-allow list, and ends its session with it.
#[tauri::command]
pub fn control_forget(app: AppHandle, state: State<'_, AppState>, peer_id: String) -> Res<()> {
    state.with(|s| {
        s.control.forget(&peer_id);
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "DELETE FROM control_allowed WHERE device_id = ?1",
                rusqlite::params![peer_id],
            );
        }
    });
    let snapshot = control_snapshot(&state);
    let _ = app.emit("control:changed", snapshot);
    Ok(())
}

/* --------------------------------------------------------------- wake on lan */

/// Wakes a device that is asleep, by the address it was last seen at.
///
/// Nothing comes back. The packet is not acknowledged by anything, so the
/// honest report is how many went out - whether the machine wakes is between
/// its network card and its firmware.
#[tauri::command]
pub fn wake_device(state: State<'_, AppState>, mac: String) -> Res<usize> {
    use std::net::Ipv4Addr;

    let Some(parsed) = crate::wol::parse_mac(&mac) else {
        return Err(format!("{mac} is not a hardware address"));
    };

    // Every network this device is on, because the sleeping machine is on one
    // of them and this end cannot tell which.
    let broadcasts: Vec<Ipv4Addr> = state.with(|s| {
        s.net
            .interfaces
            .iter()
            .filter_map(|i| {
                let ip = i.ip.parse::<Ipv4Addr>().ok()?;
                let mask = i.mask.parse::<Ipv4Addr>().ok()?;
                let o = ip.octets();
                if o[0] == 169 && o[1] == 254 {
                    return None;
                }
                Some(crate::wol::broadcast_for(ip, mask))
            })
            .collect()
    });

    crate::wol::wake(parsed, &broadcasts)
}

/// Notes every peer currently visible, and its hardware address when the ARP
/// table has one.
///
/// Called when the wake list is read rather than on a timer: the ARP table is
/// only consulted for devices that are answering right now, and looking one
/// up costs a subprocess.
///
/// The row is written even when no MAC comes back - `arp` is a subprocess
/// this app cannot spawn on Android at all, so a phone asking this question
/// never resolved one for anybody, and used to forget every device it had
/// ever seen the moment they went to sleep. A device that cannot be woken
/// still deserves to be remembered; `wakeable()` below is what turns an empty
/// address into a hidden Wake button rather than one that silently fails.
fn remember_macs(state: &AppState) {
    let seen: Vec<(String, String, String, String, String)> = state.with(|s| {
        s.peers
            .values()
            .map(|p| {
                (
                    p.device_id.clone(),
                    p.ip.clone(),
                    p.name.clone(),
                    p.device_name.clone(),
                    p.os.clone(),
                )
            })
            .collect()
    });

    for (device_id, ip, name, device_name, os) in seen {
        // A browser guest is here for as long as its tab is, and nothing of it
        // is kept: no progress, no history. Writing it down put every guest
        // ever let in on the list of devices "not here right now", for good.
        if os == "unknown" {
            continue;
        }
        // A paired device that has told us its own address is not asked again.
        // The ARP table answers with whatever is on the far side of the nearest
        // hop - a router's address, for a machine on another network - and a
        // wrong address is worse than none: the packet goes out and nothing
        // wakes.
        let told = state.with(|s| s.trusted.contains(&device_id) && s.macs.contains_key(&device_id));
        let mac = if told {
            String::new()
        } else {
            crate::wol::mac_for(&ip).unwrap_or_default()
        };
        state.with(|s| {
            if !mac.is_empty() {
                s.macs.insert(device_id.clone(), mac.clone());
            }
            if let Some(db) = s.db.as_ref() {
                let _ = db.execute(
                    // An empty address never replaces a known one: a phone
                    // cannot read ARP, so every look it took used to blank the
                    // address a paired device had just announced.
                    //
                    // The same for the kind of machine. A peer that dialled this
                    // device first has no `os` until discovery has caught up, and
                    // writing that blank over the one on file made a paired PC
                    // look like something that cannot be woken - no Wake button,
                    // with its hardware address sitting right there.
                    "INSERT INTO device_macs (device_id, mac, name, device_name, os, seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(device_id) DO UPDATE SET
                        mac = CASE WHEN ?2 = '' THEN device_macs.mac ELSE ?2 END,
                        name = ?3, device_name = ?4,
                        os = CASE WHEN ?5 = '' THEN device_macs.os ELSE ?5 END,
                        seen_at = ?6",
                    rusqlite::params![
                        device_id,
                        mac,
                        name,
                        device_name,
                        os,
                        crate::model::now_ms() as i64
                    ],
                );
            }
        });
    }
}

/// Sleeping records that are only the shadow of a device that is here.
///
/// `rows` are (name, machine name) and `alive` says which are here. A record
/// that is not here, whose name and machine name are both filled in and match
/// (ignoring case) a record that is, is a ghost of it. Where either is empty
/// nothing is claimed, so two unnamed machines are never taken for one.
fn ghosts_of_live(rows: &[(String, String)], alive: &[bool]) -> Vec<usize> {
    let key = |r: &(String, String)| {
        let (a, b) = (r.0.trim().to_lowercase(), r.1.trim().to_lowercase());
        if a.is_empty() || b.is_empty() { None } else { Some(format!("{a}\u{1}{b}")) }
    };
    let live: std::collections::HashSet<String> = rows
        .iter()
        .zip(alive)
        .filter(|(_, here)| **here)
        .filter_map(|(r, _)| key(r))
        .collect();
    rows.iter()
        .zip(alive)
        .enumerate()
        .filter(|(_, (r, here))| !**here && key(r).is_some_and(|k| live.contains(&k)))
        .map(|(i, _)| i)
        .collect()
}

/// Which remembered devices are really one machine.
///
/// `rows` are (hardware address, last seen) and `alive` says which are here
/// right now. Rows with the same, non-empty address are one machine: the one
/// that is here wins, otherwise the most recently seen, and the rest are
/// returned to be forgotten. A row with no address is never merged with
/// anything - nothing says it is the same as another.
///
/// Returns `(keep, forget)`: a flag per row, and the indexes to delete.
fn merge_by_mac(rows: &[(String, i64)], alive: &[bool]) -> (Vec<bool>, Vec<usize>) {
    let mut keep = vec![true; rows.len()];
    let mut forget = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, (mac, _)) in rows.iter().enumerate() {
        if mac.is_empty() {
            continue;
        }
        let key = mac.to_ascii_lowercase().replace('-', ":");
        match seen.get(&key).copied() {
            None => {
                seen.insert(key, i);
            }
            Some(j) => {
                // Alive beats asleep; between equals, the newer.
                let better = |a: usize, b: usize| (alive[a], rows[a].1) > (alive[b], rows[b].1);
                let (winner, loser) = if better(i, j) { (i, j) } else { (j, i) };
                keep[loser] = false;
                forget.push(loser);
                seen.insert(key, winner);
            }
        }
    }
    (keep, forget)
}

/// Whether a magic packet has any chance of reaching this kind of machine.
///
/// A phone does not answer one. Its radio is powered down in deep sleep and
/// Android does not implement Wake-on-LAN in the first place, so the button
/// was an offer that quietly did nothing - the worst kind, because nothing
/// acknowledges a wake packet either, so there is no way to tell a phone that
/// cannot be woken from a desktop whose BIOS setting is off.
///
/// Desktops can, when it is enabled in firmware and the adapter is wired.
/// Android televisions usually can over Ethernet, and they are the other
/// device in a house anybody wants to wake from the sofa - so they are
/// offered on the name, which is the only thing that distinguishes a TV from
/// a phone on this network.
fn can_be_woken(os: &str, name: &str, device_name: &str) -> bool {
    if matches!(os, "windows" | "linux" | "macos") {
        return true;
    }
    if os == "android" {
        let haystack = format!("{device_name} {name}").to_lowercase();
        return ["tv", "television", "shield", "chromecast", "firestick", "projector"]
            .iter()
            .any(|word| {
                haystack
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|part| part == *word)
            });
    }
    false
}

/// Where to fetch a peer's screen from, once it has granted control.
///
/// The address is found the same way the library finds one - by asking every
/// address that device advertises and keeping whichever answers - because the
/// one it picked for itself is not necessarily the one that works from here.
#[tauri::command]
pub async fn control_screen_url(
    state: State<'_, AppState>,
    peer_id: String,
    token: String,
) -> Res<String> {
    let owned = (*state).clone();
    let Some((host, port)) = crate::library::reachable_address(&owned, &peer_id).await else {
        return Err("that device is not reachable".into());
    };
    Ok(format!("http://{host}:{port}/control/screen?t={token}"))
}

/// Every device this machine could try to wake, with the address to use.
#[tauri::command]
pub fn wakeable(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    remember_macs(&state);
    state.with(|s| {
        /*
         * Read back from the table, not from the peers that are here.
         *
         * The name used to be taken from the live peer, which exists only
         * while the device is awake - so a sleeping machine had no name and
         * the interface fell back to printing its hardware address. A list of
         * MAC addresses is the one thing this screen must never be: nobody
         * knows which box `9C:2D:CD:1A:44:07` is, and the name has been
         * written down on every sighting since this table existed.
         */
        let Some(db) = s.db.as_ref() else {
            return Vec::new();
        };
        let Ok(mut q) = db.prepare(
            "SELECT device_id, mac, name, device_name, os, seen_at FROM device_macs ORDER BY name, device_name",
        ) else {
            return Vec::new();
        };

        let rows = q.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3).unwrap_or_default(),
                row.get::<_, String>(4).unwrap_or_default(),
                row.get::<_, i64>(5).unwrap_or(0),
            ))
        });
        let Ok(rows) = rows else {
            return Vec::new();
        };

        // Guests were remembered by older builds; they are not any more, and the
        // ones already written down are dropped here.
        let rows: Vec<(String, String, String, String, String, i64)> =
            rows.flatten().filter(|r| r.4 != "unknown").collect();
        // The same machine under two ids (a reinstall, or a profile that was
        // reset) has the same hardware address: one of them is here, or newer,
        // and the other is only a ghost of it that shows as "not here right now"
        // beside the real one.
        let alive: Vec<bool> = rows
            .iter()
            .map(|r| s.peers.values().any(|p| p.device_id == r.0))
            .collect();
        let (mut keep, mut forgotten) = merge_by_mac(
            &rows.iter().map(|r| (r.1.clone(), r.5)).collect::<Vec<_>>(),
            &alive,
        );
        // A device whose address was never learned (a phone cannot read ARP) can
        // still be recognised: the same name on the same kind of machine as one
        // that is here now is that machine, remembered under an id it no longer
        // uses. Only ever the sleeping copy is dropped.
        let ghosts = ghosts_of_live(
            &rows.iter().map(|r| (r.2.clone(), r.3.clone())).collect::<Vec<_>>(),
            &alive,
        );
        for i in ghosts {
            if keep[i] {
                keep[i] = false;
                forgotten.push(i);
            }
        }
        if let Some(db) = s.db.as_ref() {
            for i in forgotten {
                let _ = db.execute("DELETE FROM device_macs WHERE device_id = ?1", [&rows[i].0]);
            }
            let _ = db.execute("DELETE FROM device_macs WHERE os = 'unknown'", []);
        }

        let mut out: Vec<serde_json::Value> = Vec::new();
        for (index, row) in rows.into_iter().enumerate() {
            if !keep[index] {
                continue;
            }
            let (device_id, mac, name, device_name, os, _seen) = row;
            let peer = s.peers.values().find(|p| p.device_id == device_id);

            // A peer that is here is the better source: it may have been
            // renamed since it was last written down.
            let name = peer.map(|p| p.name.clone()).filter(|n| !n.is_empty()).unwrap_or(name);
            let device_name = peer
                .map(|p| p.device_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or(device_name);
            let os = peer.map(|p| p.os.clone()).filter(|o| !o.is_empty()).unwrap_or(os);

            out.push(serde_json::json!({
                "deviceId": device_id,
                "mac": mac,
                "name": name,
                "deviceName": device_name,
                "os": os,
                "online": peer.is_some(),
                // Paired: this device holds our address because it was told it,
                // not because an ARP table happened to have it.
                "paired": s.trusted.contains(&device_id),
                // No address on file - most often a phone asking about a
                // device it never got to ARP-resolve - means no packet can
                // be sent, whatever kind of machine this is.
                "wakeable": !mac.is_empty() && can_be_woken(&os, &name, &device_name),
            }));
        }
        out
    })
}

/// How this machine is set up to be woken, for the Network screen.
///
/// Runs PowerShell, so off the thread that draws the window.
#[tauri::command]
pub async fn wake_status(state: State<'_, AppState>) -> Res<crate::wol::WakeStatus> {
    let (interfaces, shared) = state.with(|s| {
        let shared = s
            .trusted
            .iter()
            .filter(|id| s.peers.values().any(|p| &p.device_id == *id))
            .count();
        (s.net.interfaces.clone(), shared)
    });
    let mut status = tauri::async_runtime::spawn_blocking(move || crate::wol::status(&interfaces))
        .await
        .map_err(|e| e.to_string())?;
    status.shared_with = shared;
    Ok(status)
}

/// Turns on what this machine needs to be woken, then reports how it stands.
///
/// Windows shows its own approval prompt; this app never holds administrator
/// rights. A declined prompt is an error the screen shows, not a silent no-op.
#[tauri::command]
pub async fn wake_enable(state: State<'_, AppState>) -> Res<crate::wol::WakeStatus> {
    let interfaces = state.with(|s| s.net.interfaces.clone());
    let again = interfaces.clone();
    tauri::async_runtime::spawn_blocking(move || crate::wol::enable(&interfaces))
        .await
        .map_err(|e| e.to_string())??;
    let mut status = tauri::async_runtime::spawn_blocking(move || crate::wol::status(&again))
        .await
        .map_err(|e| e.to_string())?;
    status.shared_with = 0;
    Ok(status)
}

/// Tells one paired device what to wake this machine by.
///
/// Only a paired device: a magic packet cannot be authenticated, so whoever
/// holds the address can wake the machine, and pairing is the one decision the
/// owner has made about who that should be. Trust is read again at the moment
/// of sending, because looking the address up takes a moment and the pairing
/// may have been removed in it.
pub(crate) fn announce_wake_address(state: &AppState, peer_id: &str) {
    if !state.with(|s| s.trusted.contains(peer_id)) {
        return;
    }
    let state = state.clone();
    let peer_id = peer_id.to_string();
    std::thread::spawn(move || {
        let interfaces = state.with(|s| s.net.interfaces.clone());
        let addresses = crate::wol::own_addresses_cached(&interfaces);
        if addresses.is_empty() {
            return;
        }
        let (links, me, name, still) = state.with(|s| {
            (
                s.links.clone(),
                s.device_id.clone(),
                s.instance.clone(),
                s.trusted.contains(&peer_id),
            )
        });
        if !still {
            return;
        }
        links.send(
            &peer_id,
            &Envelope {
                v: 1,
                from: me,
                kind: "wakeinfo".into(),
                payload: serde_json::json!({ "addresses": addresses, "name": name }),
            },
        );
    });
}

/// The same, to every paired device that is linked right now - for when this
/// machine's own networks change.
pub(crate) fn announce_wake_address_to_paired(state: &AppState) {
    let ids: Vec<String> = state.with(|s| {
        s.trusted
            .iter()
            .filter(|id| s.peers.values().any(|p| &p.device_id == *id))
            .cloned()
            .collect()
    });
    for id in ids {
        announce_wake_address(state, &id);
    }
}

/// Keeps the address a paired device announced.
///
/// Refused unless the sender is paired *here* too. Pairing is mutual, so a
/// device we have not paired with has no business choosing what we would send
/// a wake packet to. Returns whether anything was kept.
pub(crate) fn learn_wake_address(state: &AppState, from: &str, payload: &serde_json::Value) -> bool {
    if !state.with(|s| s.trusted.contains(from)) {
        return false;
    }
    let announced: Vec<crate::wol::OwnAddress> = payload
        .get("addresses")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let mine = state.with(|s| s.net.interfaces.clone());
    let Some(mac) = crate::wol::choose_address(&announced, &mine) else {
        return false;
    };
    let said_name = payload.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();

    state.with(|s| {
        let (name, device_name, os) = s
            .peers
            .values()
            .find(|p| p.device_id == from)
            .map(|p| (p.name.clone(), p.device_name.clone(), p.os.clone()))
            .unwrap_or((said_name.clone(), said_name.clone(), String::new()));
        s.macs.insert(from.to_string(), mac.clone());
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO device_macs (device_id, mac, name, device_name, os, seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(device_id) DO UPDATE SET mac = ?2, seen_at = ?6",
                rusqlite::params![from, mac, name, device_name, os, crate::model::now_ms() as i64],
            );
        }
    });
    true
}

#[cfg(test)]
mod wake_announce_tests {
    use super::*;

    fn payload() -> serde_json::Value {
        serde_json::json!({
            "name": "MIKAEL",
            "addresses": [{ "mac": "74:56:3c:8d:cf:30", "ip": "192.168.100.117", "kind": "ethernet" }],
        })
    }

    fn me() -> AppState {
        let state = AppState::new();
        state.with(|s| {
            s.net.interfaces = vec![crate::model::Interface {
                name: "wlan0".into(),
                ip: "192.168.100.147".into(),
                kind: "wifi".into(),
                mask: "255.255.255.0".into(),
                cidr: "192.168.100.0/24".into(),
            }];
        });
        state
    }

    #[test]
    fn an_address_from_a_device_that_is_not_paired_is_ignored() {
        let state = me();
        assert!(!learn_wake_address(&state, "stranger", &payload()));
        assert!(state.with(|s| s.macs.is_empty()));
    }

    #[test]
    fn an_address_from_a_paired_device_is_kept() {
        let state = me();
        state.with(|s| {
            s.trusted.insert("pc".into());
        });
        assert!(learn_wake_address(&state, "pc", &payload()));
        assert_eq!(
            state.with(|s| s.macs.get("pc").cloned()),
            Some("74:56:3c:8d:cf:30".to_string()),
        );
    }

    fn with_db() -> AppState {
        let state = me();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        state.with(|s| s.db = Some(conn));
        state
    }

    fn os_on_file(state: &AppState, id: &str) -> String {
        state.with(|s| {
            s.db.as_ref()
                .unwrap()
                .query_row("SELECT os FROM device_macs WHERE device_id = ?1", [id], |r| r.get(0))
                .unwrap()
        })
    }

    fn peer(id: &str, os: &str) -> crate::model::Peer {
        crate::model::Peer {
            id: id.into(),
            device_id: id.into(),
            name: "MIKAEL".into(),
            device_name: "MIKAEL-PC".into(),
            color: String::new(),
            emoji: String::new(),
            os: os.into(),
            ip: "192.168.100.67".into(),
            addresses: vec!["192.168.100.67".into()],
            local_address: String::new(),
            port: 7979,
            layer: crate::model::ConnLayer::Direct,
            latency_ms: -1.0,
            loss_pct: 0.0,
            status: crate::model::PeerStatus::Available,
            status_message: None,
            last_seen: 0,
            trusted: true,
            scope: crate::model::PeerScope::Local,
            initiated_by: crate::model::Initiator::Them,
            host_only: false,
            form: String::new(),
        }
    }

    /// A paired PC dialled this phone before discovery had seen it, so the peer
    /// was made from the handshake with no `os`. Seeing it again, still with
    /// none, must not wipe the "windows" that was written when discovery had.
    #[test]
    fn a_known_kind_of_machine_is_not_blanked_by_a_peer_that_does_not_say() {
        let state = with_db();
        state.with(|s| s.peers.insert("pc".into(), peer("pc", "windows")));
        remember_macs(&state);
        assert_eq!(os_on_file(&state, "pc"), "windows");

        state.with(|s| s.peers.get_mut("pc").unwrap().os = String::new());
        remember_macs(&state);
        assert_eq!(os_on_file(&state, "pc"), "windows", "a blank os replaced a known one");

        // A real change is still taken.
        state.with(|s| s.peers.get_mut("pc").unwrap().os = "linux".into());
        remember_macs(&state);
        assert_eq!(os_on_file(&state, "pc"), "linux");
    }

    #[test]
    fn nonsense_from_a_paired_device_keeps_nothing() {
        let state = me();
        state.with(|s| {
            s.trusted.insert("pc".into());
        });
        let junk = serde_json::json!({ "addresses": [{ "mac": "zz", "ip": "192.168.100.2", "kind": "ethernet" }] });
        assert!(!learn_wake_address(&state, "pc", &junk));
        assert!(!learn_wake_address(&state, "pc", &serde_json::json!({})));
        assert!(state.with(|s| s.macs.is_empty()));
    }
}

/// Applies input that arrived from the device holding control.
///
/// The gate is the first line and there is no other way in. Everything above
/// this - the prompt, the whitelist, the banner - is how the grant is decided;
/// this is the single place that acts on it, so there is exactly one thing to
/// read to know whether input can reach the machine.
#[cfg(target_os = "windows")]
pub fn control_apply(state: &AppState, from: &str, events: Vec<crate::input::RemoteEvent>) {
    if !state.with(|s| s.control.allows(from)) {
        return;
    }
    state.with(|s| {
        if s.injector.is_none() {
            s.injector = crate::input::Injector::new().ok();
        }
        if let Some(injector) = s.injector.as_mut() {
            for event in &events {
                // One bad event in a batch must not discard the rest: a
                // refused key should not swallow the release that follows it.
                let _ = injector.apply(event);
            }
        }
    });
}

/// Whether this machine hands over its screen without showing the picker.
#[tauri::command]
pub fn autoshare_get() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::autoshare::is_enabled()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Turns that on or off.
///
/// Takes effect at the next launch, because a browser's switches are fixed
/// when the browser starts. Said plainly where it is offered rather than left
/// to be discovered.
#[tauri::command]
pub fn autoshare_set(_on: bool) -> Res<()> {
    #[cfg(target_os = "windows")]
    {
        crate::autoshare::set_enabled(_on)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("only Windows can share a screen".into())
    }
}

/* --------------------------------------------------------- joining a network */

/// The networks this machine knows, the one it is on, and the one it rejoins.
#[tauri::command]
pub fn wifi_status(_app: AppHandle) -> serde_json::Value {
    #[cfg(desktop)]
    {
        let chosen = _app
            .path()
            .app_data_dir()
            .ok()
            .and_then(|dir| crate::wifi::preference(&dir));
        return serde_json::json!({
            "supported": crate::wifi::supported(),
            "current": crate::wifi::current(),
            "saved": crate::wifi::saved(),
            "chosen": chosen,
        });
    }
    #[cfg(not(desktop))]
    {
        // Android decides this itself: an app may suggest a network and the
        // person chooses. Saying so is better than an empty list that looks
        // like a machine which has never joined anything.
        serde_json::json!({
            "supported": false,
            "current": serde_json::Value::Null,
            "saved": Vec::<String>::new(),
            "chosen": serde_json::Value::Null,
        })
    }
}

/// Chooses the network to rejoin at startup, or `None` to stop doing it.
///
/// Refused unless this machine has already saved that network, because
/// LANTern has no password to offer and is never going to ask for one.
#[tauri::command]
pub fn wifi_set_startup(_app: AppHandle, _ssid: Option<String>) -> Res<()> {
    #[cfg(desktop)]
    {
        let dir = _app.path().app_data_dir().map_err(|e| e.to_string())?;
        crate::wifi::set_preference(&dir, _ssid.as_deref())
    }
    #[cfg(not(desktop))]
    {
        Err("this platform does not let an app choose the network".into())
    }
}

/// Joins a saved network now, without waiting for the next start.
#[tauri::command]
pub fn wifi_connect(_ssid: String) -> Res<()> {
    #[cfg(desktop)]
    {
        crate::wifi::connect(&_ssid)
    }
    #[cfg(not(desktop))]
    {
        Err("this platform does not let an app choose the network".into())
    }
}

/* ------------------------------------------------ sending a file from a phone */

/// Turns something a picker returned into a file this device can send.
///
/// Desktop pickers hand back a real path and there is nothing to do. Android's
/// hands back a `content://` URI, which names a file belonging to another
/// application and cannot be opened by path — and the sender's HTTP server
/// opens files by path. Without this a phone could pick files and then be told
/// there was nothing to send, which is exactly what it did.
///
/// Nothing is copied. The first attempt at this read the whole file into
/// memory and wrote it out again, which answers the question "what if the file
/// is bigger than the free space?" with "the app is killed before it finds
/// out" — the read happened first, and the size check after it, so the limit
/// prevented nothing.
///
/// What happens instead: Android hands over a file descriptor for the URI, and
/// on Linux an open descriptor is addressable as a path, `/proc/self/fd/N`.
/// So the existing server opens that and streams it exactly as it would any
/// other file. No copy, no second copy of the file on a phone that had no room
/// for one, no ceiling on the size, and the length is known from the
/// descriptor without reading a byte.
///
/// The descriptor has to stay open for as long as the offer does, which is why
/// the file is parked in state rather than dropped here.
#[tauri::command]
pub async fn files_stage(
    app: AppHandle,
    state: State<'_, AppState>,
    source: String,
) -> Res<serde_json::Value> {
    // A real path costs nothing, and is the desktop case.
    let direct = std::path::Path::new(&source);
    if direct.is_file() {
        let size = std::fs::metadata(direct).map(|m| m.len()).unwrap_or(0);
        return Ok(serde_json::json!({
            "path": source,
            "name": direct.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
            "size": size,
        }));
    }

    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        use tauri_plugin_fs::{FsExt, OpenOptions};

        let target: tauri_plugin_fs::FilePath = source
            .parse()
            .map_err(|_| format!("{source} is not a file this device can read"))?;

        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = app
            .fs()
            .open(target, opts)
            .map_err(|e| format!("could not open that file: {e}"))?;

        let meta = file
            .metadata()
            .map_err(|e| format!("could not measure that file: {e}"))?;

        // A provider is allowed to hand back a pipe rather than a file, and a
        // pipe cannot be seeked - which the transfer server needs for resuming
        // and for range requests. Refusing plainly beats a transfer that
        // half-works.
        if !meta.is_file() {
            return Err(
                "that file is being streamed by another app and cannot be sent directly. \
                 Save it to the phone first."
                    .into(),
            );
        }

        // A key rather than a path. It looks like one so that everything
        // downstream can go on passing a PathBuf around, but nothing ever
        // opens it: `/proc/self/fd/N` re-opens the file it points at, through
        // permissions this application does not have, which is why a file
        // picked on a phone arrived called "443" and then failed. The open
        // descriptor beside it is what actually gets read.
        let key = std::path::PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        let size = meta.len();
        // Ask the provider first; the URI only knows a name when the provider
        // happened to put one in it, and the Downloads and Media providers do
        // not - those files went out called "file".
        let name = crate::apkinstall::with_activity(|env, class| {
            let arg = env.new_string(&source).ok()?;
            let out = env
                .call_static_method(
                    class,
                    "displayName",
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[jni::objects::JValue::Object(&arg)],
                )
                .ok()?
                .l()
                .ok()?;
            if out.is_null() {
                return None;
            }
            let text: String = env.get_string(&jni::objects::JString::from(out)).ok()?.into();
            crate::transfers::clean_display_name(&text)
        })
        .flatten()
        .unwrap_or_else(|| crate::transfers::name_from_uri(&source));

        state.with(|s| {
            s.staged.insert(
                key.clone(),
                crate::transfers::Staged {
                    file: std::sync::Arc::new(file),
                    name: name.clone(),
                },
            )
        });

        return Ok(serde_json::json!({
            "path": key.to_string_lossy(),
            "name": name,
            "size": size,
        }));
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = (&app, &state);
        Err(format!("{source} is not a file"))
    }
}

/// Closes the descriptors held open for sending.
///
/// Called when the send dialog is dismissed. Each one is a file handle against
/// another application's file, and a phone that picked a hundred things and
/// sent none should not still be holding them.
#[tauri::command]
pub fn files_clear_outbox(state: State<'_, AppState>) -> Res<()> {
    state.with(|s| s.staged.clear());
    Ok(())
}

/* ---------------------------------------------------------- age restriction */

/// What each device is allowed to watch, and the household default.
#[tauri::command]
pub fn ratings_status(state: State<'_, AppState>) -> serde_json::Value {
    state.with(|s| {
        let devices: Vec<serde_json::Value> = s
            .device_ages
            .iter()
            .map(|(device_id, age)| {
                let name = s
                    .peers
                    .values()
                    .find(|p| &p.device_id == device_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                serde_json::json!({ "deviceId": device_id, "name": name, "maxAge": age })
            })
            .collect();

        let default_age = s
            .db
            .as_ref()
            .and_then(|db| {
                db.query_row(
                    "SELECT value FROM preferences WHERE key = 'default_max_age'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(crate::rating::DEFAULT_MAX_AGE);

        serde_json::json!({
            "devices": devices,
            "defaultAge": default_age,
            "overrides": s.title_ages.len(),
        })
    })
}

/// Sets how old a device is allowed to be.
///
/// Only ever called on the machine holding the files. A device cannot raise
/// its own allowance because it never asks — it presents a key, and the
/// answer to what that key may see is decided here.
#[tauri::command]
pub fn ratings_set_device(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    max_age: u8,
) -> Res<()> {
    ratings_set_device_apply(&app, &state, device_id, max_age)
}

/// The body of `ratings_set_device`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn ratings_set_device_apply(app: &AppHandle, state: &AppState, device_id: String, max_age: u8) -> Res<()> {
    state.with(|s| {
        s.device_ages.insert(device_id.clone(), max_age);
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO device_ages (device_id, max_age) VALUES (?1, ?2)
                 ON CONFLICT(device_id) DO UPDATE SET max_age = ?2",
                rusqlite::params![device_id, max_age as i64],
            );
        }
    });
    // The library a peer sees depends on this, so it is rebuilt rather than
    // left until something else happens to ask.
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

/// The age allowed to a device nobody has set.
#[tauri::command]
pub fn ratings_set_default(app: AppHandle, state: State<'_, AppState>, max_age: u8) -> Res<()> {
    ratings_set_default_apply(&app, &state, max_age)
}

/// The body of `ratings_set_default`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn ratings_set_default_apply(app: &AppHandle, state: &AppState, max_age: u8) -> Res<()> {
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES ('default_max_age', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![max_age.to_string()],
            );
        }
    });
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

/// Makes a published folder unlisted, for named devices only.
///
/// Unlisted is the highest tier of restriction: everyone is refused unless
/// named, and nothing else lifts it - not being vouched for, not being allowed
/// every rating. Those say what a device may watch; this says whether the
/// folder exists for them at all.
///
/// The flag is kept apart from the list because they are separate facts. An
/// unlisted folder with nobody named shows nobody, and reading an empty list
/// as "no restriction" would turn the strictest setting into the loosest at
/// exactly the moment it was switched on.
///
/// Unlisted rather than refused: the folder is absent from the index and from
/// what peers are told this device publishes, and asking for it by name gets
/// the same answer as asking for something that was never there. A folder that
/// announced itself and then said no would tell everyone it exists, which is
/// most of what anybody wanted to keep back.
#[tauri::command]
pub fn host_set_audience(
    app: AppHandle,
    state: State<'_, AppState>,
    share_id: String,
    unlisted: bool,
    device_ids: Vec<String>,
) -> Res<()> {
    host_set_audience_apply(&app, &state, share_id, unlisted, device_ids)
}

/// The body of `host_set_audience`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn host_set_audience_apply(app: &AppHandle, state: &AppState, share_id: String, unlisted: bool, device_ids: Vec<String>) -> Res<()> {
    shares::save_audience(&state, &share_id, &device_ids);
    let updated = state.with(|s| {
        let share = s.shares.iter_mut().find(|sh| sh.id == share_id).map(|share| {
            share.unlisted = unlisted;
            share.audience = device_ids.clone();
            share.clone()
        });
        share
    });
    if let Some(share) = updated.as_ref() {
        shares::save(&state, share);
    }
    let all = state.with(|s| s.shares.clone());
    let _ = app.emit("host:changed", &all);
    // What a peer is shown depends on this, so their view is rebuilt rather
    // than left until something else happens to ask.
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

/// Lets one device past the rating, for one title or for a while.
///
/// The alternative is raising that device's allowance, which is a standing
/// change made to answer a question about a single evening - and nobody ever
/// puts it back. This leaves the limit alone and records the exception, which
/// is what "yes, just this once" actually is.
///
/// `stream_path` of `*` covers everything. `minutes` of `None` never lapses,
/// which is what approving one title means once it is given: the film does not
/// stop being approved halfway through.
#[tauri::command]
pub fn ratings_approve(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    stream_path: String,
    minutes: Option<u32>,
) -> Res<()> {
    ratings_approve_apply(&app, &state, device_id, stream_path, minutes)
}

/// The body of `ratings_approve`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn ratings_approve_apply(app: &AppHandle, state: &AppState, device_id: String, stream_path: String, minutes: Option<u32>) -> Res<()> {
    let expires = match minutes {
        Some(m) => crate::model::now_ms() + (m as u64) * 60_000,
        None => crate::rating::NEVER_EXPIRES,
    };
    state.with(|s| {
        s.approvals
            .insert((device_id.clone(), stream_path.clone()), expires);
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO approvals (device_id, stream_path, expires_at, granted_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(device_id, stream_path) DO UPDATE SET expires_at = ?3, granted_at = ?4",
                rusqlite::params![
                    device_id,
                    stream_path,
                    expires as i64,
                    crate::model::now_ms() as i64
                ],
            );
        }
    });
    // What that device is shown depends on this, so their library is rebuilt
    // rather than left looking locked until something else asks.
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

/// Takes an approval back.
#[tauri::command]
pub fn ratings_revoke(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    stream_path: String,
) -> Res<()> {
    ratings_revoke_apply(&app, &state, device_id, stream_path)
}

/// The body of `ratings_revoke`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn ratings_revoke_apply(app: &AppHandle, state: &AppState, device_id: String, stream_path: String) -> Res<()> {
    state.with(|s| {
        s.approvals.remove(&(device_id.clone(), stream_path.clone()));
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "DELETE FROM approvals WHERE device_id = ?1 AND stream_path = ?2",
                rusqlite::params![device_id, stream_path],
            );
        }
    });
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

/// Every approval still standing, for the list that can take them back.
///
/// Lapsed ones are dropped as they are read rather than listed greyed out: an
/// approval that has run out is not a thing anybody needs to act on, and a
/// list full of them is a list nobody reads.
#[tauri::command]
pub fn ratings_approvals(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    let now = crate::model::now_ms();
    state.with(|s| {
        let mut out: Vec<serde_json::Value> = s
            .approvals
            .iter()
            .filter(|(_, &expires)| expires == crate::rating::NEVER_EXPIRES || expires > now)
            .map(|((device_id, stream_path), &expires)| {
                let name = s
                    .peers
                    .values()
                    .find(|p| &p.device_id == device_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                // The title as anybody would say it, rather than the path it
                // is stored against.
                let title = s
                    .media
                    .iter()
                    .find(|m| m.get("streamPath").and_then(|v| v.as_str()) == Some(stream_path))
                    .and_then(|m| m.get("title").and_then(|v| v.as_str()))
                    .unwrap_or_default()
                    .to_string();
                serde_json::json!({
                    "deviceId": device_id,
                    "name": name,
                    "streamPath": stream_path,
                    "title": title,
                    "expiresAt": expires,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a["name"].as_str().unwrap_or_default().cmp(b["name"].as_str().unwrap_or_default())
        });
        out
    })
}

/// Rates many titles at once.
///
/// A series is the unit anybody actually thinks in. Rating a show one episode
/// at a time is thirty-four decisions to express one, and the thirty-fourth is
/// the one that gets forgotten - which leaves a season with a hole in it that
/// looks exactly like a rating that did not save.
///
/// One write, one rebuild, whatever the size of the selection.
#[tauri::command]
pub fn ratings_set_titles(
    app: AppHandle,
    state: State<'_, AppState>,
    stream_paths: Vec<String>,
    min_age: Option<u8>,
) -> Res<usize> {
    ratings_set_titles_apply(&app, &state, stream_paths, min_age)
}

/// The body of `ratings_set_titles`, over the state alone, so the owner key can make the same change on
/// this machine's behalf (admin.rs) without a second copy of it to drift.
pub(crate) fn ratings_set_titles_apply(app: &AppHandle, state: &AppState, stream_paths: Vec<String>, min_age: Option<u8>) -> Res<usize> {
    let count = state.with(|s| {
        for path in &stream_paths {
            match min_age {
                Some(age) => {
                    s.title_ages.insert(path.clone(), age);
                    if let Some(db) = s.db.as_ref() {
                        let _ = db.execute(
                            "INSERT INTO title_ages (stream_path, min_age) VALUES (?1, ?2)
                             ON CONFLICT(stream_path) DO UPDATE SET min_age = ?2",
                            rusqlite::params![path, age as i64],
                        );
                    }
                }
                None => {
                    s.title_ages.remove(path);
                    if let Some(db) = s.db.as_ref() {
                        let _ = db.execute(
                            "DELETE FROM title_ages WHERE stream_path = ?1",
                            rusqlite::params![path],
                        );
                    }
                }
            }
        }
        stream_paths.len()
    });
    crate::library::spawn_refresh(&app, &state);
    Ok(count)
}

/// Sets a title's rating by hand, which always beats the guess.
///
/// `min_age` of `None` clears it, so a wrong correction can be undone rather
/// than only replaced.
#[tauri::command]
pub fn ratings_set_title(
    app: AppHandle,
    state: State<'_, AppState>,
    stream_path: String,
    min_age: Option<u8>,
) -> Res<()> {
    state.with(|s| {
        match min_age {
            Some(age) => {
                s.title_ages.insert(stream_path.clone(), age);
                if let Some(db) = s.db.as_ref() {
                    let _ = db.execute(
                        "INSERT INTO title_ages (stream_path, min_age) VALUES (?1, ?2)
                         ON CONFLICT(stream_path) DO UPDATE SET min_age = ?2",
                        rusqlite::params![stream_path, age as i64],
                    );
                }
            }
            None => {
                s.title_ages.remove(&stream_path);
                if let Some(db) = s.db.as_ref() {
                    let _ = db.execute(
                        "DELETE FROM title_ages WHERE stream_path = ?1",
                        rusqlite::params![stream_path],
                    );
                }
            }
        }
    });
    crate::library::spawn_refresh(&app, &state);
    Ok(())
}

#[cfg(test)]
mod companion_tests {
    use super::*;

    #[test]
    fn unlinking_a_companion_also_takes_away_its_standing_control() {
        let state = AppState::default();

        set_companion(&state, "phone", true);
        state.with(|s| s.control.remember("phone"));
        assert!(state.with(|s| s.companions.contains("phone")));
        assert!(state.with(|s| s.control.is_remembered("phone")));

        // "Not mine any more" must not leave a device that can still drive
        // the mouse without being asked.
        set_companion(&state, "phone", false);
        assert!(!state.with(|s| s.companions.contains("phone")));
        assert!(!state.with(|s| s.control.is_remembered("phone")));
    }

    #[test]
    fn a_companion_is_never_a_side_effect_of_trust() {
        let state = AppState::default();
        set_trusted(&state, "stranger", true);
        assert!(state.with(|s| s.trusted.contains("stranger")));
        assert!(!state.with(|s| s.companions.contains("stranger")));
    }
}

#[cfg(test)]
mod lan_installer_tests {
    use super::is_lan_installer;

    fn ok(url: &str) -> bool {
        is_lan_installer(&reqwest::Url::parse(url).unwrap())
    }

    #[test]
    fn a_device_in_the_house_offering_a_file_is_fine() {
        assert!(ok("http://192.168.100.117:7981/get/LANTV-1.3.4.apk"));
        assert!(ok("http://10.0.0.5:7981/get/LANTern-1.3.4-phone.apk"));
    }

    #[test]
    fn anything_else_is_refused() {
        // Not the internet, not a name, not https, not another path.
        assert!(!ok("http://8.8.8.8:7981/get/LANTV-1.3.4.apk"));
        assert!(!ok("http://example.com/get/LANTV-1.3.4.apk"));
        assert!(!ok("https://192.168.100.117:7981/get/LANTV-1.3.4.apk"));
        assert!(!ok("http://192.168.100.117:7981/media/film.mkv"));
        assert!(!ok("http://192.168.100.117:7981/get/../secret.apk"));
        assert!(!ok("http://192.168.100.117:7981/get/a/b.apk"));
        assert!(!ok("http://192.168.100.117:7981/get/"));
    }
}

#[cfg(test)]
mod same_machine_tests {
    use super::merge_by_mac;

    fn rows(list: &[(&str, i64)]) -> Vec<(String, i64)> {
        list.iter().map(|(m, t)| (m.to_string(), *t)).collect()
    }

    #[test]
    fn two_ids_with_one_address_become_one_and_the_live_one_stays() {
        // The old id (asleep, seen longer ago) and the new one (here now).
        let r = rows(&[("aa:bb:cc:dd:ee:01", 100), ("AA-BB-CC-DD-EE-01", 900)]);
        let (keep, forget) = merge_by_mac(&r, &[false, true]);
        assert_eq!(keep, vec![false, true]);
        assert_eq!(forget, vec![0]);
    }

    #[test]
    fn neither_here_the_newer_stays() {
        let r = rows(&[("aa:bb:cc:dd:ee:01", 900), ("aa:bb:cc:dd:ee:01", 100)]);
        let (keep, _) = merge_by_mac(&r, &[false, false]);
        assert_eq!(keep, vec![true, false]);
    }

    #[test]
    fn different_addresses_and_missing_addresses_are_left_alone() {
        let r = rows(&[("aa:bb:cc:dd:ee:01", 1), ("aa:bb:cc:dd:ee:02", 2), ("", 3), ("", 4)]);
        let (keep, forget) = merge_by_mac(&r, &[true, true, false, false]);
        assert_eq!(keep, vec![true, true, true, true]);
        assert!(forget.is_empty());
    }

    #[test]
    fn three_of_one_machine_leave_exactly_one() {
        let r = rows(&[("aa:bb:cc:dd:ee:01", 5), ("aa:bb:cc:dd:ee:01", 9), ("aa:bb:cc:dd:ee:01", 7)]);
        let (keep, forget) = merge_by_mac(&r, &[false, false, false]);
        assert_eq!(keep.iter().filter(|k| **k).count(), 1);
        assert_eq!(forget.len(), 2);
        assert!(keep[1], "the most recently seen is kept");
    }
}

#[cfg(test)]
mod ghost_tests {
    use super::ghosts_of_live;

    fn rows(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn a_sleeping_copy_of_a_device_that_is_here_is_a_ghost() {
        // The Pixel, remembered twice: once under the id it has now, once under an old one.
        let r = rows(&[("Mikael", "Pixel 9a"), ("MIKAEL", "pixel 9a")]);
        assert_eq!(ghosts_of_live(&r, &[true, false]), vec![1]);
        assert_eq!(ghosts_of_live(&r, &[false, true]), vec![0]);
    }

    #[test]
    fn two_that_are_both_asleep_or_both_here_are_left_alone() {
        let r = rows(&[("Mikael", "Pixel 9a"), ("Mikael", "Pixel 9a")]);
        assert!(ghosts_of_live(&r, &[false, false]).is_empty());
        assert!(ghosts_of_live(&r, &[true, true]).is_empty());
    }

    #[test]
    fn a_different_machine_or_an_unnamed_one_is_not_claimed() {
        let r = rows(&[("Mikael", "MIKAEL-PC"), ("Mikael", "Pixel 9a"), ("", ""), ("", "")]);
        assert!(ghosts_of_live(&r, &[true, false, true, false]).is_empty());
    }
}
