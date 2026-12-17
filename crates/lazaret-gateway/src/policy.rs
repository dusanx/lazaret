//! What a credential endpoint lets through: which requests, and what their JSON bodies may
//! ask the service to do. A service that fetches URLs on its own (web fetch, MCP servers,
//! URL image sources) would carry data past the firewall without the gateway seeing the
//! domain, so where a body can ask for that (tools, content sources) only known types pass.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

#[derive(Default)]
pub struct Policy {
    /// "METHOD /path" (before any '?'), a trailing '*' matching any rest; empty allows all.
    pub paths: Vec<String>,
    /// Top-level body fields refused.
    pub refuse_fields: Vec<String>,
    /// If not empty, the only "type"s a tool in "tools" may have ("custom" also stands for
    /// none); a trailing '*' matches any rest.
    pub tool_types: Vec<String>,
    /// If not empty, the only "type"s the "source" of a message's content block may have.
    pub source_types: Vec<String>,
}

fn matches(pattern: &str, s: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => s.starts_with(prefix),
        None => s == pattern,
    }
}

/// A path the server can't read differently than we do: '/'-separated names of letters,
/// digits, '-', '_', '.' and '~', with no empty, "." or ".." names and no '%' escapes.
fn plain_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    rest.is_empty()
        || rest.split('/').all(|name| {
            !name.is_empty()
                && name != "."
                && name != ".."
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c))
        })
}

impl Policy {
    pub fn allows(&self, method: &str, target: &str) -> bool {
        let path = target.split('?').next().unwrap_or_default();
        if !plain_path(path) {
            return false;
        }
        let request = format!("{method} {path}");
        self.paths.is_empty() || self.paths.iter().any(|p| matches(p, &request))
    }

    fn reads_bodies(&self) -> bool {
        !self.refuse_fields.is_empty()
            || !self.tool_types.is_empty()
            || !self.source_types.is_empty()
    }

    /// Why the body is refused, if it is.
    pub fn check_body(&self, body: &[u8]) -> Option<String> {
        if body.is_empty() || !self.reads_bodies() {
            return None;
        }
        let value = match serde_json::from_slice::<Strict>(body) {
            Ok(Strict(v)) => v,
            Err(e) => return Some(format!("the body isn't JSON this gateway can check ({e})")),
        };
        let Value::Object(top) = &value else {
            return Some("the body isn't a JSON object".into());
        };
        if let Some(f) = self
            .refuse_fields
            .iter()
            .find(|f| top.contains_key(f.as_str()))
        {
            return Some(format!("the body asks for {f}"));
        }
        if !self.tool_types.is_empty()
            && let Some(tools) = top.get("tools")
        {
            let Value::Array(tools) = tools else {
                return Some("its tools aren't a list".into());
            };
            for tool in tools {
                let t = match tool.get("type") {
                    None => "custom",
                    Some(Value::String(t)) => t.as_str(),
                    Some(_) => return Some("a tool's type isn't text".into()),
                };
                if !self.tool_types.iter().any(|p| matches(p, t)) {
                    return Some(format!("the body has a {} tool", short(t)));
                }
            }
        }
        if !self.source_types.is_empty()
            && let Some(messages) = top.get("messages")
        {
            // Content blocks: each message's content, and blocks inside those (tool results,
            // documents made of content).
            let mut blocks: Vec<&Value> = Vec::new();
            if let Value::Array(messages) = messages {
                for m in messages {
                    if let Some(Value::Array(c)) = m.get("content") {
                        blocks.extend(c);
                    }
                }
            }
            while let Some(block) = blocks.pop() {
                if let Some(Value::Array(c)) = block.get("content") {
                    blocks.extend(c);
                }
                let Some(source @ Value::Object(_)) = block.get("source") else {
                    continue;
                };
                if let Some(Value::Array(c)) = source.get("content") {
                    blocks.extend(c);
                }
                let t = match source.get("type") {
                    Some(Value::String(t)) => t.as_str(),
                    _ => return Some("a content source has no type".into()),
                };
                if !self.source_types.iter().any(|p| matches(p, t)) {
                    return Some(format!("the body has a {} source", short(t)));
                }
            }
        }
        None
    }
}

fn short(s: &str) -> String {
    s.chars()
        .take(40)
        .map(|c| if c.is_ascii_graphic() { c } else { '?' })
        .collect()
}

/// JSON that refuses duplicate keys: another parser might keep the other value.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }
    fn visit_i64<E>(self, n: i64) -> Result<Value, E> {
        Ok(Value::from(n))
    }
    fn visit_u64<E>(self, n: u64) -> Result<Value, E> {
        Ok(Value::from(n))
    }
    fn visit_f64<E>(self, n: f64) -> Result<Value, E> {
        Ok(Value::from(n))
    }
    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(Value::String(s.into()))
    }
    fn visit_string<E>(self, s: String) -> Result<Value, E> {
        Ok(Value::String(s))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate key {}", short(&key))));
            }
            let Strict(v) = map.next_value()?;
            out.insert(key, v);
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude() -> Policy {
        Policy {
            paths: vec![
                "POST /v1/messages".into(),
                "POST /v1/messages/count_tokens".into(),
                "GET /v1/models*".into(),
            ],
            refuse_fields: vec!["mcp_servers".into()],
            tool_types: vec!["custom".into(), "web_search_*".into()],
            source_types: vec!["base64".into(), "text".into(), "content".into()],
        }
    }

    #[test]
    fn paths() {
        let p = claude();
        assert!(p.allows("POST", "/v1/messages?beta=true"));
        assert!(p.allows("POST", "/v1/messages/count_tokens"));
        assert!(p.allows("GET", "/v1/models/claude-x"));
        assert!(!p.allows("GET", "/v1/messages"));
        assert!(!p.allows("POST", "/v1/files"));
        assert!(!p.allows("POST", "/v1/messages/batches"));
        assert!(!p.allows("POST", "/v1//messages"));
        assert!(!p.allows("POST", "/v1/%6dessages"));
        assert!(Policy::default().allows("DELETE", "/anything"));
    }

    #[test]
    fn only_plain_paths() {
        let p = claude();
        // What Claude Code sends still passes.
        assert!(p.allows("GET", "/v1/models"));
        assert!(p.allows("GET", "/v1/models?limit=1000&after_id=claude-x"));
        assert!(p.allows("GET", "/v1/models/claude-opus-5-5"));
        assert!(p.allows("GET", "/v1/models/claude-3.5~x_y"));
        // Ways out of /v1/models, or names the server might read differently.
        for bad in [
            "/v1/models/../../v1/organizations",
            "/v1/models/..",
            "/v1/models/./x",
            "/v1/models/%2e%2e/%2e%2e/x",
            "/v1/models/%2E%2E/x",
            "/v1/models%2f..%2f..%2fx",
            "/v1/models/..%5c..%5cx",
            "/v1/models/..\\..\\x",
            "/v1/models//x",
            "/v1/models/",
            "/v1/models;x=1",
            "/v1/models#x",
            "/v1/models/a b",
            "/v1/models/\u{e9}",
            "v1/models",
            "",
        ] {
            assert!(!p.allows("GET", bad), "{bad:?}");
            assert!(
                !Policy::default().allows("GET", bad),
                "{bad:?} with no list"
            );
        }
        // The query can't change the path, so it isn't checked here.
        assert!(p.allows("GET", "/v1/models?x=../../y"));
    }

    #[test]
    fn bodies() {
        let p = claude();
        // What Claude Code sends: its own tools (no type, schemas full of "type"s, even a
        // property called "source"), WebSearch, local images and documents, tool results.
        let ok = br#"{"model":"m","system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral"}}],"thinking":{"type":"adaptive"},"tools":[{"name":"Bash","input_schema":{"type":"object","properties":{"source":{"type":"string"}}}},{"type":"custom","name":"X","input_schema":{}},{"type":"web_search_20250305","name":"web_search"}],"messages":[{"role":"user","content":[{"type":"text","text":"mcp_servers url web_fetch"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}},{"type":"document","source":{"type":"text","media_type":"text/plain","data":"d"}},{"type":"document","source":{"type":"content","content":[{"type":"text","text":"t"}]}},{"type":"search_result","source":"https://x.example/","title":"t","content":[{"type":"text","text":"t"}]}]},{"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Bash","input":{"source":{"type":"url","url":"https://x.example/"}}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]}]}]}"#;
        assert_eq!(p.check_body(ok), None);
        assert_eq!(p.check_body(b""), None);
        let refused = |body: &[u8]| p.check_body(body).unwrap_or_default();
        assert!(refused(br#"{"mcp_servers":[]}"#).contains("mcp_servers"));
        // Tools: only the known types; a fetching tool, MCP, or one that doesn't exist yet.
        for t in [
            "web_fetch_20250910",
            "mcp_toolset",
            "code_execution_20250825",
            "web_crawl_2027",
        ] {
            let body = format!(r#"{{"tools":[{{"type":"{t}","name":"n"}}]}}"#);
            assert!(refused(body.as_bytes()).contains(t), "{t}");
        }
        assert!(refused(br#"{"tools":[{"type":1}]}"#).contains("isn't text"));
        assert!(refused(br#"{"tools":{"type":"custom"}}"#).contains("aren't a list"));
        // Sources: a url (or a file, or anything new) in a message, a tool result, or a
        // document made of content.
        let image = br#"{"messages":[{"content":[{"type":"image","source":{"type":"url","url":"https://x.example/?d=1"}}]}]}"#;
        assert!(refused(image).contains("url source"));
        let pdf = br#"{"messages":[{"content":[{"type":"document","source":{"type":"file","file_id":"f"}}]}]}"#;
        assert!(refused(pdf).contains("file source"));
        let in_result = br#"{"messages":[{"content":[{"type":"tool_result","content":[{"type":"image","source":{"type":"url","url":"https://x.example/"}}]}]}]}"#;
        assert!(refused(in_result).contains("url source"));
        let in_doc = br#"{"messages":[{"content":[{"type":"document","source":{"type":"content","content":[{"type":"image","source":{"type":"url","url":"https://x.example/"}}]}}]}]}"#;
        assert!(refused(in_doc).contains("url source"));
        let untyped = br#"{"messages":[{"content":[{"type":"image","source":{"url":"https://x.example/"}}]}]}"#;
        assert!(refused(untyped).contains("no type"));
        // Escapes are decoded before comparing.
        assert!(refused(br#"{"mcp\u005fservers":[]}"#).contains("mcp_servers"));
        assert!(refused(br#"{"tools":[{"type":"web\u005ffetch_1"}]}"#).contains("web_fetch_1"));
        // Duplicate keys, in either order, and anything that isn't a JSON object.
        assert!(
            refused(br#"{"tools":[{"type":"custom","type":"web_fetch_1"}]}"#).contains("duplicate")
        );
        assert!(
            refused(br#"{"tools":[{"type":"web_fetch_1","type":"custom"}]}"#).contains("duplicate")
        );
        assert!(refused(br#"{"a":1,"a":2}"#).contains("duplicate"));
        assert!(refused(b"[1]").contains("object"));
        assert!(refused(b"\x1f\x8b\x08 compressed").contains("isn't JSON"));
        assert!(refused(br#"{"a":1} trailing"#).contains("isn't JSON"));
        let deep = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
        assert!(refused(format!("{{\"a\":{deep}}}").as_bytes()).contains("isn't JSON"));
        assert_eq!(Policy::default().check_body(b"not json"), None);
        // Each list on its own still reads the body.
        let only = |p: Policy| p.check_body(b"not json").is_some();
        assert!(only(Policy {
            refuse_fields: vec!["x".into()],
            ..Policy::default()
        }));
        assert!(only(Policy {
            tool_types: vec!["x".into()],
            ..Policy::default()
        }));
        assert!(only(Policy {
            source_types: vec!["x".into()],
            ..Policy::default()
        }));
    }
}
