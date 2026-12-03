//! The Tracon plugin contract's caller context, wire format v1.
//!
//! Every `tools/call` from a Tracon node carries a signed `params._meta.tracon`.
//! The checks follow `tracon/docs/reference/plugins.md` ("Verifying it") and
//! are tested against sql-review's contract vectors. This plugin offers only
//! read tools, so it has no check 7 (a write needs an approval).

use std::{collections::HashMap, sync::Mutex};

use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const LABEL: &[u8] = b"tracon/v1/plugin-call";
const SKEW_MS: i64 = 5_000;
const MAX_LIFETIME_MS: i64 = 60_000;

/// The canonical JSON Tracon signs: sorted keys, no whitespace, integers only.
pub fn canonical(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out)?;
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Number(n) if n.is_f64() => {
            return Err("a float has no canonical form (pass decimals as strings)".into())
        }
        other => out.push_str(&other.to_string()),
    }
    Ok(())
}

pub fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// What the node starts a plugin with, read once from the environment.
pub struct Start {
    pub instance: String,
    pub node_key: VerifyingKey,
}

impl Start {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        match get("TRACON_CONTRACT").as_deref() {
            Some("1") => {}
            Some(other) => return Err(format!("TRACON_CONTRACT is {other:?}; this build speaks contract 1")),
            None => {
                return Err(
                    "TRACON_CONTRACT is not set; `tracon` runs under a Tracon node (try `pager-collector mcp`)"
                        .into(),
                )
            }
        }
        let token = get("TRACON_PLUGIN_TOKEN")
            .filter(|t| !t.is_empty())
            .ok_or("TRACON_PLUGIN_TOKEN is not set")?;
        let node_key =
            parse_node_key(&get("TRACON_NODE_KEY").ok_or("TRACON_NODE_KEY is not set")?)?;
        Ok(Self {
            instance: sha256_hex(token.as_bytes()),
            node_key,
        })
    }
}

pub fn parse_node_key(raw: &str) -> Result<VerifyingKey, String> {
    let bytes: [u8; 32] = hex::decode(raw)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("TRACON_NODE_KEY is not 64 hex characters")?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| "TRACON_NODE_KEY is not an ed25519 key".into())
}

pub struct Verifier {
    plugin: String,
    instance: String,
    key: VerifyingKey,
    nonces: Mutex<HashMap<String, i64>>,
}

impl Verifier {
    pub fn new(plugin: impl Into<String>, start: Start) -> Self {
        Self {
            plugin: plugin.into(),
            instance: start.instance,
            key: start.node_key,
            nonces: Mutex::new(HashMap::new()),
        }
    }

    /// Checks 1-6, in order; each refusal names its check and has no side effect.
    pub fn verify(
        &self,
        ctx: &Value,
        tool: &str,
        args: Option<&Map<String, Value>>,
        now: i64,
    ) -> Result<(), String> {
        let s = |k: &str| ctx.get(k).and_then(Value::as_str);
        if ctx.get("v").and_then(Value::as_u64) != Some(1) || s("plugin") != Some(&self.plugin) {
            return Err("caller context check 1 failed: wrong version or plugin".into());
        }
        if s("instance") != Some(&self.instance) {
            return Err("caller context check 2 failed: the context is for another start".into());
        }
        let body = canonical(&Value::Object(args.cloned().unwrap_or_default()))?;
        if s("tool") != Some(tool) || s("arguments_sha256") != Some(&sha256_hex(&body)) {
            return Err("caller context check 3 failed: it was signed for another call".into());
        }
        let mut unsigned = ctx.clone();
        let signature = unsigned
            .as_object_mut()
            .and_then(|m| m.remove("signature"))
            .and_then(|v| hex::decode(v.as_str()?).ok())
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
            .ok_or("caller context check 4 failed: no signature")?;
        let json = canonical(&unsigned)?;
        let mut bytes = LABEL.to_vec();
        bytes.extend_from_slice(&(json.len() as u32).to_be_bytes());
        bytes.extend_from_slice(json.as_bytes());
        self.key
            .verify_strict(&bytes, &Signature::from_bytes(&signature))
            .map_err(|_| "caller context check 4 failed: the signature does not verify")?;
        let n = |k: &str| {
            ctx.get(k)
                .and_then(Value::as_i64)
                .ok_or(format!("caller context check 5 failed: no {k}"))
        };
        let (issued, expires) = (n("issued_ms")?, n("expires_ms")?);
        if now < issued - SKEW_MS || now > expires + SKEW_MS || expires - issued > MAX_LIFETIME_MS {
            return Err("caller context check 5 failed: expired or too long-lived".into());
        }
        let nonce = s("nonce")
            .filter(|n| n.len() == 32 && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .ok_or("caller context check 6 failed: malformed nonce")?;
        let mut nonces = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        nonces.retain(|_, forget_at| *forget_at >= now);
        if nonces.contains_key(nonce) {
            return Err("caller context check 6 failed: replayed nonce".into());
        }
        nonces.insert(nonce.to_string(), expires + SKEW_MS);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn start_needs_all_three_variables() {
        let key = hex::encode(
            ed25519_dalek::SigningKey::from_bytes(&[1u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        let ok = Start::from_env(env(&[
            ("TRACON_CONTRACT", "1"),
            ("TRACON_PLUGIN_TOKEN", "tok"),
            ("TRACON_NODE_KEY", &key),
        ]))
        .unwrap();
        assert_eq!(ok.instance, sha256_hex(b"tok"));
        for partial in [
            &[
                ("TRACON_PLUGIN_TOKEN", "tok"),
                ("TRACON_NODE_KEY", key.as_str()),
            ][..],
            &[
                ("TRACON_CONTRACT", "2"),
                ("TRACON_PLUGIN_TOKEN", "tok"),
                ("TRACON_NODE_KEY", &key),
            ],
            &[("TRACON_CONTRACT", "1"), ("TRACON_NODE_KEY", &key)],
            &[("TRACON_CONTRACT", "1"), ("TRACON_PLUGIN_TOKEN", "tok")],
            &[
                ("TRACON_CONTRACT", "1"),
                ("TRACON_PLUGIN_TOKEN", "tok"),
                ("TRACON_NODE_KEY", "zz"),
            ],
        ] {
            assert!(Start::from_env(env(partial)).is_err());
        }
    }
}
