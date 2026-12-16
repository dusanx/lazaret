//! A machine's settings (machine.toml) and sizes in GB.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};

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

impl fmt::Display for PortMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host == self.guest {
            write!(f, "{}", self.host)
        } else {
            write!(f, "{}:{}", self.host, self.guest)
        }
    }
}

impl TryFrom<String> for PortMap {
    type Error = String;

    fn try_from(s: String) -> Result<PortMap, String> {
        s.parse()
    }
}

/// A size in bytes, written as a number of GB (1024^3 bytes): 2, 1.5, 0.25. 0 means none.
/// Kept in whole MB, as the hypervisor counts memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Size(pub u64);

const MB: u64 = KIB * KIB;
const GB: u64 = KIB * MB;
/// Far above any real machine, and keeps the arithmetic in range.
const MAX_GB: f64 = 1_048_576.0;

impl Size {
    pub fn from_gb(gb: f64) -> Result<Size, String> {
        if !gb.is_finite() || !(0.0..=MAX_GB).contains(&gb) {
            return Err(format!(
                "{gb} is not a size; write a number of GB, like 2 or 1.5"
            ));
        }
        Ok(Size((gb * KIB as f64).round() as u64 * MB))
    }

    /// The number of GB, as written in machine.toml: "2", "1.5", "0.25".
    pub fn gb(self) -> String {
        let text = format!("{:.3}", self.0 as f64 / GB as f64);
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

impl FromStr for Size {
    type Err = String;

    fn from_str(s: &str) -> Result<Size, String> {
        let bad = || format!("{s:?} is not a size; write a number of GB, like 2 or 1.5");
        let digits = s.bytes().filter(u8::is_ascii_digit).count();
        let dots = s.bytes().filter(|&b| b == b'.').count();
        if digits == 0 || digits + dots != s.len() || dots > 1 {
            return Err(bad());
        }
        Size::from_gb(s.parse().map_err(|_| bad())?)
    }
}

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Size, D::Error> {
        struct Gb;
        impl Visitor<'_> for Gb {
            type Value = Size;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number of GB, like 2 or 1.5 (no quotes)")
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Size, E> {
                Size::from_gb(n as f64).map_err(E::custom)
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Size, E> {
                Size::from_gb(n as f64).map_err(E::custom)
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Size, E> {
                Size::from_gb(n).map_err(E::custom)
            }
        }
        d.deserialize_any(Gb)
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} GB", self.gb())
    }
}

/// An old size like "2G" or "512M" in bytes, for the message about the new keys.
fn old_size(s: &str) -> Option<u64> {
    if s == "0" {
        return Some(0);
    }
    let unit = s.chars().last()?.to_ascii_uppercase();
    let (_, factor) = UNITS.iter().find(|(u, _)| *u == unit)?;
    s[..s.len() - 1].parse::<u64>().ok()?.checked_mul(*factor)
}

/// Says how to write a setting from before sizes were numbers of GB.
fn old_keys(text: &str) -> Option<String> {
    let table: toml::Table = text.parse().ok()?;
    let disks = table.get("disks").and_then(|d| d.as_table());
    let found = [("memory", table.get("memory"))]
        .into_iter()
        .chain(
            ["system", "home", "swap"]
                .into_iter()
                .map(|k| (k, disks.and_then(|d| d.get(k)))),
        )
        .find_map(|(k, v)| Some((k, v?)))?;
    let (key, value) = found;
    let new = value
        .as_str()
        .and_then(old_size)
        .map_or("6".to_string(), |b| Size(b).gb());
    Some(format!(
        "{key} = {value} is now {key}-gb = {new} (a number of GB, no quotes)"
    ))
}

/// A recipe line outside [credentials], usually the example uncommented without its table.
fn misplaced_credential(text: &str) -> Option<String> {
    let table: toml::Table = text.parse().ok()?;
    let (place, key, value) = std::iter::once((None, &table))
        .chain(
            table
                .iter()
                .filter(|(k, _)| *k != "credentials")
                .filter_map(|(k, v)| Some((Some(k.as_str()), v.as_table()?))),
        )
        .find_map(|(place, t)| {
            crate::secrets::RECIPES
                .iter()
                .find_map(|r| t.get(*r).map(|v| (place, *r, v)))
        })?;
    let place = match place {
        None => "with the top settings".to_string(),
        Some(t) => format!("in [{t}]"),
    };
    Some(format!(
        "{key} = {value} is {place}; it belongs under [credentials] (a line of its own above it)"
    ))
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
#[serde(rename_all = "kebab-case")]
pub struct Config {
    pub cpus: u32,
    #[serde(rename = "memory-gb")]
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
    /// Tokens kept out of the guest: recipe = name of a secret in secrets.toml.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    /// Most requests a minute through credential endpoints; 0 (the default): no limit.
    #[serde(default)]
    pub credential_requests_per_minute: usize,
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
    #[serde(default, rename = "protect-add")]
    pub protect_add: Vec<String>,
    #[serde(default, rename = "protect-remove")]
    pub protect_remove: Vec<String>,
}

impl MapConfig {
    /// The list in use: protect (or the default), plus protect-add, minus protect-remove.
    pub fn protected(&self) -> Vec<String> {
        // As 'lazaret start' shows them, so a pasted ".vscode," or ".vscode/" matches too.
        let norm = |p: &String| {
            p.trim()
                .trim_end_matches(',')
                .trim()
                .trim_matches('/')
                .to_string()
        };
        let mut list: Vec<String> = Vec::new();
        for p in self.protect.iter().chain(&self.protect_add).map(norm) {
            if !list.contains(&p) {
                list.push(p);
            }
        }
        let remove: Vec<String> = self.protect_remove.iter().map(norm).collect();
        list.retain(|p| !remove.contains(p));
        list
    }
}

const MAPS_HELP: &str = r#"# Folders kept in sync between host and guest, both ways, file for file.
# Deletes sync too, so keep your own backup of the host folder. If both sides change
# a file, the host keeps its version and the guest's is saved as name.lazaret-conflict.
#
# [maps.project]
# host = "~/code/project"
# guest = "~/project"        # under ~ (/home/user); "project" means the same, missing folders are created
# start = true               # sync at every start; otherwise only with --map project
#
# [maps.notes]
# host = "~/notes"
# guest = "notes"
# protect-add = [".zed"]          # held too, besides the default list
# protect-remove = [".vscode"]    # no longer held
#
# The same in one line per map (both forms can be mixed, each name once):
# [maps]
# project = { host = "~/code/project", guest = "~/project", start = true }
# notes = { host = "~/notes", guest = "notes" }
#
# lazaret start <machine>                             maps with start = true
# lazaret start <machine> --map project --map notes   only these
# lazaret start <machine> --map ~/code/x:~/x          a folder for this run (adhoc1, ...)
# lazaret start <machine> --no-maps                   nothing
#
# Protected paths are files that host tools run code from by themselves: git hooks and
# config, Claude Code and editor settings, and similar. Guest changes to them are held;
# the guest keeps its own version. 'lazaret start' shows each map's list, the README
# explains the default one. protect-add and protect-remove change the list, and the rest
# of the default keeps up with new versions; protect = [...] replaces it, [] protects nothing.
# See held changes with 'lazaret held <machine>', then 'lazaret accept' or 'lazaret
# drop' them (all, a map, or map:path; review before accepting all).
# Maps can't overlap, guest folders must be empty, and a folder synced by
# another running machine is refused.
"#;

/// Files that host tools run code from by themselves (git runs hooks for 'git status').
pub fn default_protect() -> Vec<String> {
    [
        ".git/config",
        ".git/hooks",
        ".git/commondir",
        ".claude",
        ".mcp.json",
        ".vscode",
        ".idea",
        ".envrc",
        "mise.toml",
        ".pre-commit-config.yaml",
        "lefthook.yml",
    ]
    .map(String::from)
    .to_vec()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disks {
    #[serde(rename = "system-gb")]
    pub system: Size,
    #[serde(rename = "home-gb")]
    pub home: Size,
    #[serde(rename = "swap-gb")]
    pub swap: Size,
}

pub const MIN_MEMORY: Size = Size(256 * MB);
pub const MIN_DISK: Size = Size(256 * MB);
pub const MAX_CPUS: u32 = 64;
pub const MAX_PORTS: usize = 32;

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        if let Some(hint) = old_keys(text).or_else(|| misplaced_credential(text)) {
            return Err(hint);
        }
        let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        config.check()?;
        Ok(config)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cpus == 0 || self.cpus > MAX_CPUS {
            return Err(format!("cpus must be 1 to {MAX_CPUS}"));
        }
        if self.memory < MIN_MEMORY {
            return Err(format!("memory-gb must be at least {}", MIN_MEMORY.gb()));
        }
        if self.disks.system < MIN_DISK || self.disks.home < MIN_DISK {
            return Err(format!(
                "system-gb and home-gb must be at least {}",
                MIN_DISK.gb()
            ));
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
        for (recipe, secret) in &self.credentials {
            if crate::secrets::recipe(recipe).is_none() {
                return Err(format!(
                    "credentials: no recipe called {recipe:?}; there is {}",
                    crate::secrets::RECIPES.join(", ")
                ));
            }
            if !crate::machine::valid_name(secret) {
                return Err(format!(
                    "credentials: {recipe} = {secret:?} must name a secret in secrets.toml"
                ));
            }
        }
        Ok(())
    }

    /// The file as written by 'lazaret init', with comments.
    pub fn to_toml(&self) -> String {
        format!(
            "# Lazaret machine settings. CPUs, memory and swap apply at the next start;\n\
             # system and home sizes only when the disk is created. Sizes are numbers of GB\n\
             # (1024^3 bytes): 2, 1.5, 0.25.\n\
             cpus = {}\n\
             memory-gb = {}\n\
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
             # Keeps an agent's token out of this machine (see Credentials in Lazaret's README):\n\
             # the guest gets a placeholder, the gateway adds the real token on the way out.\n\
             # credential-requests-per-minute = 0  # 0: no limit\n\
             [credentials]\n\
             # claude-code = \"anthropic\"  # recipe = secret, from 'lazaret edit --secrets'\n\
             \n\
             [disks]\n\
             system-gb = {}  # changes over the base: installed packages, edits outside /home\n\
             home-gb = {}    # /home/user\n\
             swap-gb = {}     # fresh at every start; 0 for none\n\
             \n\
             {MAPS_HELP}",
            self.cpus,
            self.memory.gb(),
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
            self.disks.system.gb(),
            self.disks.home.gb(),
            self.disks.swap.gb()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!("2".parse(), Ok(Size(2 << 30)));
        assert_eq!("1.5".parse(), Ok(Size(1536 << 20)));
        assert_eq!("0.25".parse(), Ok(Size(256 << 20)));
        assert_eq!("0".parse(), Ok(Size(0)));
        // Whole MB: 3.4 GB is 3481.6 MB.
        assert_eq!("3.4".parse(), Ok(Size(3482 << 20)));
        for bad in [
            "", "2G", "G", ".", "1.2.3", "-1", " 2", "1e3", "inf", "99999999",
        ] {
            assert!(bad.parse::<Size>().is_err(), "{bad}");
        }
        assert_eq!(Size(2 << 30).gb(), "2");
        assert_eq!(Size(1536 << 20).gb(), "1.5");
        assert_eq!(Size(3482 << 20).gb(), "3.4");
        assert_eq!(Size(0).gb(), "0");
        assert_eq!(Size(2 << 30).to_string(), "2 GB");
    }

    #[test]
    fn old_sizes_say_what_to_write() {
        let old =
            "cpus = 2\nmemory = \"6G\"\n[disks]\nsystem = \"32G\"\nhome = \"32G\"\nswap = \"0\"\n";
        assert_eq!(
            Config::parse(old).unwrap_err(),
            "memory = \"6G\" is now memory-gb = 6 (a number of GB, no quotes)"
        );
        let half = old
            .replace("memory = \"6G\"", "memory-gb = 6")
            .replace("\"32G\"\nhome", "\"512M\"\nhome");
        assert_eq!(
            Config::parse(&half).unwrap_err(),
            "system = \"512M\" is now system-gb = 0.5 (a number of GB, no quotes)"
        );
        let quoted =
            "cpus = 2\nmemory-gb = \"6\"\n[disks]\nsystem-gb = 32\nhome-gb = 32\nswap-gb = 0\n";
        assert!(Config::parse(quoted).unwrap_err().contains("no quotes"));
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
        let base = "cpus = 1\nmemory-gb = 1\n";
        let disks = "[disks]\nsystem-gb = 1\nhome-gb = 1\nswap-gb = 0\n";
        assert!(Config::parse(&format!("{base}ports = [\"80\", \"90:80\"]\n{disks}")).is_ok());
        assert!(Config::parse(&format!("{base}ports = [\"80\", \"80:90\"]\n{disks}")).is_err());
    }

    #[test]
    fn credentials() {
        let base = "cpus = 1\nmemory-gb = 1\n[disks]\nsystem-gb = 1\nhome-gb = 1\nswap-gb = 0\n";
        let with = |line: &str| Config::parse(&format!("{base}[credentials]\n{line}\n"));
        assert_eq!(
            with("claude-code = \"anthropic\"").unwrap().credentials["claude-code"],
            "anthropic"
        );
        assert!(with("nope = \"x\"").unwrap_err().contains("no recipe"));
        assert!(
            with("claude-code = \"a b\"")
                .unwrap_err()
                .contains("must name a secret")
        );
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
            credentials: BTreeMap::new(),
            credential_requests_per_minute: 0,
        };
        let back = Config::parse(&config.to_toml()).unwrap();
        assert!(back.credentials.is_empty());
        // Uncommenting a credentials example line gives a working file.
        let on = config
            .to_toml()
            .replace(
                "# credential-requests-per-minute",
                "credential-requests-per-minute",
            )
            .replace("# claude-code =", "claude-code =");
        let on = Config::parse(&on).unwrap();
        assert_eq!(on.credentials["claude-code"], "anthropic");
        assert_eq!(on.disks.swap, Size(2 << 30));
        // The example uncommented without its table, as older files had it.
        let off = config
            .to_toml()
            .replace("[credentials]\n", "# [credentials]\n")
            .replace("# claude-code =", "claude-code =");
        let e = Config::parse(&off).unwrap_err();
        assert!(
            e.contains("is with the top settings; it belongs under [credentials]"),
            "{e}"
        );
        let base = "cpus = 1\nmemory-gb = 1\n[disks]\nsystem-gb = 1\nhome-gb = 1\nswap-gb = 0\n";
        let e = Config::parse(&format!("{base}claude-code = \"a\"\n")).unwrap_err();
        assert!(e.contains("is in [disks]"), "{e}");
        assert!(back.nested);
        assert_eq!(back.ports, config.ports);
        assert_eq!((back.cpus, back.memory), (2, Size(2 << 30)));
        assert!(back.maps.is_empty());
        assert_eq!(back.disks.swap, Size(2 << 30));
    }

    #[test]
    fn maps_in_both_forms() {
        let base = "cpus = 2\nmemory-gb = 2\n[disks]\nsystem-gb = 32\nhome-gb = 32\nswap-gb = 0\n";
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
        let base = "cpus = 2\nmemory-gb = 2\n[disks]\nsystem-gb = 32\nhome-gb = 32\nswap-gb = 0\n";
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
        assert_eq!(a.maps["project"].protected(), default_protect());
        let mut notes = default_protect();
        notes.retain(|p| p != ".vscode");
        notes.push(".zed".into());
        assert_eq!(a.maps["notes"].protected(), notes);
    }

    #[test]
    fn protect_add_and_remove() {
        let base = "cpus = 2\nmemory-gb = 2\n[disks]\nsystem-gb = 32\nhome-gb = 32\nswap-gb = 0\n";
        let c = Config::parse(&format!(
            "{base}[maps]\na = {{ host = \"/x\", guest = \"x\", protect = [\"p\", \"q\"], \
             protect-add = [\"q\", \"r\"], protect-remove = [\"p\", \"gone\"] }}\n"
        ))
        .unwrap();
        assert_eq!(c.maps["a"].protected(), ["q", "r"]);
        let c = Config::parse(&format!(
            "{base}[maps]\na = {{ host = \"/x\", guest = \"x\", protect-add = [\".zed/\", \".zed\"], \
             protect-remove = [\".vscode/\", \" .idea, \", \"lefthook.yml\"] }}\n"
        ))
        .unwrap();
        let mut want = default_protect();
        want.retain(|p| ![".vscode", ".idea", "lefthook.yml"].contains(&p.as_str()));
        want.push(".zed".into());
        assert_eq!(c.maps["a"].protected(), want);
    }

    #[test]
    fn default_protect_holds() {
        let p = lazaret_sync::path::Protect::new(&default_protect()).unwrap();
        for held in [
            ".git/hooks/pre-commit",
            "sub/.git/config",
            ".git/commondir",
            ".git",
            ".claude/settings.json",
            "a/.claude/settings.local.json",
            ".mcp.json",
            ".vscode/tasks.json",
            ".idea/workspace.xml",
            ".envrc",
            "x/mise.toml",
            ".pre-commit-config.yaml",
            "lefthook.yml",
        ] {
            assert!(p.holds(held.as_bytes()), "{held}");
        }
        for free in [
            "src/main.rs",
            "claude.md",
            ".github/workflows/ci.yml",
            "envrc",
        ] {
            assert!(!p.holds(free.as_bytes()), "{free}");
        }
    }

    #[test]
    fn bad_configs() {
        let base = "cpus = 2\nmemory-gb = 2\n[disks]\nsystem-gb = 32\nhome-gb = 32\nswap-gb = 0\n";
        assert!(Config::parse(base).is_ok());
        for bad in [
            base.replace("cpus = 2", "cpus = 0"),
            base.replace("memory-gb = 2", "memory-gb = 0.1"),
            base.replace("memory-gb = 2", "memory-gb = \"2\""),
            base.replace("memory-gb = 2", "memory-gb = -2"),
            base.replace("swap-gb = 0", "swap-gb = 0\nextra = 1"),
            base.replace("cpus = 2\n", ""),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }
}
