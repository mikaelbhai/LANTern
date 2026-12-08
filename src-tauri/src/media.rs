//! Builds the Theatre library from published media shares.
//!
//! Titles come from filenames, because a media folder rarely carries metadata
//! and LANTern will not ask the internet for any. Duration and track lists do
//! come from the container header, read once per file and cached — see
//! `probe_cached` below.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::model::ShareMode;
use crate::state::AppState;

const VIDEO_EXTS: [&str; 7] = ["mp4", "webm", "mkv", "mov", "m4v", "avi", "ogv"];

/// One file's container header, kept as long as the file has not changed.
struct CachedProbe {
    size: u64,
    mtime_ms: u64,
    probe: crate::ebml::Probe,
}

/// Reads duration and track list from a container header, at most once per
/// file per run.
///
/// A rescan happens every time a share changes at all — one new episode
/// republishes the whole folder — and without this, every title already on
/// the shelf paid the same seek-and-parse cost as the one that actually
/// changed. Keyed on size and modified time rather than trusted blindly: a
/// file replaced in place (a better rip of the same name) gets a cache miss
/// because at least one of the two almost always changes with it.
fn probe_cached(path: &Path, size: u64, mtime_ms: u64) -> Option<crate::ebml::Probe> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, CachedProbe>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));

    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard.get(path) {
            if entry.size == size && entry.mtime_ms == mtime_ms {
                return Some(entry.probe.clone());
            }
        }
    }

    let probe = if crate::ebml::is_matroska(path) {
        crate::ebml::probe(path).ok()
    } else if crate::mp4::is_mp4(path) {
        crate::mp4::probe(path).ok()
    } else {
        None
    }?;

    if let Ok(mut guard) = cache.lock() {
        guard.insert(
            path.to_path_buf(),
            CachedProbe { size, mtime_ms, probe: probe.clone() },
        );
    }
    Some(probe)
}

/// Rescans every running media share and returns the library.
pub fn rebuild(state: &AppState) -> Vec<serde_json::Value> {
    let (shares, ip, host_port) = state.with(|s| {
        (
            s.shares
                .iter()
                .filter(|sh| sh.mode == ShareMode::Media && sh.running)
                .map(|sh| (sh.id.clone(), sh.slug.clone(), PathBuf::from(&sh.path)))
                .collect::<Vec<_>>(),
            s.net.ip.clone(),
            s.net.host_port,
        )
    });

    // This device's own library, so its own address is the right one — there
    // is no request to take a better answer from.
    let authority = format!("{ip}:{host_port}");

    let mut items = Vec::new();
    for (share_id, slug, root) in shares {
        // A copy synced onto this device is read by this device and offered to
        // nobody (the share is unlisted), so it is addressed by the one name
        // that needs no network: loopback. It used to carry this device's LAN
        // address like everything else, and that address stops existing the
        // moment Wi-Fi drops - which is exactly when a copy kept for offline
        // viewing is wanted. The film was on the phone and the phone could not
        // reach it: "Can't reach", with the file one process away.
        let authority = if slug == crate::transfers::SYNCED_SLUG {
            format!("127.0.0.1:{host_port}")
        } else {
            authority.clone()
        };
        items.extend(items_for_share(&share_id, &slug, &root, &authority));
    }
    items
}

/// Every library entry for one media share.
///
/// The single place that decides what a library entry looks like. The HTTP
/// manifest a peer fetches used to walk the same folder with its own weaker
/// implementation, emitting raw filenames with no quality, no subtitles and no
/// episode numbers — and once the two shapes drifted apart, a peer's Theatre
/// received nothing it could read at all.
pub fn items_for_share(
    share_id: &str,
    slug: &str,
    root: &Path,
    // Host and port together, as `192.168.1.5:7981`. One argument rather than
    // two because they always travel together and the caller that matters
    // reads them from a single request header.
    authority: &str,
) -> Vec<serde_json::Value> {
    let mut items = Vec::new();

    for rel in walk_videos(root) {
        let meta = std::fs::metadata(root.join(&rel)).ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime_ms = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let parsed = parse_title(&rel);

        let url_path = rel
            .split('/')
            .map(percent_encode)
            .collect::<Vec<_>>()
            .join("/");

        let mut item = serde_json::json!({
            "id": format!("{share_id}:{rel}"),
            "title": parsed.title,
            "shareId": share_id,
            "relPath": rel,
            "durationSec": 0,
            "sizeBytes": size,
            "kind": parsed.kind,
            "genres": Vec::<String>::new(),
            "addedAt": crate::model::now_ms(),
            "progressSec": 0,
            "streamUrl": format!("http://{authority}/{slug}/{url_path}"),
        });

        // Read from the raw relative path, not the cleaned title: cleaning is
        // what removes the very tags this is looking for.
        if let Some(quality) = parse_quality(&rel) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("quality".into(), serde_json::Value::String(quality));
            }
        }

        let video_path = root.join(&rel);
        let (art, sidecars) = crate::sidecar::beside(&video_path);
        let dir_prefix = match url_path.rfind('/') {
            Some(i) => &url_path[..=i],
            None => "",
        };

        // Duration and subtitle tracks both come out of the container, so the
        // header is read once and used for both.
        let mut embedded: Vec<serde_json::Value> = Vec::new();
        let mut audio_tracks: Vec<serde_json::Value> = Vec::new();
        let mut duration_sec = 0.0f64;

        // Both containers, not just Matroska. Half a typical library is MP4,
        // and a web release routinely carries a dozen subtitle tracks and
        // several audio ones — reading only MKV meant those files showed
        // nothing at all. Cached on size and modified time, so a rescan only
        // pays for the header seek-and-parse on a file that actually changed.
        let probed = probe_cached(&video_path, size, mtime_ms);

        if let Some(probed) = probed {
            duration_sec = probed.duration_sec.unwrap_or(0.0);
            for track in &probed.tracks {
                match track.kind.as_str() {
                    "subtitle" => {
                        // Bitmap subtitles would need rendering rather than
                        // converting; offering them would only fail later.
                        if track.codec.contains("PGS")
                            || track.codec.contains("VobSub")
                            || track.codec.contains("CEA")
                        {
                            continue;
                        }
                        embedded.push(serde_json::json!({
                            "label": track.label(),
                            "lang": track.lang,
                            "url": format!(
                                "http://{authority}/{slug}/{url_path}?subtitle={}",
                                track.number
                            ),
                        }));
                    }
                    "audio" => {
                        // The ordinal among audio tracks, which is what the
                        // remux endpoint maps with `0:a:N` — not the track
                        // number inside the container.
                        let ordinal = audio_tracks.len() as u64;
                        audio_tracks.push(serde_json::json!({
                            "index": ordinal,
                            "label": track.label(),
                            "lang": track.lang,
                            "codec": track.codec,
                            "default": track.default,
                            "webSafe": crate::audiotrack::is_web_safe(&track.codec),
                        }))
                    }
                    _ => {}
                }
            }
        }

        if let Some(obj) = item.as_object_mut() {
            if duration_sec > 0.0 {
                obj.insert("durationSec".into(), (duration_sec.round() as u64).into());
            }
            // A generated still, unless the folder already has real artwork.
            // Either way the client never decodes video to draw a card.
            if art.is_none() {
                obj.insert(
                    "posterUrl".into(),
                    serde_json::Value::String(format!(
                        "http://{authority}/{slug}/{url_path}?thumb=1"
                    )),
                );
            }
            if let Some(art) = art {
                obj.insert(
                    "posterUrl".into(),
                    serde_json::Value::String(format!(
                        "http://{authority}/{slug}/{dir_prefix}{}",
                        percent_encode(&art)
                    )),
                );
            }

            // Embedded first, then sidecars: a file's own tracks are the ones
            // the author intended, and a downloaded .srt is the fallback.
            let mut all = embedded;
            all.extend(sidecars.iter().map(|sub| {
                // `sub.file` may itself be a path ("Subs/Film.en.srt") when
                // the subtitle came from a subfolder — encoded segment by
                // segment like the video's own `url_path`, or the `/` that
                // separates them would be escaped into `%2F` and broken.
                let sub_path = sub.file.split('/').map(percent_encode).collect::<Vec<_>>().join("/");
                serde_json::json!({
                    "label": sub.label,
                    "lang": sub.lang,
                    "url": format!("http://{authority}/{slug}/{dir_prefix}{sub_path}"),
                })
            }));
            if !all.is_empty() {
                obj.insert("subtitles".into(), serde_json::Value::Array(all));
            }

            // Listed when there is a choice to make, and — this is the part
            // that was missing — also when there is only one track and the
            // browser cannot decode it.
            //
            // A webview cannot switch between tracks muxed into a file, so the
            // switch happens here by remuxing. Hiding a lone E-AC-3 track
            // because "there is nothing to switch to" is what left five
            // episodes playing in silence on a phone, with no control to fix
            // it: the one case that needs the remux was the one case never
            // offered it. Desktop hid the fault, because Windows lends the
            // webview a Dolby decoder that Android has none of.
            let unplayable = audio_tracks
                .iter()
                .any(|t| t.get("webSafe").and_then(|v| v.as_bool()) == Some(false));
            if audio_tracks.len() > 1 || unplayable {
                obj.insert("audioTracks".into(), serde_json::Value::Array(audio_tracks));
                // Whether *this* device, the one holding the file, can re-cut it
                // for a chosen track. The viewer used to ask itself, and a phone
                // has no ffmpeg, so it refused every switch on a film its host
                // could perfectly well have done - the menu said "needs ffmpeg
                // on the device sharing this file" about a PC that had it.
                obj.insert(
                    "canSwitchAudio".into(),
                    serde_json::Value::Bool(crate::audiotrack::ffmpeg_path().is_some()),
                );
            }
        }

        if let (Some(series), Some(season), Some(episode)) =
            (parsed.series, parsed.season, parsed.episode)
        {
            let obj = item.as_object_mut().unwrap();
            obj.insert("series".into(), series.into());
            obj.insert("season".into(), season.into());
            obj.insert("episode".into(), episode.into());
        }

        items.push(item);
    }

    items
}

/// Replaces the library and reports whether anything changed.
/// Where the viewer got to in one title, and how they were watching it.
///
/// Languages are stored rather than track numbers. A number means nothing once
/// a file is replaced by a different release of the same film, and it cannot
/// carry to the next episode; "jpn" survives both.
#[derive(Clone, Debug, Default)]
pub struct Resume {
    /// The title as it reads, not where it is kept. See `title_key`.
    pub title_key: Option<String>,
    pub duration_sec: f64,
    pub progress_sec: f64,
    pub audio_lang: Option<String>,
    pub subtitle_lang: Option<String>,
    /// When this row last changed — a proxy for "last watched," since that is
    /// the only moment anything here is written. Drives sorting by recency.
    pub watched_at: i64,
}

/// Reads every stored playback position.
///
/// One query rather than one per title: a library of a few thousand entries
/// would otherwise make a scan quadratic in database round trips.
pub fn stored_progress(state: &AppState) -> std::collections::HashMap<String, Resume> {
    state.with(|s| {
        let mut out = std::collections::HashMap::new();
        let Some(db) = s.db.as_ref() else { return out };
        let Ok(mut stmt) = db
            .prepare(
                "SELECT id, progress_sec, audio_lang, subtitle_lang, updated_at, title_key, duration_sec
                 FROM progress",
            )
        else {
            return out;
        };
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Resume {
                    title_key: r.get::<_, Option<String>>(5).unwrap_or(None),
                    duration_sec: r.get::<_, f64>(6).unwrap_or(0.0),
                    progress_sec: r.get::<_, f64>(1)?,
                    audio_lang: r.get::<_, Option<String>>(2).unwrap_or(None),
                    subtitle_lang: r.get::<_, Option<String>>(3).unwrap_or(None),
                    watched_at: r.get::<_, i64>(4).unwrap_or(0),
                },
            ))
        }) {
            for (id, resume) in rows.flatten() {
                out.insert(id, resume);
            }
        }
        out
    })
}

/// Records the languages chosen for one title.
///
/// Written separately from the position: the position changes every few
/// seconds while a language changes when someone decides it does, and a
/// language must not be lost if the app closes before the next progress tick.
pub fn save_tracks(state: &AppState, id: &str, audio: Option<&str>, subtitle: Option<&str>) {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else { return };
        // The row may not exist yet: a language can be chosen in the first
        // seconds, before any progress has been written.
        let _ = db.execute(
            "INSERT INTO progress (id, progress_sec, duration_sec, updated_at, audio_lang, subtitle_lang)
             VALUES (?1, 0, 0, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET audio_lang = ?3, subtitle_lang = ?4, updated_at = ?2",
            rusqlite::params![id, crate::model::now_ms() as i64, audio, subtitle],
        );

        // The same choice becomes the default for anything not yet watched.
        for (key, value) in [("audio_lang", audio), ("subtitle_lang", subtitle)] {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = ?2",
                rusqlite::params![key, value.unwrap_or("")],
            );
        }
    });
}

/// The languages to start a title in when it has never been opened.
pub fn preferred_languages(state: &AppState) -> (Option<String>, Option<String>) {
    state.with(|s| {
        let Some(db) = s.db.as_ref() else {
            return (None, None);
        };
        let read = |key: &str| -> Option<String> {
            db.query_row(
                "SELECT value FROM preferences WHERE key = ?1",
                rusqlite::params![key],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .filter(|v| !v.is_empty())
        };
        (read("audio_lang"), read("subtitle_lang"))
    })
}

/// What a title is, independent of where it is kept.
///
/// Positions were keyed by the item's id - the sharing device's id and a path.
/// That is a name for a *place*: the same film on another network, from another
/// device, or as the copy synced onto this phone has a different id and so a
/// different, empty position. The name and the episode number are the same
/// wherever the file is, and the length (see `SAME_LENGTH_SEC`) tells one cut
/// of a title from another.
pub fn title_key(item: &serde_json::Value) -> Option<String> {
    let name = item
        .get("series")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("title").and_then(|v| v.as_str()))?;
    let plain: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if plain.is_empty() {
        return None;
    }
    match (
        item.get("season").and_then(|v| v.as_u64()),
        item.get("episode").and_then(|v| v.as_u64()),
    ) {
        (Some(s), Some(e)) => Some(format!("{plain}|s{s}e{e}")),
        _ => Some(plain),
    }
}

/// How far apart two lengths of the same title can be and still be the same
/// cut. Container rounding and a second of credits differ between releases of
/// one file; a director's cut does not hide inside half a minute.
pub const SAME_LENGTH_SEC: f64 = 30.0;

/// The saved position that applies to a title: its own, or the most recent one
/// recorded for the same title at the same length anywhere else.
pub fn resume_for<'a>(
    saved: &'a std::collections::HashMap<String, Resume>,
    id: &str,
    key: Option<&str>,
    duration_sec: f64,
) -> Option<&'a Resume> {
    let own = saved.get(id);
    let (Some(key), true) = (key, duration_sec > 0.0) else {
        return own;
    };
    // Every row for this title at this length - its own and anywhere else.
    let candidates = || {
        own.into_iter().chain(saved.values().filter(|r| {
            r.title_key.as_deref() == Some(key)
                && r.duration_sec > 0.0
                && (r.duration_sec - duration_sec).abs() <= SAME_LENGTH_SEC
        }))
    };
    let newest = candidates().max_by_key(|r| r.watched_at)?;
    // A row that says "the very start" is what a position looks like after
    // something went wrong - a stream that dropped, a copy that was reset - and
    // the newest write is not always the true one. Where any other row has a
    // real position for the same title, the newest of those is the one to
    // resume from.
    if newest.progress_sec < RESET_BELOW_SEC {
        if let Some(real) = candidates()
            .filter(|r| r.progress_sec > REAL_ABOVE_SEC)
            .max_by_key(|r| r.watched_at)
        {
            return Some(real);
        }
    }
    Some(newest)
}

/// A saved position under this many seconds reads as "at the start".
pub const RESET_BELOW_SEC: f64 = 5.0;
/// ...and over this many as somebody having really watched some of it.
pub const REAL_ABOVE_SEC: f64 = 60.0;

/// Whether writing this position would throw away a real one.
///
/// A film an hour in does not move to the first seconds by itself. Anything that
/// says it has - an element that was rebuilt after the host dropped and reported
/// zero, a stale copy, a reconnect that raced a save - is refused here, at the
/// one place every write passes through. Somebody who deliberately starts over
/// says so (`force`) and is let through; a few seconds in, which is what
/// starting over looks like a moment later, is above the line anyway.
pub fn regresses(state: &AppState, id: &str, progress_sec: f64) -> bool {
    if progress_sec >= RESET_BELOW_SEC {
        return false;
    }
    let before: Option<f64> = state.with(|s| {
        s.db.as_ref().and_then(|db| {
            db.query_row("SELECT progress_sec FROM progress WHERE id = ?1", [id], |r| r.get(0))
                .ok()
        })
    });
    before.is_some_and(|b| b > REAL_ABOVE_SEC)
}

/// Writes down that a position was refused, and what it would have replaced.
pub fn note_blocked(state: &AppState, id: &str, wanted: f64) {
    let before: f64 = state.with(|s| {
        s.db.as_ref()
            .and_then(|db| {
                db.query_row("SELECT progress_sec FROM progress WHERE id = ?1", [id], |r| r.get(0))
                    .ok()
            })
            .unwrap_or(0.0)
    });
    eprintln!("progress: refused {wanted:.1}s for {id}, which is at {before:.1}s");
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO progress_blocked (at, id, wanted, before) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![crate::model::now_ms() as i64, id, wanted, before],
            );
            // A log, not an archive.
            let _ = db.execute(
                "DELETE FROM progress_blocked WHERE rowid NOT IN
                 (SELECT rowid FROM progress_blocked ORDER BY at DESC LIMIT 200)",
                [],
            );
        }
    });
}

/// Records where the viewer got to, so it survives a restart.
///
/// Returns whether it was written. Refuses a position that would throw away a
/// real one (see `regresses`) unless `force` says that was meant.
pub fn save_progress(
    state: &AppState,
    id: &str,
    progress_sec: f64,
    duration_sec: f64,
    key: Option<&str>,
    force: bool,
) -> bool {
    if !force && regresses(state, id, progress_sec) {
        note_blocked(state, id, progress_sec);
        return false;
    }
    state.with(|s| {
        let Some(db) = s.db.as_ref() else { return false };
        // What is already known about the title is kept when this write does
        // not know it. While a host is away its titles are not on the shelf, so
        // a position saved then arrives with no length and no title key; the
        // row used to be overwritten with those blanks, which is how the same
        // title stopped being recognisable on another device or after the host
        // came back.
        db.execute(
            "INSERT INTO progress (id, progress_sec, duration_sec, updated_at, title_key)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                progress_sec = ?2,
                duration_sec = CASE WHEN ?3 > 0 THEN ?3 ELSE COALESCE(duration_sec, 0) END,
                updated_at = ?4,
                title_key = COALESCE(?5, title_key)",
            rusqlite::params![id, progress_sec, duration_sec, crate::model::now_ms() as i64, key],
        )
        .is_ok()
    })
}

/// The other devices' titles as they were the last time they were read.
///
/// A television that has just started has found nobody yet, and used to show
/// an empty shelf - then "nothing to watch" - for the seconds it takes the
/// network to answer, which a viewer cannot tell from there being nothing. The
/// last library is kept on disk and shown at once, with this device's own
/// positions on it, and replaced by the real one as each device answers. Marked
/// `cached` so anything that cares can tell.
pub fn remembered_library(state: &AppState) -> Vec<serde_json::Value> {
    let stored = state.with(|s| {
        s.db.as_ref().and_then(|db| {
            db.query_row(
                "SELECT value FROM preferences WHERE key = 'library_cache'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
    });
    let Some(mut items) = stored.and_then(|text| serde_json::from_str::<Vec<serde_json::Value>>(&text).ok())
    else {
        return Vec::new();
    };
    for item in items.iter_mut() {
        if let Some(fields) = item.as_object_mut() {
            fields.insert("cached".into(), serde_json::Value::Bool(true));
        }
    }
    apply_saved_progress(state, &mut items);
    items
}

/// Writes the other devices' titles down for the next start. Skipped when
/// nothing changed, because a library is hundreds of kilobytes and this runs
/// every time anybody joins.
pub fn remember_library(state: &AppState, remote: &[serde_json::Value]) {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);

    let text = serde_json::to_string(remote).unwrap_or_default();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    let hash = h.finish();
    if LAST.swap(hash, Ordering::Relaxed) == hash {
        return;
    }
    state.with(|s| {
        if let Some(db) = s.db.as_ref() {
            let _ = db.execute(
                "INSERT INTO preferences (key, value) VALUES ('library_cache', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![text],
            );
        }
    });
}

/// Puts what this device remembers onto a list of titles: where each was left,
/// when, and the audio and subtitle language it was watched in.
///
/// Used for this device's own titles and, since a title on another device has
/// no history here until it is given one, for those as well. A title from
/// another device arrives carrying *that* device's position - nothing about
/// this one's - so Continue watching was empty at first load and the place
/// only turned up once the film was opened.
pub fn apply_saved_progress(state: &AppState, built: &mut Vec<serde_json::Value>) {
    // Positions saved in an earlier session. Applied before the in-memory
    // carry-over below, so a live value still wins for a title being watched
    // right now.
    let saved = stored_progress(state);
    let (default_audio, default_subtitle) = preferred_languages(state);
    // Rows written before positions carried a title key. Given one the first
    // time their own title is seen, so the history already on this device
    // starts matching copies elsewhere without anyone having to rewatch.
    let mut unkeyed: Vec<(String, String)> = Vec::new();
    for item in built.iter_mut() {
        let Some(id) = item.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
            continue;
        };
        let key = title_key(item);
        let length = item.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let resume = resume_for(&saved, &id, key.as_deref(), length);
        if let (Some(row), Some(k)) = (saved.get(&id), key.as_ref()) {
            if row.title_key.is_none() {
                unkeyed.push((id.clone(), k.clone()));
            }
        }
        let Some(obj) = item.as_object_mut() else { continue };

        if let Some(resume) = resume {
            obj.insert(
                "progressSec".into(),
                serde_json::Value::from(resume.progress_sec),
            );
            if resume.watched_at > 0 {
                obj.insert("watchedAt".into(), serde_json::Value::from(resume.watched_at));
            }
        }

        // This title's own choice if it has one, otherwise the last choice
        // made anywhere — which is what makes the next episode open the way
        // the previous one was watched.
        let audio = resume
            .and_then(|r| r.audio_lang.clone())
            .or_else(|| default_audio.clone());
        let subtitle = resume
            .and_then(|r| r.subtitle_lang.clone())
            .or_else(|| default_subtitle.clone());

        if let Some(lang) = audio {
            obj.insert("audioLang".into(), serde_json::Value::from(lang));
        }
        if let Some(lang) = subtitle {
            obj.insert("subtitleLang".into(), serde_json::Value::from(lang));
        }
    }

    if !unkeyed.is_empty() {
        state.with(|s| {
            if let Some(db) = s.db.as_ref() {
                for (id, key) in &unkeyed {
                    let _ = db.execute(
                        "UPDATE progress SET title_key = ?2 WHERE id = ?1 AND title_key IS NULL",
                        rusqlite::params![id, key],
                    );
                }
            }
        });
    }

}

pub fn refresh(state: &AppState) -> Vec<serde_json::Value> {
    let mut built = rebuild(state);

    apply_saved_progress(state, &mut built);

    state.with(|s| {
        // Carry over playback positions so a rescan does not lose someone's place.
        for item in built.iter_mut() {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if let Some(previous) = s
                .media
                .iter()
                .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))
            {
                // The copy already on the shelf wins only when it is the newer
                // word. It used to win always, so a copy that had been reset (or
                // never had a position) replaced the one saved on disk the moment
                // a host came back and the shelf was rebuilt.
                let at = |v: &serde_json::Value| v.get("watchedAt").and_then(|x| x.as_i64()).unwrap_or(0);
                let sec = |v: &serde_json::Value| v.get("progressSec").and_then(|x| x.as_f64()).unwrap_or(0.0);
                let newer = at(previous) > at(item) || (at(previous) == at(item) && sec(previous) >= sec(item));
                // ...and a position at the very start never replaces a real one.
                let would_reset = sec(previous) < RESET_BELOW_SEC && sec(item) > REAL_ABOVE_SEC;
                if newer && !would_reset {
                    if let Some(progress) = previous.get("progressSec").cloned() {
                        item.as_object_mut().unwrap().insert("progressSec".into(), progress);
                    }
                    for key in ["audioLang", "subtitleLang", "watchedAt"] {
                        if let Some(lang) = previous.get(key).cloned() {
                            item.as_object_mut().unwrap().insert(key.into(), lang);
                        }
                    }
                } else {
                    // Languages are not positions: keep the chosen ones either way.
                    for key in ["audioLang", "subtitleLang"] {
                        if item.get(key).is_none() {
                            if let Some(lang) = previous.get(key).cloned() {
                                item.as_object_mut().unwrap().insert(key.into(), lang);
                            }
                        }
                    }
                }
            }
        }
        // A freshly scanned episode has never been rated, which looks exactly
        // like a rating that reset to whoever added it: every other episode
        // still carries the host's own choice, and this one silently does
        // not. Where every existing, explicitly-rated sibling in the same
        // series agrees, a new episode inherits that rating rather than
        // starting over - it can still be changed by hand afterwards, the
        // same as any title. A series with no rated siblings yet, or one
        // that disagrees with itself, is left alone: there is nothing
        // unambiguous to inherit.
        let mut inherited: Vec<(String, u8)> = Vec::new();
        for item in &built {
            let Some(series) = item.get("series").and_then(|v| v.as_str()) else { continue };
            let Some(url) = item.get("streamUrl").and_then(|v| v.as_str()) else { continue };
            let path = crate::rating::stream_path(url);
            if s.title_ages.contains_key(&path) {
                continue;
            }
            let mut agreed: Option<u8> = None;
            let mut all_agree = true;
            for other in &built {
                if other.get("series").and_then(|v| v.as_str()) != Some(series) {
                    continue;
                }
                let Some(other_url) = other.get("streamUrl").and_then(|v| v.as_str()) else {
                    continue;
                };
                let other_path = crate::rating::stream_path(other_url);
                if other_path == path {
                    continue;
                }
                // No entry means no signal from this sibling either way - not
                // agreement, not disagreement, just nothing to weigh yet.
                let Some(&age) = s.title_ages.get(&other_path) else {
                    continue;
                };
                match agreed {
                    None => agreed = Some(age),
                    Some(a) if a == age => {}
                    _ => {
                        all_agree = false;
                        break;
                    }
                }
            }
            if all_agree {
                if let Some(age) = agreed {
                    inherited.push((path, age));
                }
            }
        }
        for (path, age) in inherited {
            s.title_ages.insert(path, age);
        }

        // A copy synced onto this device before ratings travelled with it has
        // none, and reads as unrated. Where the same title - same name, same
        // length - is on the shelf with a rating from its host, the copy takes
        // that, and keeps it once the host is off the network.
        let mut adopted: Vec<(String, u8)> = Vec::new();
        for copy in &built {
            let Some(url) = copy.get("streamUrl").and_then(|v| v.as_str()) else { continue };
            if !url.contains("/lantern-synced/") {
                continue;
            }
            let path = crate::rating::stream_path(url);
            if s.title_ages.contains_key(&path) {
                continue;
            }
            let key = title_key(copy);
            let length = copy.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if key.is_none() || length <= 0.0 {
                continue;
            }
            let age = built.iter().find_map(|other| {
                let other_url = other.get("streamUrl").and_then(|v| v.as_str())?;
                if other_url.contains("/lantern-synced/") || title_key(other) != key {
                    return None;
                }
                let other_length = other.get("durationSec").and_then(|v| v.as_f64())?;
                if (other_length - length).abs() > SAME_LENGTH_SEC {
                    return None;
                }
                other.get("minAge").and_then(|v| v.as_u64()).map(|a| a as u8)
            });
            if let Some(age) = age {
                adopted.push((path, age));
            }
        }
        for (path, age) in adopted {
            if let Some(db) = s.db.as_ref() {
                let _ = db.execute(
                    "INSERT INTO title_ages (stream_path, min_age) VALUES (?1, ?2)
                     ON CONFLICT(stream_path) DO UPDATE SET min_age = ?2",
                    rusqlite::params![path, age as i64],
                );
            }
            s.title_ages.insert(path, age);
        }

        // What each title is rated, carried on the entry itself. Marked up
        // here rather than where the library is handed out, so every reader -
        // the screen that asks for it, and the four places that push it -
        // sees the same thing.
        for item in &mut built {
            crate::rating::annotate_with(&s.title_ages, item);
        }
        s.media = built.clone();
    });

    built
}

fn walk_videos(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut queue: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];

    while let Some((dir, depth)) = queue.pop() {
        if depth > 8 || out.len() > 5000 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                queue.push((path, depth + 1));
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !VIDEO_EXTS.contains(&ext.as_str()) {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

struct Parsed {
    title: String,
    kind: &'static str,
    series: Option<String>,
    season: Option<u32>,
    episode: Option<u32>,
}

/// Reads what it can from a filename: `Show.Name.S01E02.mkv` and friends.
fn parse_title(rel: &str) -> Parsed {
    let stem = rel
        .rsplit('/')
        .next()
        .unwrap_or(rel)
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(rel);

    if let Some((season, episode, at)) = find_episode_marker(stem) {
        let prefix = clean(&stem[..at]);
        let series = if prefix.is_empty() {
            // No show name in the filename — borrow the parent folder's.
            rel.rsplit('/')
                .nth(1)
                .map(clean)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Series".into())
        } else {
            prefix
        };
        return Parsed {
            title: series.clone(),
            kind: "episode",
            series: Some(series),
            season: Some(season),
            episode: Some(episode),
        };
    }

    // Films only: a series name is a key other things are grouped by, and what
    // the episodes of one show are called is not for this to second-guess.
    let title = tidy(&clean(stem));
    Parsed {
        // Short files read as clips; the distinction only drives which row
        // they land in, so filename length is a good enough signal on its own.
        kind: "film",
        title: if title.is_empty() { stem.to_string() } else { title },
        series: None,
        season: None,
        episode: None,
    }
}

/// Where a filename starts saying which episode it is, and which one.
///
/// Returns the season, the episode, and the byte at which the episode part
/// begins — everything before that is the show's name.
///
/// Release groups write this half a dozen ways and a library that only knows
/// one of them is a library that shows nine copies of the same programme as
/// nine separate films, which is exactly what it did:
///
/// ```text
///   Show.S03E12.1080p            the scene convention
///   Show Season 3 Episode 12     what a download site writes
///   Show Episode 9 In HD ...     the same, with no season
///   Show 3x12                    the older convention
///   Show S3 9                    a season, then a number, and no E
///   Show - 12                    anime, and the dangerous one
/// ```
///
/// The last is deliberately not matched. "Deadpool - 2016" and "Show - 1080p"
/// are the same shape, and turning a film into episode 2016 of itself is a
/// worse failure than leaving one anime file ungrouped: a wrong grouping hides
/// the film inside a series nobody will look in.
///
/// Where several markers appear, the earliest wins, because everything before
/// it is the name. "Season 3 Episode 12" has to be read as one thing, or the
/// show ends up called "Mushoku Tensei Season 3".
pub fn find_episode_marker(stem: &str) -> Option<(u32, u32, usize)> {
    let lower = stem.to_ascii_lowercase();

    let mut best: Option<(u32, u32, usize)> = None;
    let mut consider = |found: Option<(u32, u32, usize)>| {
        if let Some((s, e, at)) = found {
            if best.is_none_or(|(_, _, prev)| at < prev) {
                best = Some((s, e, at));
            }
        }
    };

    consider(scene_marker(&lower));
    consider(worded_marker(&lower));
    consider(cross_marker(&lower));
    consider(season_then_number(&lower));

    best
}

/// `S03E12`, and `s3e12`.
fn scene_marker(lower: &str) -> Option<(u32, u32, usize)> {
    let bytes = lower.as_bytes();
    for (i, _) in lower.match_indices('s') {
        // Must not be the tail of a word: "episodes12" is not a season.
        if i > 0 && (bytes[i - 1] as char).is_ascii_alphanumeric() {
            continue;
        }
        // `continue`, not `?`. The first "s" in "Show" has no digits after it,
        // and bailing out of the whole search there meant every scene-named
        // file whose title happened to contain an s was never matched.
        let Some((season, after)) = number_at(lower, i + 1) else {
            continue;
        };
        if after >= bytes.len() || bytes[after] != b'e' {
            continue;
        }
        let Some((episode, _)) = number_at(lower, after + 1) else {
            continue;
        };
        return Some((season, episode, i));
    }
    None
}

/// `S3 9` — a season marker, a separator, and the episode as a bare number.
///
/// The season is what makes this safe. "Show - 12" is refused because it is
/// the same shape as "Deadpool - 2016", but "Jujutsu Kaisen S3 9" has already
/// said which season it belongs to, and nothing but an episode follows that.
fn season_then_number(lower: &str) -> Option<(u32, u32, usize)> {
    let bytes = lower.as_bytes();
    for (i, _) in lower.match_indices('s') {
        if i > 0 && (bytes[i - 1] as char).is_ascii_alphanumeric() {
            continue;
        }
        let Some((season, after)) = number_at(lower, i + 1) else {
            continue;
        };
        // Two digits at most: "S2024" is a year somebody wrote without a gap.
        if after - (i + 1) > 2 {
            continue;
        }
        // A separator has to follow. Without one this is a resolution or a
        // year rather than a season, and "s01e02" belongs to the scene reader.
        if after >= bytes.len() || !matches!(bytes[after], b' ' | b'.' | b'-' | b'_') {
            continue;
        }
        let mut j = after;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'.' | b'-' | b'_') {
            j += 1;
        }
        let Some((episode, end)) = number_at(lower, j) else {
            continue;
        };
        // Three digits at most, and no letter welded to the end: "S2 1080p"
        // is a season and a resolution, not episode 1080.
        if end - j > 3 || (end < bytes.len() && (bytes[end] as char).is_ascii_alphabetic()) {
            continue;
        }
        return Some((season, episode, i));
    }
    None
}

/// `Season 3 Episode 12`, `Episode 9`, `Ep. 4`.
///
/// A season with no episode after it is not a marker: "Season 2" alone names
/// a folder of a programme, not one instalment of it, and treating it as
/// episode 1 would collapse a whole season into a single entry.
fn worded_marker(lower: &str) -> Option<(u32, u32, usize)> {
    let season_at = find_word(lower, "season");
    let season = season_at.and_then(|at| number_after(lower, at + "season".len()));

    for word in ["episode", "ep"] {
        let Some(at) = find_word(lower, word) else {
            continue;
        };
        let Some(episode) = number_after(lower, at + word.len()) else {
            continue;
        };
        // The name ends wherever the description of the episode starts, which
        // is the season if one was written before it.
        let start = match (season_at, season) {
            (Some(s_at), Some(_)) if s_at < at => s_at,
            _ => at,
        };
        return Some((season.unwrap_or(1), episode, start));
    }
    None
}

/// `3x12`, the convention before the scene settled on S03E12.
fn cross_marker(lower: &str) -> Option<(u32, u32, usize)> {
    let bytes = lower.as_bytes();
    for (i, _) in lower.match_indices('x') {
        if i == 0 || i + 1 >= bytes.len() {
            continue;
        }
        // Walk back over the season digits.
        let mut start = i;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        if start == i {
            continue;
        }
        // "1920x1080" is a resolution, not a season. A season in three digits
        // does not happen; a resolution always is.
        if i - start > 2 {
            continue;
        }
        if start > 0 && (bytes[start - 1] as char).is_ascii_alphanumeric() {
            continue;
        }
        let Ok(season) = lower[start..i].parse::<u32>() else {
            continue;
        };
        let Some((episode, after)) = number_at(lower, i + 1) else {
            continue;
        };
        if after - (i + 1) > 3 {
            continue;
        }
        return Some((season, episode, start));
    }
    None
}

/// The word, as a whole word rather than a fragment of another.
fn find_word(haystack: &str, word: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(word) {
        let at = from + rel;
        let before_ok = at == 0 || !(bytes[at - 1] as char).is_ascii_alphanumeric();
        let end = at + word.len();
        // "ep" must not match inside "epic", but "ep." and "ep 4" are fine.
        let after_ok = end >= bytes.len() || !(bytes[end] as char).is_ascii_alphabetic();
        if before_ok && after_ok {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// The first number after some separators, e.g. the 12 in `episode - 12`.
fn number_after(lower: &str, from: usize) -> Option<u32> {
    let bytes = lower.as_bytes();
    let mut i = from;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'.' | b'-' | b'_' | b':' | b'#') {
        i += 1;
    }
    number_at(lower, i).map(|(n, _)| n)
}

/// The number starting exactly at `from`, and where it ends.
fn number_at(lower: &str, from: usize) -> Option<(u32, usize)> {
    let bytes = lower.as_bytes();
    let mut end = from;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == from || end - from > 4 {
        return None;
    }
    lower[from..end].parse().ok().map(|n| (n, end))
}

/// The resolution and HDR flavour a filename is advertising.
///
/// Release names carry this and nothing else does: there is no way to know a
/// file is 2160p without decoding it, and decoding every title to scan a
/// library is not something anyone wants to wait for.
pub fn parse_quality(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();

    // Ordered widest-first so "2160p" is not matched as "60p" by a looser
    // pattern later, and so 4K wins over an incidental 1080 elsewhere.
    const RESOLUTIONS: [(&str, &str); 8] = [
        ("2160p", "4K"),
        ("4320p", "8K"),
        ("uhd", "4K"),
        ("4k", "4K"),
        ("1440p", "1440p"),
        ("1080p", "1080p"),
        ("720p", "720p"),
        ("480p", "480p"),
    ];

    let resolution = RESOLUTIONS
        .iter()
        .find(|(needle, _)| lower.contains(needle))
        .map(|(_, label)| *label);

    // Dolby Vision outranks HDR10+ outranks HDR: a file is tagged with all
    // three often enough that picking the best one is what a viewer means.
    let dynamic = if lower.contains(" dv ") || lower.contains(".dv.") || lower.contains("dolby vision") {
        Some("DV")
    } else if lower.contains("hdr10+") {
        Some("HDR10+")
    } else if lower.contains("hdr") {
        Some("HDR")
    } else {
        None
    };

    match (resolution, dynamic) {
        (Some(r), Some(d)) => Some(format!("{r} {d}")),
        (Some(r), None) => Some(r.to_string()),
        (None, Some(d)) => Some(d.to_string()),
        (None, None) => None,
    }
}

/// Removes every bracketed group from a name.
///
/// Release groups, quality tags and tracker names all live in brackets, and
/// none of them belong in a title on screen. The quality is read out first and
/// shown as its own badge, so nothing useful is lost.
fn strip_brackets(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for c in raw.chars() {
        match c {
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Drops the tracker's name from the front of a filename.
///
/// "www.UIndex.org - Palestine 36 (2025)" is one of a family: the site writes
/// itself in ahead of the title, and it is the only part of the name that is
/// not about the film.
fn strip_site_prefix(raw: &str) -> &str {
    const TLDS: [&str; 20] = [
        "com", "org", "net", "info", "io", "tv", "me", "cc", "to", "in", "is", "se", "ru", "eu",
        "xyz", "site", "top", "pro", "biz", "la",
    ];

    let Some(at) = raw.find(" - ") else { return raw };
    let head = raw[..at].trim();

    // A domain rather than a title: dotted, unspaced, and ending in a suffix
    // instead of a word. "Mr.Robot - S01E01" keeps its name; so does
    // "Dr. Strangelove - Something", because that head has a space in it.
    let ends_in_a_suffix = head.rsplit('.').next().is_some_and(|tail| {
        let tail = tail.to_ascii_lowercase();
        TLDS.contains(&tail.as_str())
    });
    let is_site = !head.contains(' ')
        && head.contains('.')
        && (head.to_ascii_lowercase().starts_with("www.") || ends_in_a_suffix);

    if is_site {
        raw[at + 3..].trim_start()
    } else {
        raw
    }
}

/// Tags that mean the title has ended.
///
/// This does not have to be complete, because only the *first* one is ever
/// needed — but it does have to be right, so anything ambiguous enough to be
/// a word in a real title is left out and caught as a pair instead: "web"
/// alone is Web of Lies, "web" followed by "dl" is a source tag.
const MARKERS: &[&str] = &[
    // Resolution.
    "480p", "576p", "720p", "1080p", "1440p", "2160p", "4320p", "4k", "8k", "uhd", "hd",
    // Codec and bit depth.
    "x264", "x265", "h264", "h265", "hevc", "avc", "av1", "xvid", "divx", "vp9", "8bit", "10bit",
    "12bit", "hi10p",
    // Where it came from.
    "bluray", "brrip", "bdrip", "bdremux", "remux", "webrip", "webdl", "hdtv", "pdtv", "dvdrip",
    "dvdscr", "hdrip", "camrip", "telesync", "amzn", "dsnp", "hmax", "atvp", "itunes", "repack",
    "proper",
    // Dynamic range.
    "hdr", "hdr10", "hdr10+", "sdr", "dolbyvision", "dovi",
    // Language and subtitles.
    "multi", "multisub", "dual", "dualaudio", "sub", "subs", "subbed", "esub", "esubs", "msubs",
    "dub", "dubbed",
    // Groups and trackers.
    "yify", "yts", "rarbg", "ettv", "eztv", "galaxyrg", "tgx", "psa", "mkvcage", "shaanig",
    "anoxmous", "tigole", "qxr", "megusta", "nogrp", "ntb", "cmrg", "edith", "successfulcrab",
];

/// The latest four-digit number that could be a release year rather than a name.
///
/// Blade Runner 2049 is the reason this is not simply "any four digits from
/// 1900". A film named after a future year is named, not dated, and dropping
/// that number deletes the title instead of tidying it. Nothing has been
/// released in 2049, so nothing released can be confused with it.
///
/// Taken from the clock rather than written down, because a constant here
/// would quietly start eating real years a few of them from now.
fn latest_plausible_year() -> u32 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Approximate, deliberately: this decides only whether four digits are a
    // year, and being a day out at New Year changes nothing.
    1970 + (secs / 31_556_952) as u32 + 1
}

fn is_release_year(token: &str, latest: u32) -> bool {
    token.len() == 4 && matches!(token.parse::<u32>(), Ok(y) if (1900..=latest).contains(&y))
}

/// Turns `Some.Show.Name-1080p_x264` into `Some Show Name`.
///
/// By truncation, not by filtering. A release name is laid out as `Title
/// (Year) Quality Source Codec Audio-GROUP`, so everything from the first tag
/// onwards is bookkeeping and none of it is the title.
///
/// Filtering meant naming every tag that exists, which is a list that can only
/// ever be one release short: "Flow 2024 1080p WEB-DL HEVC x265 BONE" reached
/// the screen as "Flow DL BONE" — DL because it was the far half of a
/// hyphenated tag that the separator had already split in two, and BONE
/// because no list contains every group's name. Truncating has to recognise
/// one tag, not all of them, and what follows can be anything at all.
fn clean(raw: &str) -> String {
    let stripped = strip_brackets(raw);
    let raw = strip_site_prefix(stripped.trim());

    /// Audio formats, which arrive with a channel count welded on: AAC5,
    /// DDP5, DTS, EAC3. Matching on the prefix catches every variation
    /// without listing them.
    const AUDIO: [&str; 11] = [
        "aac", "ac3", "eac3", "ddp", "dd", "dts", "truehd", "atmos", "flac", "opus", "mp3",
    ];

    let is_audio = |lower: &str| {
        AUDIO.iter().any(|a| {
            lower.starts_with(a) && lower[a.len()..].chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    };

    let tokens: Vec<&str> = raw
        .split(|c: char| c == '.' || c == '_' || c == '-' || c == ' ')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();

    let is_marker = |i: usize| {
        let one = tokens[i].to_ascii_lowercase();
        if MARKERS.contains(&one.as_str()) || is_audio(&one) {
            return true;
        }
        // Hyphenated and dotted tags arrive in halves, because the separator
        // between them is the same one that separates words: WEB-DL, Blu-Ray,
        // x.265, HDR 10.
        tokens.get(i + 1).is_some_and(|next| {
            let joined = format!("{one}{}", next.to_ascii_lowercase());
            MARKERS.contains(&joined.as_str())
        })
    };

    // From one, not zero. A name that is nothing but tags is a name this
    // cannot improve, and showing it verbatim beats showing nothing.
    let cut = (1..tokens.len()).find(|&i| is_marker(i)).unwrap_or(tokens.len());
    let truncated = cut < tokens.len();
    let mut kept: Vec<&str> = tokens[..cut].to_vec();

    // A bare four-digit year is the release year rather than part of the name
    // — but only where the filename is evidently a release name, which is
    // either because tags followed it or because the whole name is written in
    // dots. A film somebody named by hand keeps whatever number is in it.
    //
    // Anywhere in the name, not only at the end: the year sits before the
    // edition as often as after it, which left "Jujutsu Kaisen 0 The Movie
    // 2021 JAPANESE" and "Kingdom Of Heaven 2005 DIRECTOR'S CUT" carrying a
    // date in the middle of a sentence.
    if truncated || !raw.contains(' ') {
        let latest = latest_plausible_year();
        let trimmed: Vec<&str> = kept
            .iter()
            .copied()
            .filter(|t| !is_release_year(t, latest))
            .collect();
        if !trimmed.is_empty() {
            kept = trimmed;
        } else {
            // Every token was a year, so the first one is the title and the
            // rest are the date: 1917 came out in 2019, 2012 in 2009. Both
            // are films, and both would otherwise be left as a pair of
            // numbers or thrown away entirely.
            kept.truncate(1);
        }
    }

    kept.join(" ").trim().to_string()
}

/// Words a title keeps in lower case unless they open it.
const SMALL_WORDS: [&str; 17] = [
    "a", "an", "and", "the", "of", "in", "on", "to", "for", "at", "by", "or", "vs", "with", "from", "into", "as",
];

/// Edition tags that a release shouts at the end of a name.
const EDITIONS: [&str; 6] = ["extended", "unrated", "uncut", "remastered", "theatrical", "imax"];

/// Makes a title read as a title.
///
/// Releases write "Harry Potter And The Goblet Of Fire" in one file and "Harry
/// Potter and the Prisoner of Azkaban" in the next, and a saga's sheet showed the
/// two side by side, with "Sorcerers Stone EXTENDED" shouted at the end. Found
/// reading a real collection, not a list of rules.
///
/// Only a name that is already in Title Case is touched: one somebody typed in
/// lower case, or with their own mix, is theirs. Capitalisation never reaches a
/// key (`title_key` folds it), so nothing keyed on a title moves.
fn tidy(title: &str) -> String {
    let words: Vec<&str> = title.split(' ').filter(|w| !w.is_empty()).collect();
    let titled = |w: &&str| w.chars().next().map_or(true, |c| !c.is_alphabetic() || c.is_uppercase());
    if words.len() < 2 || !words.iter().all(titled) {
        return title.to_string();
    }

    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut edition: Option<String> = None;
    for (i, w) in words.iter().enumerate() {
        let lower = w.to_lowercase();
        // The last word, in capitals, naming a cut: an edition, not a title.
        if i == words.len() - 1 && i > 0 && EDITIONS.contains(&lower.as_str()) && w.chars().all(|c| !c.is_lowercase()) {
            let mut c = lower.chars();
            edition = c.next().map(|f| format!("({}{})", f.to_uppercase(), c.as_str()));
            continue;
        }
        let after_colon = out.last().is_some_and(|p| p.ends_with(':'));
        if i > 0 && !after_colon && SMALL_WORDS.contains(&lower.as_str()) {
            out.push(lower);
        } else if lower == "sorcerers" || lower == "philosophers" {
            // The possessive the filename had no way to write.
            out.push(format!("{}'s", &w[..w.len() - 1]));
        } else {
            out.push((*w).to_string());
        }
    }
    out.extend(edition);
    out.join(" ")
}


/// Percent-encodes a single path segment for use in a URL.
pub(crate) fn percent_encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{clean, parse_quality, tidy};

    #[test]
    fn a_title_in_title_case_reads_as_a_title() {
        assert_eq!(tidy("Harry Potter And The Goblet Of Fire"), "Harry Potter and the Goblet of Fire");
        assert_eq!(tidy("Harry Potter And The Sorcerers Stone EXTENDED"), "Harry Potter and the Sorcerer's Stone (Extended)");
        assert_eq!(tidy("The Lord Of The Rings"), "The Lord of the Rings");
        assert_eq!(tidy("Star Wars: A New Hope"), "Star Wars: A New Hope");
        // Somebody's own writing is left alone.
        assert_eq!(tidy("my holiday in Spain"), "my holiday in Spain");
        assert_eq!(tidy("Harry Potter and the Prisoner of Azkaban"), "Harry Potter and the Prisoner of Azkaban");
        // A one-word name that happens to be an edition is a name.
        assert_eq!(tidy("EXTENDED"), "EXTENDED");
    }

    /// Real names from a real library — the ones that were showing verbatim.
    #[test]
    fn strips_bracketed_noise_from_titles() {
        assert_eq!(
            clean("Top Gun Maverick (2022) [1080p]"),
            "Top Gun Maverick (2022)",
            "a quality tag in brackets is not part of the title"
        );
        assert_eq!(
            clean("Jujutsu Kaisen 0 The Movie JAPANESE AAC5 1 [YTS MX]"),
            "Jujutsu Kaisen 0 The Movie JAPANESE",
            "the release group goes, the film name stays"
        );
        assert_eq!(clean("La La Land 10bit AAC5 1 [YTS MX]"), "La La Land");
    }

    /// Names straight out of the library this was reported from, and what
    /// each of them used to put on screen: "Flow DL BONE", "Chronicle BrRip
    /// YIFY", "Palestine 36 WORLD".
    #[test]
    fn the_title_stops_where_the_release_tags_start() {
        for (raw, want) in [
            ("Flow 2024 1080p WEB-DL HEVC x265 BONE", "Flow"),
            ("Flow.2024.1080p.WEB-DL.HEVC.x265-BONE", "Flow"),
            ("Chronicle 2012 BrRip XviD AC3 YIFY", "Chronicle"),
            (
                "Chainsaw Man The Movie Reze Arc 2025 2160p iT WEB-DL DV HDR10+ MULTi",
                "Chainsaw Man The Movie Reze Arc",
            ),
            (
                "www.UIndex.org - Palestine 36 (2025) 1080p WEBRip x264 WORLD",
                "Palestine 36 (2025)",
            ),
            ("The.Quiet.Harbour.2023.1080p.x265", "The Quiet Harbour"),
            ("Some Film 2019 Blu-Ray 10bit DTS 5.1", "Some Film"),
            // The year sits before the edition as often as after it.
            (
                "Jujutsu.Kaisen.0.The.Movie.2021.JAPANESE.1080p.BluRay.x264.AAC5.1",
                "Jujutsu Kaisen 0 The Movie JAPANESE",
            ),
            (
                "Kingdom.Of.Heaven.2005.DIRECTOR'S.CUT.ROADSHOW.BLURAY.1080p",
                "Kingdom Of Heaven DIRECTOR'S CUT ROADSHOW",
            ),
        ] {
            assert_eq!(clean(raw), want, "{raw}");
        }
    }

    /// Files from the library this was reported from, by their path under the
    /// share. Each arrived on screen with its release tags, or as twelve films
    /// instead of twelve episodes.
    #[test]
    fn the_reported_library_reads_as_it_should() {
        let film = |rel: &str| {
            let p = parse_title(rel);
            (p.title, p.kind, p.series, p.season, p.episode)
        };
        assert_eq!(
            film("Iron Man 2 (2010) [1080p]/Iron.Man.2.2010.1080p.BrRip.x264.YIFY.mp4"),
            ("Iron Man 2".to_string(), "film", None, None, None)
        );
        assert_eq!(
            film("Thunderbolts (2025) [REPACK] [1080p] [WEBRip] [x265] [10bit] [5.1] [YTS.MX]/Thunderbolts.2025.REPACK.1080p.WEBRip.x265.10bit.AAC5.1-[YTS.MX].mp4"),
            ("Thunderbolts".to_string(), "film", None, None, None)
        );
        let ep = film("Shows/Jaadugar A Witch In Mongolia/Jaadugar A Witch In Mongolia Episode 9 In HD Online For Free - Animenosub.mp4");
        assert_eq!(ep.1, "episode", "{ep:?}");
        assert_eq!(ep.2.as_deref(), Some("Jaadugar A Witch In Mongolia"), "{ep:?}");
        assert_eq!(ep.4, Some(9), "{ep:?}");
    }

    /// A film named after a future year is named, not dated. This is the one
    /// case where dropping the number deletes the title instead of tidying
    /// it, so it survives even with release tags stacked behind it.
    #[test]
    fn a_year_that_has_not_happened_is_part_of_the_name() {
        assert_eq!(clean("Blade Runner 2049 1080p WEB-DL x265"), "Blade Runner 2049");
        assert_eq!(clean("Blade.Runner.2049.2017.1080p.BluRay"), "Blade Runner 2049");
        // A name that is nothing but years keeps the first, which is the
        // title; the rest is when it came out.
        assert_eq!(clean("1917.2019.1080p.BluRay.x264"), "1917");
        assert_eq!(clean("2012.2009.1080p.BluRay"), "2012");
        assert_eq!(clean("1917"), "1917");
    }

    /// The other half of the same job: a name with nothing to strip must come
    /// out exactly as it went in. Truncation that fires early is worse than
    /// junk left on the end, because it deletes the film's actual name.
    #[test]
    fn a_name_with_nothing_to_strip_is_untouched() {
        for name in [
            "English Vinglish",
            "Blade Runner 2049",
            "Palestine 36",
            "La La Land",
            "Se7en",
            "1917",
        ] {
            assert_eq!(clean(name), name, "{name}");
        }

        // A dotted head before a dash is only a tracker when it ends in one
        // of their suffixes. This one is a show, and keeps its name.
        assert_eq!(clean("Mr.Robot - Something"), "Mr Robot Something");
    }

    #[test]
    fn reads_resolution_and_dynamic_range() {
        assert_eq!(parse_quality("Spider Man [2160p]").as_deref(), Some("4K"));
        assert_eq!(parse_quality("Logan (2017) [1080p]").as_deref(), Some("1080p"));
        assert_eq!(parse_quality("Show.S01E01.720p.mkv").as_deref(), Some("720p"));
        assert_eq!(
            parse_quality("Chainsaw Man The Movie iT WEB DL DV HDR10+ MULTi").as_deref(),
            Some("DV"),
            "Dolby Vision wins when several tags are present"
        );
        assert_eq!(
            parse_quality("Film 2160p HDR10+").as_deref(),
            Some("4K HDR10+"),
        );
    }

    #[test]
    fn a_plain_name_advertises_no_quality() {
        assert_eq!(parse_quality("Home Video.mp4"), None);
    }

    use super::*;
    use crate::model::{now_ms, Share};

    /// The whole point: a published media folder must appear in the library.
    #[test]
    fn a_published_media_folder_becomes_library_entries() {
        let root = std::env::temp_dir().join(format!("lantern-media-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("Subnet")).unwrap();
        std::fs::write(root.join("The.Quiet.Harbour.2023.mp4"), b"x").unwrap();
        std::fs::write(root.join("Subnet/S01E02.mkv"), b"x").unwrap();
        std::fs::write(root.join("notes.txt"), b"not a video").unwrap();

        let state = AppState::new();
        state.with(|s| {
            s.net.ip = "192.168.1.5".into();
            s.net.host_port = 7981;
            s.shares.push(Share {
                id: "sh".into(),
                name: "Videos".into(),
                path: root.to_string_lossy().to_string(),
                slug: "videos".into(),
                mode: ShareMode::Media,
                running: true,
                require_phrase: false,
                phrase: None,
                allow_upload: false,
                unlisted: false,
                audience: Vec::new(),
                file_count: 3,
                total_bytes: 3,
                created_at: now_ms(),
                requests: 0,
                bytes_served: 0,
                active_viewers: 0,
                last_request_at: None,
            });
        });

        let items = refresh(&state);
        assert_eq!(items.len(), 2, "expected 2 videos, got {}", items.len());

        let titles: Vec<String> = items
            .iter()
            .map(|i| i["title"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(titles.contains(&"The Quiet Harbour".to_string()), "{titles:?}");
        assert!(titles.contains(&"Subnet".to_string()), "{titles:?}");

        // Stream URLs must point at this device's host server.
        let url = items[0]["streamUrl"].as_str().unwrap();
        assert!(url.starts_with("http://192.168.1.5:7981/videos/"), "{url}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fault: a synced copy was addressed by the LAN address, which is gone
    /// when the network is. Its own address must not depend on one.
    #[test]
    fn a_synced_copy_is_addressed_by_loopback_not_the_lan() {
        let root = std::env::temp_dir().join(format!("lantern-media-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Loki.S01E01.mkv"), b"x").unwrap();

        let state = AppState::new();
        state.with(|s| {
            s.net.ip = "192.168.1.5".into();
            s.net.host_port = 7981;
            s.shares.push(Share {
                id: "sy".into(),
                name: "Synced".into(),
                path: root.to_string_lossy().to_string(),
                slug: crate::transfers::SYNCED_SLUG.into(),
                mode: ShareMode::Media,
                running: true,
                require_phrase: false,
                phrase: None,
                allow_upload: false,
                unlisted: true,
                audience: Vec::new(),
                file_count: 1,
                total_bytes: 1,
                created_at: now_ms(),
                requests: 0,
                bytes_served: 0,
                active_viewers: 0,
                last_request_at: None,
            });
        });

        let items = rebuild(&state);
        assert_eq!(items.len(), 1);
        let url = items[0]["streamUrl"].as_str().unwrap();
        assert!(url.starts_with("http://127.0.0.1:7981/lantern-synced/"), "{url}");

        // Ratings are keyed by the path, which the address must not change.
        assert_eq!(
            crate::rating::stream_path(url),
            "/lantern-synced/Loki.S01E01.mkv",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stopped_share_contributes_nothing() {
        let root = std::env::temp_dir().join(format!("lantern-media-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("clip.mp4"), b"x").unwrap();

        let state = AppState::new();
        state.with(|s| {
            s.shares.push(Share {
                id: "sh".into(),
                name: "Videos".into(),
                path: root.to_string_lossy().to_string(),
                slug: "videos".into(),
                mode: ShareMode::Media,
                running: false,
                require_phrase: false,
                phrase: None,
                allow_upload: false,
                unlisted: false,
                audience: Vec::new(),
                file_count: 1,
                total_bytes: 1,
                created_at: now_ms(),
                requests: 0,
                bytes_served: 0,
                active_viewers: 0,
                last_request_at: None,
            });
        });

        assert!(refresh(&state).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_episode_inherits_its_series_agreed_rating() {
        let root = std::env::temp_dir().join(format!("lantern-media-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("Subnet")).unwrap();
        std::fs::write(root.join("Subnet/S01E01.mkv"), b"x").unwrap();
        std::fs::write(root.join("Subnet/S01E02.mkv"), b"x").unwrap();

        let state = AppState::new();
        state.with(|s| {
            s.net.ip = "192.168.1.5".into();
            s.net.host_port = 7981;
            s.shares.push(Share {
                id: "sh".into(),
                name: "Videos".into(),
                path: root.to_string_lossy().to_string(),
                slug: "videos".into(),
                mode: ShareMode::Media,
                running: true,
                require_phrase: false,
                phrase: None,
                allow_upload: false,
                unlisted: false,
                audience: Vec::new(),
                file_count: 2,
                total_bytes: 2,
                created_at: now_ms(),
                requests: 0,
                bytes_served: 0,
                active_viewers: 0,
                last_request_at: None,
            });
        });

        // Both existing episodes rated by hand, in agreement, the way the
        // host actually does it: one title at a time or the whole show.
        let first = refresh(&state);
        for item in &first {
            let path = item["streamPath"].as_str().unwrap().to_string();
            state.with(|s| {
                s.title_ages.insert(path, 16);
            });
        }
        let annotated = refresh(&state);
        assert!(annotated.iter().all(|i| i["ratedByHost"].as_bool() == Some(true)));

        // A new episode lands in the same folder, the way it would from a
        // peer sync or a fresh download - nobody has rated this file yet.
        std::fs::write(root.join("Subnet/S01E03.mkv"), b"x").unwrap();
        let after = refresh(&state);
        assert_eq!(after.len(), 3, "expected 3 episodes, got {}", after.len());

        let new_one = after
            .iter()
            .find(|i| i["episode"].as_u64() == Some(3))
            .expect("the new episode should be in the library");
        assert_eq!(new_one["minAge"].as_u64(), Some(16), "{new_one:?}");
        assert_eq!(new_one["ratedByHost"].as_bool(), Some(true), "{new_one:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_episode_does_not_inherit_a_disputed_rating() {
        let root = std::env::temp_dir().join(format!("lantern-media-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("Subnet")).unwrap();
        std::fs::write(root.join("Subnet/S01E01.mkv"), b"x").unwrap();
        std::fs::write(root.join("Subnet/S01E02.mkv"), b"x").unwrap();

        let state = AppState::new();
        state.with(|s| {
            s.shares.push(Share {
                id: "sh".into(),
                name: "Videos".into(),
                path: root.to_string_lossy().to_string(),
                slug: "videos".into(),
                mode: ShareMode::Media,
                running: true,
                require_phrase: false,
                phrase: None,
                allow_upload: false,
                unlisted: false,
                audience: Vec::new(),
                file_count: 2,
                total_bytes: 2,
                created_at: now_ms(),
                requests: 0,
                bytes_served: 0,
                active_viewers: 0,
                last_request_at: None,
            });
        });

        // The two existing episodes disagree with each other - a household
        // where somebody restricted one episode and not the other, on
        // purpose or not. Either way, nothing unambiguous to hand a new
        // episode.
        let first = refresh(&state);
        for (item, age) in first.iter().zip([13u8, 18u8]) {
            let path = item["streamPath"].as_str().unwrap().to_string();
            state.with(|s| {
                s.title_ages.insert(path, age);
            });
        }

        std::fs::write(root.join("Subnet/S01E03.mkv"), b"x").unwrap();
        let after = refresh(&state);
        let new_one = after
            .iter()
            .find(|i| i["episode"].as_u64() == Some(3))
            .expect("the new episode should be in the library");
        assert_eq!(new_one["ratedByHost"].as_bool(), Some(false), "{new_one:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_series_markers_from_filenames() {
        let p = parse_title("Subnet.S01E03.1080p.mkv");
        assert_eq!(p.kind, "episode");
        assert_eq!(p.series.as_deref(), Some("Subnet"));
        assert_eq!(p.season, Some(1));
        assert_eq!(p.episode, Some(3));
    }

    #[test]
    fn falls_back_to_the_folder_name_for_bare_episodes() {
        let p = parse_title("Copper Signal/s02e10.mp4");
        assert_eq!(p.series.as_deref(), Some("Copper Signal"));
        assert_eq!(p.season, Some(2));
        assert_eq!(p.episode, Some(10));
    }

    #[test]
    fn strips_release_noise_from_film_titles() {
        let p = parse_title("The.Quiet.Harbour.2023.1080p.x265.mp4");
        assert_eq!(p.kind, "film");
        assert_eq!(p.title, "The Quiet Harbour");
    }

    #[test]
    fn encodes_paths_that_need_it() {
        assert_eq!(percent_encode("a file.mp4"), "a%20file.mp4");
        assert_eq!(percent_encode("clip.mp4"), "clip.mp4");
    }
}

#[cfg(test)]
mod episode_tests {
    use super::{find_episode_marker, parse_title};

    fn marker(name: &str) -> Option<(u32, u32)> {
        find_episode_marker(name).map(|(s, e, _)| (s, e))
    }

    #[test]
    fn the_scene_convention() {
        assert_eq!(marker("Show.S03E12.1080p.WEB"), Some((3, 12)));
        assert_eq!(marker("show s1e2"), Some((1, 2)));
        assert_eq!(marker("Show S01E01"), Some((1, 1)));
    }

    /// What download sites write, and what this library was full of.
    #[test]
    fn the_worded_convention() {
        assert_eq!(marker("Jaadugar A Witch In Mongolia Episode 9 In HD Online For Free"), Some((1, 9)));
        assert_eq!(marker("Mushoku Tensei Season 3 Episode 12"), Some((3, 12)));
        assert_eq!(marker("Some Show Ep 4"), Some((1, 4)));
        assert_eq!(marker("Some Show Ep. 4"), Some((1, 4)));
        assert_eq!(marker("Some Show - Episode 07"), Some((1, 7)));
    }

    /// A season, then the episode as a bare number. What the reported file
    /// was named, and it had been showing as nine separate films.
    #[test]
    fn a_season_and_then_a_bare_number() {
        assert_eq!(marker("Jujutsu Kaisen S3 9 SUB"), Some((3, 9)));
        assert_eq!(marker("Jujutsu Kaisen S3 09"), Some((3, 9)));
        assert_eq!(marker("Show.S2-14.1080p"), Some((2, 14)));

        let p = parse_title("Jujutsu Kaisen S3 9 SUB.mp4");
        assert_eq!(p.kind, "episode");
        assert_eq!(p.series.as_deref(), Some("Jujutsu Kaisen"));
        assert_eq!(p.season, Some(3));
        assert_eq!(p.episode, Some(9));
    }

    /// The shapes that look like it and are not.
    #[test]
    fn a_season_and_then_something_that_is_not_an_episode() {
        assert_eq!(marker("Show S2 1080p"), None, "a resolution is not an episode");
        assert_eq!(marker("Show S1 2024 1080p"), None, "a year is not an episode");
        assert_eq!(marker("Oceans 8"), None);
        assert_eq!(marker("Ocean's 8"), None);
        assert_eq!(marker("Toy Story 3 1080p"), None);
    }

    #[test]
    fn the_older_convention() {
        assert_eq!(marker("Show 3x12"), Some((3, 12)));
        assert_eq!(marker("Show - 1x05 - Pilot"), Some((1, 5)));
    }

    /// A film must never become an episode. Hiding a film inside a series
    /// nobody thinks to open is worse than leaving it ungrouped.
    #[test]
    fn films_are_left_alone() {
        for film in [
            "Deadpool 2 (2016) 1080p",
            "Guardians of the Galaxy Vol 2",
            "The Batman (2022) 2160p HDR",
            "Flow 2024 1080p WEB-DL HEVC x265 BONE",
            "Blade Runner 2049",
            "Frankenstein",
        ] {
            assert_eq!(marker(film), None, "{film} was read as an episode");
        }
    }

    /// A resolution is two numbers with an x between them, and so is an old
    /// episode marker. The difference is how many digits.
    #[test]
    fn a_resolution_is_not_an_episode() {
        assert_eq!(marker("Show 1920x1080"), None);
        assert_eq!(marker("Show 3840x2160"), None);
        assert_eq!(marker("Show 720x480"), None);
    }

    #[test]
    fn a_season_alone_is_not_an_episode() {
        // A folder named for a season is not one instalment of it, and
        // reading it as episode 1 would collapse the season into one entry.
        assert_eq!(marker("Smiling Friends Season 2"), None);
        assert_eq!(marker("Season 3"), None);
    }

    #[test]
    fn words_that_merely_contain_the_letters() {
        assert_eq!(marker("Epic Adventure"), None, "epic is not an episode");
        assert_eq!(marker("The Serpent"), None);
        assert_eq!(marker("Deep Space"), None);
    }

    /// The whole point: the name stops where the episode marker starts.
    #[test]
    fn the_series_name_loses_the_junk_after_it() {
        let p = parse_title("Jaadugar A Witch In Mongolia Episode 9 In HD Online For Free Animenosub.mkv");
        assert_eq!(p.kind, "episode");
        assert_eq!(p.series.as_deref(), Some("Jaadugar A Witch In Mongolia"));
        assert_eq!(p.episode, Some(9));
        assert_eq!(p.season, Some(1));
    }

    /// "Season 3 Episode 12" has to be read as one marker, or the programme
    /// ends up called "Mushoku Tensei ... Season 3" and each season becomes
    /// its own series.
    #[test]
    fn a_season_and_episode_together_are_one_marker() {
        let p = parse_title("Mushoku Tensei Jobless Reincarnation Season 3 Episode 12.mkv");
        assert_eq!(p.series.as_deref(), Some("Mushoku Tensei Jobless Reincarnation"));
        assert_eq!(p.season, Some(3));
        assert_eq!(p.episode, Some(12));
    }

    /// Every episode of one programme must produce the *same* series name, or
    /// they scatter into separate collections.
    #[test]
    fn every_episode_agrees_on_the_name() {
        let names: Vec<String> = (1..=12)
            .map(|n| {
                parse_title(&format!(
                    "Jaadugar A Witch In Mongolia Episode {n} In HD Online For Free Animenosub.mkv"
                ))
                .series
                .unwrap_or_default()
            })
            .collect();
        let first = &names[0];
        assert!(
            names.iter().all(|n| n == first),
            "the twelve episodes produced {} different names: {names:?}",
            names.iter().collect::<std::collections::HashSet<_>>().len(),
        );
    }

    /// And they must order 1, 2, 3 rather than 1, 10, 11, 12, 2.
    #[test]
    fn episodes_carry_a_number_to_sort_by() {
        let mut found: Vec<u32> = [1u32, 10, 11, 12, 2]
            .iter()
            .filter_map(|n| {
                parse_title(&format!("Jaadugar A Witch In Mongolia Episode {n} In HD.mkv")).episode
            })
            .collect();
        assert_eq!(found.len(), 5, "an episode number went missing");
        found.sort_unstable();
        assert_eq!(found, vec![1, 2, 10, 11, 12]);
    }
}

#[cfg(test)]
mod progress_guard_tests {
    use super::*;

    fn state_with_db() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lantern-progress-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new();
        let conn = crate::db::open(&dir).unwrap();
        state.with(|s| s.db = Some(conn));
        (state, dir)
    }

    fn at(state: &AppState, id: &str) -> f64 {
        state.with(|s| {
            s.db.as_ref()
                .unwrap()
                .query_row("SELECT progress_sec FROM progress WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        })
    }

    #[test]
    fn a_film_an_hour_in_is_not_sent_back_to_the_start_by_a_stray_zero() {
        let (state, dir) = state_with_db();
        assert!(save_progress(&state, "film", 3600.0, 5400.0, Some("film"), false));

        // What a rebuilt element reports after the host dropped.
        assert!(!save_progress(&state, "film", 0.0, 0.0, None, false));
        assert!(!save_progress(&state, "film", 2.5, 0.0, None, false));
        assert_eq!(at(&state, "film"), 3600.0);

        // It is on record, for when this next happens.
        let refused: i64 = state.with(|s| {
            s.db.as_ref().unwrap().query_row("SELECT COUNT(*) FROM progress_blocked", [], |r| r.get(0)).unwrap()
        });
        assert_eq!(refused, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn starting_over_on_purpose_is_let_through_and_so_is_normal_progress() {
        let (state, dir) = state_with_db();
        save_progress(&state, "film", 3600.0, 5400.0, Some("film"), false);
        assert!(save_progress(&state, "film", 0.0, 5400.0, Some("film"), true));
        assert_eq!(at(&state, "film"), 0.0);

        // And an ordinary rewind a few minutes is not a regression at all.
        save_progress(&state, "other", 3600.0, 5400.0, None, false);
        assert!(save_progress(&state, "other", 3300.0, 5400.0, None, false));
        // A short film that was only a minute in is below the line to begin with.
        save_progress(&state, "clip", 30.0, 60.0, None, false);
        assert!(save_progress(&state, "clip", 0.0, 60.0, None, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_made_while_the_host_is_away_does_not_blank_what_is_known() {
        let (state, dir) = state_with_db();
        save_progress(&state, "film", 1000.0, 5400.0, Some("the film|"), false);
        // The shelf has no entry for it now, so no length and no key arrive.
        save_progress(&state, "film", 1200.0, 0.0, None, false);
        let (duration, key): (f64, Option<String>) = state.with(|s| {
            s.db.as_ref()
                .unwrap()
                .query_row("SELECT duration_sec, title_key FROM progress WHERE id = 'film'", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap()
        });
        assert_eq!(duration, 5400.0);
        assert_eq!(key.as_deref(), Some("the film|"));
        assert_eq!(at(&state, "film"), 1200.0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reset_row_never_beats_a_real_position_for_the_same_title() {
        use std::collections::HashMap;
        let row = |progress: f64, at: i64| Resume {
            title_key: Some("k".into()),
            duration_sec: 5400.0,
            progress_sec: progress,
            watched_at: at,
            ..Default::default()
        };
        let mut saved = HashMap::new();
        saved.insert("a".to_string(), row(0.0, 200)); // newer, reset
        saved.insert("b".to_string(), row(3000.0, 100)); // older, real
        let chosen = resume_for(&saved, "a", Some("k"), 5400.0).unwrap();
        assert_eq!(chosen.progress_sec, 3000.0);

        // Two real positions: the newer one, as before.
        saved.insert("a".to_string(), row(1200.0, 300));
        assert_eq!(resume_for(&saved, "a", Some("k"), 5400.0).unwrap().progress_sec, 1200.0);
    }
}

#[cfg(test)]
mod title_key_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn row(key: &str, duration: f64, progress: f64, at: i64) -> Resume {
        Resume {
            title_key: Some(key.into()),
            duration_sec: duration,
            progress_sec: progress,
            watched_at: at,
            ..Default::default()
        }
    }

    #[test]
    fn a_title_is_the_same_wherever_it_is_kept() {
        let a = json!({"id": "dev1:media:Movies/Deadpool.2016.mp4", "title": "Deadpool"});
        let b = json!({"id": "dev2:media:Film/deadpool (2016).mkv", "title": "DEADPOOL"});
        assert_eq!(title_key(&a), title_key(&b));
        assert_ne!(title_key(&a), title_key(&json!({"title": "Deadpool 2"})));
    }

    #[test]
    fn an_episode_is_its_series_and_its_number() {
        let e1 = json!({"title": "Pilot", "series": "Lanterns", "season": 1, "episode": 1});
        let e2 = json!({"title": "Other", "series": "Lanterns", "season": 1, "episode": 2});
        assert_ne!(title_key(&e1), title_key(&e2));
        assert_eq!(title_key(&e1).as_deref(), Some("lanterns|s1e1"));
    }

    #[test]
    fn a_copy_elsewhere_gives_its_place_to_a_title_with_none() {
        let mut saved = HashMap::new();
        saved.insert("synced:deadpool".to_string(), row("deadpool", 6486.0, 1170.0, 100));
        // A different id, a length a few seconds off: the same film.
        let found = resume_for(&saved, "peer:deadpool", Some("deadpool"), 6490.0).unwrap();
        assert_eq!(found.progress_sec, 1170.0);
    }

    #[test]
    fn a_different_cut_is_not_the_same_title() {
        let mut saved = HashMap::new();
        saved.insert("a".to_string(), row("deadpool", 6486.0, 1170.0, 100));
        assert!(resume_for(&saved, "b", Some("deadpool"), 8040.0).is_none());
    }

    #[test]
    fn the_most_recent_watch_wins() {
        let mut saved = HashMap::new();
        saved.insert("a".to_string(), row("film", 5000.0, 100.0, 10));
        saved.insert("b".to_string(), row("film", 5001.0, 900.0, 20));
        assert_eq!(resume_for(&saved, "a", Some("film"), 5000.0).unwrap().progress_sec, 900.0);
        assert_eq!(resume_for(&saved, "c", Some("film"), 5000.0).unwrap().progress_sec, 900.0);
    }

    #[test]
    fn an_unknown_length_only_matches_its_own_id() {
        let mut saved = HashMap::new();
        saved.insert("a".to_string(), row("film", 5000.0, 100.0, 10));
        assert!(resume_for(&saved, "b", Some("film"), 0.0).is_none());
        assert!(resume_for(&saved, "a", Some("film"), 0.0).is_some());
    }
}

#[cfg(test)]
mod remembered_tests {
    use super::*;
    use serde_json::json;

    fn state_with_db() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lantern-remembered-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new();
        let conn = crate::db::open(&dir).unwrap();
        state.with(|s| s.db = Some(conn));
        (state, dir)
    }

    /// A title on another device, the way a peer's library lists it: with that
    /// device's own idea of how far in somebody is (here, nothing).
    fn peer_film(id: &str) -> serde_json::Value {
        json!({
            "id": id, "title": "The Quiet Harbour", "peerId": "host-1",
            "relPath": "Films/The.Quiet.Harbour.2023.mkv", "durationSec": 6000.0,
            "progressSec": 0, "kind": "film", "genres": [], "addedAt": 1,
        })
    }

    #[test]
    fn another_devices_title_gets_the_place_this_device_left_it() {
        let (state, dir) = state_with_db();
        // Watched on this device, under the id the other device's copy has.
        let id = "host-1:media:Films/The.Quiet.Harbour.2023.mkv";
        assert!(save_progress(&state, id, 1800.0, 6000.0, Some("thequietharbour"), false));

        let mut library = vec![peer_film(id)];
        apply_saved_progress(&state, &mut library);
        assert_eq!(library[0]["progressSec"], 1800.0, "Continue watching would be empty");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_same_film_under_another_id_is_still_found_by_what_it_is() {
        let (state, dir) = state_with_db();
        // Left under one device's id...
        assert!(save_progress(&state, "old-host:media:Q.mkv", 2400.0, 6000.0, Some("thequietharbour"), false));
        // ...and listed now under another's.
        let mut library = vec![peer_film("host-2:media:Films/The.Quiet.Harbour.2023.mkv")];
        apply_saved_progress(&state, &mut library);
        assert_eq!(library[0]["progressSec"], 2400.0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_library_remembered_from_last_time_comes_back_marked_and_with_positions() {
        let (state, dir) = state_with_db();
        let id = "host-1:media:Films/The.Quiet.Harbour.2023.mkv";
        remember_library(&state, &[peer_film(id)]);
        assert!(save_progress(&state, id, 900.0, 6000.0, Some("thequietharbour"), false));

        let back = remembered_library(&state);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0]["cached"], true);
        assert_eq!(back[0]["progressSec"], 900.0, "positions are this session's, not last session's copy");
        let _ = std::fs::remove_dir_all(dir);
    }
}
