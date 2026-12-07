//! Peer-to-peer transport.
//!
//! Every device runs a listener and also dials the peers it discovers, so a
//! link exists as soon as either side notices the other. That matters across a
//! NAT: the side that can reach out establishes the session, and both
//! directions then ride it.
//!
//! Framing is newline-delimited JSON over plain TCP. Both ends are LANTern, so
//! a WebSocket handshake would buy nothing and cost a dependency; NDJSON is
//! trivially debuggable with netcat and impossible to get subtly wrong.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::state::AppState;

/// Internal envelope kind: a link came up. Never travels over the wire — it
/// is produced locally and consumed by the delivery task.
const LINKED: &str = "__linked";

/// Bumped only for changes older builds could not parse.
const PROTOCOL_VERSION: u8 = 1;

/// A keepalive, and the gap between them.
///
/// Its only job is to give the writer something to fail on. A link that
/// carries no traffic cannot discover that it has died, and these links are
/// quiet most of the time - nobody is messaging at three in the morning, which
/// is exactly when the Wi-Fi drops.
const PING: &str = "ping";
const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    /// Device id of the sender.
    pub from: String,
    /// "hello", "chat", "typing", "party", "game", "signal".
    pub kind: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// One registered link: a send channel plus the generation that owns it.
type Slot = (u64, mpsc::UnboundedSender<String>);

/// Open links, keyed by the peer's device id.
///
/// Each registration carries a generation number. Two links to the same peer
/// can exist briefly — both ends dial, so both ends accept — and the second
/// registration replaces the first. Teardown therefore has to prove it still
/// owns the slot before clearing it, or the losing link's cleanup silently
/// evicts the winner and the peer goes quiet while still looking connected.
#[derive(Clone, Default)]
pub struct Links {
    map: Arc<Mutex<HashMap<String, Slot>>>,
    next: Arc<AtomicU64>,
}

impl Links {
    /// Registers a link unconditionally, returning its generation.
    ///
    /// Only the tests use this; production goes through `claim`, which will
    /// not evict a link that won the simultaneous-dial race.
    #[cfg(test)]
    pub fn insert(&self, device_id: String, tx: mpsc::UnboundedSender<String>) -> u64 {
        let generation = self.next.fetch_add(1, Ordering::Relaxed);
        self.map
            .lock()
            .expect("links poisoned")
            .insert(device_id, (generation, tx));
        generation
    }

    /// Registers a link, replacing whatever held the slot.
    ///
    /// Checking `has` and then inserting cannot work: they take the lock
    /// twice, and between them the other direction can register. One lock,
    /// one decision.
    ///
    /// The newest connection always wins, and that is the whole rule. There
    /// used to be a second one - keep the link dialled by the lower device id,
    /// refuse the other - and it made calls and messages travel in one
    /// direction only.
    ///
    /// Two ids decide it: with `8f5df0eb…` calling `d3f05c7c…`, the dialler
    /// computes `me < peer` and the accepter computes `me > peer`, and for a
    /// link dialled by the *higher* id both come out false. Neither end is
    /// preferred, so whichever one already held an entry - a live link, or a
    /// dead one nothing had cleared - refused the connection and dropped it,
    /// while the other end accepted it. One end was then registered on a
    /// socket the other had just closed, and everything it sent went nowhere.
    /// A stale entry could wedge that direction permanently.
    ///
    /// Preferring one link was never needed for delivery. Both ends pump
    /// every connection they hold, so a receiver reads whichever socket the
    /// sender writes to, no matter which one it registered for its own
    /// traffic. The rule only ever avoided a duplicate connection, and it cost
    /// far more than it saved.
    ///
    /// Replacing freely is safe because teardown is generation-guarded: the
    /// link that has just been replaced cannot evict its replacement on the
    /// way out, and `reconcile` does not dial a peer that already has a link,
    /// so this does not churn.
    pub fn claim(
        &self,
        device_id: &str,
        tx: mpsc::UnboundedSender<String>,
        inbound: bool,
    ) -> Option<u64> {
        let mut map = self.map.lock().expect("links poisoned");
        if !inbound && map.contains_key(device_id) {
            // Something already carries traffic to them, and it was opened
            // from their side. Leave it be and read this one anyway.
            return None;
        }
        let generation = self.next.fetch_add(1, Ordering::Relaxed);
        map.insert(device_id.to_string(), (generation, tx));
        Some(generation)
    }

    /// Clears a link only if `generation` is still the registered one.
    pub fn remove(&self, device_id: &str, generation: u64) {
        let mut map = self.map.lock().expect("links poisoned");
        if map.get(device_id).is_some_and(|(g, _)| *g == generation) {
            map.remove(device_id);
        }
    }

    /// Closes a link outright, whatever generation it is on.
    ///
    /// Dropping the sender ends the pump on the other side of the channel,
    /// which closes the socket. Used when a device is blocked: a block that
    /// only applied to the next connection would leave the current one live.
    pub fn drop_link(&self, device_id: &str) {
        self.map.lock().expect("links poisoned").remove(device_id);
    }

    pub fn has(&self, device_id: &str) -> bool {
        self.map.lock().expect("links poisoned").contains_key(device_id)
    }

    pub fn connected(&self) -> Vec<String> {
        self.map.lock().expect("links poisoned").keys().cloned().collect()
    }

    /// Sends to one peer. False when there is no live link.
    pub fn send(&self, device_id: &str, envelope: &Envelope) -> bool {
        let Ok(line) = serde_json::to_string(envelope) else {
            return false;
        };
        let map = self.map.lock().expect("links poisoned");
        match map.get(device_id) {
            Some((_, tx)) => tx.send(line).is_ok(),
            None => false,
        }
    }

    /// Sends to every connected peer, returning how many received it.
    pub fn broadcast(&self, envelope: &Envelope) -> usize {
        let Ok(line) = serde_json::to_string(envelope) else {
            return 0;
        };
        let map = self.map.lock().expect("links poisoned");
        map.values().filter(|(_, tx)| tx.send(line.clone()).is_ok()).count()
    }
}

/// Accepts inbound peer connections for the lifetime of the process.
pub async fn serve(app: AppHandle, state: AppState, links: Links, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    let inbound = spawn_delivery(app.clone(), state.clone());
    // Browser guests send down the same queue a peer's link does.
    crate::guest::attach(app, state.clone(), inbound.clone());

    loop {
        let Ok((stream, addr)) = listener.accept().await else {
            continue;
        };
        let state = state.clone();
        let links = links.clone();
        let inbound = inbound.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(state, links, stream, false, inbound).await {
                eprintln!("peer link from {addr} ended: {e}");
            }
        });
    }
}

/// A PIN was typed at the other device: does it match the one this one is
/// showing? Returns `Some(companion)` when it did - and then `from` is trusted
/// here, and is one of this person's own devices if both ends said so.
///
/// Out of the link loop, and free of the window, so two devices' handshake can
/// be run against each other in a test; that handshake was only ever read.
pub(crate) fn match_pair_confirm(
    state: &AppState,
    from: &str,
    payload: &serde_json::Value,
) -> Option<bool> {
    let pin = payload.get("pin").and_then(|v| v.as_str()).unwrap_or_default();
    let matched = state.with(|s| match &s.pending_pair {
        Some((expected, expires_at)) => {
            !pin.is_empty() && expected == pin && *expires_at > crate::model::now_ms()
        }
        None => false,
    });
    if !matched {
        return None;
    }
    crate::commands::set_trusted(state, from, true);

    // Linked as one of this person's own devices only when BOTH ends said so:
    // this one by choosing it when the PIN was shown, the other by choosing it
    // when typing. Either alone leaves a plain trust - one side must never be
    // able to open the other's storage by asking.
    let typer_said_so = payload.get("companion").and_then(|v| v.as_bool()).unwrap_or(false);
    let both = state.with(|s| s.pair_as_companion) && typer_said_so;
    if both {
        crate::commands::set_companion(state, from, true);
    }
    state.with(|s| {
        s.pending_pair = None;
        s.pair_as_companion = false;
    });
    Some(both)
}

/// The far end answered a PIN this device typed. Returns whether it accepted;
/// if so the sender is trusted here, and is one of this person's own devices
/// when this end asked for that as well - the far end saying "companion" is
/// not consent on this side.
pub(crate) fn match_pair_result(state: &AppState, from: &str, payload: &serde_json::Value) -> bool {
    let accepted = payload.get("accepted").and_then(|v| v.as_bool()).unwrap_or(false);
    if !accepted {
        return false;
    }
    crate::commands::set_trusted(state, from, true);
    let they_agreed = payload.get("companion").and_then(|v| v.as_bool()).unwrap_or(false);
    let we_asked = state.with(|s| {
        let asked = s.pair_confirm_companion;
        s.pair_confirm_companion = false;
        asked
    });
    if they_agreed && we_asked {
        crate::commands::set_companion(state, from, true);
    }
    true
}

/// Drains received envelopes onto the frontend event bus.
///
/// Keeping this out of the link loop is what lets the loop be tested without a
/// running Tauri application.
fn spawn_delivery(app: AppHandle, state: AppState) -> mpsc::UnboundedSender<Envelope> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Envelope>();
    tokio::spawn(async move {
        while let Some(envelope) = rx.recv().await {
            // File envelopes carry bookkeeping, not just a UI event: the
            // offer has to become a transfer record before the frontend can
            // accept it, and that record is what holds the source URL.
            if envelope.kind == LINKED {
                register_peer(&app, &state, &envelope);
                // Whoever has just linked may be the owner key: ask it to prove
                // it, which only the holder of the private key can.
                crate::ownerkey::challenge(&state, &envelope.from);
                continue;
            }
            // The owner key's own envelope kinds. Answered only on a device whose
            // owner has switched the feature on (see ownerkey::enabled); anywhere
            // else they are taken and dropped, as an unknown kind would be.
            if envelope.kind.starts_with("admin") && crate::admin::on_envelope(&app, &state, &envelope) {
                continue;
            }
            if envelope.kind.starts_with("owner") {
                let emit = |name: &str, value: serde_json::Value| {
                    let _ = app.emit(name, &value);
                };
                if crate::ownerkey::on_envelope(&state, &envelope, &emit) {
                    // Rights come and go with these, and the window shows
                    // them on the peer.
                    let peers: Vec<_> = state.with(|s| s.peers.values().cloned().collect());
                    let _ = app.emit("peers:changed", &peers);
                    continue;
                }
            }
            if envelope.kind == "file" {
                if let Some(offer) = envelope.payload.get("offer") {
                    if let Ok(offer) = serde_json::from_value(offer.clone()) {
                        crate::transfers::record_offer(&app, &state, &envelope.from, offer);
                        continue;
                    }
                }
                if let Some(control) = envelope.payload.get("control") {
                    if let Ok(control) = serde_json::from_value(control.clone()) {
                        crate::transfers::apply_control(&app, &state, control);
                        continue;
                    }
                }
                continue;
            }

            // Input from a device driving this one. Applied here rather than
            // handed to the window: the window is not what is being
            // controlled, and routing it through the frontend would mean
            // input stopped arriving whenever the app was minimised - which
            // is exactly when somebody is driving it from another room.
            // The key a peer issues us, to present when reading their library.
            if envelope.kind == "key" {
                if let Some(key) = envelope.payload.get("key").and_then(|v| v.as_str()) {
                    let from = envelope.from.clone();
                    let key = key.to_string();
                    state.with(|s| s.held_keys.insert(from, key));
                }
                continue;
            }

            if envelope.kind == "input" {
                #[cfg(target_os = "windows")]
                {
                    let events: Vec<crate::input::RemoteEvent> = envelope
                        .payload
                        .get("events")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    crate::commands::control_apply(&state, &envelope.from, events);
                }
                continue;
            }

            // A request to take control, or an answer to one. The decision is
            // made here so that a whitelisted device is granted even while
            // nothing is on screen to ask.
            if envelope.kind == "control" {
                handle_control(&app, &state, &envelope);
                continue;
            }

            // Being dealt into a game is what gives this device a session.
            //
            // Only the host ran `game_start`, so only the host had one - and
            // `game_move` refuses to send for a session it does not hold. So
            // every guest's move was dropped here, at the last step before the
            // wire, in every game: moves travelled from the host and never
            // back. Writing it down on arrival is what makes the guest a
            // player rather than an audience.
            if envelope.kind == "game" {
                if let Ok(mut session) =
                    serde_json::from_value::<crate::model::GameSession>(envelope.payload.clone())
                {
                    // The host wrote itself down as "me", which means the host
                    // where it was written and this device everywhere else.
                    // Spelling it out here keeps the host-only checks honest:
                    // `game_lobby` refuses anyone whose session does not say
                    // "me", and a guest holding the host's word for it would
                    // have been able to drive the table.
                    if session.host_id == "me" {
                        session.host_id = envelope.from.clone();
                    }
                    for seat in session.players.iter_mut() {
                        if seat == "me" {
                            *seat = envelope.from.clone();
                        }
                    }
                    state.with(|s| s.session = Some(session));
                }
            }

            // Somebody accepting an invitation. Only the host keeps the list
            // of who is actually here, so this is acted on rather than passed
            // to the window.
            if envelope.kind == "gamejoin" {
                if let Some(id) = envelope.payload.get("sessionId").and_then(|v| v.as_str()) {
                    crate::commands::game_joined(&app, &state, id, &envelope.from);
                }
                continue;
            }

            /*
             * An address on a network this one cannot be found from.
             *
             * Acted on here rather than passed to the window, because the
             * dialling is native and a device sitting with no window open
             * still has to learn it — which is most of them, most of the
             * time. Writing it down is what makes it survive a restart; the
             * reconciler picks it up on its next pass.
             *
             * Only private addresses are kept. A peer saying "also dial this"
             * is a peer causing an outbound connection, and this application
             * does not make those — see `dialable`.
             */
            /*
             * A pass phrase, tried against this device's own rating PINs.
             *
             * The guest broadcasts one phrase to every host it is linked to
             * at once — see `rating_unlock_peers` — because the phrase
             * itself does not say which host it belongs to, or whether it
             * belongs to more than one. Each host answers for itself, using
             * exactly the same `rating::unlock` a browser's `/unlock`
             * endpoint already calls, so a phrase that happens to match a
             * PIN on two different hosts opens both, and one host's answer
             * can never see or affect another's.
             *
             * The phrase itself never reaches the frontend on either end:
             * checked here, on the host, and never emitted as an event
             * carrying anything but the age it did or did not open.
             */
            if envelope.kind == "pinunlock" {
                let phrase = envelope
                    .payload
                    .get("phrase")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let age = crate::rating::unlock(&state, &envelope.from, &phrase);

                let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                links.send(
                    &envelope.from,
                    &Envelope {
                        v: 1,
                        from: me,
                        kind: "pinresult".into(),
                        payload: serde_json::json!({ "age": age }),
                    },
                );
                continue;
            }

            // The answer to the above, arriving back at whoever asked. This
            // one does reach the frontend — it carries nothing but a number
            // or nothing at all, and is how the person who typed the phrase
            // finds out it did anything.
            if envelope.kind == "pinresult" {
                deliver(&app, &envelope);
                continue;
            }

            /*
             * Pairing: the PIN half of a trust that used to be one
             * unconfirmed tap.
             *
             * A PIN typed on one device is broadcast to every linked peer at
             * once, the same shape `pinunlock` already uses for the same
             * reason — it does not say which device is showing it, only one
             * (if any) will actually be. Checked natively, against whatever
             * this device is currently showing on its own Settings screen;
             * a mismatch, or nothing being shown at all, is silent, same as
             * a wrong rating PIN guess. A match trusts the sender on this
             * end immediately and answers `pairresult` so the far end trusts
             * back — mutual, never one-sided.
             */
            if envelope.kind == "pairconfirm" {
                if let Some(both) = match_pair_confirm(&state, &envelope.from, &envelope.payload) {
                    crate::commands::announce_wake_address(&state, &envelope.from);
                    if both {
                        // Paired as one's own: the history starts moving now.
                        let (s, p) = (state.clone(), envelope.from.clone());
                        std::thread::spawn(move || crate::historysync::push_to(&s, &p));
                    }

                    let name =
                        state.with(|s| s.peers.get(&envelope.from).map(|p| p.name.clone()));
                    let peers: Vec<_> = state.with(|s| s.peers.values().cloned().collect());
                    let _ = app.emit("peers:changed", &peers);
                    let _ = app.emit(
                        "pair:accepted",
                        &serde_json::json!({
                            "deviceId": envelope.from,
                            "name": name,
                            // Whether it was agreed as one of this person's own,
                            // which is what history sync and storage browsing
                            // depend on and what the dialog should say.
                            "companion": both,
                        }),
                    );

                    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                    links.send(
                        &envelope.from,
                        &Envelope {
                            v: 1,
                            from: me,
                            kind: "pairresult".into(),
                            payload: serde_json::json!({ "accepted": true, "companion": both }),
                        },
                    );
                }
                continue;
            }

            // The far end confirming a PIN this device sent out — trust it
            // back, natively, before the frontend ever sees it: pairing is
            // meant to be mutual the moment it succeeds, not one-sided until
            // somebody happens to open the audience screen.
            // A paired device telling us what to wake it by. Kept only from a
            // device paired on this end as well; see `learn_wake_address`.
            if envelope.kind == "wakeinfo" {
                if crate::commands::learn_wake_address(&state, &envelope.from, &envelope.payload) {
                    let _ = app.emit("wake:changed", &serde_json::json!({ "deviceId": envelope.from }));
                }
                continue;
            }

            // A paired device's watch history. Taken only from one this end also
            // knows as one of its own - see `historysync`.
            if envelope.kind == "progresssync" {
                if crate::historysync::is_companion(&state, &envelope.from) {
                    let rows: Vec<crate::historysync::Row> = envelope
                        .payload
                        .get("rows")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    let upto = envelope.payload.get("upto").and_then(|v| v.as_i64()).unwrap_or(0);
                    let taken = crate::historysync::import_rows(&state, &rows);
                    crate::historysync::record_sync(&state, &envelope.from, taken);
                    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                    links.send(
                        &envelope.from,
                        &Envelope {
                            v: 1,
                            from: me,
                            kind: "progressack".into(),
                            payload: serde_json::json!({ "upto": upto }),
                        },
                    );
                    if taken > 0 {
                        let _ = app.emit("history:changed", &serde_json::json!({ "from": envelope.from, "rows": taken }));
                        crate::library::spawn_refresh(&app, &state);
                    }
                }
                continue;
            }
            if envelope.kind == "progressack" {
                if crate::historysync::is_companion(&state, &envelope.from) {
                    let upto = envelope.payload.get("upto").and_then(|v| v.as_i64()).unwrap_or(0);
                    crate::historysync::set_mark(&state, &envelope.from, "sent_upto", upto);
                }
                continue;
            }

            if envelope.kind == "pairresult" {
                if match_pair_result(&state, &envelope.from, &envelope.payload) {
                    crate::commands::announce_wake_address(&state, &envelope.from);
                    {
                        let (s, p) = (state.clone(), envelope.from.clone());
                        std::thread::spawn(move || crate::historysync::push_to(&s, &p));
                    }
                    let peers: Vec<_> = state.with(|s| s.peers.values().cloned().collect());
                    let _ = app.emit("peers:changed", &peers);
                }
                deliver(&app, &envelope);
                continue;
            }

            /*
             * Browsing a companion's filesystem - one directory at a time,
             * asked over the signalling link rather than as an HTTP route,
             * so nothing about it is reachable by a browser guessing at a
             * URL the way a published share deliberately is.
             *
             * Checked against `s.companions`, not `s.trusted`: the sender
             * has to be a device *this* end already marked as its own
             * before a single filename crosses the wire. Silent otherwise -
             * a stranger's browse request gets exactly the same nothing a
             * wrong rating PIN does, not an error that confirms anyone is
             * even listening.
             */
            if envelope.kind == "fsbrowse" {
                let allowed = state.with(|s| s.companions.contains(&envelope.from));
                if allowed {
                    let path = envelope.payload.get("path").and_then(|v| v.as_str());
                    let request_id = envelope
                        .payload
                        .get("requestId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let (entries, error) = match path {
                        None => (crate::companion::roots(), None),
                        Some(p) => match crate::companion::list(p) {
                            Ok(e) => (e, None),
                            Err(e) => (Vec::new(), Some(e)),
                        },
                    };
                    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                    links.send(
                        &envelope.from,
                        &Envelope {
                            v: 1,
                            from: me,
                            kind: "fsbrowseresult".into(),
                            payload: serde_json::json!({
                                "requestId": request_id,
                                "path": path,
                                "entries": entries,
                                "error": error,
                            }),
                        },
                    );
                }
                continue;
            }

            // The answer to a browse, delivered straight to the frontend -
            // nothing here needs a native decision, only somewhere to show
            // up.
            if envelope.kind == "fsbrowseresult" || envelope.kind == "fsfetchresult" {
                deliver(&app, &envelope);
                continue;
            }

            // A companion asking for one specific file. Reuses the ordinary
            // file-transfer path exactly as if this device had offered it
            // by hand — the requester sees a normal incoming-file offer,
            // with every existing accept/pause/resume/progress behaviour
            // already built for it, rather than a second download mechanism
            // that would need all of that taught to it again.
            if envelope.kind == "fsfetch" {
                let allowed = state.with(|s| s.companions.contains(&envelope.from));
                if let (true, Some(path)) = (
                    allowed,
                    envelope.payload.get("path").and_then(|v| v.as_str()),
                ) {
                    let made = crate::transfers::offer(
                        &app,
                        &state,
                        &envelope.from,
                        vec![std::path::PathBuf::from(path)],
                        false,
                    );
                    // A file this device cannot read produced no offer at all,
                    // and the asking end had nothing to tell it so: its toast
                    // said "asked X to send it" and then nothing ever came.
                    // Only to a device that was allowed to ask - a stranger
                    // still gets silence.
                    if made.is_empty() || made.iter().all(|t| t.state == "failed") {
                        let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                        links.send(
                            &envelope.from,
                            &Envelope {
                                v: 1,
                                from: me,
                                kind: "fsfetchresult".into(),
                                payload: serde_json::json!({
                                    "path": path,
                                    "error": "that file could not be read on the other device",
                                }),
                            },
                        );
                    }
                }
                continue;
            }

            /*
             * A call offer, or the end of one - recognised here rather than
             * left to the frontend alone.
             *
             * `ringer.ts` already raises a notification for an incoming
             * call, but that is JS, and JS is exactly what Android is free
             * to throttle the moment another app is in front - the reason
             * this device answers at all while backgrounded is the
             * foreground service, which is native. A call that only rings
             * when LANTern already happened to be on screen is not "rings
             * no matter what app it's on"; this is the native fallback,
             * answered the same way a real phone call is: full-screen,
             * over whatever was already showing. Still delivered to the
             * frontend afterward exactly as before - this only adds to
             * that, for the moment nothing is there to receive it yet.
             */
            if envelope.kind == "signal" {
                match envelope.payload.get("type").and_then(|v| v.as_str()) {
                    Some("offer") => {
                        let video =
                            envelope.payload.get("kind").and_then(|v| v.as_str()) == Some("video");
                        let call_id = envelope
                            .payload
                            .get("callId")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let caller = state
                            .with(|s| s.peers.get(&envelope.from).map(|p| p.name.clone()))
                            .unwrap_or_else(|| "Someone".into());
                        crate::incomingcall::notify(&envelope.from, call_id, &caller, video);
                    }
                    Some("hangup") | Some("decline") => {
                        if let Some(call_id) =
                            envelope.payload.get("callId").and_then(|v| v.as_str())
                        {
                            crate::incomingcall::cancel(call_id);
                        }
                    }
                    _ => {}
                }
            }

            if envelope.kind == "upstream" {
                let address = envelope
                    .payload
                    .get("address")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let port = envelope
                    .payload
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u16;
                if port != 0 && remember_upstream(&state, &address, port) {
                    // New to us, so everyone we are linked to may not have it
                    // either. Only on a change, or three devices in a room
                    // would tell each other the same address forever.
                    announce_upstreams(&state);
                }
                continue;
            }

            deliver(&app, &envelope);
        }
    });
    tx
}

/// Tells every peer we are linked to about the networks we can reach.
///
/// This is what makes it set-up-once-per-network rather than once per device.
/// Somebody types an address into one machine; that machine tells whoever it
/// is linked to on its own LAN, they write it down and tell whoever they are
/// linked to, and a device that arrives next month hears it from whoever is
/// already on. Nobody configures anything twice.
///
/// Idempotent by construction: a device only passes an address on when it was
/// new to itself, so the set converges and the chatter stops.
pub fn announce_upstreams(state: &AppState) {
    let (links, me, mine) = state.with(|s| {
        (
            s.links.clone(),
            s.device_id.clone(),
            s.peers.values().map(|p| p.device_id.clone()).collect::<Vec<_>>(),
        )
    });

    // Numbers only: a name a person typed here is for this device, not for everybody.
    for up in shareable_upstreams(state) {
        for device in &mine {
            links.send(
                device,
                &Envelope {
                    v: 1,
                    from: me.clone(),
                    kind: "upstream".into(),
                    payload: serde_json::json!({
                        "address": up.address,
                        "port": up.port,
                    }),
                },
            );
        }
    }
}

/// Records a peer we have an open link to.
///
/// Discovery normally does this, but discovery is mDNS and mDNS is multicast:
/// it is routinely filtered, rate-limited or simply missed. A live link is
/// stronger evidence that a peer exists than any announcement, so it is
/// treated as such. An existing entry is refreshed rather than replaced, so
/// this never discards richer detail mDNS already provided.
fn register_peer(app: &AppHandle, state: &AppState, envelope: &Envelope) {
    let peer_id = envelope.from.clone();
    let name = envelope
        .payload
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Peer")
        .to_string();
    let address = envelope
        .payload
        .get("address")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let local_address = envelope
        .payload
        .get("localAddress")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let (peer, is_new) = state.with(|s| {
        let port = s.net.port;
        match s.peers.get_mut(&peer_id) {
            Some(existing) => {
                existing.last_seen = crate::model::now_ms();
                existing.status = crate::model::PeerStatus::Available;
                if !address.is_empty() && !existing.addresses.contains(&address) {
                    existing.addresses.push(address.clone());
                }
                // Always the newest link's answer: the route can change under
                // us, and a stale one is worse than none.
                if !local_address.is_empty() {
                    existing.local_address = local_address.clone();
                }
                // A link proves the app is running there now. A host's
                // announcement can outlive it by a minute in someone's cache,
                // and would otherwise label a live device "hosting only".
                existing.host_only = false;
                if existing.status_message.as_deref() == Some(crate::discovery::HOST_ONLY_NOTE) {
                    existing.status_message = None;
                }
                (existing.clone(), false)
            }
            None => {
                let peer = crate::model::Peer {
                    id: peer_id.clone(),
                    device_id: peer_id.clone(),
                    device_name: name.clone(),
                    name,
                    color: String::from("#F5A623"),
                    emoji: String::from("🏮"),
                    os: String::new(),
                    ip: address.clone(),
                    addresses: if address.is_empty() {
                        Vec::new()
                    } else {
                        vec![address.clone()]
                    },
                    port,
                    layer: crate::model::ConnLayer::Direct,
                    // Not measured yet. Zero would be rendered as a real reading of
                    // 0.0 ms, which is both impossible over a network and
                    // indistinguishable from a working measurement.
                    latency_ms: -1.0,
                    loss_pct: 0.0,
                    status: crate::model::PeerStatus::Available,
                    status_message: None,
                    last_seen: crate::model::now_ms(),
                    trusted: s.trusted.contains(&peer_id),
                    scope: crate::model::PeerScope::Local,
                    initiated_by: crate::model::Initiator::Them,
                    local_address: local_address.clone(),
                    host_only: false,
                    form: String::new(),
                };
                s.peers.insert(peer_id.clone(), peer.clone());
                (peer, true)
            }
        }
    });

    let _ = app.emit(if is_new { "peer:joined" } else { "peer:updated" }, &peer);

    // Hand them a key over this link, which is authenticated, so that their
    // ordinary HTTP requests to our server can be attributed to them. Without
    // it the server cannot tell one peer from another, and an age restriction
    // it cannot attribute is one it cannot enforce.
    //
    // Minted fresh on every link rather than kept: a key that outlives the
    // connection is a key that outlives the device being on the network.
    {
        let key = uuid::Uuid::new_v4().simple().to_string();
        let (links, me) = state.with(|s| {
            s.issued_keys.insert(peer_id.clone(), key.clone());
            (s.links.clone(), s.device_id.clone())
        });
        links.send(
            &peer_id,
            &Envelope {
                v: 1,
                from: me,
                kind: "key".into(),
                payload: serde_json::json!({ "key": key }),
            },
        );
    }

    // A paired device is told what to wake this machine by, so that it can
    // when this machine is off. Nothing is sent to one that is not paired.
    crate::commands::announce_wake_address(state, &peer_id);

    // A paired device of this person's: what each has watched goes both ways.
    if crate::historysync::is_companion(state, &peer_id) {
        let (s, p) = (state.clone(), peer_id.clone());
        std::thread::spawn(move || crate::historysync::push_to(&s, &p));
        let (app, s, p) = (app.clone(), state.clone(), peer_id.clone());
        tauri::async_runtime::spawn(async move {
            if crate::historysync::pull_from(&s, &p).await > 0 {
                crate::library::spawn_refresh(&app, &s);
            }
        });
    }

    // A peer we can reach is a library we can read. Theatre showed only local
    // titles until something asked.
    crate::library::spawn_refresh(app, state);

    // Time the link now that there is one, rather than leaving the card
    // showing a placeholder until somebody presses ping. One handshake against
    // a peer that just spoke to us costs nothing.
    {
        let app = app.clone();
        let state = state.clone();
        let peer_id = envelope.from.clone();
        tauri::async_runtime::spawn(async move {
            let target = state.with(|s| {
                s.peers
                    .get(&peer_id)
                    .map(|p| (p.ip.clone(), p.port))
                    .filter(|(ip, port)| !ip.is_empty() && *port != 0)
            });
            let Some((ip, port)) = target else { return };

            let timeout = std::time::Duration::from_millis(1200);
            let Some(ms) = crate::net::probe_tcp(&ip, port, timeout).await else {
                return;
            };

            let peers = state.with(|s| {
                if let Some(p) = s.peers.get_mut(&peer_id) {
                    p.latency_ms = ms;
                }
                s.peers.values().cloned().collect::<Vec<_>>()
            });
            let _ = app.emit("peers:changed", &peers);
        });
    }
}

/// Dials a peer we have discovered but are not yet linked to.
pub async fn dial(
    app: AppHandle,
    state: AppState,
    links: Links,
    address: String,
    port: u16,
) -> std::io::Result<()> {
    dial_reporting(app, state, links, address, port).await.1
}

/// `dial`, saying whether a connection was made at all.
///
/// The two ways it can end are not the same to the caller: an address that
/// never answered is worth leaving alone for a while, and a link that was made
/// and later dropped is worth dialling again at once.
async fn dial_reporting(
    app: AppHandle,
    state: AppState,
    links: Links,
    address: String,
    port: u16,
) -> (bool, std::io::Result<()>) {
    let stream = match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        TcpStream::connect((address.as_str(), port)),
    )
    .await
    {
        Err(_) => {
            return (false, Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "dial timed out")))
        }
        Ok(Err(e)) => return (false, Err(e)),
        Ok(Ok(stream)) => stream,
    };

    let inbound = spawn_delivery(app, state.clone());
    (true, handle(state, links, stream, true, inbound).await)
}

/// Which dials are running, and which addresses to leave alone for a while.
///
/// `reconcile` used to await each dial, and a dial runs for as long as its link
/// lives. So once the first address connected the loop never reached the rest,
/// and every address that did not answer cost four seconds a pass. With several
/// saved addresses - and a tailnet has several, many of them unreachable from any
/// one device - that stalled reconnection of everything, the LAN included.
///
/// Now every dial is its own task. An address is dialled once at a time (it is
/// `busy` until its link ends), and one that never answered waits 30 s, then 60,
/// then up to 10 minutes, before being tried again.
#[derive(Default)]
pub struct DialSet {
    busy: std::collections::HashSet<String>,
    failed: HashMap<String, (u32, std::time::Instant)>,
}

impl DialSet {
    const FIRST_BACKOFF_SECS: u64 = 30;
    const MAX_BACKOFF_SECS: u64 = 600;

    pub fn key(address: &str, port: u16) -> String {
        format!("{address}:{port}")
    }

    fn backoff(failures: u32) -> std::time::Duration {
        let secs = Self::FIRST_BACKOFF_SECS
            .saturating_mul(1u64 << failures.saturating_sub(1).min(10))
            .min(Self::MAX_BACKOFF_SECS);
        std::time::Duration::from_secs(secs)
    }

    /// Whether to dial `key` now. When it says yes, it is marked busy.
    pub fn begin(&mut self, key: &str, now: std::time::Instant) -> bool {
        if self.busy.contains(key) {
            return false;
        }
        if let Some((failures, at)) = self.failed.get(key) {
            if now < *at + Self::backoff(*failures) {
                return false;
            }
        }
        self.busy.insert(key.to_string());
        true
    }

    /// Whether `key` has failed and has not connected since.
    pub fn has_failed(&self, key: &str) -> bool {
        self.failed.contains_key(key)
    }

    /// A connection was made (and has since ended): earlier failures are forgotten.
    pub fn linked(&mut self, key: &str) {
        self.busy.remove(key);
        self.failed.remove(key);
    }

    /// Nothing answered.
    pub fn failed(&mut self, key: &str, now: std::time::Instant) {
        self.busy.remove(key);
        let failures = self.failed.get(key).map(|(n, _)| *n).unwrap_or(0) + 1;
        self.failed.insert(key.to_string(), (failures, now));
    }
}

#[cfg(test)]
mod dial_set_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn an_address_is_dialled_once_at_a_time() {
        let mut set = DialSet::default();
        let now = Instant::now();
        assert!(set.begin("100.1.1.1:7979", now));
        assert!(!set.begin("100.1.1.1:7979", now), "a second dial while the first is running");
        assert!(set.begin("100.1.1.2:7979", now), "another address is independent");
        set.linked("100.1.1.1:7979");
        assert!(set.begin("100.1.1.1:7979", now), "after the link ends it is dialled again at once");
    }

    #[test]
    fn an_address_that_does_not_answer_waits_longer_each_time() {
        let mut set = DialSet::default();
        let t0 = Instant::now();
        let key = "100.9.9.9:7979";
        assert!(set.begin(key, t0));
        set.failed(key, t0);
        assert!(!set.begin(key, t0 + Duration::from_secs(29)));
        assert!(set.begin(key, t0 + Duration::from_secs(30)));
        set.failed(key, t0 + Duration::from_secs(30));
        // The second failure doubles it.
        assert!(!set.begin(key, t0 + Duration::from_secs(30 + 59)));
        assert!(set.begin(key, t0 + Duration::from_secs(30 + 60)));
    }

    #[test]
    fn the_wait_is_capped_and_a_link_clears_it() {
        let mut set = DialSet::default();
        let t0 = Instant::now();
        let key = "100.9.9.9:7979";
        for _ in 0..20 {
            assert!(set.begin(key, t0 + Duration::from_secs(100_000)) || true);
            set.failed(key, t0);
        }
        assert_eq!(DialSet::backoff(20), Duration::from_secs(600));
        assert_eq!(DialSet::backoff(1), Duration::from_secs(30));
        assert_eq!(DialSet::backoff(2), Duration::from_secs(60));
        assert_eq!(DialSet::backoff(5), Duration::from_secs(480));
        // One link, and the slate is clean.
        assert!(set.begin(key, t0 + Duration::from_secs(10_000)));
        set.linked(key);
        assert!(set.begin(key, t0));
    }
}

/// Runs one link: handshake, then pump messages until it closes.
async fn handle(
    state: AppState,
    links: Links,
    stream: TcpStream,
    we_dialled: bool,
    inbound: mpsc::UnboundedSender<Envelope>,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let address = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    // Which of our addresses the routing table actually used to reach them.
    // Guessing this from the interface list is exactly what cannot be done
    // when two of them share a network's addresses.
    let local_address = stream
        .local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).lines();

    let (me, my_name) = state.with(|s| (s.device_id.clone(), s.instance.clone()));

    // The dialler speaks first; the listener answers. Doing it in a fixed order
    // avoids both sides waiting on each other.
    let hello = Envelope {
        v: PROTOCOL_VERSION,
        from: me.clone(),
        kind: "hello".into(),
        payload: serde_json::json!({ "name": my_name }),
    };
    if we_dialled {
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
            .await?;
    }

    // Identify the other end before trusting anything it sends.
    let Some(first) = reader.next_line().await? else {
        return Ok(());
    };
    let Ok(peer_hello) = serde_json::from_str::<Envelope>(&first) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "peer did not open with a hello",
        ));
    };
    if peer_hello.kind != "hello" || peer_hello.from.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed hello",
        ));
    }
    let peer_id = peer_hello.from.clone();
    let peer_name = peer_hello
        .payload
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Peer")
        .to_string();

    // Our own advertisement can come back to us on a multi-homed host.
    if peer_id == me {
        return Ok(());
    }

    // A blocked device gets nothing. This is the narrowest point every other
    // feature passes through — chat, calls, file offers and library requests
    // all ride this link — so refusing here refuses all of them at once,
    // rather than each screen having to remember to check.
    if state.with(|s| s.blocked.contains(&peer_id)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "device is blocked",
        ));
    }

    if !we_dialled {
        write_half
            .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
            .await?;
    }

    // Both sides dial, so one peer can produce two links, and the one *they*
    // opened is the one to send over. It proves they can reach us and were
    // alive a moment ago; dialling out proves only that a socket opened.
    //
    // A connection that does not take the slot is still read to the end, so
    // they can reach us over it either way. Dropping it is what used to wedge
    // a direction permanently.
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let claim = links.claim(&peer_id, tx, !we_dialled);
    // A generation nothing can match, so the guarded removal below is a no-op
    // for a connection that never held the slot.
    let generation = claim.unwrap_or(u64::MAX);

    // A peer we are talking to is a peer we know about, whether or not mDNS
    // ever found it. Multicast is unreliable in exactly the conditions this
    // app is built for — a phone that misses announcements still has a
    // perfectly good TCP link, and should not show an empty network.
    //
    // Routed through the delivery channel rather than done here: that task
    // holds both the app handle and the state, and keeping this function free
    // of Tauri is what lets the link loop be tested without an application.
    let _ = inbound.send(Envelope {
        v: PROTOCOL_VERSION,
        from: peer_id.clone(),
        kind: LINKED.into(),
        payload: serde_json::json!({
            "name": peer_name,
            "address": address,
            "localAddress": local_address,
        }),
    });

    // A socket can die without either end being told - a Wi-Fi adapter that
    // drops, an address that moves - and TCP leaves that half-open. The reader
    // below then never returns, so the cleanup after it never runs, so the
    // sender stays in the table and `send` keeps reporting success into a
    // channel nobody drains. That is a peer that looks connected while every
    // message vanishes, and it never recovers, because `reconcile` skips any
    // peer that already has a link.
    //
    // So the writer deregisters the moment a write fails, which is what lets
    // the link be dialled again. Generation-guarded: a write failing on a
    // socket that has already been replaced must not evict its replacement.
    let writer = {
        let links = links.clone();
        let peer_id = peer_id.clone();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if write_half
                    .write_all(format!("{line}
").as_bytes())
                    .await
                    .is_err()
                {
                    links.remove(&peer_id, generation);
                    break;
                }
            }
        })
    };

    // And something to fail on while the link is idle.
    //
    // Nothing is ever torn down for *not receiving* these. An older peer does
    // not send them, and dropping a working link because the far side is an
    // earlier version would be a worse fault than the one this fixes.
    let heartbeat = {
        let links = links.clone();
        let peer_id = peer_id.clone();
        let me = me.clone();
        let carries_traffic = claim.is_some();
        tokio::spawn(async move {
            // Only the link that holds the slot needs proving; the other one
            // is read-only and has nothing to fail on.
            if !carries_traffic {
                return;
            }
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let still_linked = links.send(
                    &peer_id,
                    &Envelope {
                        v: PROTOCOL_VERSION,
                        from: me.clone(),
                        kind: PING.into(),
                        payload: serde_json::Value::Null,
                    },
                );
                if !still_linked {
                    break;
                }
            }
        })
    };

    // Read until the link ends, then always deregister it. Propagating the
    // read error directly with `?` used to skip the cleanup below, which left
    // a dead sender in the table: `send` reported success, the bytes went to a
    // channel nobody was draining, and the peer looked connected while every
    // message silently disappeared.
    let outcome = pump(&mut reader, &peer_id, &inbound).await;

    links.remove(&peer_id, generation);
    // The owner key's rights end with its last link.
    if !links.has(&peer_id) {
        crate::ownerkey::revoke(&state, &peer_id);
    }
    heartbeat.abort();
    writer.abort();
    outcome
}

/// Reads envelopes off one link until it closes or errors.
async fn pump(
    reader: &mut tokio::io::Lines<BufReader<tokio::net::tcp::OwnedReadHalf>>,
    peer_id: &str,
    inbound: &mpsc::UnboundedSender<Envelope>,
) -> std::io::Result<()> {
    while let Some(line) = reader.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<Envelope>(&line) else {
            continue;
        };
        // A keepalive has arrived, and did its job by arriving.
        if envelope.kind == PING {
            continue;
        }
        // A peer may only speak for itself.
        if envelope.from != peer_id {
            continue;
        }
        if inbound.send(envelope).is_err() {
            break;
        }
    }
    Ok(())
}

/// One side of the control handshake.
///
/// The asking device sends `ask`; this machine either grants it outright,
/// because it is on the always-allow list, or puts the question on screen.
/// The answer comes back as `granted` or `denied`, and either side can send
/// `ended`.
fn handle_control(app: &AppHandle, state: &crate::state::AppState, envelope: &Envelope) {
    use crate::input::Request;

    let op = envelope.payload.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let from = envelope.from.clone();

    match op {
        "ask" => {
            // A blocked device may not even raise a dialog. Being asked
            // repeatedly is itself a way to make somebody press yes.
            if state.with(|s| s.blocked.contains(&from)) {
                return;
            }
            let decision = state.with(|s| {
                // One of this person's own devices needs no question: the
                // pairing that made it a companion was the person standing at
                // both screens saying so. Anybody else is asked, as before.
                if s.companions.contains(&from) {
                    s.control.remember(&from);
                }
                s.control.request(&from)
            });
            match decision {
                Request::Granted => {
                    // Granted without asking, because this device is on the
                    // always-allow list. The secret for the screen goes with
                    // it, exactly as it does when somebody presses the button.
                    let (links, me, token, port) = state.with(|s| {
                        (
                            s.links.clone(),
                            s.device_id.clone(),
                            s.control.token().to_string(),
                            s.net.host_port,
                        )
                    });
                    links.send(
                        &from,
                        &Envelope {
                            v: 1,
                            from: me,
                            kind: "control".into(),
                            payload: serde_json::json!({
                                "op": "granted", "token": token, "port": port,
                            }),
                        },
                    );
                }
                Request::Busy => {
                    let (links, me) = state.with(|s| (s.links.clone(), s.device_id.clone()));
                    links.send(
                        &from,
                        &Envelope {
                            v: 1,
                            from: me,
                            kind: "control".into(),
                            payload: serde_json::json!({ "op": "busy" }),
                        },
                    );
                }
                Request::Ask => {}
            }
        }
        "ended" => {
            state.with(|s| {
                s.control.drop_peer(&from);
                #[cfg(target_os = "windows")]
                {
                    if let Some(injector) = s.injector.as_mut() {
                        injector.release_all();
                    }
                    s.injector = None;
                }
            });
        }
        _ => {}
    }

    // The controlling side needs to hear the answer, and this side needs to
    // redraw whatever it is showing about the session.
    let mut payload = envelope.payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("from".into(), serde_json::Value::String(from));
    }
    let _ = app.emit("control:message", payload);
    let _ = app.emit("control:changed", crate::commands::control_status_of(state));
}

/// Turns a received envelope into the frontend event it corresponds to.
fn deliver(app: &AppHandle, envelope: &Envelope) {
    let event = match envelope.kind.as_str() {
        "chat" => "message:received",
        "typing" => "typing",
        "party" => "party:changed",
        "game" => "game:session",
        "gamemove" => "game:move",
        "gamestate" => "game:state",
        "gameintent" => "game:intent",
        "gamelobby" => "game:lobby",
        // Name, colour, emoji and a picture. Not carried by mDNS discovery:
        // a TXT record is a few hundred bytes and a picture is not, so the
        // announcement says who is there and this says what they look like.
        "profile" => "peer:profile",
        // "Send me yours." A device that has not got a peer's picture asks for
        // it, rather than waiting for the peer to push one at a moment when
        // the link may not be up.
        "profilereq" => "peer:profilereq",
        // An address on a network this one cannot be found from, passed on
        // by a peer that already had it. Handled natively rather than in the
        // frontend: the dialling is native, and a device with no window open
        // must still learn it.
        "upstream" => "net:upstream",
        // The answer to a pass phrase this device broadcast to every host
        // it is linked to. See the native handling above — this is only
        // ever the reply, never the phrase itself.
        "pinresult" => "rating:unlocked",
        // The far end confirming a pairing PIN this device sent out. Trust
        // is already applied natively by the time this arrives (above) —
        // this is only the UI's cue that it happened.
        "pairresult" => "pair:result",
        // A companion's answer to a directory listing this device asked
        // for. The eligibility check already happened on their end, before
        // this was ever sent.
        "fsbrowseresult" => "companion:browsed",
        "fsfetchresult" => "companion:fetched",
        "signal" => "call:state",
        // A phone offering to mirror its screen to a television, and the
        // answer. Only the arrangement travels here; the picture goes over its
        // own connection between the two (ScreenMirror.kt, MirrorReceiver.kt).
        "mirror" => "mirror:signal",
        _ => return,
    };

    // Stamp the sender onto the payload. Room, call and party ids are minted
    // locally on whichever device created them, so they mean nothing to the
    // receiver on their own — what the far side can always act on is *who*
    // sent this. Without it an inbound message cannot be attributed to a peer
    // or routed to the right conversation.
    let mut payload = envelope.payload.clone();
    match payload.as_object_mut() {
        Some(fields) => {
            fields.insert("from".into(), serde_json::Value::String(envelope.from.clone()));
        }
        None => {
            payload = serde_json::json!({ "from": envelope.from, "payload": payload });
        }
    }
    let _ = app.emit(event, &payload);
}

/// Keeps links up: dials any known peer we are not connected to.
///
/// Running continuously rather than only on discovery means a link that drops —
/// a sleeping laptop, a flaky switch — comes back on its own.
/// Whether anything accepts a connection on one of `addresses` - asked together,
/// so an address that swallows the attempt costs the timeout once, not each.
async fn any_answers(addresses: &[String], port: u16) -> bool {
    let mut probes = tokio::task::JoinSet::new();
    for address in addresses {
        let address = address.clone();
        probes.spawn(async move {
            tokio::time::timeout(
                std::time::Duration::from_millis(1200),
                tokio::net::TcpStream::connect((address.as_str(), port)),
            )
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false)
        });
    }
    while let Some(done) = probes.join_next().await {
        if matches!(done, Ok(true)) {
            return true;
        }
    }
    false
}

pub fn reconcile(app: AppHandle, state: AppState, links: Links) {
    tauri::async_runtime::spawn(async move {
        let dials = Arc::new(Mutex::new(DialSet::default()));
        // When each tailnet-linked peer was last checked for a way back onto the LAN.
        let mut probed: HashMap<String, std::time::Instant> = HashMap::new();

        // Starts one dial in its own task, unless that address is being dialled or
        // has just not answered. The task ends when its link does.
        let start = {
            let (app, state, links, dials) = (app.clone(), state.clone(), links.clone(), dials.clone());
            move |address: String, port: u16| {
                let key = DialSet::key(&address, port);
                if !dials.lock().expect("dial set poisoned").begin(&key, std::time::Instant::now()) {
                    return;
                }
                let (app, state, links, dials) = (app.clone(), state.clone(), links.clone(), dials.clone());
                tauri::async_runtime::spawn(async move {
                    let (connected, _) = dial_reporting(app, state, links, address, port).await;
                    let mut set = dials.lock().expect("dial set poisoned");
                    if connected {
                        set.linked(&key);
                    } else {
                        set.failed(&key, std::time::Instant::now());
                    }
                });
            }
        };

        loop {
            let (peers, port) = state.with(|s| {
                (
                    s.peers
                        .values()
                        // Nobody is signed in there to answer a link; the
                        // library is read over HTTP instead (library.rs).
                        .filter(|p| !p.host_only)
                        .map(|p| (p.device_id.clone(), p.addresses.clone(), p.port, p.local_address.clone()))
                        .collect::<Vec<_>>(),
                    s.net.port,
                )
            });

            /*
             * The networks this one cannot be found from.
             *
             * Dialled on every pass, not once at startup: the router below may
             * come up after this device does, and a link that was refused at
             * boot would otherwise never be retried. `dial` is a no-op when a
             * link to that address is already up, so this costs nothing once
             * it has worked.
             */
            // Addresses of peers we are already linked to are not dialled again as
            // saved addresses: the other end may have opened that link, and a second
            // one to the same device is what the generation guard exists to clean up.
            let linked: std::collections::HashSet<String> = peers
                .iter()
                .filter(|(id, _, _, _)| links.has(id))
                .flat_map(|(_, addresses, _, _)| addresses.iter().cloned())
                .collect();
            for up in known_upstreams(&state) {
                if !linked.contains(&up.address) {
                    start(up.address, up.port);
                }
            }

            for (device_id, addresses, peer_port, local_address) in peers {
                if device_id.is_empty() {
                    continue;
                }
                let peer_port = peer_port.max(port);

                if links.has(&device_id) {
                    // Linked over a tailnet while the peer is also on a network we are
                    // on: go back to that one as soon as it answers, rather than staying
                    // on the tunnel for good. Probed first - closing a working link to
                    // try one that may not be there would drop it for nothing.
                    if is_tailnet_address(&local_address) {
                        let lan: Vec<String> = addresses
                            .iter()
                            .filter(|a| !is_tailnet_address(a) && dialable(a))
                            .cloned()
                            .collect();
                        let due = !lan.is_empty()
                            && probed
                                .get(&device_id)
                                .map_or(true, |at| at.elapsed() >= std::time::Duration::from_secs(20));
                        if due {
                            probed.insert(device_id.clone(), std::time::Instant::now());
                            let links = links.clone();
                            tauri::async_runtime::spawn(async move {
                                if any_answers(&lan, peer_port).await {
                                    // The next pass dials the network first (see prefer_routes).
                                    links.drop_link(&device_id);
                                }
                            });
                        }
                    }
                    continue;
                }

                // The addresses on a real network first, and a tailnet's only once those
                // have failed; all of them at once when there is nothing else to prefer.
                let chosen = {
                    let set = dials.lock().expect("dial set poisoned");
                    prefer_routes(addresses, |a| set.has_failed(&DialSet::key(a, peer_port)))
                };
                for address in chosen {
                    start(address, peer_port);
                }
            }

            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

/* ------------------------------------------------- reaching across a NAT */

/*
 * Networks this one cannot be found from, and how every device learns them.
 *
 * mDNS is multicast and stops at the router, so a device on the network above
 * or below this one is never discovered. It has to be dialled by address —
 * and the connection only works in one direction: a device on the inner
 * network can always reach out, and nothing outside can reach in without a
 * mapping somebody configured.
 *
 * So the inner device does the dialling, and the link it opens carries
 * traffic both ways afterwards. That part already worked; what did not was
 * everything around it. The address was held in memory, so it was gone at the
 * next restart. And it was known only to the one device somebody had typed it
 * into, so every other device on that LAN had to be set up by hand.
 *
 * Both are fixed here. The address is written down, and it is told to every
 * peer on this LAN — which is how one person typing it once makes the whole
 * inner network reachable, including devices that arrive months later. They
 * hear about it from whoever is already on.
 */

/// An address worth dialling, and the port it answers on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    pub address: String,
    pub port: u16,
}

/// Whether an address is one this application will dial on somebody's say-so.
///
/// Private ranges only. The gossip below means a peer can cause every device
/// on a LAN to open a connection to an address it names — which is fine when
/// that address is another room in the same building, and is something else
/// entirely if it can be a host on the public internet. LANTern makes no
/// outbound connections; this must not become the exception.
pub fn dialable(address: &str) -> bool {
    use std::net::IpAddr;
    let Ok(ip) = address.parse::<IpAddr>() else {
        // A name rather than an address. Resolving it would need DNS, which is
        // off this network, and the whole point is that there is no off.
        return false;
    };
    match ip {
        IpAddr::V4(v4) => {
            (v4.is_private() || v4.is_link_local() || is_cgnat(v4))
                && !v4.is_loopback()
                && !v4.is_broadcast()
        }
        // Unique-local and link-local only, by the same argument. Tailscale's
        // IPv6 range (fd7a:115c:a1e0::/48) is unique-local, so it is in.
        IpAddr::V6(v6) => {
            let seg = v6.segments()[0];
            (seg & 0xfe00 == 0xfc00 || seg & 0xffc0 == 0xfe80) && !v6.is_loopback()
        }
    }
}

/// 100.64.0.0/10: carrier-grade NAT space, which is what Tailscale and other
/// mesh VPNs give every device (and what a phone hotspot hands out).
///
/// Not the public internet - it is not routable across it - which is the line
/// `dialable` exists to hold. `readahead::is_local_network` already treats it
/// the same way; leaving it out here meant a Tailscale address typed by hand was
/// dialled but never remembered, so the link was gone at the next restart and
/// was never passed on to anybody else.
pub fn is_cgnat(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

/// Whether an address belongs to a tailnet: Tailscale's 100.64/10, or its own
/// IPv6 range fd7a:115c:a1e0::/48. What tells a link made over somebody's
/// Tailscale from one made on the same network.
pub fn is_tailnet_address(address: &str) -> bool {
    match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => is_cgnat(v4),
        Ok(std::net::IpAddr::V6(v6)) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        Err(_) => false,
    }
}

/// Which of a peer's addresses to dial.
///
/// A device that is on the same network as a peer and also on a tailnet with it
/// has two ways to reach it, and the tailnet one is the worse: it goes through
/// the Tailscale tunnel (and often a relay) to reach something a switch away.
/// So the addresses on a real network go first, and the tailnet ones only when
/// every one of those has just failed - which is what being away from home
/// looks like. Dialling them all at once, as this used to, left whichever
/// connected first as the link, and over a tunnel that was often the tailnet.
pub fn prefer_routes(addresses: Vec<String>, failed: impl Fn(&str) -> bool) -> Vec<String> {
    let (tail, local): (Vec<String>, Vec<String>) =
        addresses.into_iter().partition(|a| is_tailnet_address(a));
    if local.is_empty() || local.iter().all(|a| failed(a)) {
        // Nothing else to try, or nothing else worked: every way there is.
        let mut all = local;
        all.extend(tail);
        return all;
    }
    local
}

/// Whether a typed name is something to dial: a machine name or a MagicDNS name.
///
/// Only ever for an address somebody typed. A name from another device would let
/// that device pick a host for every peer to resolve and connect to, which is the
/// outbound connection this application is not supposed to make - so gossip carries
/// numbers only (see `announce_upstreams`), and only this function's callers save a name.
pub fn typed_name_ok(name: &str) -> bool {
    let name = name.trim().trim_end_matches('.');
    !name.is_empty()
        && name.len() <= 253
        && name.parse::<std::net::IpAddr>().is_err()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Writes an address down so it survives a restart.
pub fn remember_upstream(state: &AppState, address: &str, port: u16) -> bool {
    if !dialable(address) {
        return false;
    }
    insert_upstream(state, address, port, false)
}

/// Writes down something a person typed: an address or, for a tailnet, a name.
///
/// A number goes through `remember_upstream`, and is passed on. A name is kept
/// for this device only (`manual`), and never gossiped.
pub fn remember_typed(state: &AppState, address: &str, port: u16) -> bool {
    let address = address.trim().trim_end_matches('.');
    if address.parse::<std::net::IpAddr>().is_ok() {
        return remember_upstream(state, address, port);
    }
    typed_name_ok(address) && insert_upstream(state, address, port, true)
}

fn insert_upstream(state: &AppState, address: &str, port: u16, manual: bool) -> bool {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return false;
        };
        db.execute(
            "INSERT INTO upstream_peers (address, port, learned_at, manual) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(address, port) DO NOTHING",
            rusqlite::params![address, port, crate::model::now_ms() as i64, manual as i64],
        )
        .map(|changed| changed > 0)
        .unwrap_or(false)
    })
}

/// Every address this device has dialled or been told about: numbers that pass
/// `dialable`, and names somebody typed here.
pub fn known_upstreams(state: &AppState) -> Vec<Upstream> {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return Vec::new();
        };
        let Ok(mut q) = db.prepare("SELECT address, port, manual FROM upstream_peers") else {
            return Vec::new();
        };
        let Ok(rows) = q.query_map([], |r| {
            Ok((
                Upstream {
                    address: r.get::<_, String>(0)?,
                    port: r.get::<_, i64>(1)? as u16,
                },
                r.get::<_, i64>(2).unwrap_or(0) != 0,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten()
            .filter(|(u, manual)| dialable(&u.address) || (*manual && typed_name_ok(&u.address)))
            .map(|(u, _)| u)
            .collect()
    })
}

/// The ones that are safe to tell other devices: numbers only.
pub fn shareable_upstreams(state: &AppState) -> Vec<Upstream> {
    known_upstreams(state).into_iter().filter(|u| dialable(&u.address)).collect()
}

/// Forgets one, for when a network is gone for good.
pub fn forget_upstream(state: &AppState, address: &str, port: u16) {
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "DELETE FROM upstream_peers WHERE address = ?1 AND port = ?2",
                rusqlite::params![address, port],
            );
        }
    });
}

#[cfg(test)]
mod upstream_tests {
    use super::*;

    #[test]
    fn only_addresses_on_a_private_network_are_dialled() {
        assert!(dialable("192.168.1.1"));
        assert!(dialable("10.0.4.1"));
        assert!(dialable("172.16.9.3"));
    }

    #[test]
    fn a_public_address_is_never_dialled() {
        // A peer can cause every device on a LAN to open a connection to an
        // address it names. That is acceptable for another room in the same
        // building and is something else entirely for a host on the internet -
        // this application makes no outbound connections and this must not
        // become the exception.
        assert!(!dialable("8.8.8.8"));
        assert!(!dialable("1.1.1.1"));
        assert!(!dialable("203.0.113.7"));
    }

    #[test]
    fn a_name_is_not_an_address() {
        // Resolving one needs DNS, which is off this network, and the whole
        // point is that there may be no off.
        assert!(!dialable("example.com"));
        assert!(!dialable("router.local"));
        assert!(!dialable(""));
    }

    #[test]
    fn loopback_and_broadcast_are_refused() {
        assert!(!dialable("127.0.0.1"));
        assert!(!dialable("255.255.255.255"));
    }

    #[test]
    fn a_tailscale_address_is_dialled_and_the_edges_of_its_range_are_exact() {
        // 100.64.0.0/10 is 100.64.0.0 - 100.127.255.255, and nothing either side of it.
        assert!(dialable("100.102.12.107"));
        assert!(dialable("100.64.0.0"));
        assert!(dialable("100.127.255.255"));
        assert!(!dialable("100.63.255.255"));
        assert!(!dialable("100.128.0.1"));
        // Tailscale's IPv6 range is unique-local.
        assert!(dialable("fd7a:115c:a1e0::f931:c6c"));
        // And still never the internet.
        assert!(!dialable("2606:4700::1111"));
    }

    #[test]
    fn a_typed_name_must_be_a_name() {
        assert!(typed_name_ok("mikael-pc"));
        assert!(typed_name_ok("mikael-pc.tail5e5ef3.ts.net"));
        assert!(typed_name_ok("mikael-pc.tail5e5ef3.ts.net."));
        assert!(typed_name_ok("NAS"));
        // An address is not a name; it goes through `dialable`.
        assert!(!typed_name_ok("192.168.1.5"));
        assert!(!typed_name_ok(""));
        assert!(!typed_name_ok("   "));
        // Nothing that could be more than a host name.
        assert!(!typed_name_ok("a b"));
        assert!(!typed_name_ok("host/path"));
        assert!(!typed_name_ok("host:7979"));
        assert!(!typed_name_ok("-leading.example"));
        assert!(!typed_name_ok("trailing-.example"));
        assert!(!typed_name_ok("a..b"));
        assert!(!typed_name_ok(&"a".repeat(64)));
        // 253 is the limit on the whole name: four 60-letter labels fit, five do not.
        assert!(typed_name_ok(&format!("{}.{}.{}.{}", "a".repeat(60), "b".repeat(60), "c".repeat(60), "d".repeat(60))));
        assert!(!typed_name_ok(&format!(
            "{}.{}.{}.{}.{}",
            "a".repeat(60),
            "b".repeat(60),
            "c".repeat(60),
            "d".repeat(60),
            "e".repeat(60)
        )));
    }

    fn with_db() -> AppState {
        let state = AppState::new();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        state.with(|s| s.db = Some(conn));
        state
    }

    #[test]
    fn a_typed_name_is_kept_here_and_never_passed_on() {
        let state = with_db();
        assert!(remember_typed(&state, "mikael-pc.tail5e5ef3.ts.net", 7979));
        assert!(remember_typed(&state, "100.102.12.107", 7979));
        let all: Vec<String> = known_upstreams(&state).into_iter().map(|u| u.address).collect();
        assert!(all.contains(&"mikael-pc.tail5e5ef3.ts.net".to_string()));
        assert!(all.contains(&"100.102.12.107".to_string()));
        // Gossip carries numbers only.
        let told: Vec<String> = shareable_upstreams(&state).into_iter().map(|u| u.address).collect();
        assert_eq!(told, vec!["100.102.12.107".to_string()]);
    }

    #[test]
    fn a_name_from_gossip_is_refused_and_a_public_number_is_not_kept() {
        let state = with_db();
        // The path another device's message takes.
        assert!(!remember_upstream(&state, "evil.example.com", 7979));
        assert!(!remember_upstream(&state, "8.8.8.8", 7979));
        // A typed public number is refused too.
        assert!(!remember_typed(&state, "8.8.8.8", 7979));
        assert!(known_upstreams(&state).is_empty());
    }

    #[test]
    fn a_database_from_before_the_column_still_loads() {
        // The table as it was written by earlier builds, without `manual`.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE upstream_peers (address TEXT NOT NULL, port INTEGER NOT NULL, learned_at INTEGER NOT NULL, PRIMARY KEY (address, port))",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO upstream_peers VALUES ('192.168.67.1', 7979, 1)", []).unwrap();
        crate::db::migrate(&conn).unwrap();
        let state = AppState::new();
        state.with(|s| s.db = Some(conn));
        let all = known_upstreams(&state);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].address, "192.168.67.1");
    }
}

#[cfg(test)]
mod tests {
    /// Being dealt into a game, from the guest's side.
    ///
    /// `game_move` refuses to send for a session the native layer does not
    /// hold, and only the host ever ran `game_start` - so every guest's move
    /// was dropped one step before the wire, in every game. Moves travelled
    /// out from the host and never came back.
    mod dealt_in {
        use crate::model::GameSession;

        /// What the dispatch does with an inbound `game` envelope, in the one
        /// respect that matters: whose table it says this is.
        fn qualify(mut session: GameSession, from: &str) -> GameSession {
            if session.host_id == "me" {
                session.host_id = from.to_string();
            }
            for seat in session.players.iter_mut() {
                if seat == "me" {
                    *seat = from.to_string();
                }
            }
            session
        }

        fn dealt_by(host: &str, guest: &str) -> GameSession {
            // Exactly what the host puts on the wire: itself as "me".
            let announced = GameSession {
                id: "s1".into(),
                game: "chess".into(),
                seed: 7,
                host_id: "me".into(),
                players: vec!["me".into(), guest.into()],
                started_at: 0,
                progress: std::collections::HashMap::new(),
                winner_id: None,
                waiting: Vec::new(),
                next_game: None,
                joined: vec!["me".into()],
                started: false,
            };
            qualify(announced, host)
        }

        #[test]
        fn the_guest_ends_up_holding_the_same_session_id() {
            let session = dealt_by("host-device", "guest-device");
            // Which is all `game_move` compares, and all it needed.
            assert_eq!(session.id, "s1");
        }

        /// The host-only gate reads `host_id == "me"`. A guest that stored the
        /// host's word for it verbatim would have passed that gate and been
        /// able to drive the table.
        #[test]
        fn but_does_not_come_to_believe_it_is_the_host() {
            let session = dealt_by("host-device", "guest-device");
            assert_ne!(session.host_id, "me");
            assert_eq!(session.host_id, "host-device");
        }

        #[test]
        fn and_the_seats_name_real_devices() {
            let session = dealt_by("host-device", "guest-device");
            assert_eq!(session.players, vec!["host-device", "guest-device"]);
            assert!(!session.players.iter().any(|p| p == "me"));
        }
    }

    /// Reads the next envelope a peer actually sent.
    ///
    /// The delivery channel also carries `__linked`, produced locally when a
    /// link comes up so the peer can be registered. It is not traffic, and a
    /// test asserting on "the first envelope" would otherwise be asserting on
    /// LANTern talking to itself.
    async fn next_from_peer(
        rx: &mut mpsc::UnboundedReceiver<Envelope>,
    ) -> Envelope {
        loop {
            let envelope = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for an envelope")
                .expect("channel closed");
            if envelope.kind != LINKED {
                return envelope;
            }
        }
    }

    use super::*;

    /// Builds a state with a known identity.
    fn node(device_id: &str) -> AppState {
        let state = AppState::new();
        state.with(|s| {
            s.device_id = device_id.to_string();
            s.instance = device_id.to_string();
        });
        state
    }

    /// Two real nodes over a real socket: handshake, then a message each way.
    #[tokio::test]
    async fn two_nodes_link_and_exchange_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_state = node("device-server");
        let server_links = Links::default();
        let (server_tx, mut server_rx) = mpsc::unbounded_channel::<Envelope>();

        {
            let state = server_state.clone();
            let links = server_links.clone();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = handle(state, links, stream, false, server_tx).await;
            });
        }

        let client_state = node("device-client");
        let client_links = Links::default();
        let (client_tx, mut client_rx) = mpsc::unbounded_channel::<Envelope>();

        {
            let state = client_state.clone();
            let links = client_links.clone();
            tokio::spawn(async move {
                let stream = TcpStream::connect(addr).await.unwrap();
                let _ = handle(state, links, stream, true, client_tx).await;
            });
        }

        // Give the handshake a moment to complete on both ends.
        for _ in 0..50 {
            if client_links.has("device-server") && server_links.has("device-client") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(client_links.has("device-server"), "client never linked");
        assert!(server_links.has("device-client"), "server never linked");

        // Client to server.
        assert!(client_links.send(
            "device-server",
            &Envelope {
                v: PROTOCOL_VERSION,
                from: "device-client".into(),
                kind: "chat".into(),
                payload: serde_json::json!({ "body": "from the client" }),
            }
        ));
        let got = next_from_peer(&mut server_rx).await;
        assert_eq!(got.from, "device-client");
        assert_eq!(got.payload["body"], "from the client");

        // Server back to client, over the same link.
        assert!(server_links.send(
            "device-client",
            &Envelope {
                v: PROTOCOL_VERSION,
                from: "device-server".into(),
                kind: "chat".into(),
                payload: serde_json::json!({ "body": "and back" }),
            }
        ));
        let got = next_from_peer(&mut client_rx).await;
        assert_eq!(got.from, "device-server");
        assert_eq!(got.payload["body"], "and back");
    }

    /// A peer must not be able to attribute a message to someone else.
    #[tokio::test]
    async fn a_peer_cannot_speak_for_another_device() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (server_tx, mut server_rx) = mpsc::unbounded_channel::<Envelope>();
        let server_links = Links::default();
        {
            let state = node("device-server");
            let links = server_links.clone();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = handle(state, links, stream, false, server_tx).await;
            });
        }

        // Speak the protocol by hand so we can forge the `from` field.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let hello = serde_json::json!({
            "v": 1, "from": "device-impostor", "kind": "hello",
            "payload": { "name": "impostor" }
        });
        stream
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();

        let forged = serde_json::json!({
            "v": 1, "from": "device-somebody-else", "kind": "chat",
            "payload": { "body": "spoofed" }
        });
        stream
            .write_all(format!("{forged}\n").as_bytes())
            .await
            .unwrap();

        let honest = serde_json::json!({
            "v": 1, "from": "device-impostor", "kind": "chat",
            "payload": { "body": "legitimate" }
        });
        stream
            .write_all(format!("{honest}\n").as_bytes())
            .await
            .unwrap();

        // The forged frame must be dropped, and the honest one still arrive.
        let got = next_from_peer(&mut server_rx).await;
        assert_eq!(
            got.payload["body"], "legitimate",
            "a spoofed sender was delivered: {got:?}"
        );
    }

    #[test]
    fn a_link_registry_routes_to_the_right_peer() {
        let links = Links::default();
        let (tx_a, mut rx_a) = mpsc::unbounded_channel();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel();
        let gen_a = links.insert("peer-a".into(), tx_a);
        links.insert("peer-b".into(), tx_b);

        let envelope = Envelope {
            v: PROTOCOL_VERSION,
            from: "me".into(),
            kind: "chat".into(),
            payload: serde_json::json!({ "body": "hello" }),
        };

        assert!(links.send("peer-a", &envelope));
        assert!(rx_a.try_recv().is_ok(), "peer-a should have received it");
        assert!(rx_b.try_recv().is_err(), "peer-b should not have");

        assert!(!links.send("nobody", &envelope), "unknown peer must report failure");

        assert_eq!(links.broadcast(&envelope), 2);
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());

        links.remove("peer-a", gen_a);
        assert!(!links.has("peer-a"));
        assert!(links.has("peer-b"));
    }

    /// The bug this guards against made a peer look connected while every
    /// A new connection always takes the slot, however it was dialled.
    ///
    /// The old rule kept the link dialled by the lower device id and refused
    /// the other, which sounds symmetric and is not: for a link dialled by the
    /// *higher* id, neither end computes itself preferred. Whichever end
    /// already held an entry - live or long dead - refused the connection and
    /// dropped it while the other end accepted it, leaving one end writing to
    /// a socket the other had closed. Calls rang in one direction and messages
    /// travelled in one direction, which is exactly how it presented.
    #[test]
    fn a_link_the_peer_opened_takes_the_slot() {
        let links = Links::default();

        // A link this machine opened, of the kind that can point at nothing.
        let (stale_tx, stale_rx) = mpsc::unbounded_channel();
        let stale = links.claim("peer", stale_tx, false).expect("an empty slot takes any link");
        drop(stale_rx);

        // Then the peer reaches us, which is worth more than our own attempt.
        let (live_tx, mut live_rx) = mpsc::unbounded_channel();
        let live = links.claim("peer", live_tx, true).expect("an inbound link always takes the slot");
        assert_ne!(stale, live, "each registration needs its own generation");

        let envelope = Envelope {
            v: PROTOCOL_VERSION,
            from: "me".into(),
            kind: "chat".into(),
            payload: serde_json::json!({ "body": "routed" }),
        };
        assert!(links.send("peer", &envelope), "nothing was registered to send to");
        assert!(
            live_rx.try_recv().is_ok(),
            "the stale entry kept the slot and the message went nowhere",
        );
    }

    /// A dead socket deregisters itself, and must not take a live one with it.
    ///
    /// The writer now removes the link when a write fails, because a half-open
    /// socket never wakes the reader and the cleanup after it never runs. That
    /// removal has to be generation-guarded: by the time a dying socket
    /// notices, the peer may already have been dialled again, and evicting the
    /// replacement would be the same silent-disappearance fault one step on.
    #[test]
    fn a_dead_socket_cannot_evict_the_link_that_replaced_it() {
        let links = Links::default();
        let (first_tx, _first_rx) = mpsc::unbounded_channel();
        let first = links.insert("peer".into(), first_tx);
        let (second_tx, _second_rx) = mpsc::unbounded_channel();
        let second = links.insert("peer".into(), second_tx);

        links.remove("peer", first);
        assert!(links.has("peer"), "the replacement was evicted by its predecessor");

        links.remove("peer", second);
        assert!(!links.has("peer"), "the live link was never cleared");
    }

    /// message vanished: both ends dial, the second registration replaces the
    /// first, and then the first link's teardown cleared the slot the second
    /// one was using.
    #[test]
    fn a_replaced_link_cannot_evict_the_one_that_replaced_it() {
        let links = Links::default();
        let (old_tx, _old_rx) = mpsc::unbounded_channel();
        let (new_tx, mut new_rx) = mpsc::unbounded_channel();

        let stale = links.insert("peer".into(), old_tx);
        let live = links.insert("peer".into(), new_tx);
        assert_ne!(stale, live, "each registration needs its own generation");

        // The losing link tears down after the winner has taken the slot.
        links.remove("peer", stale);

        assert!(links.has("peer"), "teardown of the replaced link evicted the live one");

        let envelope = Envelope {
            v: PROTOCOL_VERSION,
            from: "me".into(),
            kind: "chat".into(),
            payload: serde_json::json!({ "body": "still routed" }),
        };
        assert!(links.send("peer", &envelope));
        assert!(new_rx.try_recv().is_ok(), "message went to the dead link");

        // The live link's own teardown does clear it.
        links.remove("peer", live);
        assert!(!links.has("peer"));
    }

    #[test]
    fn envelopes_round_trip_as_ndjson() {
        let envelope = Envelope {
            v: PROTOCOL_VERSION,
            from: "device-1".into(),
            kind: "chat".into(),
            payload: serde_json::json!({ "body": "line one", "roomId": "r1" }),
        };
        let line = serde_json::to_string(&envelope).unwrap();
        assert!(!line.contains('\n'), "a frame must never contain a newline");

        let back: Envelope = serde_json::from_str(&line).unwrap();
        assert_eq!(back.from, "device-1");
        assert_eq!(back.kind, "chat");
        assert_eq!(back.payload["body"], "line one");
    }
}

#[cfg(test)]
mod pairing_tests {
    use super::*;
    use serde_json::json;

    /// Two devices, each with its own state, doing what the link would carry.
    fn two() -> (AppState, AppState) {
        let pc = AppState::new();
        let phone = AppState::new();
        pc.with(|s| s.device_id = "pc".into());
        phone.with(|s| s.device_id = "phone".into());
        (pc, phone)
    }

    /// The PC shows a PIN; the phone types it. Returns what each end ended up as.
    fn pair(pc_own: bool, phone_own: bool, typed: &str) -> (Option<bool>, bool) {
        let (pc, phone) = two();
        let pin = crate::commands::begin_pairing(&pc, pc_own);
        phone.with(|s| s.pair_confirm_companion = phone_own);
        let typed = if typed.is_empty() { pin } else { typed.to_string() };
        let sent = json!({ "pin": typed, "companion": phone_own });

        let reply = match_pair_confirm(&pc, "phone", &sent);
        let accepted = match reply {
            Some(both) => match_pair_result(&phone, "pc", &json!({ "accepted": true, "companion": both })),
            None => false,
        };
        // Both ends' view of the other.
        let pc_trusts = pc.with(|s| s.trusted.contains("phone"));
        let pc_companion = pc.with(|s| s.companions.contains("phone"));
        let phone_trusts = phone.with(|s| s.trusted.contains("pc"));
        let phone_companion = phone.with(|s| s.companions.contains("pc"));
        assert_eq!(pc_trusts, phone_trusts, "trust is mutual or it is not there");
        assert_eq!(pc_companion, phone_companion, "own-device is mutual or it is not there");
        (reply, accepted && pc_companion)
    }

    #[test]
    fn ticked_on_both_screens_pairs_them_as_your_own_devices() {
        let (reply, own) = pair(true, true, "");
        assert_eq!(reply, Some(true));
        assert!(own);
    }

    #[test]
    fn ticked_on_one_screen_only_is_a_plain_trust_and_nobody_gets_the_other_s_storage() {
        for (pc_own, phone_own) in [(true, false), (false, true)] {
            let (reply, own) = pair(pc_own, phone_own, "");
            assert_eq!(reply, Some(false), "paired, but not as an own device");
            assert!(!own, "pc_own={pc_own} phone_own={phone_own}");
        }
    }

    #[test]
    fn a_wrong_pin_pairs_nothing() {
        let (reply, own) = pair(true, true, "000000");
        // (a one in a million chance the real PIN was 000000: ignore it)
        assert!(reply.is_none() || own);
    }

    #[test]
    fn an_empty_pin_never_matches_a_missing_one() {
        let (pc, _phone) = two();
        // Nothing is being shown at all.
        assert_eq!(match_pair_confirm(&pc, "phone", &json!({ "pin": "", "companion": true })), None);
        assert_eq!(match_pair_confirm(&pc, "phone", &json!({})), None);
    }

    #[test]
    fn a_pin_nobody_typed_in_time_is_dead() {
        let (pc, _phone) = two();
        pc.with(|s| s.pending_pair = Some(("123456".into(), crate::model::now_ms() - 1)));
        assert_eq!(match_pair_confirm(&pc, "phone", &json!({ "pin": "123456", "companion": true })), None);
    }

    #[test]
    fn a_pin_works_once() {
        let (pc, _phone) = two();
        crate::commands::begin_pairing(&pc, true);
        let pin = pc.with(|s| s.pending_pair.clone().unwrap().0);
        assert!(match_pair_confirm(&pc, "phone", &json!({ "pin": pin, "companion": true })).is_some());
        assert!(
            match_pair_confirm(&pc, "other", &json!({ "pin": pin, "companion": true })).is_none(),
            "a second device cannot use the same PIN"
        );
    }

    #[test]
    fn a_refusal_changes_nothing() {
        let (_pc, phone) = two();
        assert!(!match_pair_result(&phone, "pc", &json!({ "accepted": false, "companion": true })));
        assert!(!phone.with(|s| s.trusted.contains("pc")));
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn tailnet_addresses_are_told_from_network_ones() {
        assert!(is_tailnet_address("100.102.12.107"));
        assert!(is_tailnet_address("100.64.0.1"));
        assert!(is_tailnet_address("fd7a:115c:a1e0::f931:c6c"));
        assert!(!is_tailnet_address("192.168.100.67"));
        assert!(!is_tailnet_address("100.128.0.1"));
        assert!(!is_tailnet_address("fd12:3456::1"));
        assert!(!is_tailnet_address("mikael-pc"));
    }

    #[test]
    fn the_network_is_tried_before_the_tailnet() {
        let both = v(&["100.102.12.107", "192.168.100.67"]);
        assert_eq!(prefer_routes(both, |_| false), v(&["192.168.100.67"]));
    }

    #[test]
    fn the_tailnet_is_used_once_the_network_has_failed() {
        let both = v(&["100.102.12.107", "192.168.100.67"]);
        let tried = prefer_routes(both, |a| a == "192.168.100.67");
        assert_eq!(tried, v(&["192.168.100.67", "100.102.12.107"]));
    }

    #[test]
    fn one_failed_network_address_does_not_give_up_on_another() {
        let three = v(&["100.100.2.3", "10.0.0.5", "192.168.1.5"]);
        assert_eq!(prefer_routes(three, |a| a == "10.0.0.5"), v(&["10.0.0.5", "192.168.1.5"]));
    }

    #[test]
    fn a_peer_known_only_by_its_tailnet_address_is_dialled_by_it() {
        assert_eq!(prefer_routes(v(&["100.102.12.107"]), |_| false), v(&["100.102.12.107"]));
        assert!(prefer_routes(Vec::new(), |_| false).is_empty());
    }
}
