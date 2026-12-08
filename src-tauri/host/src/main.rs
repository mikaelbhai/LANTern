//! The part of LANTern that keeps running.
//!
//! Closing the app — or rebuilding it, which is the case that prompted this —
//! took the file server down with it. Anyone mid-download lost the transfer,
//! and a library that was there a moment ago simply vanished from everyone
//! else's Theatre. That is the wrong shape for something whose whole job is to
//! be reachable.
//!
//! So hosting can outlive the window. This binary is the smallest thing that
//! can serve: it opens the same database, reads the same published folders,
//! and answers on the same port. No interface, no calls, no chat — those need
//! somebody sitting in front of them, and the process would only be holding
//! resources for a person who is not there.
//!
//! It is deliberately a separate process rather than a background thread. A
//! thread dies with its process, which is exactly what we are trying to
//! survive.
//!
//! Handing over is by port. Only one process can hold 7981, so:
//!
//!   * the app, on starting, stops this one and takes over;
//!   * this one, on starting, waits for the port to come free — because it is
//!     usually launched by an app that is in the middle of quitting.
//!
//! Nothing is shared but the database and the port, so neither side can
//! corrupt the other's state.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use lantern_lib::hosting;
use lantern_lib::shares;
use lantern_lib::state::AppState;

/// How long to keep trying the port before giving up.
///
/// The app releases it as it exits, which is quick, but a machine under load
/// can take a few seconds to actually close the socket.
const BIND_TIMEOUT: Duration = Duration::from_secs(20);

struct Args {
    data_dir: PathBuf,
    port: u16,
    name: String,
    /// Announce on the network, for a host running with no app beside it.
    announce: bool,
    /// The person's name, as the app announces it.
    who: String,
}

fn parse_args() -> Option<Args> {
    let mut data_dir = None;
    let mut port = 7981u16;
    let mut name = String::from("LANTern");
    let mut announce = false;
    let mut who = String::new();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => data_dir = args.next().map(PathBuf::from),
            "--port" => port = args.next()?.parse().ok()?,
            "--name" => name = args.next()?,
            "--who" => who = args.next()?,
            "--announce" => announce = true,
            _ => {}
        }
    }

    Some(Args {
        // The app passes this, because it is the one that knows where Tauri
        // put it. Guessing the path here would mean reimplementing that logic
        // and getting it subtly wrong on one platform.
        data_dir: data_dir?,
        port,
        name,
        announce,
        who,
    })
}

/// Appends to `host.log` beside the database. Started at boot as SYSTEM this
/// process has no console, so stderr is lost and a library that never shows up
/// on other devices could not be explained. Kept short: it is rewritten from
/// scratch once it passes 64 KB.
fn log(data_dir: &std::path::Path, message: &str) {
    use std::io::Write;
    eprintln!("lantern-host: {message}");
    let path = data_dir.join("host.log");
    if std::fs::metadata(&path).map(|m| m.len() > 64 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{secs} {message}");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Some(args) = parse_args() else {
        eprintln!(
            "usage: lantern-host --data-dir <path> [--port 7981] [--name <device>] [--who <person>] [--announce]"
        );
        std::process::exit(2);
    };

    let state = AppState::new();

    match lantern_lib::db::open(&args.data_dir) {
        Ok(conn) => state.with(|s| s.db = Some(conn)),
        Err(e) => {
            eprintln!("lantern-host: cannot open the database at {:?}: {e}", args.data_dir);
            std::process::exit(1);
        }
    }

    // What the owner rated by hand and what was hidden, before the first request:
    // a restriction that is not loaded is not in force.
    lantern_lib::db::load_policy(&state);

    // The folders the app published, exactly as it left them.
    let restored = shares::restore(&state);
    let live = restored.iter().filter(|s| s.running).count();
    // The app's own cache of thumbnails, so a frame it has cut is not cut again,
    // and the place it wrote down where ffmpeg is: this process runs as the
    // system account when it starts with the computer, and cannot find a
    // person's ffmpeg by itself.
    lantern_lib::audiotrack::set_data_dir(&args.data_dir);
    lantern_lib::server::init(&args.data_dir);
    let thumbs = args.data_dir.join("thumbnails");
    state.with(|s| {
        s.shares = restored;
        s.net.host_port = args.port;
        s.instance = args.name.clone();
        s.thumb_dir = Some(thumbs);
    });

    // A server has something to serve as soon as it is on: its own store.
    let live = live + usize::from(lantern_lib::server::prepare(&state));
    if live == 0 {
        // Nothing to serve. Exiting is more honest than sitting on a port.
        eprintln!("lantern-host: nothing is published; not starting");
        return;
    }

    // Record the process so the app can stop it again, and the port so it knows
    // where to ask.
    let pid_file = args.data_dir.join("host.pid");
    let port_file = args.data_dir.join("host.port");
    let _ = std::fs::write(&pid_file, std::process::id().to_string());
    let _ = std::fs::write(&port_file, args.port.to_string());

    // Asked to leave by the app that is starting, rather than killed: this may
    // be running as SYSTEM, which the person signing in cannot kill.
    let handover = hosting::enable_handover();

    // Listed on the network while there is no app to list it. Kept until this
    // function returns, when dropping it tells everyone the library has gone.
    let _announcement = if args.announce {
        let log_dir = args.data_dir.clone();
        match lantern_lib::bootstart::announce(&args.data_dir, &args.name, &args.who, args.port, move |m| {
            log(&log_dir, &m)
        }) {
            Ok(a) => Some(a),
            Err(e) => {
                log(&args.data_dir, &format!("could not announce: {e}"));
                None
            }
        }
    } else {
        None
    };

    log(&args.data_dir, &format!("serving {live} folder(s) on port {}", args.port));

    // The app that launched this is usually still exiting, so the port is
    // still held for a moment. Waiting beats failing and leaving nothing up.
    let started = Instant::now();
    loop {
        let served = tokio::select! {
            r = hosting::serve(state.clone(), args.port) => r,
            // A permit is kept if this arrives while sleeping between tries.
            _ = handover.notified() => {
                log(&args.data_dir, "handing over to the app");
                break;
            }
        };
        match served {
            Ok(()) => break,
            Err(e) if started.elapsed() < BIND_TIMEOUT => {
                eprintln!("lantern-host: port {} busy ({e}); retrying", args.port);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => {
                eprintln!("lantern-host: giving up on port {}: {e}", args.port);
                break;
            }
        }
    }

    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_file(&port_file);
}
