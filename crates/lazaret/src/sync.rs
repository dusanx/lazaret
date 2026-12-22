//! The host side of folder sync for one run: handshake, engine, and the state file that
//! `lazaret status` reads.

use std::fs;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lazaret_proto::SYNC_PORT;
use lazaret_sync::engine::{self, Hooks, MapSpec, Side};
use lazaret_sync::fsops::Root;
use lazaret_sync::msg::{self, Msg};

use crate::config::Size;
use crate::machine::Machine;
use crate::maps::Active;
use crate::start::say;
use crate::text::escape_log;

const HANDSHAKE: Duration = Duration::from_secs(10);
pub const STATE_FILE: &str = "maps.state";
const STARTING: &str = "starting";
const FIRST_COPY: &str = "first copy";

/// True while a map's first copy is not in place yet; sessions wait for it.
pub fn copying(state: &str) -> bool {
    state == STARTING || state == FIRST_COPY
}

pub struct Session {
    sync: engine::Sync,
    stream: UnixStream,
}

/// Each map's state, also written to the runtime directory for `lazaret status`.
struct State {
    file: PathBuf,
    rows: Mutex<Vec<(String, String)>>,
}

impl State {
    fn set(&self, name: &str, state: &str) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        match rows.iter_mut().find(|r| r.0 == name) {
            Some(r) => r.1 = state.to_string(),
            None => rows.push((name.to_string(), state.to_string())),
        }
        let text: String = rows.iter().map(|(n, s)| format!("{n}\t{s}\n")).collect();
        let _ = fs::write(&self.file, text);
    }

    /// Maps still copying end in `state`; returns their names.
    fn end_copies(&self, state: &str) -> Vec<String> {
        let names: Vec<String> = {
            let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            rows.iter()
                .filter(|r| copying(&r.1))
                .map(|r| r.0.clone())
                .collect()
        };
        for n in &names {
            self.set(n, state);
        }
        names
    }
}

struct HostHooks {
    state: Arc<State>,
    names: Vec<String>,
    started: Instant,
    /// Files and bytes of each map's first copy, reported once the guest has it in place.
    sent: Mutex<Vec<(u64, u64)>>,
}

impl Hooks for HostHooks {
    fn log(&self, line: &str) {
        say(&format!("\x1b[33m{}\x1b[0m", escape_log(line.as_bytes())));
    }

    fn copied(&self, map: usize, files: u64, bytes: u64) {
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = sent.get_mut(map) {
            *s = (files, bytes);
        }
    }

    fn mounted(&self, map: usize, error: Option<&str>) {
        let name = &self.names[map];
        if let Some(e) = error {
            let e = escape_log(e.as_bytes());
            say(&format!(
                "\x1b[33msync: {name}: the guest could not use the first copy: {e}\n\
                 This folder is not synced in this run.\x1b[0m"
            ));
            self.state.set(name, &format!("failed: {e}"));
            return;
        }
        let (files, bytes) = self.sent.lock().unwrap_or_else(|e| e.into_inner())[map];
        say(&format!(
            "sync: {name}: first copy done, {files} file{}, {} in {:.1}s; now syncing both ways",
            if files == 1 { "" } else { "s" },
            Size(bytes).human(),
            self.started.elapsed().as_secs_f32()
        ));
        self.state.set(name, "in sync");
    }

    fn stopped(&self, why: &str) {
        self.state
            .end_copies(&format!("stopped: {}", escape_log(why.as_bytes())));
    }
}

/// Reads the state file of a running machine: map name to state.
pub fn states(rt: &Path) -> Vec<(String, String)> {
    fs::read_to_string(rt.join(STATE_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// Connects to the guest, sets up the maps, and starts syncing. Maps the guest refuses
/// are reported and left out; None if it refused them all.
pub fn begin(
    socket: &Path,
    rt: &Path,
    m: &Machine,
    maps: &[Active],
) -> Result<Option<Session>, String> {
    let state = Arc::new(State {
        file: rt.join(STATE_FILE),
        rows: Mutex::new(Vec::new()),
    });
    for a in maps {
        state.set(&a.name, STARTING);
    }
    connect(socket, m, maps, &state).inspect_err(|e| {
        state.end_copies(&format!("failed: {e}"));
    })
}

fn connect(
    socket: &Path,
    m: &Machine,
    maps: &[Active],
    state: &Arc<State>,
) -> Result<Option<Session>, String> {
    let mut stream = crate::hybrid_vsock::connect(socket, SYNC_PORT)?;
    stream
        .set_read_timeout(Some(HANDSHAKE))
        .map_err(|e| e.to_string())?;
    let hello = Msg::Hello {
        maps: maps
            .iter()
            .map(|a| (a.name.clone(), a.guest.as_bytes().to_vec()))
            .collect(),
    };
    msg::write(&mut stream, &hello)?;
    let mut ok = vec![false; maps.len()];
    for _ in maps {
        match msg::read(&mut stream).map_err(|e| format!("sync handshake: {e}"))? {
            Some(Msg::MapState { map, error }) if (map as usize) < maps.len() => {
                let a = &maps[map as usize];
                match error {
                    None => ok[map as usize] = true,
                    Some(e) => {
                        let e = escape_log(e.as_bytes());
                        say(&format!(
                            "\x1b[33msync: {}: refused by the guest: {e}\x1b[0m",
                            a.name
                        ));
                        state.set(&a.name, &format!("refused: {e}"));
                    }
                }
            }
            other => return Err(format!("sync handshake: unexpected {other:?}")),
        }
    }
    stream.set_read_timeout(None).map_err(|e| e.to_string())?;

    let mut specs = Vec::new();
    let mut names = Vec::new();
    for (i, a) in maps.iter().enumerate() {
        if !ok[i] {
            continue;
        }
        let root = Root::open(&a.host, None).map_err(|e| format!("{}: {e}", a.host.display()))?;
        specs.push(MapSpec {
            id: i as u16,
            name: a.name.clone(),
            root,
            protect: a.protect.clone(),
            held: Some(m.held_dir().join(&a.name)),
        });
        names.push(a.name.clone());
        state.set(&a.name, FIRST_COPY);
    }
    if specs.is_empty() {
        return Ok(None);
    }
    let clone = || stream.try_clone().map_err(|e| e.to_string());
    let hooks = HostHooks {
        state: Arc::clone(state),
        sent: Mutex::new(vec![(0, 0); names.len()]),
        names,
        started: Instant::now(),
    };
    let sync = engine::start(
        Side::Host,
        specs,
        Box::new(hooks),
        Box::new(clone()?),
        Box::new(clone()?),
    );
    Ok(Some(Session { sync, stream }))
}

impl Session {
    pub fn last_activity(&self) -> Instant {
        self.sync.last_activity()
    }

    /// Ends the session; true if the guest's final changes all arrived.
    pub fn end(self) -> bool {
        let clean = self.sync.flushed();
        let _ = self.stream.shutdown(Shutdown::Both);
        self.sync.stop();
        clean
    }
}
