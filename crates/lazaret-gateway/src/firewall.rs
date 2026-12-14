//! firewall.toml: which domains the guest may reach, and questions about domains it doesn't list.
//!
//! A rule names one host exactly ("github.com"), or every name under one ("*.github.com", not
//! github.com itself). The most specific rule wins. Names with no rule follow `default`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a question waits for an answer.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(15);
/// A question with no answer denies the name for this long, as a line in the file.
const NO_ANSWER: u64 = 300;
const NO_ANSWER_NOTE: &str = "no answer";
/// More open questions than this are denied without asking.
const MAX_QUESTIONS: usize = 4;
const DEFAULT_HOURS: u64 = 12;
const MAX_HOURS: u64 = 24 * 366;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Default {
    Ask,
    Allow,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub allow: bool,
    /// Seconds since the epoch; the rule is ignored from then on.
    pub until: Option<u64>,
    /// An answer for this run: the line is removed when the machine stops or starts.
    pub run: bool,
}

#[derive(Debug)]
pub struct Rules {
    pub default: Default,
    /// Allow or deny every name not listed, until the machine stops.
    pub this_run: Option<bool>,
    pub hours: u64,
    pub hosts: BTreeMap<String, Rule>,
}

impl Rules {
    /// The rule for `host` that is in force at `now`, if any.
    pub fn rule_for(&self, host: &str, now: u64) -> Option<Rule> {
        let live = |k: &str| {
            self.hosts
                .get(k)
                .copied()
                .filter(|r| r.until.is_none_or(|u| now < u))
        };
        if let Some(r) = live(host) {
            return Some(r);
        }
        if host.contains(':') || host.parse::<Ipv4Addr>().is_ok() {
            return None;
        }
        host.match_indices('.')
            .find_map(|(i, _)| live(&format!("*{}", &host[i..])))
    }
}

/// Parses the text of firewall.toml.
pub fn parse(text: &str) -> Result<Rules, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let mut rules = Rules {
        default: Default::Ask,
        this_run: None,
        hours: DEFAULT_HOURS,
        hosts: BTreeMap::new(),
    };
    for (key, value) in &table {
        match key.as_str() {
            "default" => {
                rules.default = match value.as_str() {
                    Some("ask") => Default::Ask,
                    Some("allow") => Default::Allow,
                    Some("deny") => Default::Deny,
                    _ => return Err("default must be \"ask\", \"allow\" or \"deny\"".into()),
                }
            }
            "this-run" => {
                rules.this_run = match value.as_str() {
                    Some("allow") => Some(true),
                    Some("deny") => Some(false),
                    _ => return Err("this-run must be \"allow\" or \"deny\"".into()),
                }
            }
            "hours" => {
                rules.hours = value
                    .as_integer()
                    .and_then(|h| u64::try_from(h).ok())
                    .filter(|h| (1..=MAX_HOURS).contains(h))
                    .ok_or(format!("hours must be a number from 1 to {MAX_HOURS}"))?
            }
            "hosts" => {
                let hosts = value.as_table().ok_or("hosts must be a table: [hosts]")?;
                for (name, v) in hosts {
                    if v.is_table() {
                        return Err(format!(
                            "hosts: quote domains, like \"{name}.com\" = \"allow\""
                        ));
                    }
                    let rule = v.as_str().and_then(parse_rule).ok_or_else(|| {
                        format!(
                            "hosts: {name:?}: write \"allow\", \"deny\", or either with \
                             \"until 2026-12-31 18:00 UTC\" or \"this run\""
                        )
                    })?;
                    let key = host_key(name).ok_or_else(|| {
                        format!(
                            "hosts: {name:?} is not a domain, \"*.\" and a domain, \
                             or an IP address"
                        )
                    })?;
                    if rules.hosts.insert(key, rule).is_some() {
                        return Err(format!("hosts: {name:?} is listed twice"));
                    }
                }
            }
            other => return Err(format!("unknown setting {other:?}")),
        }
    }
    Ok(rules)
}

fn parse_rule(s: &str) -> Option<Rule> {
    let (word, run) = match s.strip_suffix(" this run") {
        Some(w) => (w, true),
        None => (s, false),
    };
    let (word, until) = match word.split_once(" until ") {
        Some((w, t)) if !run => (w, Some(parse_utc(t)?)),
        _ => (word, None),
    };
    let allow = match word {
        "allow" => true,
        "deny" => false,
        _ => return None,
    };
    Some(Rule { allow, until, run })
}

fn rule_text(rule: Rule) -> String {
    let word = if rule.allow { "allow" } else { "deny" };
    match rule.until {
        _ if rule.run => format!("{word} this run"),
        Some(t) => format!("{word} until {}", format_utc(t)),
        None => word.to_string(),
    }
}

/// A rule's name, normalized: a host name, "*." and a host name, or an IP address.
fn host_key(name: &str) -> Option<String> {
    let name = name.to_ascii_lowercase();
    if let Ok(ip) = name.parse::<Ipv6Addr>() {
        return Some(ip.to_string());
    }
    let (wild, rest) = match name.strip_prefix("*.") {
        Some(rest) => (true, rest),
        None => (false, name.as_str()),
    };
    if rest.parse::<Ipv4Addr>().is_ok() {
        return (!wild).then_some(name);
    }
    crate::http::valid_name(rest).then_some(name)
}

/// Seconds since the epoch, now.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// "2026-12-14 04:00 UTC" for a time in seconds since the epoch.
pub fn format_utc(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let (y, m, d) = civil_from_days(days);
    let minutes = secs % 86400 / 60;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        minutes / 60,
        minutes % 60
    )
}

/// The reverse of format_utc.
pub fn parse_utc(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix(" UTC")?;
    let (date, time) = s.split_once(' ')?;
    let num = |t: &str, len: usize| {
        (t.len() == len && t.bytes().all(|b| b.is_ascii_digit()))
            .then(|| t.parse::<u32>().ok())
            .flatten()
    };
    let mut ymd = date.split('-');
    let (y, m, d) = (
        num(ymd.next()?, 4)?,
        num(ymd.next()?, 2)?,
        num(ymd.next()?, 2)?,
    );
    let (hh, mm) = time.split_once(':')?;
    let (hh, mm) = (num(hh, 2)?, num(mm, 2)?);
    if ymd.next().is_some() || !(1970..=9999).contains(&y) || hh > 23 || mm > 59 {
        return None;
    }
    let days = days_from_civil(y as i64, m, d)?;
    Some(days as u64 * 86400 + u64::from(hh * 3600 + mm * 60))
}

// Howard Hinnant's civil calendar algorithms (proleptic Gregorian, days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    let month_days = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let max = if m == 2 && leap {
        29
    } else {
        *month_days.get(m as usize - 1)?
    };
    if !(1..=12).contains(&m) || d == 0 || d > max {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// The file's text with `host` set to `rule`, as one line in [hosts]; rules that ran out
/// before `now` are removed. Other lines and comments stay as they are.
pub fn set_in_text(
    text: &str,
    host: &str,
    rule: Rule,
    note: Option<&str>,
    now: u64,
) -> Result<String, String> {
    let note = note.map(|n| format!("  # {n}")).unwrap_or_default();
    let line = format!("\"{host}\" = \"{}\"{note}\n", rule_text(rule));
    let mut out: Vec<String> = Vec::new();
    let mut in_hosts = false;
    let mut hosts_end: Option<usize> = None; // index after the last non-blank line of [hosts]
    let mut replaced = false;
    for l in text.split_inclusive('\n') {
        let t = l.trim();
        if t.starts_with('[') {
            in_hosts = t.starts_with("[hosts]");
            out.push(l.to_string());
            if in_hosts {
                hosts_end = Some(out.len());
            }
            continue;
        }
        if in_hosts && let Some((key, value)) = one_entry(l) {
            if key == host {
                if !replaced {
                    out.push(line.clone());
                    replaced = true;
                }
                hosts_end = Some(out.len());
                continue;
            }
            if parse_rule(&value).is_some_and(|r| r.until.is_some_and(|u| u <= now)) {
                continue;
            }
        }
        out.push(l.to_string());
        if in_hosts && !t.is_empty() {
            hosts_end = Some(out.len());
        }
    }
    if !replaced {
        match hosts_end {
            Some(i) => out.insert(i, line),
            None => {
                if out.last().is_some_and(|l| !l.ends_with('\n')) {
                    out.push("\n".into());
                }
                out.push(format!("\n[hosts]\n{line}"));
            }
        }
    }
    let new = out.concat();
    let rules = parse(&new).map_err(|e| format!("the result would not parse ({e})"))?;
    if rules.hosts.get(host) != Some(&rule) {
        return Err("could not place the rule; add it by hand".into());
    }
    Ok(new)
}

/// The file's text without its "this run" lines and `this-run`, or None if it has none.
pub fn without_run(text: &str) -> Option<String> {
    strip_run(text, true)
}

/// Removes `this-run` (or this_run, its old name), and with `hosts` the "this run" lines too.
fn strip_run(text: &str, hosts: bool) -> Option<String> {
    let mut in_hosts = false;
    let mut top = true;
    let mut removed = false;
    let mut out = String::new();
    for l in text.split_inclusive('\n') {
        let t = l.trim();
        if t.starts_with('[') {
            in_hosts = t.starts_with("[hosts]");
            top = false;
        } else if top && entry(l).is_some_and(|(k, _)| k == "this-run" || k == "this_run") {
            removed = true;
            continue;
        } else if hosts
            && in_hosts
            && let Some((_, value)) = one_entry(l)
            && parse_rule(&value).is_some_and(|r| r.run)
        {
            removed = true;
            continue;
        }
        out.push_str(l);
    }
    removed.then_some(out)
}

/// The file's text with `this-run` set, on the line after `default` (or first).
pub fn set_this_run(text: &str, allow: bool) -> Result<String, String> {
    let word = if allow { "allow" } else { "deny" };
    let line =
        format!("this-run = \"{word}\"  # every domain not listed, until the machine stops\n");
    let base = strip_run(text, false).unwrap_or_else(|| text.to_string());
    let mut out = String::new();
    let mut top = true;
    let mut placed = false;
    for l in base.split_inclusive('\n') {
        top &= !l.trim().starts_with('[');
        out.push_str(l);
        if top && !placed && entry(l).is_some_and(|(k, _)| k == "default") {
            if !l.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&line);
            placed = true;
        }
    }
    let new = if placed { out } else { format!("{line}{base}") };
    let rules = parse(&new).map_err(|e| format!("the result would not parse ({e})"))?;
    if rules.this_run != Some(allow) {
        return Err("could not place this-run; add it by hand".into());
    }
    Ok(new)
}

/// A line holding one `key = "value"` entry.
fn entry(line: &str) -> Option<(String, String)> {
    let table: toml::Table = line.parse().ok()?;
    let (k, v) = table.iter().next().filter(|_| table.len() == 1)?;
    Some((k.clone(), v.as_str()?.to_string()))
}

/// A line holding one `"name" = "value"` entry, with the name normalized.
fn one_entry(line: &str) -> Option<(String, String)> {
    let (k, v) = entry(line)?;
    Some((host_key(&k)?, v))
}

/// The text a new firewall.toml starts with.
pub fn template(default: Default) -> String {
    let default = match default {
        Default::Ask => "ask",
        Default::Allow => "allow",
        Default::Deny => "deny",
    };
    format!(
        r#"# Which domains the guest may reach. Changes apply to new connections at once, also while
# the machine runs. Local and private addresses are always refused.

# Domains with no rule: "ask" (in the 'lazaret start' terminal or a window), "allow" or "deny".
default = "{default}"
# How long a 12-hour answer lasts ("a" or "d" when asked).
hours = 12

# "github.com" is that domain only; "*.github.com" is every domain under it, not github.com
# itself. The most specific rule wins. Values: "allow", "deny", or either with
# "until 2026-12-31 18:00 UTC" or "this run" (removed when the machine stops). Answers to
# questions are added here; a question with no answer adds a deny for 5 minutes, marked
# with # no answer: change it to decide the domain for good. The question window can also
# add a this-run line after default: it allows or denies every domain not listed, until
# the machine stops.
[hosts]
# Debian packages (apt):
# "deb.debian.org" = "allow"
# "security.debian.org" = "allow"
# Rust (rustup, cargo):
# "static.rust-lang.org" = "allow"
# "index.crates.io" = "allow"
# "static.crates.io" = "allow"
# Python (pip):
# "pypi.org" = "allow"
# "files.pythonhosted.org" = "allow"
# Node (npm):
# "registry.npmjs.org" = "allow"
# GitHub, downloads:
# "github.com" = "allow"
# "codeload.github.com" = "allow"
# "objects.githubusercontent.com" = "allow"
# Claude Code:
# "api.anthropic.com" = "allow"
"#
    )
}

/// What the gateway does with one connection.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    Run,
    Hours,
    Always,
}

/// An answer to a question: allow or deny, and for how long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub allow: bool,
    pub span: Span,
    /// The same for every name not listed, until the machine stops (Span::Run only).
    pub all: bool,
}

impl Answer {
    /// The answer for a key in the 'lazaret start' terminal.
    pub fn from_key(key: u8) -> Option<Answer> {
        let (allow, span) = match key {
            b'a' => (true, Span::Hours),
            b'A' => (true, Span::Always),
            b'r' => (true, Span::Run),
            b'd' => (false, Span::Hours),
            b'D' => (false, Span::Always),
            b'R' => (false, Span::Run),
            _ => return None,
        };
        Some(Answer {
            allow,
            span,
            all: false,
        })
    }
}

/// The rules of one running machine, reread when firewall.toml changes, and its questions.
pub struct Firewall {
    path: PathBuf,
    /// Is anyone there to answer questions?
    interactive: bool,
    timeout: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    rules: Rules,
    /// The file's modification time and size when last read.
    seen: Option<(SystemTime, u64)>,
    /// Answers for this run that could not be written to the file.
    run: HashMap<String, bool>,
    /// Open questions, oldest first, with when each was shown: only the first one is.
    questions: Vec<(String, Option<Instant>)>,
}

impl Firewall {
    /// Reads `path`, first removing "this run" lines a run left; fails if it is missing or
    /// broken.
    pub fn open(path: PathBuf, interactive: bool) -> Result<Firewall, String> {
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        // Parsed without the run lines (an old this_run included); a broken file is not written.
        let clean = without_run(&text);
        let rules = parse(clean.as_deref().unwrap_or(&text))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some(new) = &clean {
            replace(&path, new).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let seen = stamp(&path);
        Ok(Firewall {
            path,
            interactive,
            timeout: ASK_TIMEOUT,
            state: Mutex::new(State {
                rules,
                seen,
                run: HashMap::new(),
                questions: Vec::new(),
            }),
            changed: Condvar::new(),
        })
    }

    /// Decides a connection to `host`; may wait for an answer up to ASK_TIMEOUT.
    pub fn check(&self, host: &str) -> Verdict {
        let mut st = self.lock();
        self.reload(&mut st);
        if let Some(v) = self.settle(&mut st, host) {
            return v;
        }
        if !self.interactive {
            return Verdict::Deny("not in firewall.toml, and no terminal to ask in".into());
        }
        if !st.questions.iter().any(|q| q.0 == host) {
            if st.questions.len() >= MAX_QUESTIONS {
                return Verdict::Deny("too many open questions".into());
            }
            st.questions.push((host.to_string(), None));
            self.next_question(&mut st);
        }
        // The time to answer starts when the question is shown, not while it waits its turn.
        loop {
            let left = match st.questions.iter().find(|q| q.0 == host) {
                Some((_, Some(shown))) => self.timeout.saturating_sub(shown.elapsed()),
                Some((_, None)) => Duration::from_secs(1),
                None => Duration::ZERO,
            };
            if left.is_zero() {
                break;
            }
            st = self
                .changed
                .wait_timeout(st, left.min(Duration::from_secs(1)))
                .map_or_else(|e| e.into_inner().0, |r| r.0);
            self.reload(&mut st);
            if let Some(v) = self.settle(&mut st, host) {
                self.drop_question(&mut st, host);
                return v;
            }
        }
        // The first waiter to time out writes the deny; the others find it done.
        if st.questions.iter().any(|q| q.0 == host) {
            self.drop_question(&mut st, host);
            let rule = Rule {
                allow: false,
                until: Some((now() + NO_ANSWER).div_ceil(60) * 60),
                run: false,
            };
            st.rules.hosts.insert(host.to_string(), rule);
            match self.write_rule(host, rule, Some(NO_ANSWER_NOTE)) {
                Ok(()) => st.seen = stamp(&self.path),
                Err(e) => {
                    st.run.insert(host.to_string(), false);
                    crate::log(&format!("{host}: denied for this run; firewall.toml: {e}"));
                }
            }
            self.changed.notify_all();
        }
        Verdict::Deny(format!(
            "no answer within {}s; denied for {} minutes (a line in firewall.toml)",
            self.timeout.as_secs(),
            NO_ANSWER / 60
        ))
    }

    /// How long a 12-hour answer lasts.
    pub fn hours(&self) -> u64 {
        self.lock().rules.hours
    }

    /// Open questions, oldest first.
    pub fn questions(&self) -> Vec<String> {
        let mut st = self.lock();
        self.reload(&mut st);
        let open: Vec<String> = st
            .questions
            .iter()
            .filter(|q| decided(&st, &q.0).is_none())
            .map(|q| q.0.clone())
            .collect();
        st.questions.retain(|q| open.contains(&q.0));
        self.next_question(&mut st);
        open
    }

    /// Records an answer; returns how it was kept, for the terminal.
    pub fn answer(&self, host: &str, answer: Answer) -> String {
        let mut st = self.lock();
        let word = if answer.allow { "allowed" } else { "denied" };
        let rule = Rule {
            allow: answer.allow,
            // Whole minutes, as the file shows them.
            until: (answer.span == Span::Hours).then(|| (now() + st.rules.hours * 3600) / 60 * 60),
            run: answer.span == Span::Run,
        };
        st.rules.hosts.insert(host.to_string(), rule);
        let how = match (answer.span, rule.until) {
            (Span::Run, _) => "for this run".to_string(),
            (_, Some(t)) => format!("until {}", format_utc(t)),
            _ => "always".into(),
        };
        let kept = match self.write_rule(host, rule, None) {
            Ok(()) if answer.all && answer.span == Span::Run => {
                st.rules.this_run = Some(answer.allow);
                let every = if answer.allow { "allowed" } else { "denied" };
                match self.write_this_run(answer.allow) {
                    Ok(()) => {
                        st.seen = stamp(&self.path);
                        format!(
                            "{word} {host}, and every domain not listed is {every} until the \
                             machine stops (this-run in firewall.toml; delete it to end this)"
                        )
                    }
                    Err(e) => {
                        st.rules.this_run = None;
                        st.seen = stamp(&self.path);
                        format!("{word} {host} {how} (firewall.toml); this_run: {e}")
                    }
                }
            }
            Ok(()) => {
                st.seen = stamp(&self.path);
                format!("{word} {host} {how} (firewall.toml)")
            }
            Err(e) => {
                // Still holds for this run, even if the file is reread.
                st.run.insert(host.to_string(), answer.allow);
                format!("{word} {host} for this run only; firewall.toml: {e}")
            }
        };
        self.drop_question(&mut st, host);
        kept
    }

    fn drop_question(&self, st: &mut State, host: &str) {
        st.questions.retain(|q| q.0 != host);
        self.next_question(st);
    }

    /// Starts the first question's time, if it hasn't started.
    fn next_question(&self, st: &mut State) {
        if let Some(q) = st.questions.first_mut()
            && q.1.is_none()
        {
            q.1 = Some(Instant::now());
        }
        self.changed.notify_all();
    }

    /// Removes the "this run" lines, for when the machine stops.
    pub fn end_run(&self) {
        let mut st = self.lock();
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        if let Some(new) = without_run(&text) {
            match replace(&self.path, &new) {
                Ok(()) => st.seen = None,
                Err(e) => crate::log(&format!("firewall.toml: {e}; the next start cleans it")),
            }
        }
    }

    fn write_this_run(&self, allow: bool) -> Result<(), String> {
        let text = fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        replace(&self.path, &set_this_run(&text, allow)?)
    }

    /// Like decided(), and a name settled by `this-run` gets its own "this run" line.
    fn settle(&self, st: &mut State, host: &str) -> Option<Verdict> {
        let verdict = decided(st, host)?;
        if st.rules.rule_for(host, now()).is_none()
            && !st.run.contains_key(host)
            && let Some(allow) = st.rules.this_run
        {
            let rule = Rule {
                allow,
                until: None,
                run: true,
            };
            st.rules.hosts.insert(host.to_string(), rule);
            if self.write_rule(host, rule, None).is_ok() {
                st.seen = stamp(&self.path);
            }
        }
        Some(verdict)
    }

    fn write_rule(&self, host: &str, rule: Rule, note: Option<&str>) -> Result<(), String> {
        let text = fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        replace(&self.path, &set_in_text(&text, host, rule, note, now())?)
    }

    /// Rereads the file if it changed; a broken file keeps the rules in force.
    fn reload(&self, st: &mut State) {
        let seen = stamp(&self.path);
        if seen == st.seen {
            return;
        }
        st.seen = seen;
        let parsed = fs::read_to_string(&self.path)
            .map_err(|e| e.to_string())
            .and_then(|t| parse(&t));
        match parsed {
            Ok(rules) => {
                st.rules = rules;
                crate::log("firewall.toml changed; new rules in force");
            }
            Err(e) => crate::log(&format!(
                "firewall.toml: {}; the previous rules stay in force",
                one_line(&e)
            )),
        }
        self.changed.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Writes a file through a temporary one, so readers never see half of it.
fn replace(path: &std::path::Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("toml.new");
    fs::write(&tmp, text)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| e.to_string())
}

/// The verdict for `host` from the rules, unwritten answers, or `default`; None means ask.
fn decided(st: &State, host: &str) -> Option<Verdict> {
    let deny = |why: &str| Some(Verdict::Deny(why.to_string()));
    if let Some(rule) = st.rules.rule_for(host, now()) {
        return match (rule.allow, rule.run) {
            (true, _) => Some(Verdict::Allow),
            (false, true) => deny("denied for this run (firewall.toml)"),
            (false, false) => deny("denied in firewall.toml"),
        };
    }
    match st.run.get(host) {
        Some(true) => return Some(Verdict::Allow),
        Some(false) => return deny("denied for this run"),
        None => {}
    }
    match st.rules.this_run {
        Some(true) => return Some(Verdict::Allow),
        Some(false) => return deny("denied for this run (this-run in firewall.toml)"),
        None => {}
    }
    match st.rules.default {
        Default::Allow => Some(Verdict::Allow),
        Default::Deny => deny("not in firewall.toml (default deny)"),
        Default::Ask => None,
    }
}

/// A TOML error's first and last lines ("... at line 3, column 9: expected ..."), for logs.
pub fn one_line(e: &str) -> String {
    let mut lines = e.lines().map(str::trim).filter(|l| !l.is_empty());
    match (lines.next(), lines.next_back()) {
        (Some(first), Some(last)) => format!("{first}: {last}"),
        (Some(first), None) => first.to_string(),
        _ => String::new(),
    }
}

fn stamp(path: &std::path::Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn rules(hosts: &str) -> Rules {
        parse(&format!("[hosts]\n{hosts}")).unwrap()
    }

    #[test]
    fn exact_names_and_wildcards() {
        let r = rules(
            r#""github.com" = "allow"
               "*.github.com" = "allow"
               "*.gist.github.com" = "deny"
               "gist.github.com" = "deny"
               "*.example.org" = "deny"
               "1.2.3.4" = "allow"
               "2001:DB8::1" = "allow""#,
        );
        let allow = |h: &str| r.rule_for(h, 0).map(|r| r.allow);
        assert_eq!(allow("github.com"), Some(true));
        assert_eq!(allow("api.github.com"), Some(true));
        assert_eq!(allow("a.b.github.com"), Some(true));
        assert_eq!(allow("gist.github.com"), Some(false));
        assert_eq!(allow("x.gist.github.com"), Some(false));
        assert_eq!(allow("evilgithub.com"), None);
        assert_eq!(allow("github.com.evil.net"), None);
        assert_eq!(allow("example.org"), None);
        assert_eq!(allow("www.example.org"), Some(false));
        assert_eq!(allow("1.2.3.4"), Some(true));
        assert_eq!(allow("2001:db8::1"), Some(true));
        assert_eq!(allow("5.2.3.4"), None);
    }

    #[test]
    fn timed_rules_run_out() {
        let r = rules(r#""a.com" = "allow until 2026-12-14 04:00 UTC""#);
        let t = parse_utc("2026-12-14 04:00 UTC").unwrap();
        assert_eq!(r.rule_for("a.com", t - 1).map(|r| r.allow), Some(true));
        assert_eq!(r.rule_for("a.com", t), None);
    }

    #[test]
    fn settings_and_mistakes() {
        let r = parse("default = \"deny\"\nhours = 2\n").unwrap();
        assert_eq!((r.default, r.hours), (Default::Deny, 2));
        assert_eq!(parse("").unwrap().default, Default::Ask);
        for bad in [
            "default = \"maybe\"",
            "hours = 0",
            "colour = 1",
            "[hosts]\ngithub.com = \"allow\"",
            "[hosts]\n\"github.com\" = \"yes\"",
            "[hosts]\n\"*\" = \"allow\"",
            "[hosts]\n\"a.*.com\" = \"allow\"",
            "[hosts]\n\"*.1.2.3.4\" = \"allow\"",
            "[hosts]\n\"bücher.de\" = \"allow\"",
            "[hosts]\n\"A.com\" = \"allow\"\n\"a.com\" = \"deny\"",
            "[hosts]\n\"a.com\" = \"allow until tomorrow\"",
            "[hosts]\n\"a.com\" = \"allow until 2026-02-30 04:00 UTC\"",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn utc_text() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc(951_782_400), "2000-02-29 00:00 UTC");
        for t in [
            0,
            951_782_400,
            1_765_684_800,
            4_102_444_799,
            1_234_567_890 - 30,
        ] {
            let back = parse_utc(&format_utc(t)).unwrap();
            assert_eq!(back, t - t % 60);
        }
        for bad in [
            "2026-12-14 04:00",
            "2026-13-01 00:00 UTC",
            "2026-12-14 24:00 UTC",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn answers_are_written_as_lines() {
        let text = template(Default::Ask);
        let allow = Rule {
            allow: true,
            until: None,
            run: false,
        };
        let new = set_in_text(&text, "deb.debian.org", allow, None, 0).unwrap();
        assert!(new.starts_with(&text));
        assert!(new.ends_with("\"deb.debian.org\" = \"allow\"\n"));
        // Replaced in place, not added twice.
        let deny = Rule {
            allow: false,
            until: Some(100 * 86400),
            run: false,
        };
        let again = set_in_text(&new, "deb.debian.org", deny, None, 0).unwrap();
        assert!(again.ends_with("\"deb.debian.org\" = \"deny until 1970-04-11 00:00 UTC\"\n"));
        assert_eq!(again.matches("\n\"deb.debian.org\" =").count(), 1);
        // Rules that ran out go; other sections and comments stay.
        let text = "default = \"ask\"\n[hosts]\n\"old.com\" = \"allow until 1970-01-02 00:00 UTC\"\n# note\n\"keep.com\" = \"deny\"\n";
        let new = set_in_text(text, "new.com", allow, None, 2 * 86400).unwrap();
        assert_eq!(
            new,
            "default = \"ask\"\n[hosts]\n# note\n\"keep.com\" = \"deny\"\n\"new.com\" = \"allow\"\n"
        );
        // No [hosts] yet.
        let new = set_in_text("default = \"ask\"", "a.com", allow, None, 0).unwrap();
        assert_eq!(new, "default = \"ask\"\n\n[hosts]\n\"a.com\" = \"allow\"\n");
        // A note goes after the value, and the line is still found again.
        let noted = set_in_text("[hosts]\n", "a.com", deny, Some("no answer"), 0).unwrap();
        assert_eq!(
            noted,
            "[hosts]\n\"a.com\" = \"deny until 1970-04-11 00:00 UTC\"  # no answer\n"
        );
        let new = set_in_text(&noted, "a.com", allow, None, 0).unwrap();
        assert_eq!(new, "[hosts]\n\"a.com\" = \"allow\"\n");
        // An inline table can't take a line.
        assert!(set_in_text("hosts = {}\n", "a.com", allow, None, 0).is_err());
    }

    fn scratch(text: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lazaret-fw-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("firewall.toml");
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn defaults_and_nobody_to_ask() {
        let p = scratch("default = \"allow\"\n[hosts]\n\"bad.com\" = \"deny\"\n");
        let fw = Firewall::open(p.clone(), false).unwrap();
        assert_eq!(fw.check("a.com"), Verdict::Allow);
        assert!(matches!(fw.check("bad.com"), Verdict::Deny(_)));
        // Edits apply at once; the size changes, so even the same mtime is seen.
        fs::write(&p, "default = \"ask\"\n").unwrap();
        assert!(matches!(fw.check("a.com"), Verdict::Deny(w) if w.contains("no terminal")));
        // A broken file keeps the rules in force.
        fs::write(&p, "default = \"allow\" oops\n").unwrap();
        assert!(matches!(fw.check("a.com"), Verdict::Deny(_)));
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn questions_and_answers() {
        let p = scratch(&template(Default::Ask));
        let fw = Arc::new(Firewall::open(p.clone(), true).unwrap());
        // Two connections to one name: one question, one answer for both.
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let fw = Arc::clone(&fw);
                std::thread::spawn(move || fw.check("deb.debian.org"))
            })
            .collect();
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fw.questions(), ["deb.debian.org"]);
        let said = fw.answer("deb.debian.org", Answer::from_key(b'A').unwrap());
        assert_eq!(said, "allowed deb.debian.org always (firewall.toml)");
        for w in waiters {
            assert_eq!(w.join().unwrap(), Verdict::Allow);
        }
        assert!(fw.questions().is_empty());
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.ends_with("\"deb.debian.org\" = \"allow\"\n"));

        // For this run: a line too, removed when the run ends.
        let fw2 = Arc::clone(&fw);
        let w = std::thread::spawn(move || fw2.check("x.com"));
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let said = fw.answer("x.com", Answer::from_key(b'R').unwrap());
        assert_eq!(said, "denied x.com for this run (firewall.toml)");
        assert!(matches!(w.join().unwrap(), Verdict::Deny(_)));
        assert!(matches!(fw.check("x.com"), Verdict::Deny(w) if w.contains("this run")));
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            format!("{text}\"x.com\" = \"deny this run\"\n")
        );
        fw.end_run();
        assert_eq!(fs::read_to_string(&p).unwrap(), text);
        // Gone from the rules too: asked again.
        let fw2 = Arc::clone(&fw);
        let w = std::thread::spawn(move || fw2.check("x.com"));
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        fw.answer("x.com", Answer::from_key(b'r').unwrap());
        assert_eq!(w.join().unwrap(), Verdict::Allow);
        assert!(
            fs::read_to_string(&p)
                .unwrap()
                .contains("\"x.com\" = \"allow this run\"")
        );

        // For 12 hours: written with its end time.
        let fw2 = Arc::clone(&fw);
        let w = std::thread::spawn(move || fw2.check("z.com"));
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let said = fw.answer("z.com", Answer::from_key(b'd').unwrap());
        assert!(said.starts_with("denied z.com until "), "{said}");
        assert!(said.ends_with(" UTC (firewall.toml)"), "{said}");
        assert!(matches!(w.join().unwrap(), Verdict::Deny(_)));
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"z.com\" = \"deny until "));

        // An edit to the file answers too.
        let fw2 = Arc::clone(&fw);
        let w = std::thread::spawn(move || fw2.check("y.com"));
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::write(&p, format!("{text}\"y.com\" = \"allow\"\n")).unwrap();
        assert_eq!(w.join().unwrap(), Verdict::Allow);
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn run_lines_go_at_the_next_start() {
        let text = "default = \"ask\"\n[hosts]\n\"a.com\" = \"allow this run\"\n\"b.com\" = \"deny\"\n\"c.com\" = \"deny this run\"  # x\n";
        let r = parse(text).unwrap();
        assert!(r.hosts["a.com"].run && r.hosts["a.com"].allow);
        assert!(r.hosts["c.com"].run && !r.hosts["c.com"].allow);
        assert!(
            parse("[hosts]\n\"a.com\" = \"allow this run until 2026-12-31 18:00 UTC\"").is_err()
        );
        assert!(
            parse("[hosts]\n\"a.com\" = \"allow until 2026-12-31 18:00 UTC this run\"").is_err()
        );
        // An old spelling, left by a crash before the rename, goes too.
        let old = "default = \"ask\"\nthis_run = \"allow\"\n[hosts]\n";
        let p = scratch(old);
        Firewall::open(p.clone(), false).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "default = \"ask\"\n[hosts]\n"
        );
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
        // Left by a run that never cleaned up: the next one does.
        let p = scratch(text);
        let fw = Firewall::open(p.clone(), false).unwrap();
        let clean = "default = \"ask\"\n[hosts]\n\"b.com\" = \"deny\"\n";
        assert_eq!(fs::read_to_string(&p).unwrap(), clean);
        assert!(matches!(fw.check("a.com"), Verdict::Deny(w) if w.contains("no terminal")));
        assert_eq!(without_run(clean), None);
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn this_run_setting() {
        let text = template(Default::Ask);
        let new = set_this_run(&text, true).unwrap();
        assert!(new.contains(
            "default = \"ask\"\nthis-run = \"allow\"  # every domain not listed, until the machine stops\n"
        ));
        // Set again: replaced, not added twice.
        let again = set_this_run(&new, false).unwrap();
        assert_eq!(again.matches("this-run =").count(), 1);
        assert_eq!(parse(&again).unwrap().this_run, Some(false));
        // Host lines stay; cleanup takes both.
        let with_line = format!("{again}\"a.com\" = \"allow this run\"\n");
        assert_eq!(
            set_this_run(&with_line, true)
                .unwrap()
                .matches("allow this run")
                .count(),
            1
        );
        assert_eq!(without_run(&with_line).unwrap(), text);
        // No default line: it goes first.
        assert_eq!(
            set_this_run("[hosts]\n", true).unwrap(),
            "this-run = \"allow\"  # every domain not listed, until the machine stops\n[hosts]\n"
        );
        assert!(parse("this-run = \"maybe\"").is_err());
    }

    #[test]
    fn one_answer_for_every_new_name() {
        let p = scratch(&template(Default::Ask));
        let fw = Arc::new(Firewall::open(p.clone(), true).unwrap());
        let waiters: Vec<_> = ["first.com", "second.com"]
            .into_iter()
            .map(|h| {
                let fw = Arc::clone(&fw);
                std::thread::spawn(move || fw.check(h))
            })
            .collect();
        while fw.questions().len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let first = fw.questions()[0].clone();
        let all = Answer {
            all: true,
            ..Answer::from_key(b'r').unwrap()
        };
        let said = fw.answer(&first, all);
        assert!(
            said.contains("every domain not listed is allowed"),
            "{said}"
        );
        // The waiting question is settled too, and new names are not asked.
        for w in waiters {
            assert_eq!(w.join().unwrap(), Verdict::Allow);
        }
        assert_eq!(fw.check("third.com"), Verdict::Allow);
        assert!(fw.questions().is_empty());
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("this-run = \"allow\""));
        for h in ["first.com", "second.com", "third.com"] {
            assert!(
                text.contains(&format!("\"{h}\" = \"allow this run\"")),
                "{h}"
            );
        }
        // Your own lines still win.
        fs::write(&p, format!("{text}\"bad.com\" = \"deny\"\n")).unwrap();
        assert!(matches!(fw.check("bad.com"), Verdict::Deny(_)));
        // The end of the run takes it all away.
        fw.end_run();
        let text = fs::read_to_string(&p).unwrap();
        assert!(!text.contains("this-run =") && !text.contains("allow this run\""));
        let fw2 = Arc::clone(&fw);
        let w = std::thread::spawn(move || fw2.check("fourth.com"));
        while fw.questions().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        fw.answer("fourth.com", Answer::from_key(b'R').unwrap());
        assert!(matches!(w.join().unwrap(), Verdict::Deny(_)));
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn no_answer_is_a_line_in_the_file() {
        let p = scratch(&template(Default::Ask));
        let mut fw = Firewall::open(p.clone(), true).unwrap();
        fw.timeout = Duration::from_millis(300);
        let before = now();
        assert!(matches!(fw.check("late.com"), Verdict::Deny(w) if w.contains("no answer")));
        let text = fs::read_to_string(&p).unwrap();
        let line = text.lines().last().unwrap();
        assert!(line.starts_with("\"late.com\" = \"deny until "), "{line}");
        assert!(line.ends_with(" UTC\"  # no answer"), "{line}");
        let until = parse(&text).unwrap().hosts["late.com"].until.unwrap();
        assert!(until >= before + NO_ANSWER && until <= before + NO_ANSWER + 60);
        // Not asked again; the file decides.
        assert!(matches!(fw.check("late.com"), Verdict::Deny(w) if w.contains("firewall.toml")));
        assert!(fw.questions().is_empty());
        // Changing the line is the answer.
        fs::write(&p, text.replace(line, "\"late.com\" = \"allow\"")).unwrap();
        assert_eq!(fw.check("late.com"), Verdict::Allow);
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn time_to_answer_starts_when_shown() {
        let p = scratch(&template(Default::Ask));
        let mut fw = Firewall::open(p.clone(), true).unwrap();
        fw.timeout = Duration::from_millis(400);
        let fw = Arc::new(fw);
        let start = Instant::now();
        let waiters: Vec<_> = ["first.com", "second.com"]
            .into_iter()
            .map(|h| {
                let fw = Arc::clone(&fw);
                std::thread::spawn(move || (fw.check(h), start.elapsed()))
            })
            .collect();
        let times: Vec<Duration> = waiters
            .into_iter()
            .map(|w| {
                let (v, t) = w.join().unwrap();
                assert!(matches!(v, Verdict::Deny(_)));
                t
            })
            .collect();
        // One after the other, each with its full time.
        let (first, last) = (times.iter().min().unwrap(), times.iter().max().unwrap());
        assert!(*first >= Duration::from_millis(400), "{times:?}");
        assert!(*last >= Duration::from_millis(800), "{times:?}");
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn too_many_questions() {
        let p = scratch("");
        let fw = Arc::new(Firewall::open(p.clone(), true).unwrap());
        let waiters: Vec<_> = (0..MAX_QUESTIONS)
            .map(|i| {
                let fw = Arc::clone(&fw);
                std::thread::spawn(move || fw.check(&format!("n{i}.com")))
            })
            .collect();
        while fw.questions().len() < MAX_QUESTIONS {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(fw.check("more.com"), Verdict::Deny(w) if w.contains("too many")));
        for (i, w) in waiters.into_iter().enumerate() {
            fw.answer(&format!("n{i}.com"), Answer::from_key(b'r').unwrap());
            assert_eq!(w.join().unwrap(), Verdict::Allow);
        }
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }
}
