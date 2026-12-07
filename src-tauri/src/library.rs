//! The shared library: everything published by every device on the network.
//!
//! Each device already serves a manifest of its media shares over HTTP. What
//! was missing was anyone reading them — so Theatre only ever showed titles
//! from the machine you were sitting at, and a phone that publishes nothing
//! showed an empty screen no matter how much its peers were sharing.
//!
//! Peers are polled over plain HTTP rather than pushed over the signalling
//! link. A library can run to thousands of entries, the HTTP server is already
//! there and already handles range requests for the video itself, and keeping
//! the link free of bulk keeps chat and calls responsive.

use std::time::Duration;

use tauri::{AppHandle, Emitter};

use crate::state::AppState;

/// How long to wait on a peer before giving up on its library.
const TIMEOUT: Duration = Duration::from_secs(4);

/// A minimal HTTP GET returning the response body.
///
/// LANTern has no HTTP client dependency and does not want one for this: the
/// requests are two fixed paths against a server we wrote, on a LAN, with no
/// redirects, no TLS and no authentication. `reqwest` would add a megabyte of
/// binary and a TLS stack to fetch a JSON file from the machine next door.
pub(crate) async fn get(host: &str, port: u16, path: &str) -> std::io::Result<String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let stream = tokio::time::timeout(
        TIMEOUT,
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"))??;

    let mut stream = stream;
    stream
        .write_all(
            format!("GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;

    let mut reader = BufReader::new(stream);

    let mut status = String::new();
    reader.read_line(&mut status).await?;
    if !status.contains(" 200") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("peer answered: {}", status.trim()),
        ));
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await? == 0 || header.trim().is_empty() {
            break;
        }
    }

    let mut body = String::new();
    tokio::time::timeout(TIMEOUT, reader.read_to_string(&mut body))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "read timed out"))??;
    Ok(body)
}

/// Reads one peer's published media and returns it as library entries.
///
/// Entries are stamped with the peer's id and an absolute stream URL pointing
/// back at that peer, so playing one streams from the device holding the file
/// rather than copying it first.
/// The first address a peer answers on, and the port to use with it.
///
/// A device with several network interfaces advertises several addresses and
/// only some of them are routable from here, so every caller that wants to
/// talk to a peer has to find the working one. This is that search, in one
/// place.
pub async fn reachable_address(state: &AppState, peer_id: &str) -> Option<(String, u16)> {
    // `state.with` hands back whatever the closure returns, so the Option is
    // unwrapped outside it rather than with `?` inside.
    let found: Option<(Vec<String>, u16)> = state.with(|s| {
        let default_port = s.net.host_port;
        s.peers
            .values()
            .find(|p| p.id == peer_id || p.device_id == peer_id)
            .map(|p| {
                let mut addresses = p.addresses.clone();
                if !p.ip.is_empty() && !addresses.contains(&p.ip) {
                    addresses.insert(0, p.ip.clone());
                }
                (addresses, default_port)
            })
    });
    let (addresses, port) = found?;
    let address = first_to_answer(addresses, port).await?;
    Some((address, port))
}

/// The first of several addresses to answer, asked all at once.
///
/// Serially was the obvious way and it was wrong on a real network. An address
/// that is merely unroutable does not refuse a connection — it swallows it, and
/// the attempt sits there for the full timeout. Asking one at a time therefore
/// costs four seconds every time the dead address happens to come first, and
/// mDNS hands them over in no particular order, so it was four seconds
/// roughly half the time and instant the other half. Intermittent slowness
/// with no pattern is close to unreportable.
///
/// Asked together, a dead address costs nothing at all: the live one answers
/// in milliseconds and the rest are dropped mid-flight.
async fn first_to_answer(addresses: Vec<String>, port: u16) -> Option<String> {
    let mut probes = tokio::task::JoinSet::new();
    for address in addresses {
        probes.spawn(async move {
            get(&address, port, "/shares.json").await.ok().map(|_| address)
        });
    }

    // A tailnet address that answers first is held for a moment in case a network
    // one is about to: both reach the same server, but the tailnet one goes through
    // a tunnel to a machine that may be a switch away. A quarter of a second is
    // longer than any LAN answer and shorter than anyone notices.
    let mut tunnel: Option<String> = None;
    loop {
        let next = match &tunnel {
            None => probes.join_next().await,
            Some(_) => match tokio::time::timeout(std::time::Duration::from_millis(250), probes.join_next()).await {
                Ok(next) => next,
                Err(_) => break,
            },
        };
        let Some(finished) = next else { break };
        if let Ok(Some(address)) = finished {
            if crate::signaling::is_tailnet_address(&address) {
                tunnel.get_or_insert(address);
                continue;
            }
            // Nothing the others could say now matters.
            probes.abort_all();
            return Some(address);
        }
    }
    probes.abort_all();
    tunnel
}

/// Everything a peer is publishing, media and plain folders alike.
///
/// `fetch_peer` deliberately keeps only media shares, because Theatre is a
/// library of titles. This is the other half: the folders somebody published
/// to hand files around, which until now could only be opened by typing their
/// address into a browser.
pub async fn peer_shares(state: &AppState, peer_id: &str) -> Vec<serde_json::Value> {
    let Some((host, port)) = reachable_address(state, peer_id).await else {
        return Vec::new();
    };
    // Present the key they issued us, so a folder published only to this
    // device is listed for it. Without it we are an anonymous caller and an
    // unlisted folder is invisible - which is correct, and is why it is sent.
    let key = state.with(|s| s.held_keys.get(peer_id).cloned());
    let path = match key {
        Some(key) => format!("/shares.json?k={key}"),
        None => "/shares.json".to_string(),
    };
    let Ok(body) = get(&host, port, &path).await else {
        return Vec::new();
    };
    let Ok(shares) = serde_json::from_str::<Vec<serde_json::Value>>(&body) else {
        return Vec::new();
    };

    shares
        .into_iter()
        .filter_map(|share| {
            let slug = share.get("slug")?.as_str()?.to_string();
            let name = share
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&slug)
                .to_string();
            let mode = share
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("files")
                .to_string();
            Some(serde_json::json!({
                "slug": slug,
                "name": name,
                "mode": mode,
                "url": format!("http://{host}:{port}/{slug}"),
            }))
        })
        .collect()
}

/// One directory inside a peer's published folder.
pub async fn peer_listing(
    state: &AppState,
    peer_id: &str,
    slug: &str,
    path: &str,
) -> Option<serde_json::Value> {
    let (host, port) = reachable_address(state, peer_id).await?;

    let encoded = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(crate::media::percent_encode)
        .collect::<Vec<_>>()
        .join("/");
    let route = if encoded.is_empty() {
        format!("/{slug}?json=1")
    } else {
        format!("/{slug}/{encoded}?json=1")
    };

    let body = get(&host, port, &route).await.ok()?;

    // An older LANTern does not know `?json=1` and answers with the HTML page
    // meant for browsers. Saying so beats showing an empty folder, which is
    // indistinguishable from the folder actually being empty and sends people
    // looking for a fault in the wrong place.
    let Ok(mut listing) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Some(serde_json::json!({
            "entries": [],
            "error": "That device is running an older version of LANTern, which cannot list                       its folders for the app. Update it and try again.",
        }));
    };

    // Give each entry an address that works from here, so the UI never has to
    // reassemble one.
    if let Some(entries) = listing.get_mut("entries").and_then(|v| v.as_array_mut()) {
        for entry in entries.iter_mut() {
            let Some(rel) = entry.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            let encoded = rel
                .split('/')
                .map(crate::media::percent_encode)
                .collect::<Vec<_>>()
                .join("/");
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(
                    "url".into(),
                    serde_json::Value::String(format!("http://{host}:{port}/{slug}/{encoded}")),
                );
            }
        }
    }
    Some(listing)
}

/// Points every URL in a peer's manifest at the address we reached it on.
///
/// A machine with more than one network interface answers on several
/// addresses, and it builds its manifest using whichever one it considers its
/// own. That is frequently not the one that works from here: a phone on the
/// second interface's subnet cannot reach the first interface's address at
/// all, so the library arrived full of posters, subtitles and audio tracks
/// pointing somewhere unreachable while the peer itself was plainly online.
///
/// Only `streamUrl` used to be corrected, so a film would start and have no
/// artwork, no subtitles and no way to change language.
///
/// Every string in the manifest that addresses the peer's own server is
/// rewritten, so a field added later is covered without anyone remembering to
/// come back here.
fn rehost(value: &mut serde_json::Value, host: &str, port: u16) {
    match value {
        serde_json::Value::String(text) => {
            if let Some(rest) = text.strip_prefix("http://") {
                // Split off the authority; keep the path and query exactly.
                let path = rest.split_once('/').map(|(_, p)| p).unwrap_or("");
                *text = format!("http://{host}:{port}/{path}");
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rehost(item, host, port);
            }
        }
        serde_json::Value::Object(fields) => {
            for (_, field) in fields.iter_mut() {
                rehost(field, host, port);
            }
        }
        _ => {}
    }
}

/// Reads a peer's shared library.
///
/// `None` means the peer's file server could not be reached at this address;
/// `Some(vec![])` means it answered and is sharing nothing. Collapsing the two
/// into an empty list is what made a blocked port look identical to an empty
/// library, and left Theatre with nothing to say.
pub async fn fetch_peer(
    peer_id: &str,
    // Who this library belongs to, carried with it.
    //
    // The screen used to look the name up in the live peer list, which is a
    // different thing from the library and not always there: a peer that has
    // momentarily dropped, or has not been re-announced yet, left every one of
    // its titles labelled "Peer". The library knows whose it is at the moment
    // it is fetched, so it says so.
    owner_name: &str,
    host: &str,
    port: u16,
    // The key that peer issued us over the signalling link, so its server can
    // tell which device is asking and answer with what this one may watch.
    // Without it the reply is whatever an anonymous browser would get.
    key: Option<&str>,
) -> Option<Vec<serde_json::Value>> {
    let body = get(host, port, "/shares.json").await.ok()?;
    let shares = serde_json::from_str::<Vec<serde_json::Value>>(&body).ok()?;

    let mut out = Vec::new();
    for share in shares {
        let slug = share.get("slug").and_then(|v| v.as_str()).unwrap_or_default();
        let mode = share.get("mode").and_then(|v| v.as_str()).unwrap_or_default();
        if slug.is_empty() || mode != "media" {
            continue;
        }

        let route = match key {
            Some(k) => format!("/{slug}/index.json?k={k}"),
            None => format!("/{slug}/index.json"),
        };
        let Ok(body) = get(host, port, &route).await else {
            continue;
        };
        let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(&body) else {
            continue;
        };

        for entry in entries {
            let rel = entry.get("relPath").and_then(|v| v.as_str()).unwrap_or_default();
            if rel.is_empty() {
                continue;
            }
            let mut item = entry.clone();
            let Some(fields) = item.as_object_mut() else { continue };

            // Ids must not collide with the same file on another device, and
            // must stay stable so playback positions survive a refresh.
            fields.insert(
                "id".into(),
                serde_json::Value::String(format!("{peer_id}:{slug}:{rel}")),
            );
            fields.insert("peerId".into(), serde_json::Value::String(peer_id.into()));
            if !owner_name.is_empty() {
                fields.insert(
                    "ownerName".into(),
                    serde_json::Value::String(owner_name.into()),
                );
            }

            // Every address in the manifest, not just the one to press play on.
            rehost(&mut item, host, port);
            out.push(item);
        }
    }
    Some(out)
}

/// How a peer groups its library, if it says. Best effort: an older build has no
/// such address and the library is shown grouped by filename, as it always was.
async fn fetch_collections(host: &str, port: u16, key: Option<&str>) -> Option<serde_json::Value> {
    let route = match key {
        Some(k) => format!("/collections.json?k={k}"),
        None => "/collections.json".to_string(),
    };
    let body = get(host, port, &route).await.ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    value.is_object().then_some(value)
}

/// Refreshes the library from every peer with a live link, then republishes it.
///
/// Local entries are rebuilt first so the two halves cannot drift: this is the
/// one place that decides what Theatre shows.
pub async fn refresh_all(app: AppHandle, state: AppState) {
    // `media::refresh` walks every published folder and probes every video
    // container on disk - real, synchronous I/O. Called directly on an async
    // task the way `media_manifest` and subtitle extraction in hosting.rs
    // already know not to: a rescan of a large library would otherwise
    // occupy a Tokio worker thread for its whole duration, and that pool is
    // shared with the axum server streaming to every connected peer. A guest
    // mid-stream should not stall because someone else's device rescanned.
    let owned = state.clone();
    let local = tokio::task::spawn_blocking(move || crate::media::refresh(&owned))
        .await
        .unwrap_or_default();

    let (links, peers, default_port) = state.with(|s| {
        (
            s.links.connected(),
            s.peers.values().cloned().collect::<Vec<_>>(),
            s.net.host_port,
        )
    });

    let mut remote = Vec::new();
    // What each peer says about how its library is grouped, read when its
    // library is.
    let mut grouped: Vec<(String, serde_json::Value)> = Vec::new();

    // Peers that are linked and talking, but whose library could not be read
    // from any of their addresses. This is worth naming rather than showing an
    // empty Theatre: it means the peer is right there and something between
    // the two devices is dropping the connection to its file server - most
    // often a firewall that allows the app on one network profile and not the
    // other, which looks exactly like "calls work but videos do not".
    let mut unreachable: Vec<String> = Vec::new();

    for peer in peers {
        // Linked, or announcing as a host: with nobody signed in there is no
        // link to be had, and the library is still served.
        if !links.contains(&peer.device_id) && !peer.host_only {
            continue;
        }
        // A device can answer on several addresses; the one that responds is
        // the one this device can actually stream from. Which is found before
        // fetching anything, rather than by attempting the whole library
        // against each address in turn.
        let mut addresses = peer.addresses.clone();
        if !peer.ip.is_empty() && !addresses.contains(&peer.ip) {
            addresses.push(peer.ip.clone());
        }

        let mut reached = false;
        if let Some(address) = first_to_answer(addresses, default_port).await {
            let key = state.with(|s| s.held_keys.get(&peer.device_id).cloned());
            if let Some(items) =
                fetch_peer(
                    &peer.device_id,
                    &peer.name,
                    &address,
                    default_port,
                    key.as_deref(),
                )
                .await
            {
                remote.extend(items);
                reached = true;
                if let Some(published) = fetch_collections(&address, default_port, key.as_deref()).await {
                    grouped.push((
                        peer.device_id.clone(),
                        crate::collections_sync::import(&peer.device_id, &published),
                    ));
                }
            }
        }

        // Answered on none of its addresses, while the signalling link to it is
        // live. The peer is there; the path to its file server is not.
        if !reached {
            unreachable.push(peer.name.clone());
        }
    }

    // What the other device says about how far in somebody is is about its own
    // viewer. The place this device left each title is its own to remember.
    //
    // Except from a device paired as the same person's: that device's place *is*
    // this person's place, and it stands in for a title this device has no record
    // of yet (apply_saved_progress below overrides it whenever there is one), so
    // Continue watching is there before the history has had time to sync.
    let companions = state.with(|s| s.companions.clone());
    for item in remote.iter_mut() {
        let theirs = item
            .get("peerId")
            .and_then(|v| v.as_str())
            .map(|p| companions.contains(p))
            .unwrap_or(false);
        if theirs {
            continue;
        }
        if let Some(fields) = item.as_object_mut() {
            fields.insert("progressSec".into(), serde_json::Value::from(0));
            fields.remove("watchedAt");
        }
    }
    crate::media::apply_saved_progress(&state, &mut remote);

    crate::media::remember_library(&state, &remote);

    // For the first moments after starting, a device that has not answered yet is
    // not a device that has gone: what was remembered of it stays on the shelf
    // until it does, rather than the shelf emptying and filling again.
    const STARTUP_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
    static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    if STARTED.get_or_init(std::time::Instant::now).elapsed() < STARTUP_GRACE {
        let answered: std::collections::HashSet<String> = remote
            .iter()
            .filter_map(|i| i.get("peerId").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        let kept: Vec<serde_json::Value> = state.with(|s| {
            s.media
                .iter()
                .filter(|m| m.get("cached").and_then(|v| v.as_bool()).unwrap_or(false))
                .filter(|m| {
                    m.get("peerId")
                        .and_then(|v| v.as_str())
                        .map(|p| !answered.contains(p))
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        });
        remote.extend(kept);
    }

    let mut all: Vec<serde_json::Value> = local.into_iter().chain(remote).collect();
    state.with(|s| {
        // Our own titles say what they are rated. A peer's arrive already
        // marked by the device holding the files, which is the only one
        // entitled to say, so they are left exactly as they came.
        for item in &mut all {
            if item.get("peerId").map(|v| v.is_null()).unwrap_or(true) {
                crate::rating::annotate_with(&s.title_ages, item);
            }
        }
        s.media = all.clone();
        s.library_unreachable = unreachable.clone();
        // A peer that could not be read keeps what it last said.
        for (id, value) in grouped {
            s.peer_collections.insert(id, value);
        }
    });
    let collections = state.with(|s| serde_json::to_value(&s.peer_collections).unwrap_or_default());
    let _ = app.emit("library:collections", &collections);
    let _ = app.emit("media:changed", &all);
    let _ = app.emit("library:unreachable", &unreachable);
}

/// Kicks off a refresh without making the caller wait for the network.
pub fn spawn_refresh(app: &AppHandle, state: &AppState) {
    let app = app.clone();
    let state = state.clone();
    tauri::async_runtime::spawn(refresh_all(app, state));
}

#[cfg(test)]
mod rehost_tests {
    use super::rehost;

    #[test]
    fn every_address_in_the_manifest_is_corrected() {
        let mut item = serde_json::json!({
            "title": "A Film",
            "streamUrl": "http://192.168.1.5:7981/media/A%20Film.mkv",
            "posterUrl": "http://192.168.1.5:7981/media/A%20Film.mkv?thumb=1",
            "subtitles": [
                { "label": "English", "url": "http://192.168.1.5:7981/media/A%20Film.mkv?subtitle=3" }
            ],
            "durationSec": 5971.0
        });

        rehost(&mut item, "10.0.0.9", 7981);

        assert_eq!(
            item["streamUrl"], "http://10.0.0.9:7981/media/A%20Film.mkv",
            "the film itself"
        );
        assert_eq!(
            item["posterUrl"], "http://10.0.0.9:7981/media/A%20Film.mkv?thumb=1",
            "artwork was the field that stayed broken"
        );
        assert_eq!(
            item["subtitles"][0]["url"],
            "http://10.0.0.9:7981/media/A%20Film.mkv?subtitle=3",
            "nested inside an array"
        );
        assert_eq!(item["durationSec"], 5971.0, "non-URL fields are untouched");
        assert_eq!(item["title"], "A Film", "plain strings are untouched");
    }

    #[test]
    fn a_query_string_survives_intact() {
        let mut v = serde_json::Value::String(
            "http://192.168.1.5:7981/media/x.mkv?audio=4&codec=E-AC-3&t=2362".into(),
        );
        rehost(&mut v, "10.0.0.9", 7981);
        assert_eq!(v, "http://10.0.0.9:7981/media/x.mkv?audio=4&codec=E-AC-3&t=2362");
    }
}

#[cfg(test)]
mod address_tests {
    use super::*;

    /// An address that swallows connections rather than refusing them.
    ///
    /// TEST-NET-1, reserved by RFC 5737 and routed nowhere, which is the same
    /// thing a second router on a clashing subnet looks like from here.
    const BLACK_HOLE: &str = "192.0.2.1";

    /// A server that answers `/shares.json`, standing in for a live peer.
    async fn live_peer() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    // The request is read before anything is sent back.
                    // Closing a socket on Windows while bytes are still
                    // unread resets the connection, which destroys the reply
                    // along with them — so the stub would look dead.
                    let mut scratch = [0u8; 1024];
                    let _ = socket.read(&mut scratch).await;
                    let _ = socket
                        .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                        .await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn a_dead_address_does_not_hold_up_a_live_one() {
        let port = live_peer().await;

        // The dead one first, which is the order that used to cost four
        // seconds. mDNS gives no guarantee about which comes first, so this
        // was slow about half the time and nobody could say when.
        let started = std::time::Instant::now();
        let found = first_to_answer(
            vec![BLACK_HOLE.to_string(), "127.0.0.1".to_string()],
            port,
        )
        .await;
        let took = started.elapsed();

        assert_eq!(found.as_deref(), Some("127.0.0.1"), "did not find the live address");
        assert!(
            took < TIMEOUT,
            "waited {took:?} on a dead address before trying the live one",
        );
    }

    #[tokio::test]
    async fn the_order_it_is_given_them_in_makes_no_difference() {
        let port = live_peer().await;
        let found = first_to_answer(
            vec!["127.0.0.1".to_string(), BLACK_HOLE.to_string()],
            port,
        )
        .await;
        assert_eq!(found.as_deref(), Some("127.0.0.1"));
    }

    /// Nothing answering is still an answer, and has to arrive rather than
    /// hang: Theatre says "could not read that device's library" on it.
    #[tokio::test]
    async fn nothing_answering_reports_nothing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);

        let found = first_to_answer(vec!["127.0.0.1".to_string()], dead_port).await;
        assert_eq!(found, None);
    }

    #[tokio::test]
    async fn no_addresses_at_all() {
        assert_eq!(first_to_answer(Vec::new(), 7981).await, None);
    }
}
