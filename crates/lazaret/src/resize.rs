//! Growing and shrinking a stopped machine's system and home disks. The host only changes
//! file lengths and renames files; a boot of the machine in task mode (lazaret-init's
//! task.rs) does the filesystem work, so the host never reads guest data.

use std::fs::{self, File};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;

use crate::cache::Runtime;
use crate::config::{MIN_DISK, Size};
use crate::machine::{Lock, Machine, row};
use crate::start::{POLL, cmdline, disk_arg, say, step};
use crate::{disk, paths};

const GB: u64 = 1 << 30;
/// Enough for the kernel, cp and the scratch root in memory.
const TASK_MEMORY: Size = Size(512 << 20);

pub fn list(m: &Machine) -> Result<(), String> {
    m.load()?;
    for (name, path, _) in disks(m) {
        let (size, used) = sizes(&path)?;
        let line = format!(
            "{:<8} used {:<8} smallest {}",
            Size(size).to_string(),
            tenths(used).to_string(),
            smallest(used)
        );
        out!("{}", row(name, &line));
    }
    out!(
        "{}",
        row(
            "Host",
            &format!("{} free in {}", tenths(free(&m.dir)), paths::tilde(&m.dir))
        )
    );
    out!(
        "Change one (size in GB): lazaret resize {} home 64\n\
         Growing is quick; shrinking copies the disk.",
        m.cli_arg()
    );
    Ok(())
}

pub fn resize(m: &Machine, which: &str, size: Size) -> Result<(), String> {
    m.load()?;
    let (_, path, label) = disks(m)
        .into_iter()
        .find(|d| d.0 == which)
        .ok_or("only system and home can be resized")?;
    let lock = m.lock_stopped()?;
    let (now, used) = sizes(&path)?;
    let free = free(&m.dir);
    let new = m.dir.join(format!("{which}-new.ext4"));
    let _ = fs::remove_file(&new);
    let what = format!("{which} of {}", m.short_name());
    if size < MIN_DISK {
        return Err(format!("the smallest disk is {MIN_DISK}"));
    }
    if size.0 == now {
        out!("{what} is already {size}.");
        return Ok(());
    }
    if size.0 > now {
        if size.0 > used + free {
            say(&format!(
                "Note: the host has {} free; the guest could fill more than that.",
                tenths(free)
            ));
        }
        step(&format!("Growing {what} from {} to {size}", Size(now)));
        let file = fs::OpenOptions::new().write(true).open(&path);
        file.and_then(|f| f.set_len(size.0))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        run_task(m, &lock, "grow", &[(&path, "lazaret-disk")]).map_err(|e| {
            format!("{e}\nThe disk file is {size} already; the same command tries again.")
        })?;
    } else {
        let min = smallest(used);
        if size < min {
            return Err(format!(
                "{what} uses {} on the host; the smallest size for it is {min}",
                tenths(used)
            ));
        }
        if used > free {
            return Err(format!(
                "not enough space: the copy needs about {}, the host has {} free",
                tenths(used),
                tenths(free)
            ));
        }
        if !confirm(&format!(
            "Shrink {what} from {} to {size}? It copies about {}. [y/N] ",
            Size(now),
            tenths(used)
        )) {
            return Err("not resized".into());
        }
        step(&format!("Copying {what} into a new {size} disk"));
        disk::create_ext4(&new, size.0, label)?;
        let copied = run_task(
            m,
            &lock,
            "copy",
            &[(&path, "lazaret-old"), (&new, "lazaret-new")],
        )
        .and_then(|()| fs::rename(&new, &path).map_err(|e| format!("rename: {e}")));
        if let Err(e) = copied {
            let _ = fs::remove_file(&new);
            return Err(format!("{e}\nThe old disk is unchanged."));
        }
    }
    say(&format!("{what} is now {size}."));
    Ok(())
}

/// The disks that can be resized: name, file, filesystem label.
fn disks(m: &Machine) -> [(&'static str, PathBuf, &'static str); 2] {
    [
        ("system", m.system_disk(), "lazaret-system"),
        ("home", m.home_disk(), "lazaret-home"),
    ]
}

/// The size the guest sees and the bytes it takes on the host.
fn sizes(path: &Path) -> Result<(u64, u64), String> {
    match (disk::apparent(path), disk::allocated(path)) {
        (Some(size), Some(used)) => Ok((size, used)),
        _ => Err(format!("missing disk {}", path.display())),
    }
}

/// Bytes free for us on the file system holding `dir`.
fn free(dir: &Path) -> u64 {
    rustix::fs::statvfs(dir).map_or(0, |st| st.f_bavail * st.f_frsize)
}

/// What's used plus room to work: 10%, at least 1 GB.
fn smallest(used: u64) -> Size {
    let gb = (used + (used / 10).max(GB)) as f64 / GB as f64;
    Size::from_gb((gb * 10.0).ceil() / 10.0)
        .unwrap_or(MIN_DISK)
        .max(MIN_DISK)
}

/// Rounded to a tenth of a GB, for reports.
fn tenths(bytes: u64) -> Size {
    Size::from_gb((bytes as f64 / GB as f64 * 10.0).round() / 10.0).unwrap_or(Size(bytes))
}

fn confirm(question: &str) -> bool {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().lock().read_line(&mut answer);
    matches!(answer.trim(), "y" | "Y" | "yes")
}

/// Boots the machine's kernel and init with `task` and the given disks (file, serial), and
/// waits for the outcome in the serial log.
fn run_task(m: &Machine, lock: &Lock, task: &str, disks: &[(&Path, &str)]) -> Result<(), String> {
    let config = m.load()?;
    let runtime = Runtime::find()?;
    let base = m.base_disk();
    if !base.is_file() {
        crate::machine::copy_base(m, &m.base()?)?;
    }
    let _ = fs::remove_file(m.serial_log());
    let cmdline = format!("{} lazaret.task={task}", cmdline(false));
    let mut cmd = crate::start::hypervisor(
        m,
        &runtime,
        &cmdline,
        config.cpus.min(2),
        TASK_MEMORY,
        false,
    )?;
    cmd.arg("--disk").arg(disk_arg(
        &base,
        ",readonly=on,sparse=off,serial=lazaret-base",
    ));
    for (path, serial) in disks {
        cmd.arg(disk_arg(path, &format!(",serial={serial}")));
    }
    let stop = crate::start::stop_signals()?;
    let mut child = crate::start::spawn(cmd, lock)?;
    let mut log = Follow::new(m.serial_log());
    let show = io::stdout().is_terminal();
    let mut outcome = None;
    loop {
        let exited = child.try_wait().map_err(|e| e.to_string())?.is_some();
        for line in log.lines() {
            let Some(text) = line.strip_prefix("lazaret-task: ") else {
                continue;
            };
            let num = |s: Option<&str>| s.and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            match text.split_once(' ').unwrap_or((text, "")) {
                ("ok", _) => outcome = Some(Ok(())),
                ("error", e) => outcome = Some(Err(crate::text::escape_log(e.as_bytes()))),
                ("copied", n) if show => {
                    let mut n = n.split(' ');
                    let (done, total) = (num(n.next()), num(n.next()));
                    print!("\r    copied {} of {}", tenths(done), tenths(total));
                    let _ = io::stdout().flush();
                }
                _ => {}
            }
        }
        if exited {
            break;
        }
        if stop.try_recv().is_ok() {
            let _ = child.kill();
            let _ = child.wait();
            outcome = Some(Err("interrupted".into()));
            break;
        }
        thread::sleep(POLL);
    }
    if show {
        say("");
    }
    outcome.unwrap_or_else(|| {
        Err(format!(
            "the task ended without a result; see {}",
            m.serial_log().display()
        ))
    })
}

/// The new whole lines of a file another process writes.
struct Follow {
    path: PathBuf,
    file: Option<File>,
    pending: Vec<u8>,
}

impl Follow {
    fn new(path: PathBuf) -> Follow {
        Follow {
            path,
            file: None,
            pending: Vec::new(),
        }
    }

    fn lines(&mut self) -> Vec<String> {
        if self.file.is_none() {
            self.file = File::open(&self.path).ok();
        }
        if let Some(f) = &mut self.file {
            let _ = f.read_to_end(&mut self.pending);
        }
        let Some(end) = self.pending.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        let done: Vec<u8> = self.pending.drain(..=end).collect();
        String::from_utf8_lossy(&done)
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_in_reports() {
        assert_eq!(smallest(0), Size(1 << 30));
        assert_eq!(smallest(300 << 20).gb(), "1.3");
        // 10% once that is more than 1 GB.
        assert_eq!(smallest(20 << 30).gb(), "22");
        assert_eq!(tenths(0), Size(0));
        assert_eq!(tenths(1610612736 - (1 << 20)).gb(), "1.5");
    }

    #[test]
    fn follows_whole_lines() {
        let dir = std::env::temp_dir().join(format!("lazaret-follow-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        let mut follow = Follow::new(path.clone());
        assert!(follow.lines().is_empty());
        fs::write(&path, "a\r\nb").unwrap();
        assert_eq!(follow.lines(), ["a"]);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"c\n").unwrap();
        assert_eq!(follow.lines(), ["bc"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
