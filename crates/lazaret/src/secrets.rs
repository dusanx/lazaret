//! Secrets for credential binding: ~/.config/lazaret/secrets.toml names a host command for
//! each one, run when a machine that uses it starts. The value never enters a machine.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use lazaret_gateway::{Binding, Bindings, Policy};
use lazaret_proto::{GUEST_PROXY, SetupItem};

use crate::{machine, paths};

/// How a service takes its credential, what the endpoint lets through, and what the guest
/// needs to use it. Built in for now.
pub struct Recipe {
    pub host: &'static str,
    pub header: &'static str,
    pub scheme: &'static str,
    /// Other credential headers the guest may not send.
    pub refuse: &'static [&'static str],
    pub paths: &'static [&'static str],
    pub refuse_fields: &'static [&'static str],
    pub tool_types: &'static [&'static str],
    pub source_types: &'static [&'static str],
    /// Session environment; {url} is the endpoint, {placeholder} the secret's placeholder.
    pub env: &'static [(&'static str, &'static str)],
    /// /etc/DIR/FILE for this boot only.
    pub etc_files: &'static [(&'static str, &'static str, &'static str)],
    /// ~/FILE, written only if missing.
    pub home_files: &'static [(&'static str, &'static str)],
}

pub const RECIPES: [&str; 1] = ["claude-code"];

pub fn recipe(name: &str) -> Option<Recipe> {
    match name {
        // Host, header and paths as Claude Code 2.1.347 sends them with an OAuth token.
        "claude-code" => Some(Recipe {
            host: "api.anthropic.com",
            header: "authorization",
            scheme: "Bearer ",
            refuse: &["x-api-key"],
            paths: &[
                "POST /v1/messages",
                "POST /v1/messages/count_tokens",
                "GET /v1/models*",
            ],
            // Makes Anthropic's servers fetch a URL the request names.
            refuse_fields: &["mcp_servers"],
            // Claude Code's own tools, and its WebSearch (the search provider isn't a site
            // the guest picks). Server tools that fetch, MCP and anything new are refused.
            tool_types: &["custom", "web_search_*"],
            // Local images and documents; a url source would be fetched by the servers.
            source_types: &["base64", "text", "content"],
            env: &[
                ("ANTHROPIC_BASE_URL", "{url}"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "{placeholder}"),
                // Account and settings calls go to api.anthropic.com directly, not the URL.
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ],
            // WebFetch otherwise asks api.anthropic.com directly whether a domain is safe.
            etc_files: &[(
                "claude-code",
                "managed-settings.json",
                "{\"skipWebFetchPreflight\": true}\n",
            )],
            // The first interactive start otherwise checks api.anthropic.com directly.
            home_files: &[(".claude.json", "{\"hasCompletedOnboarding\": true}\n")],
        }),
        _ => None,
    }
}

/// Host environment variables holding a secret: kept from the processes Lazaret starts.
static SCRUB: OnceLock<Vec<OsString>> = OnceLock::new();

pub fn scrub(cmd: &mut Command) {
    for var in SCRUB.get().into_iter().flatten() {
        cmd.env_remove(var);
    }
}

/// The gateway's bindings for machine.toml's [credentials]: runs each secret's command.
pub fn bindings(
    credentials: &BTreeMap<String, String>,
    nested: bool,
    per_minute: usize,
) -> Result<Bindings, String> {
    if credentials.is_empty() {
        return Ok(Bindings::none());
    }
    let names: Vec<String> = credentials
        .values()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let secrets = load(&names)?;
    let holding: Vec<OsString> = std::env::vars_os()
        .filter(|(_, v)| {
            let v = v.to_string_lossy();
            secrets.values().any(|s| v.contains(s.value()))
        })
        .map(|(k, _)| k)
        .collect();
    let _ = SCRUB.set(holding);
    let mut list = Vec::new();
    for (name, secret) in credentials {
        let r = recipe(name).ok_or_else(|| format!("credentials: no recipe called {name:?}"))?;
        list.push(Binding {
            name: name.clone(),
            host: r.host.into(),
            header: r.header.into(),
            scheme: r.scheme.into(),
            placeholder: placeholder(secret),
            secret: secrets[secret].value().into(),
            refuse_headers: r.refuse.iter().map(|h| h.to_string()).collect(),
            policy: Policy {
                paths: strings(r.paths),
                refuse_fields: strings(r.refuse_fields),
                tool_types: strings(r.tool_types),
                source_types: strings(r.source_types),
            },
        });
    }
    Bindings::new(list, nested, per_minute)
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// What init sets up inside for machine.toml's [credentials].
pub fn guest_setup(credentials: &BTreeMap<String, String>) -> Vec<SetupItem> {
    let mut items = Vec::new();
    for (name, secret) in credentials {
        let Some(r) = recipe(name) else { continue };
        let url = format!("http://{GUEST_PROXY}/{name}");
        let fill = |v: &str| {
            v.replace("{url}", &url)
                .replace("{placeholder}", &placeholder(secret))
        };
        for (var, value) in r.env {
            items.push(SetupItem::Env {
                name: var.to_string(),
                value: fill(value),
            });
        }
        for (dir, file, content) in r.etc_files {
            items.push(SetupItem::EtcFile {
                dir: dir.to_string(),
                file: file.to_string(),
                content: content.as_bytes().to_vec(),
            });
        }
        for (file, content) in r.home_files {
            items.push(SetupItem::HomeFile {
                file: file.to_string(),
                content: content.as_bytes().to_vec(),
            });
        }
    }
    items
}

const TEMPLATE: &str = r#"# Secrets for Lazaret machines, one per line: NAME = "COMMAND".
# The command runs on this computer (with sh -c) when a machine that uses the secret starts,
# and what it prints is the secret. The secret never enters a machine: the machine gets
# lazaret-NAME-placeholder, and Lazaret puts the real value in on the way out.
# This file runs commands on your computer: Lazaret refuses it when others can read or write it.
#
# anthropic = "printenv LAZARET_ANTHROPIC_TOKEN"
# anthropic = "cat ~/.config/lazaret/anthropic-token"
# anthropic = "pass show anthropic/setup-token"
# anthropic = "echo sk-ant-oat01-..."
"#;

pub fn path() -> Result<PathBuf, String> {
    Ok(paths::config_dir()?.join("secrets.toml"))
}

/// What the guest is given instead of the secret called `name`.
pub fn placeholder(name: &str) -> String {
    format!("lazaret-{name}-placeholder")
}

/// A secret's value; never shown by `{:?}`.
pub struct Secret(String);

impl Secret {
    pub fn value(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Creates the folder (0700) and the file (0600, examples only) if missing.
pub fn ensure() -> Result<PathBuf, String> {
    let dir = paths::config_dir()?;
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", paths::tilde(parent)))?;
    }
    paths::private_dir(&dir)?;
    let path = path()?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut f) => f
            .write_all(TEMPLATE.as_bytes())
            .map_err(|e| format!("{}: {e}", paths::tilde(&path)))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", paths::tilde(&path))),
    }
    Ok(path)
}

/// Refuses the file when someone else owns it or could read or change it, or its folder.
pub fn check_private(path: &Path) -> Result<(), String> {
    let uid = rustix::process::getuid().as_raw();
    let shown = paths::tilde(path);
    let meta = fs::metadata(path).map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_file() || meta.uid() != uid {
        return Err(format!("{shown} must be a file you own"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{shown}: others can read or change it; run: chmod 600 {shown}"
        ));
    }
    if let Some(dir) = path.parent() {
        let shown = paths::tilde(dir);
        let meta = fs::metadata(dir).map_err(|e| format!("{shown}: {e}"))?;
        if meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "{shown} must be a folder you own that others can't change; run: chmod 700 {shown}"
            ));
        }
    }
    Ok(())
}

/// NAME = "COMMAND" lines.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>, String> {
    let table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut out = BTreeMap::new();
    for (name, value) in table {
        if !machine::valid_name(&name) {
            return Err(format!(
                "{name:?}: names are 1 to {} of A-Z a-z 0-9 _ -",
                machine::MAX_NAME
            ));
        }
        let Some(command) = value.as_str() else {
            return Err(format!(
                "{name}: write the command in quotes, like {name} = \"pass show {name}\""
            ));
        };
        if command.trim().is_empty() {
            return Err(format!("{name}: the command is empty"));
        }
        out.insert(name, command.to_string());
    }
    Ok(out)
}

/// Runs `command` and takes what it prints, without the final newline, as the secret.
pub fn fetch(name: &str, command: &str) -> Result<Secret, String> {
    // The terminal stays the command's own, so a password prompt (pass, gpg) works.
    let out = Command::new("/bin/sh")
        .args(["-c", command])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("secret {name}: sh: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "secret {name}: {command:?} failed ({})",
            out.status
        ));
    }
    let text = String::from_utf8(out.stdout)
        .map_err(|_| format!("secret {name}: {command:?} printed something that isn't text"))?;
    let value = text
        .strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(&text);
    if value.is_empty() {
        return Err(format!("secret {name}: {command:?} printed nothing"));
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "secret {name}: {command:?} printed spaces, more lines or control characters"
        ));
    }
    Ok(Secret(value.to_string()))
}

/// The secrets called `names`, each from its command.
pub fn load(names: &[String]) -> Result<BTreeMap<String, Secret>, String> {
    let path = path()?;
    let shown = paths::tilde(&path);
    if !path.exists() {
        return Err(format!(
            "{shown} doesn't exist; 'lazaret edit --secrets' creates it"
        ));
    }
    check_private(&path)?;
    let text = fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
    let commands = parse(&text).map_err(|e| format!("{shown}: {e}"))?;
    let mut out = BTreeMap::new();
    for name in names {
        let command = commands
            .get(name)
            .ok_or_else(|| format!("{shown} has no secret called {name}"))?;
        out.insert(name.clone(), fetch(name, command)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_guest_setup() {
        let creds = BTreeMap::from([("claude-code".to_string(), "anthropic".to_string())]);
        let items = guest_setup(&creds);
        let env = |name: &str| {
            items.iter().find_map(|i| match i {
                SetupItem::Env { name: n, value } if n == name => Some(value.clone()),
                _ => None,
            })
        };
        assert_eq!(
            env("ANTHROPIC_BASE_URL").as_deref(),
            Some("http://127.0.0.1:3128/claude-code")
        );
        assert_eq!(
            env("CLAUDE_CODE_OAUTH_TOKEN").as_deref(),
            Some("lazaret-anthropic-placeholder")
        );
        assert!(lazaret_proto::Frame::Setup(items).encode().is_ok());
        assert!(guest_setup(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn template_parses_to_nothing() {
        assert!(parse(TEMPLATE).unwrap().is_empty());
    }

    #[test]
    fn parsing() {
        let m = parse("anthropic = \"pass show a\"\nopen-ai = 'printenv X'\n").unwrap();
        assert_eq!(m["anthropic"], "pass show a");
        assert_eq!(m["open-ai"], "printenv X");
        assert!(parse("a = 1").unwrap_err().contains("in quotes"));
        assert!(parse("a = '  '").unwrap_err().contains("empty"));
        assert!(parse("\"a.b\" = 'x'").unwrap_err().contains("names are"));
        assert!(parse("[a]\nb = 'x'").is_err());
    }

    #[test]
    fn fetching() {
        assert_eq!(fetch("a", "echo abc123").unwrap().value(), "abc123");
        assert_eq!(fetch("a", "printf 'abc\\r\\n'").unwrap().value(), "abc");
        assert_eq!(fetch("a", "printf abc").unwrap().value(), "abc");
        assert!(fetch("a", "printf ''").unwrap_err().contains("nothing"));
        assert!(fetch("a", "echo").unwrap_err().contains("nothing"));
        assert!(fetch("a", "exit 3").unwrap_err().contains("failed"));
        assert!(
            fetch("a", "printf 'a\\nb\\n'")
                .unwrap_err()
                .contains("more lines")
        );
        assert!(fetch("a", "echo 'a b'").unwrap_err().contains("spaces"));
        assert_eq!(
            format!("{:?}", fetch("a", "echo abc").unwrap()),
            "Secret(..)"
        );
    }

    #[test]
    fn privacy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lazaret-secrets-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let f = dir.join("secrets.toml");
        fs::write(&f, "").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        check_private(&f).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(check_private(&f).unwrap_err().contains("chmod 600"));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(check_private(&f).unwrap_err().contains("chmod 700"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
