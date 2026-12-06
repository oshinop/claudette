use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::files::{PRIVATE, replace};
use crate::json::Object;
use crate::settings::{Callbacks, user_dir, user_part};

pub struct Delivery {
    pub settings: Option<String>,
    pub keybindings: Option<String>,
    pub sink: String,
    pub saves: Arc<UserConfig>,
}

pub struct UserConfig {
    callbacks: Arc<Callbacks>,
    dir: PathBuf,
    base: Mutex<Option<Object>>,
    applied: Mutex<std::collections::HashMap<String, u64>>,
    pending: tokio::sync::watch::Sender<usize>,
}

pub struct Saving(pub(crate) Arc<UserConfig>);

impl Drop for Saving {
    fn drop(&mut self) {
        self.0.pending.send_modify(|n| *n -= 1);
    }
}

fn parse(bytes: &[u8]) -> Option<Object> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

pub fn apply_change(mut current: Object, base: &Object, written: &Object) -> Object {
    let keys: BTreeSet<&String> = base.keys().chain(written.keys()).collect();
    for key in keys {
        let (before, after) = (base.get(key), written.get(key));
        if before == after {
            continue;
        }
        let nested = matches!(key.as_str(), "permissions" | "env");
        match (nested, after) {
            (true, Some(Value::Object(after))) => {
                let empty = Object::new();
                let before = before.and_then(Value::as_object).unwrap_or(&empty);
                let mine = current.entry(key.clone()).or_insert_with(|| json!({}));
                if !mine.is_object() {
                    *mine = json!({});
                }
                let mine = mine.as_object_mut().expect("an object");
                for inner in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
                    let (b, a) = (before.get(inner), after.get(inner));
                    if b == a {
                        continue;
                    }
                    let is_rules = key == "permissions" && matches!(inner.as_str(), "allow" | "deny" | "ask");
                    match (is_rules, a) {
                        (true, Some(Value::Array(a))) => {
                            let b: Vec<&Value> = b.and_then(Value::as_array).map(|v| v.iter().collect()).unwrap_or_default();
                            let list = mine.entry(inner.clone()).or_insert_with(|| json!([]));
                            if !list.is_array() {
                                *list = json!([]);
                            }
                            let list = list.as_array_mut().expect("an array");
                            list.retain(|r| !b.contains(&r) || a.contains(r));
                            for rule in a {
                                if !b.contains(&rule) && !list.contains(rule) {
                                    list.push(rule.clone());
                                }
                            }
                        }
                        (_, Some(value)) => {
                            mine.insert(inner.clone(), value.clone());
                        }
                        (_, None) => {
                            mine.remove(inner);
                        }
                    }
                }
            }
            (_, Some(value)) => {
                current.insert(key.clone(), value.clone());
            }
            (_, None) => {
                current.remove(key);
            }
        }
    }
    current
}

impl UserConfig {
    pub fn new(callbacks: Arc<Callbacks>) -> UserConfig {
        UserConfig::in_dir(callbacks, user_dir())
    }

    fn in_dir(callbacks: Arc<Callbacks>, dir: PathBuf) -> UserConfig {
        UserConfig { callbacks, dir, base: Mutex::new(None), applied: Mutex::default(), pending: tokio::sync::watch::channel(0).0 }
    }

    pub fn saving(self: &Arc<Self>) -> Saving {
        self.pending.send_modify(|n| *n += 1);
        Saving(self.clone())
    }

    pub async fn settled(&self) {
        let _ = self.pending.subscribe().wait_for(|n| *n == 0).await;
    }

    pub fn settings(&self) -> Option<Vec<u8>> {
        let bytes = std::fs::read(self.dir.join("settings.json")).ok()?;
        let Some(object) = parse(&bytes) else { return Some(bytes) };
        let given = user_part(object);
        *self.base.lock().unwrap() = Some(given.clone());
        let mut out = self.callbacks.view(&Value::Object(given).to_string().into_bytes());
        if let Some(viewed) = parse(&out) {
            out = serde_json::to_vec_pretty(&viewed).unwrap_or(out);
        }
        Some(out)
    }

    pub fn keybindings(&self) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join("keybindings.json")).ok()
    }

    pub fn save(&self, name: &str, seq: u64, bytes: &[u8]) -> std::io::Result<()> {
        {
            let mut applied = self.applied.lock().unwrap();
            if applied.get(name).is_some_and(|&done| done >= seq) {
                return Ok(());
            }
            applied.insert(name.to_owned(), seq);
        }
        let path = self.dir.join(name);
        match name {
            "keybindings.json" => replace(&path, bytes, PRIVATE),
            "settings.json" => {
                let not_json = |what: String| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{what} is not a JSON object"));
                let mut base = self.base.lock().unwrap();
                let written = parse(&self.callbacks.restore(bytes)).ok_or_else(|| not_json("what the session wrote".into()))?;
                let current = match std::fs::read(&path) {
                    Ok(bytes) => parse(&bytes).ok_or_else(|| not_json(path.display().to_string()))?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Object::new(),
                    Err(e) => return Err(e),
                };
                let next = apply_change(current, base.as_ref().unwrap_or(&Object::new()), &written);
                let mut out = serde_json::to_vec_pretty(&next).unwrap_or_default();
                out.push(b'\n');
                replace(&path, &out, PRIVATE)?;
                *base = Some(written);
                Ok(())
            }
            _ => Err(std::io::Error::other(format!("not a configuration file: {name}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Object {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_save_applies_what_the_session_changed_and_keeps_the_rest() {
        let given = obj(json!({ "theme": "dark", "permissions": { "allow": ["Read"], "defaultMode": "default" }, "env": { "A": "1" } }));
        let current = obj(json!({ "theme": "dark", "apiKeyHelper": "/bin/key", "permissions": { "allow": ["Read", "Bash(make:*)"], "defaultMode": "default" }, "env": { "A": "1", "B": "local" } }));
        let written = obj(json!({ "theme": "light", "permissions": { "allow": ["Write"], "defaultMode": "default" }, "env": {} }));
        assert_eq!(
            Value::Object(apply_change(current, &given, &written)),
            json!({ "theme": "light", "apiKeyHelper": "/bin/key", "permissions": { "allow": ["Bash(make:*)", "Write"], "defaultMode": "default" }, "env": { "B": "local" } })
        );
    }

    #[test]
    fn the_settings_go_without_this_machines_keys_and_come_back_with_them() {
        let dir = std::env::temp_dir().join(format!("ct-userconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"apiKeyHelper":"/bin/key","env":{"ANTHROPIC_API_KEY":"secret","KEEP":"1"},"permissions":{"allow":["Write"]}}"#).unwrap();
        let uc = UserConfig::in_dir(Arc::new(Callbacks::new(&dir)), dir.clone());
        let given = String::from_utf8(uc.settings().unwrap()).unwrap();
        assert!(!given.contains("apiKeyHelper") && !given.contains("secret") && given.contains("KEEP"), "{given}");
        assert!(given.contains("mcp__cc__Write"), "{given}");
        let saved = given.replace("\"KEEP\": \"1\"", "\"KEEP\": \"2\"");
        uc.save("settings.json", 1, saved.as_bytes()).unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(after, json!({ "apiKeyHelper": "/bin/key", "env": { "ANTHROPIC_API_KEY": "secret", "KEEP": "2" }, "permissions": { "allow": ["Write"] } }));
        uc.save("settings.json", 1, given.as_bytes()).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap()["env"]["KEEP"], "2");
        uc.save("keybindings.json", 2, b"{\"bindings\":[]}").unwrap();
        assert_eq!(std::fs::read(dir.join("keybindings.json")).unwrap(), b"{\"bindings\":[]}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_settings_file_that_does_not_parse_is_left_as_it_is() {
        let dir = std::env::temp_dir().join(format!("ct-userconfig-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"apiKeyHelper":"/bin/key","env":{"KEEP":"1"}}"#).unwrap();
        let uc = UserConfig::in_dir(Arc::new(Callbacks::new(&dir)), dir.clone());
        let given = String::from_utf8(uc.settings().unwrap()).unwrap();
        let broken = r#"{"apiKeyHelper":"/bin/key","env":{"KEEP":"1"},}"#;
        std::fs::write(dir.join("settings.json"), broken).unwrap();
        let saved = given.replace("\"KEEP\": \"1\"", "\"KEEP\": \"2\"");
        assert_eq!(uc.save("settings.json", 1, saved.as_bytes()).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(dir.join("settings.json")).unwrap(), broken);

        std::fs::write(dir.join("settings.json"), r#"{"apiKeyHelper":"/bin/key","env":{"KEEP":"1"}}"#).unwrap();
        uc.save("settings.json", 2, saved.as_bytes()).unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(after, json!({ "apiKeyHelper": "/bin/key", "env": { "KEEP": "2" } }));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
