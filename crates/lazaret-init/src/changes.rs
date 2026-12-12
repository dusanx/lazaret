//! A summary of the kept system changes (the overlay's upper layer), printed at boot.
//! Runs inside the guest; the host only shows the text (escaped).

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const DPKG_STATUS: &str = "var/lib/dpkg/status";
const MAX_NAMES: usize = 15;

pub fn summarize(lower: &Path, upper: &Path) {
    let (changed, bytes, removed) = count(upper);
    if changed == 0 && removed == 0 {
        println!("lazaret-init: system changes kept: none");
        return;
    }
    println!(
        "lazaret-init: system changes kept: {changed} files changed or added ({:.1} MB), \
         {removed} removed",
        bytes as f64 / 1e6
    );
    let after = upper.join(DPKG_STATUS);
    if after.exists() {
        let before = installed(&lower.join(DPKG_STATUS));
        let after = installed(&after);
        print_names("packages added", after.difference(&before));
        print_names("packages removed", before.difference(&after));
    }
}

/// Files changed or added, their total size, and files removed (overlay whiteouts).
/// Iterative, so a deep tree cannot overflow the stack.
fn count(upper: &Path) -> (u64, u64, u64) {
    let (mut changed, mut bytes, mut removed) = (0, 0, 0);
    let mut dirs: Vec<PathBuf> = vec![upper.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            let kind = meta.file_type();
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_char_device() && meta.rdev() == 0 {
                removed += 1;
            } else {
                changed += 1;
                bytes += meta.len();
            }
        }
    }
    (changed, bytes, removed)
}

/// Names of installed packages in a dpkg status file.
fn installed(status: &Path) -> BTreeSet<String> {
    let text = fs::read_to_string(status).unwrap_or_default();
    text.split("\n\n")
        .filter(|stanza| stanza.lines().any(|l| l == "Status: install ok installed"))
        .filter_map(|stanza| {
            stanza
                .lines()
                .find_map(|l| l.strip_prefix("Package: "))
                .map(str::to_string)
        })
        .collect()
}

fn print_names<'a>(what: &str, names: impl Iterator<Item = &'a String>) {
    let names: Vec<&String> = names.collect();
    if names.is_empty() {
        return;
    }
    let shown: Vec<&str> = names.iter().take(MAX_NAMES).map(|s| s.as_str()).collect();
    let more = match names.len().saturating_sub(MAX_NAMES) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    println!("lazaret-init: {what}: {}{more}", shown.join(", "));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_packages() {
        let dir = std::env::temp_dir().join(format!("lazaret-changes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let status = dir.join("status");
        fs::write(
            &status,
            "Package: a\nStatus: install ok installed\nVersion: 1\n\n\
             Package: b\nStatus: deinstall ok config-files\n\n\
             Package: c\nVersion: 2\nStatus: install ok installed\n",
        )
        .unwrap();
        let names: Vec<String> = installed(&status).into_iter().collect();
        assert_eq!(names, ["a", "c"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
