//! Folder sync, guest side. The host's folders are copied to the maps disk (fresh every
//! run) and bind-mounted at their guest paths once the first copy is complete; changes
//! then flow both ways until power off, which waits for a final sync.

use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::chown;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use lazaret_sync::engine::{self, Hooks, MapSpec, Side};
use lazaret_sync::fsops::Root;
use lazaret_sync::msg::{self, Msg};
use lazaret_sync::path::{self as spath, Protect, show};
use rustix::mount::{MountFlags, mount, mount_bind};

use crate::{Context, Res, disks, user, vsock};

const MAPS_ROOT: &str = "/run/lazaret/maps";
/// Guest folders made for maps (under home, NUL separated), removed at the next boot.
/// On the home disk, outside the user's home.
const MADE_LIST: &str = "/home/.lazaret-made";
/// How long power off waits for the host while nothing moves.
const FLUSH_QUIET: Duration = Duration::from_secs(30);

static SYNC: OnceLock<Mutex<Option<engine::Sync>>> = OnceLock::new();
static MADE: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Removes the guest folders made for the last run's maps, deepest first, where still empty.
/// Folders that were there before are never on the list. Call before maps are mounted.
pub fn remove_made_folders() {
    let Ok(text) = fs::read(MADE_LIST) else {
        return;
    };
    let mut made: Vec<&[u8]> = text
        .split(|&b| b == 0)
        .filter(|p| spath::valid(p))
        .collect();
    made.sort_by_key(|p| std::cmp::Reverse(p.len()));
    if let Ok(home) = Root::open(Path::new(user::HOME), None) {
        for p in made {
            if let Ok((dir, name)) = home.parent(p, false)
                && home.rmdir(&dir, name).is_ok()
            {
                println!(
                    "lazaret-init: removed {}/{} (made for a map)",
                    user::HOME,
                    show(p)
                );
            }
        }
    }
    if let Err(e) = fs::remove_file(MADE_LIST) {
        println!("lazaret-init: {MADE_LIST}: {e}");
    }
}

/// Adds folders to the list, written before they are used.
fn note_made(new: Vec<Vec<u8>>) -> Res<()> {
    if new.is_empty() {
        return Ok(());
    }
    let mut made = MADE.lock().map_err(|_| "made list lock".to_string())?;
    for p in new {
        if !made.contains(&p) {
            made.push(p);
        }
    }
    let tmp = format!("{MADE_LIST}.new");
    fs::write(&tmp, made.join(&0u8)).ctx(&tmp)?;
    fs::rename(&tmp, MADE_LIST).ctx(MADE_LIST)
}

/// Mounts the maps disk if the host attached one.
pub fn mount_disk() -> bool {
    let Ok(dev) = disks::find_by_label("lazaret-maps") else {
        return false;
    };
    let res = fs::create_dir_all(MAPS_ROOT)
        .ctx("create maps root")
        .and_then(|()| {
            mount(
                &dev,
                MAPS_ROOT,
                "ext4",
                MountFlags::NOSUID | MountFlags::NODEV,
                Some(c"discard"),
            )
            .ctx("mount maps disk")
        });
    match res {
        Ok(()) => true,
        Err(e) => {
            println!("lazaret-init: {e}");
            false
        }
    }
}

/// Serves the host's one sync connection of this run.
pub fn serve(listener: OwnedFd, disk: bool) {
    let conn = match vsock::accept(&listener) {
        Ok(c) => c,
        Err(e) => return println!("lazaret-init: sync: {e}"),
    };
    // One sync per run: later connections are closed at once.
    std::thread::spawn(move || {
        while let Ok(c) = vsock::accept(&listener) {
            drop(c);
        }
    });
    if let Err(e) = start(conn, disk) {
        println!("lazaret-init: sync: {e}");
    }
}

struct Target {
    name: String,
    store: PathBuf,
    guest: PathBuf,
    /// The guest path under the home folder.
    rel: Vec<u8>,
}

struct GuestHooks(Vec<Target>);

impl Hooks for GuestHooks {
    fn log(&self, line: &str) {
        println!("lazaret-init: {line}");
    }

    fn ready(&self, map: usize) -> Result<(), String> {
        let t = &self.0[map];
        // Checked again: something may have appeared since the handshake. Mounted through
        // the checked descriptor, so a symlink swapped in since can't redirect the mount.
        let dir = guest_folder(&t.rel)?;
        let target = format!("/proc/self/fd/{}", dir.as_raw_fd());
        mount_bind(&t.store, target.as_str()).map_err(|e| format!("bind mount: {e}"))?;
        println!(
            "lazaret-init: sync: {} ready at {}",
            t.name,
            t.guest.display()
        );
        Ok(())
    }
}

fn start(mut conn: fs::File, disk: bool) -> Res<()> {
    let maps = match msg::read(&mut conn)? {
        Some(Msg::Hello { maps }) => maps,
        other => return Err(format!("expected Hello, got {other:?}")),
    };
    let mut specs = Vec::new();
    let mut targets = Vec::new();
    for (i, (name, guest)) in maps.into_iter().enumerate() {
        let prepared = if disk {
            prepare(i, &guest)
        } else {
            Err("no maps disk".into())
        };
        let error = match prepared {
            Ok((root, store, rel)) => {
                specs.push(MapSpec {
                    id: i as u16,
                    name: name.clone(),
                    root,
                    protect: Protect::default(),
                    held: None,
                });
                let guest = Path::new(user::HOME).join(String::from_utf8_lossy(&rel).as_ref());
                targets.push(Target {
                    name,
                    store,
                    guest,
                    rel,
                });
                None
            }
            Err(e) => Some(e),
        };
        msg::write(
            &mut conn,
            &Msg::MapState {
                map: i as u16,
                error,
            },
        )?;
    }
    if specs.is_empty() {
        return Ok(());
    }
    let reader = conn.try_clone().ctx("sync connection")?;
    let sync = engine::start(
        Side::Guest,
        specs,
        Box::new(GuestHooks(targets)),
        Box::new(reader),
        Box::new(conn),
    );
    let _ = SYNC.set(Mutex::new(Some(sync)));
    Ok(())
}

/// Checks the guest path, makes its folders, and makes the map's folder on the maps disk.
/// Returns the guest path relative to the home folder.
fn prepare(i: usize, guest: &[u8]) -> Res<(Root, PathBuf, Vec<u8>)> {
    let rel = guest
        .strip_prefix(format!("{}/", user::HOME).as_bytes())
        .filter(|r| spath::valid(r))
        .ok_or_else(|| format!("invalid guest path {}", show(guest)))?
        .to_vec();
    guest_folder(&rel)?;
    let store = Path::new(MAPS_ROOT).join(i.to_string());
    fs::create_dir(&store).ctx("create map folder")?;
    chown(&store, Some(user::UID), Some(user::GID)).ctx("chown")?;
    let root = Root::open(&store, Some((user::UID, user::GID))).ctx("open map folder")?;
    Ok((root, store, rel))
}

/// The empty guest folder at `rel` under home, made if missing. Opened without following
/// symlinks anywhere on the way: the user controls everything under home.
fn guest_folder(rel: &[u8]) -> Res<OwnedFd> {
    let shown = format!("{}/{}", user::HOME, show(rel));
    let home = Root::open(Path::new(user::HOME), Some((user::UID, user::GID))).ctx(user::HOME)?;
    let mut made = Vec::new();
    let dir = home.mkdirs_noting(rel, &mut made);
    note_made(made)?;
    let dir = dir.map_err(|e| format!("{shown} must be a folder, without symlinks: {e}"))?;
    if !home.list(&dir).ctx(&shown)?.is_empty() {
        return Err(format!(
            "{shown} is not empty in the guest; move its contents away first"
        ));
    }
    Ok(dir)
}

/// Sends the last changes and waits until the host has them. Called before power off.
pub fn flush() {
    let Some(sync) = SYNC.get().and_then(|s| s.lock().ok()?.take()) else {
        return;
    };
    println!("lazaret-init: syncing folders before power off");
    if sync.flush(FLUSH_QUIET) {
        println!("lazaret-init: folders synced");
    } else {
        println!("lazaret-init: the final folder sync did not finish");
    }
}
