//! A machine's settings (machine.toml) and sizes like "2G".

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;

const KIB: u64 = 1024;
const UNITS: [(char, u64); 4] = [
    ('T', KIB * KIB * KIB * KIB),
    ('G', KIB * KIB * KIB),
    ('M', KIB * KIB),
    ('K', KIB),
];

/// A guest TCP port reachable on the host's 127.0.0.1: "8765", or "9000:80" (host:guest).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct PortMap {
    pub host: u16,
    pub guest: u16,
}

impl FromStr for PortMap {
    type Err = String;

    fn from_str(s: &str) -> Result<PortMap, String> {
        let port = |p: &str| {
            p.parse::<u16>()
                .ok()
                .filter(|&n| n > 0 && p.bytes().all(|c| c.is_ascii_digit()))
                .ok_or_else(|| {
                    format!("{s:?} is not a port; use \"8765\" or \"9000:80\" (host:guest)")
                })
        };
        match s.split_once(':') {
            None => port(s).map(|p| PortMap { host: p, guest: p }),
            Some((h, g)) => Ok(PortMap {
                host: port(h)?,
                guest: port(g)?,
            }),
        }
    }
}

impl TryFrom<String> for PortMap {
    type Error = String;

    fn try_from(s: String) -> Result<PortMap, String> {
        s.parse()
    }
}

/// A size in bytes, written with a unit: 512M, 2G, 1T (powers of 1024). 0 means none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct Size(pub u64);

impl FromStr for Size {
    type Err = String;

    fn from_str(s: &str) -> Result<Size, String> {
        let bad = || format!("{s:?} is not a size; use a number and K, M, G or T, like 2G");
        if s == "0" {
            return Ok(Size(0));
        }
        let unit = s.chars().last().ok_or_else(bad)?.to_ascii_uppercase();
        let (_, factor) = UNITS.iter().find(|(u, _)| *u == unit).ok_or_else(bad)?;
        let digits = &s[..s.len() - 1];
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        let n: u64 = digits.parse().map_err(|_| bad())?;
        n.checked_mul(*factor).map(Size).ok_or_else(bad)
    }
}

impl TryFrom<String> for Size {
    type Error = String;

    fn try_from(s: String) -> Result<Size, String> {
        s.parse()
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return write!(f, "0");
        }
        for (unit, factor) in UNITS {
            if self.0.is_multiple_of(factor) {
                return write!(f, "{}{unit}", self.0 / factor);
            }
        }
        write!(f, "{}B", self.0)
    }
}

impl Size {
    /// Approximate, for reports: "1.5 GB", "312 MB".
    pub fn human(self) -> String {
        let n = self.0 as f64;
        match self.0 {
            0..1_000_000 => format!("{:.0} kB", n / 1e3),
            1_000_000..1_000_000_000 => format!("{:.0} MB", n / 1e6),
            _ => format!("{:.1} GB", n / 1e9),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub cpus: u32,
    pub memory: Size,
    pub disks: Disks,
    /// The guest may set (never read) the host clipboard in attach and shell sessions.
    #[serde(default = "yes")]
    pub clipboard: bool,
    #[serde(default)]
    pub ports: Vec<PortMap>,
    /// The guest may run VMs itself (nested KVM).
    #[serde(default)]
    pub nested: bool,
    #[serde(default)]
    pub maps: BTreeMap<String, MapConfig>,
}

fn yes() -> bool {
    true
}

/// A host folder kept in sync with a guest folder (checked and resolved in maps.rs).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapConfig {
    pub host: String,
    pub guest: String,
    /// Synced at every start; otherwise only when named with --map.
    #[serde(default)]
    pub start: bool,
    /// Guest changes to these paths are held for review.
    #[serde(default = "default_protect")]
    pub protect: Vec<String>,
}

const MAPS_HELP: &str = r#"# Folders kept in sync between host and guest, both ways, file for file.
# Deletes sync too, so keep your own backup of the host folder. If both sides change
# a file, the host keeps its version and the guest's is saved as name.lazaret-conflict.
#
# [maps.project]
# host = "~/code/project"
# guest = "~/project"        # under ~ (/home/user); "project" means the same, missing folders are created
# start = true               # sync at every start; otherwise only with --map project
# protect = [".git/config", ".git/hooks"]   # the default; [] syncs these too
#
# [maps.notes]
# host = "~/notes"
# guest = "notes"
# protect = [".git/config", ".git/hooks", ".envrc"]
#
# The same in one line per map (both forms can be mixed, each name once):
# [maps]
# project = { host = "~/code/project", guest = "~/project", start = true }
# notes = { host = "~/notes", guest = "notes" }
#
# lazaret start <machine>                             maps with start = true
# lazaret start <machine> --map project --map notes   only these
# lazaret start <machine> --no-maps                   nothing
#
# Guest changes to protected paths are held: see them with 'lazaret held <machine>',
# then 'lazaret accept' or 'lazaret drop' them (all, a map, or map:path).
# Maps can't overlap, guest folders must be empty, and a folder synced by
# another running machine is refused.
"#;

/// Files that run code on the host by themselves (git runs them for 'git status').
pub fn default_protect() -> Vec<String> {
    vec![".git/config".into(), ".git/hooks".into()]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disks {
    pub system: Size,
    pub home: Size,
    pub swap: Size,
}

pub const MIN_MEMORY: Size = Size(256 * KIB * KIB);
pub const MIN_DISK: Size = Size(256 * KIB * KIB);
pub const MAX_CPUS: u32 = 64;
pub const MAX_PORTS: usize = 32;

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        config.check()?;
        Ok(config)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cpus == 0 || self.cpus > MAX_CPUS {
            return Err(format!("cpus must be 1 to {MAX_CPUS}"));
        }
        if self.memory < MIN_MEMORY {
            return Err(format!("memory must be at least {MIN_MEMORY}"));
        }
        if self.disks.system < MIN_DISK || self.disks.home < MIN_DISK {
            return Err(format!("system and home disks must be at least {MIN_DISK}"));
        }
        if self.disks.swap != Size(0) && self.disks.swap < Size(KIB * KIB) {
            return Err("swap must be 0 (none) or at least 1M".into());
        }
        if self.ports.len() > MAX_PORTS {
            return Err(format!("at most {MAX_PORTS} ports per machine"));
        }
        for (i, p) in self.ports.iter().enumerate() {
            if self.ports[..i].iter().any(|q| q.host == p.host) {
                return Err(format!("host port {} is listed twice in ports", p.host));
            }
        }
        if self.maps.len() > lazaret_sync::msg::MAX_MAPS {
            return Err(format!(
                "at most {} maps per machine",
                lazaret_sync::msg::MAX_MAPS
            ));
        }
        Ok(())
    }

    /// The file as written by 'lazaret init', with comments.
    pub fn to_toml(&self) -> String {
        format!(
            "# Lazaret machine settings. CPUs, memory and swap apply at the next start;\n\
             # system and home sizes only when the disk is created.\n\
             cpus = {}\n\
             memory = \"{}\"\n\
             # Lets the guest set (never read) the host clipboard, like tmux copy over ssh.\n\
             # Only plain text passes. false if you don't trust this guest with it.\n\
             clipboard = {}\n\
             # Guest TCP ports reachable from the host, on 127.0.0.1 only (any host program\n\
             # can connect). \"8765\" is the same port on both sides, \"9000:80\" is host 9000\n\
             # to guest 80. The guest server may listen on 127.0.0.1 or 0.0.0.0.\n\
             ports = [{}]\n\
             # Lets this machine run VMs itself (/dev/kvm in the guest, for user too). It also\n\
             # gives the guest more of the host's KVM code to attack: only for machines that need it.\n\
             nested = {}\n\
             \n\
             [disks]\n\
             system = \"{}\"  # changes over the base: installed packages, edits outside /home\n\
             home = \"{}\"    # /home/user\n\
             swap = \"{}\"     # fresh at every start; \"0\" for none\n\
             \n\
             {MAPS_HELP}",
            self.cpus,
            self.memory,
            self.clipboard,
            self.ports
                .iter()
                .map(|p| if p.host == p.guest {
                    format!("\"{}\"", p.host)
                } else {
                    format!("\"{}:{}\"", p.host, p.guest)
                })
                .collect::<Vec<_>>()
                .join(", "),
            self.nested,
            self.disks.system,
            self.disks.home,
            self.disks.swap
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!("2G".parse(), Ok(Size(2 << 30)));
        assert_eq!("512m".parse(), Ok(Size(512 << 20)));
        assert_eq!("1T".parse(), Ok(Size(1 << 40)));
        assert_eq!("0".parse(), Ok(Size(0)));
        for bad in ["", "2", "G", "2GB", "-1G", "1.5G", " 2G", "99999999999999T"] {
            assert!(bad.parse::<Size>().is_err(), "{bad}");
        }
        assert_eq!(Size(2 << 30).to_string(), "2G");
        assert_eq!(Size(1536 << 20).to_string(), "1536M");
    }

    #[test]
    fn ports() {
        assert_eq!(
            "8765".parse(),
            Ok(PortMap {
                host: 8765,
                guest: 8765
            })
        );
        assert_eq!(
            "9000:80".parse(),
            Ok(PortMap {
                host: 9000,
                guest: 80
            })
        );
        for bad in [
            "", "0", "65536", "+80", "80:", ":80", "1:2:3", " 80", "http",
        ] {
            assert!(bad.parse::<PortMap>().is_err(), "{bad}");
        }
        let base = "cpus = 1\nmemory = \"1G\"\n";
        let disks = "[disks]\nsystem = \"1G\"\nhome = \"1G\"\nswap = \"0\"\n";
        assert!(Config::parse(&format!("{base}ports = [\"80\", \"90:80\"]\n{disks}")).is_ok());
        assert!(Config::parse(&format!("{base}ports = [\"80\", \"80:90\"]\n{disks}")).is_err());
    }

    #[test]
    fn written_config_parses_back() {
        let config = Config {
            cpus: 2,
            memory: Size(2 << 30),
            disks: Disks {
                system: Size(32 << 30),
                home: Size(32 << 30),
                swap: Size(2 << 30),
            },
            clipboard: true,
            ports: vec![
                PortMap {
                    host: 8765,
                    guest: 8765,
                },
                PortMap {
                    host: 9000,
                    guest: 80,
                },
            ],
            nested: true,
            maps: BTreeMap::new(),
        };
        let back = Config::parse(&config.to_toml()).unwrap();
        assert!(back.nested);
        assert_eq!(back.ports, config.ports);
        assert_eq!((back.cpus, back.memory), (2, Size(2 << 30)));
        assert!(back.maps.is_empty());
        assert_eq!(back.disks.swap, Size(2 << 30));
    }

    #[test]
    fn maps_in_both_forms() {
        let base =
            "cpus = 2\nmemory = \"2G\"\n[disks]\nsystem = \"32G\"\nhome = \"32G\"\nswap = \"0\"\n";
        let text = format!(
            "{base}[maps.a]\nhost = \"~/x\"\nguest = \"~/x\"\nstart = true\n\
             [maps]\nb = {{ host = \"/y\", guest = \"y\", protect = [] }}\n"
        );
        let c = Config::parse(&text).unwrap();
        assert!(c.maps["a"].start && c.maps["a"].protect == default_protect());
        assert!(!c.maps["b"].start && c.maps["b"].protect.is_empty());
        assert!(Config::parse(&format!("{base}[maps.a]\nhost = \"/x\"\n")).is_err());
        assert!(
            Config::parse(&format!(
                "{base}[maps.a]\nhost = \"/x\"\nguest = \"x\"\nx = 1\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn maps_help_examples_parse() {
        let base =
            "cpus = 2\nmemory = \"2G\"\n[disks]\nsystem = \"32G\"\nhome = \"32G\"\nswap = \"0\"\n";
        let uncomment = |p: &str| -> String {
            p.lines()
                .filter(|l| !l.starts_with("# The same"))
                .map(|l| l.strip_prefix("# ").unwrap_or(l).to_string() + "\n")
                .collect()
        };
        let paragraphs: Vec<&str> = MAPS_HELP.split("#\n").collect();
        let tables: String = paragraphs
            .iter()
            .filter(|p| p.starts_with("# [maps."))
            .map(|p| uncomment(p))
            .collect();
        let inline = paragraphs
            .iter()
            .find(|p| p.contains("# [maps]\n"))
            .map(|p| uncomment(p))
            .unwrap();
        let a = Config::parse(&format!("{base}{tables}")).unwrap();
        let b = Config::parse(&format!("{base}{inline}")).unwrap();
        assert_eq!(a.maps.len(), 2);
        assert_eq!(b.maps.len(), 2);
        for (name, m) in &a.maps {
            let n = &b.maps[name];
            assert_eq!((&m.host, &m.guest, m.start), (&n.host, &n.guest, n.start));
            crate::maps::guest_path(&m.guest).unwrap();
        }
        assert!(a.maps["project"].start && !a.maps["notes"].start);
        assert_eq!(a.maps["project"].protect, default_protect());
        assert!(a.maps["notes"].protect.contains(&".envrc".to_string()));
    }

    #[test]
    fn bad_configs() {
        let base =
            "cpus = 2\nmemory = \"2G\"\n[disks]\nsystem = \"32G\"\nhome = \"32G\"\nswap = \"0\"\n";
        assert!(Config::parse(base).is_ok());
        for bad in [
            base.replace("cpus = 2", "cpus = 0"),
            base.replace("\"2G\"", "\"100M\""),
            base.replace("\"2G\"", "2"),
            base.replace("swap = \"0\"", "swap = \"0\"\nextra = 1"),
            base.replace("cpus = 2\n", ""),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }
}
