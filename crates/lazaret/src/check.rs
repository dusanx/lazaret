//! `lazaret check`: can this computer run machines, and build the base image?

use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::paths;

/// Free space wanted in the cache: downloads, the build environment, the base.
const MIN_FREE_GB: u64 = 4;

struct Report {
    quiet: bool,
    color: bool,
    failed: usize,
    /// Problems here are shown but don't fail the check.
    optional: bool,
}

impl Report {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    fn heading(&self, s: &str) {
        if !self.quiet {
            out!("{}", self.paint("1", s));
        }
    }

    fn ok(&self, s: &str) {
        if !self.quiet {
            out!("  {}    {s}", self.paint("32", "ok"));
        }
    }

    fn fail(&mut self, s: &str, how: &[String]) {
        if self.optional {
            if !self.quiet {
                out!("  {}    {s}", self.paint("33", "--"));
            }
            return;
        }
        out!("  {}  {s}", self.paint("31", "FAIL"));
        for line in how {
            out!("        {line}");
        }
        self.failed += 1;
    }

    /// Information that never fails the check: "ok" or "--", with hints under it.
    fn note(&self, good: bool, s: &str, how: &[String]) {
        if self.quiet {
            return;
        }
        if good {
            self.ok(s);
        } else {
            out!("  {}    {s}", self.paint("33", "--"));
        }
        for line in how {
            out!("        {line}");
        }
    }

    fn check(&mut self, result: Result<String, (String, Vec<String>)>) {
        match result {
            Ok(s) => self.ok(&s),
            Err((s, how)) => self.fail(&s, &how),
        }
    }
}

type Check = Result<String, (String, Vec<String>)>;

/// Prints the checks; false if any failed.
pub fn run(quiet: bool) -> bool {
    let mut r = Report {
        quiet,
        color: std::io::stdout().is_terminal(),
        failed: 0,
        optional: false,
    };
    r.heading("To run machines");
    r.check(platform());
    #[cfg(target_os = "linux")]
    r.check(kvm());
    #[cfg(target_os = "macos")]
    macos(&mut r);
    r.check(tool(
        "curl",
        "curl",
        "it downloads the hypervisor, the kernel and the base",
    ));
    r.check(free_space());
    if cfg!(target_os = "macos") {
        r.heading("\nThe base image");
        r.note(true, "downloaded: building it needs Linux", &[]);
    } else if crate::base::needs_no_build() {
        r.heading(
            "\nTo build the base image yourself (not needed: lazaret has the base or downloads it)",
        );
        r.optional = true;
    } else {
        r.heading("\nTo build the base image");
    }
    if !cfg!(target_os = "macos") {
        for c in build_checks() {
            r.check(c);
        }
    }
    questions(&r);
    if r.failed == 0 {
        let msg = if quiet {
            "Host check passed"
        } else {
            "\nAll checks passed."
        };
        out!("{}", r.paint(if quiet { "1" } else { "32" }, msg));
        true
    } else {
        out!(
            "\n{} Fix them and run 'lazaret check' again.",
            r.paint("31", &format!("{} check(s) failed.", r.failed))
        );
        false
    }
}

fn build_checks() -> Vec<Check> {
    let mut checks: Vec<Check> = [("bash", "bash"), ("tar", "tar"), ("sha256sum", "coreutils")]
        .into_iter()
        .map(|(t, package)| tool(t, package, "the base build scripts use it"))
        .collect();
    checks.extend([unshare(), uidmap(), subids()]);
    if in_path("unshare").is_some() && unshare_maps_auto() {
        checks.push(userns());
    }
    checks
}

/// Before building the base: the first problem, if any.
pub fn ready_to_build() -> Result<(), String> {
    match build_checks().into_iter().find_map(Result::err) {
        None => Ok(()),
        Some((why, _)) => Err(format!(
            "this computer can't build the base image: {why}; 'lazaret check' shows how to fix it"
        )),
    }
}

fn platform() -> Check {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("Linux on x86_64".into()),
        ("macos", "aarch64") => Ok("macOS on Apple silicon".into()),
        (os, arch) => Err((
            format!(
                "Linux on x86_64 or macOS on Apple silicon is required (this is {os} on {arch})"
            ),
            vec!["Linux on arm64 and Windows are planned but not supported yet.".into()],
        )),
    }
}

/// Oldest macOS lazaret runs on (the framework calls it makes need 12.3; tested on 26).
#[cfg(target_os = "macos")]
const MIN_MACOS: (u32, u32) = (13, 0);

#[cfg(target_os = "macos")]
fn macos_version() -> Option<(u32, u32)> {
    let v = output("/usr/bin/sw_vers", &["-productVersion"])?;
    let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next().flatten().unwrap_or(0)))
}

/// Whether this Mac can run nested VMs; the framework answers only from macOS 15 on.
#[cfg(target_os = "macos")]
pub fn nested_supported() -> bool {
    macos_version().is_some_and(|v| v >= (15, 0)) && crate::vz::nested_supported()
}

#[cfg(target_os = "macos")]
fn macos(r: &mut Report) {
    let version = macos_version();
    r.check(match version {
        Some(v) if v >= MIN_MACOS => Ok(format!("macOS {}.{}", v.0, v.1)),
        Some(v) => Err((
            format!(
                "macOS {}.{} is too old; lazaret needs {}.{} or newer",
                v.0, v.1, MIN_MACOS.0, MIN_MACOS.1
            ),
            vec![],
        )),
        None => Err(("can't tell the macOS version (sw_vers)".into(), vec![])),
    });
    r.check(
        if output("/usr/sbin/sysctl", &["-n", "kern.hv_support"]).as_deref() == Some("1") {
            Ok("hardware virtualization (Hypervisor framework)".into())
        } else {
            Err((
                "hardware virtualization is not available (kern.hv_support is not 1)".into(),
                vec!["Inside a VM, macOS can't run VMs of its own.".into()],
            ))
        },
    );
    r.check(if std::path::Path::new("/usr/bin/codesign").is_file() {
        Ok("codesign (signs lazaret-vmm for Apple's Virtualization framework)".into())
    } else {
        Err(("/usr/bin/codesign not found".into(), vec![]))
    });
    let nested = nested_supported();
    r.note(
        nested,
        if nested {
            "nested VMs (nested = true) are possible"
        } else {
            "nested VMs (nested = true) need an M3 or newer and macOS 15 or newer"
        },
        &[],
    );
}

#[cfg(target_os = "linux")]
fn kvm() -> Check {
    let kvm = std::path::Path::new("/dev/kvm");
    if !kvm.exists() {
        return Err((
            "/dev/kvm does not exist, so hardware virtualization is not available".into(),
            vec![
                "On a physical machine: enable virtualization (Intel VT-x or AMD-V/SVM) in the \
                 BIOS/UEFI settings,"
                    .into(),
                "then check that the kvm_intel or kvm_amd module is loaded (lsmod | grep kvm)."
                    .into(),
                "Inside a VM: enable nested virtualization for that VM on its host.".into(),
            ],
        ));
    }
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm)
        .is_err()
    {
        let group = output("stat", &["-c", "%G", "/dev/kvm"]).unwrap_or_else(|| "kvm".into());
        return Err((
            "/dev/kvm exists but your user cannot use it".into(),
            vec![
                "Add yourself to its group, then log out and back in:".into(),
                format!("  sudo usermod -aG {group} {}", user()),
            ],
        ));
    }
    if let Err(e) = crate::host::kvm_features() {
        return Err((
            e,
            vec![
                "Ubuntu 22.04: its HWE kernel is 6.8 (sudo apt install linux-generic-hwe-22.04, \
                 then reboot)."
                    .into(),
                "Debian 12: a newer kernel from bookworm-backports.".into(),
            ],
        ));
    }
    Ok("/dev/kvm is usable".into())
}

fn tool(name: &str, package: &str, why: &str) -> Check {
    match in_path(name) {
        Some(_) => Ok(name.into()),
        None => Err((
            format!("{name} not found ({why})"),
            vec![install_hint(package, package, package)],
        )),
    }
}

fn free_space() -> Check {
    let cache = paths::cache_dir().map_err(|e| (e, vec![]))?;
    let unusable = |e: String| {
        (
            format!("cannot create or read {}: {e}", cache.display()),
            vec!["Set LAZARET_CACHE to a writable directory.".into()],
        )
    };
    fs::create_dir_all(&cache).map_err(|e| unusable(e.to_string()))?;
    let st = rustix::fs::statvfs(&cache).map_err(|e| unusable(e.to_string()))?;
    let free_gb = st.f_bavail * st.f_frsize / (1 << 30);
    if free_gb < MIN_FREE_GB {
        return Err((
            format!(
                "only {free_gb} GB free for {}; about {MIN_FREE_GB} GB is needed",
                cache.display()
            ),
            vec!["Free some space, or set LAZARET_CACHE to a directory on a larger disk.".into()],
        ));
    }
    Ok(format!("{free_gb} GB free in {}", cache.display()))
}

fn unshare_maps_auto() -> bool {
    output("unshare", &["--help"]).is_some_and(|h| h.contains("--map-auto"))
}

fn unshare() -> Check {
    if in_path("unshare").is_none() {
        return Err((
            "unshare not found (part of util-linux)".into(),
            vec![install_hint("util-linux", "util-linux", "util-linux")],
        ));
    }
    if !unshare_maps_auto() {
        let version = output("unshare", &["--version"])
            .and_then(|v| v.split_whitespace().last().map(String::from))
            .unwrap_or_default();
        return Err((
            format!(
                "unshare is too old: --map-auto needs util-linux 2.38 or newer (you have {version})"
            ),
            vec![
                "Ubuntu 22.04 and other older releases ship 2.37. Use a newer distribution \
                 release."
                    .into(),
            ],
        ));
    }
    Ok("unshare supports --map-auto".into())
}

fn uidmap() -> Check {
    if in_path("newuidmap").is_some() && in_path("newgidmap").is_some() {
        Ok("newuidmap and newgidmap".into())
    } else {
        Err((
            "newuidmap/newgidmap not found; they give rootless user namespaces a range of \
             user ids"
                .into(),
            vec![install_hint("uidmap", "shadow-utils", "shadow")],
        ))
    }
}

/// A line for this user (by name or uid) with at least 65536 ids.
fn has_range(text: &str, user: &str, uid: u32) -> bool {
    text.lines().any(|l| {
        let f: Vec<&str> = l.split(':').collect();
        f.len() == 3
            && (f[0] == user || f[0] == uid.to_string())
            && f[2].trim().parse::<u64>().is_ok_and(|n| n >= 65536)
    })
}

fn subids() -> Check {
    let (user, uid) = (user(), rustix::process::getuid().as_raw());
    let ok = |file| fs::read_to_string(file).is_ok_and(|t| has_range(&t, &user, uid));
    if ok("/etc/subuid") && ok("/etc/subgid") {
        Ok(format!(
            "subordinate uid/gid ranges for {user} (65536 or more)"
        ))
    } else {
        Err((
            format!(
                "no subordinate uid/gid range of at least 65536 for {user} in /etc/subuid and \
                 /etc/subgid"
            ),
            vec![
                "The rootless build needs them so packages can own files as different users. \
                 Add one:"
                    .into(),
                format!(
                    "  sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 {user}"
                ),
                "(pick another range if 100000-165535 is already used by someone else in those \
                 files)"
                    .into(),
            ],
        ))
    }
}

/// The real test: a rootless user namespace with a full id range.
fn userns() -> Check {
    let map = output(
        "unshare",
        &[
            "--map-root-user",
            "--map-auto",
            "--mount",
            "--pid",
            "--fork",
            "cat",
            "/proc/self/uid_map",
        ],
    );
    if map.is_some_and(|m| m.lines().count() >= 2) {
        return Ok("rootless user namespaces work".into());
    }
    let sysctl = |p: &str| fs::read_to_string(p).map(|s| s.trim().to_string()).ok();
    let (why, how): (&str, Vec<String>) =
        if sysctl("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref() == Some("1")
        {
            (
                "rootless user namespaces are blocked by AppArmor (Ubuntu 24.04 and newer do this \
             by default)",
                vec![
                    "Quick fix, until the next reboot (this allows any program to create user \
                 namespaces):"
                        .into(),
                    "  sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0".into(),
                    "To keep it: echo 'kernel.apparmor_restrict_unprivileged_userns=0' | sudo tee \
                 /etc/sysctl.d/60-userns.conf"
                        .into(),
                    "Narrower alternative: an AppArmor profile that allows 'userns' only for \
                 /usr/bin/unshare."
                        .into(),
                ],
            )
        } else if sysctl("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0") {
            (
                "rootless user namespaces are disabled (kernel.unprivileged_userns_clone=0)",
                vec!["  sudo sysctl kernel.unprivileged_userns_clone=1".into()],
            )
        } else if sysctl("/proc/sys/user/max_user_namespaces").as_deref() == Some("0") {
            (
                "rootless user namespaces are disabled (user.max_user_namespaces=0)",
                vec!["  sudo sysctl user.max_user_namespaces=15000".into()],
            )
        } else {
            (
                "creating a rootless user namespace failed; run this to see why:",
                vec![
                "  unshare --map-root-user --map-auto --mount --pid --fork true".into(),
                "Common causes: no subordinate id range (see above), or newuidmap not installed \
                 setuid root."
                    .into(),
            ],
            )
        };
    Err((why.into(), how))
}

fn in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// A program's stdout, if it ran and succeeded.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn user() -> String {
    std::env::var("USER").unwrap_or_else(|_| rustix::process::getuid().as_raw().to_string())
}

/// How firewall questions will show: what 'lazaret start' itself picks (ask::dialog).
#[cfg(target_os = "macos")]
fn questions(r: &Report) {
    r.heading("\nFirewall questions (optional; the start terminal always works)");
    let window = crate::ask::dialog().is_some();
    r.note(
        window,
        if window {
            "in Lazaret's window"
        } else if std::env::var_os("SSH_CONNECTION").is_some() {
            "in the start terminal only: logged in over SSH (LAZARET_DIALOG=1 shows the window)"
        } else {
            "in the start terminal only: windows turned off (LAZARET_DIALOG=0)"
        },
        &[],
    );
}

#[cfg(not(target_os = "macos"))]
fn questions(r: &Report) {
    use crate::ask::Dialog;
    r.heading("\nFirewall questions (optional; the start terminal always works)");
    let set = |v: &str| std::env::var_os(v).is_some_and(|s| !s.is_empty());
    let choice = std::env::var("LAZARET_DIALOG").unwrap_or_default();
    let gtk = install_hint(
        "python3-gi gir1.2-gtk-4.0",
        "python3-gobject gtk4",
        "python-gobject gtk4",
    );
    let only = "in the start terminal only:";
    if choice == "0" {
        return r.note(
            false,
            &format!("{only} windows turned off (LAZARET_DIALOG=0)"),
            &[],
        );
    }
    if !(set("WAYLAND_DISPLAY") || set("DISPLAY")) {
        let why = "no desktop in this session (no DISPLAY or WAYLAND_DISPLAY)";
        return r.note(false, &format!("{only} {why}"), &[]);
    }
    match crate::ask::dialog() {
        Some(Dialog::Gtk(_)) => r.note(true, "in Lazaret's window (GTK 4 for Python)", &[]),
        Some(Dialog::Zenity(_)) if choice == "zenity" => {
            r.note(true, "in a zenity window (LAZARET_DIALOG=zenity)", &[])
        }
        Some(Dialog::Zenity(_)) => r.note(
            true,
            "in a zenity window",
            &["For Lazaret's own window, GTK 4 for Python:".into(), gtk],
        ),
        None if !choice.is_empty() => r.note(
            false,
            &format!("{only} LAZARET_DIALOG={choice}, which is not available here"),
            &[],
        ),
        None => r.note(
            false,
            &format!("{only} no window program"),
            &[
                "For Lazaret's window, GTK 4 for Python:".into(),
                gtk,
                "Or zenity.".into(),
            ],
        ),
    }
}

/// An install command for the package with a tool, for the distribution family found.
fn install_hint(debian: &str, fedora: &str, arch: &str) -> String {
    if in_path("apt-get").is_some() {
        format!("Install: sudo apt-get install {debian}")
    } else if in_path("dnf").is_some() {
        format!("Install: sudo dnf install {fedora}")
    } else if in_path("pacman").is_some() {
        format!("Install: sudo pacman -S {arch}")
    } else {
        format!(
            "Install the package that provides it (Debian: {debian}, Fedora: {fedora}, Arch: \
             {arch})."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subordinate_ranges() {
        let t = "root:100000:65536\nuser:165536:65536\n1001:300000:1000\n";
        assert!(has_range(t, "user", 1000));
        assert!(!has_range(t, "nobody", 0));
        assert!(!has_range(t, "other", 1001));
        assert!(has_range("1001:300000:65536\n", "other", 1001));
    }
}
