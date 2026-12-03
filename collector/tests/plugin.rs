//! The Tracon plugin mode: caller-context vectors, the manifest, and the
//! socket server end to end.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use ed25519_dalek::{Signer, SigningKey};
use pager_collector::{
    contract::{canonical, parse_node_key, sha256_hex, Start, Verifier},
    model::CaptureBatch,
    store::Archive,
};
use serde_json::{json, Map, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use uuid::Uuid;

// Copied verbatim from tracon's node/tests/fixtures/plugin_contract/sql-review.json.
const VECTORS: &str = include_str!("fixtures/contract_vectors.json");

fn verifier_for(v: &Value) -> Verifier {
    Verifier::new(
        v["plugin"].as_str().unwrap(),
        Start {
            instance: sha256_hex(v["plugin_token"].as_str().unwrap()),
            node_key: parse_node_key(v["public_key"].as_str().unwrap()).unwrap(),
        },
    )
}

fn check(verifier: &Verifier, call: &Value, ctx: &Value, now: i64) -> Result<(), String> {
    verifier.verify(
        ctx,
        call["tool"].as_str().unwrap(),
        call["arguments"].as_object(),
        now,
    )
}

#[test]
fn contract_vectors_verify_and_refuse_at_the_named_check() {
    let v: Value = serde_json::from_str(VECTORS).unwrap();
    let now = v["now_ms"].as_i64().unwrap();
    assert_eq!(
        v["instance"],
        sha256_hex(v["plugin_token"].as_str().unwrap())
    );

    let valid = verifier_for(&v);
    check(&valid, &v["call"], &v["valid"]["context"], now).unwrap();
    let preview = &v["valid_preview_token"];
    check(
        &verifier_for(&v),
        &preview["call"],
        &preview["context"],
        now,
    )
    .unwrap();

    for case in v["tampered"].as_array().unwrap() {
        let n = case["check"].as_u64().unwrap();
        if n == 7 {
            continue; // A write needs an approval; this plugin has no write tools.
        }
        let call = case.get("call").unwrap_or(&v["call"]);
        let verifier = verifier_for(&v);
        // `replay`: the context is accepted once, then refused.
        if case["replay"] == true {
            check(&verifier, call, &case["context"], now).unwrap();
        }
        let err = check(&verifier, call, &case["context"], now).unwrap_err();
        assert!(
            err.contains(&format!("check {n} ")),
            "{}: refused as {err:?}, expected check {n}",
            case["name"]
        );
    }
}

#[test]
fn manifest_names_exactly_the_tools_the_server_lists() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Table =
        toml::from_str(&std::fs::read_to_string(dir.join("tracon-plugin.toml")).unwrap()).unwrap();
    assert_eq!(
        manifest["name"].as_str(),
        Some(pager_collector::plugin::PLUGIN_NAME)
    );
    assert_eq!(manifest["contract"].as_integer(), Some(1));
    // release-please bumps both together; the tag must match the manifest.
    let version = std::fs::read_to_string(dir.join("../version.txt")).unwrap();
    assert_eq!(manifest["version"].as_str(), Some(version.trim()));
    let exec: Vec<&str> = manifest["exec"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(exec, ["bin/pager-collector", "tracon"]);

    let tools = manifest["tool"].as_array().unwrap();
    let mut names: Vec<String> = tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort_unstable();
    assert_eq!(names, pager_collector::mcp::tool_names());
    assert!(tools.iter().all(|t| t["hint"].as_str() == Some("read")));
}

/// A signing node, for exercising the server the way Tracon calls it.
struct Node {
    key: SigningKey,
    token: String,
}

impl Node {
    fn context(&self, tool: &str, args: &Value, now: i64) -> Value {
        let mut ctx = json!({
            "v": 1,
            "plugin": "pager",
            "instance": sha256_hex(&self.token),
            "tool": tool,
            "arguments_sha256": sha256_hex(canonical(args).unwrap()),
            "caller": {"kind": "agent", "session": null, "harness": "external"},
            "channel": "work",
            "approval_id": null,
            "issued_ms": now,
            "expires_ms": now + 30_000,
            "nonce": Uuid::new_v4().simple().to_string(),
            "credentials": {},
        });
        let body = canonical(&ctx).unwrap();
        let mut bytes = b"tracon/v1/plugin-call".to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(body.as_bytes());
        ctx["signature"] = json!(hex::encode(self.key.sign(&bytes).to_bytes()));
        ctx
    }
}

/// One HTTP/1.1 request over the socket; returns the JSON-RPC message and the
/// session id, if the server set one.
async fn post(
    socket: &Path,
    session: Option<&str>,
    body: &Value,
) -> (Option<Value>, Option<String>) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let body = body.to_string();
    let mut req = format!(
        "POST / HTTP/1.1\r\nhost: plugin\r\ncontent-type: application/json\r\n\
         accept: application/json, text/event-stream\r\nmcp-protocol-version: 2025-06-18\r\n\
         connection: close\r\ncontent-length: {}\r\n",
        body.len()
    );
    if let Some(id) = session {
        req.push_str(&format!("mcp-session-id: {id}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&body);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw);
    let (head, rest) = raw.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 2"), "{head}");
    let session = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("mcp-session-id")
            .then(|| v.trim().to_string())
    });
    let message = rest.lines().find_map(|l| {
        let l = l.trim().strip_prefix("data:").unwrap_or(l.trim()).trim();
        serde_json::from_str::<Value>(l)
            .ok()
            .filter(|v| v.get("jsonrpc").is_some())
    });
    (message, session)
}

async fn wait_for(socket: &Path) {
    for _ in 0..100 {
        if UnixStream::connect(socket).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the plugin never bound {}", socket.display());
}

fn seeded_archive(dir: &Path) {
    let archive = Archive::init(dir).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let batch: CaptureBatch = serde_json::from_value(json!({"version":1,"installationId":"fixture","bridgeUrl":"http://localhost:4500/capture","events":[
      {"eventId":Uuid::new_v4(),"source":"teams","accountId":"tenant:alice","observedAt":now,"kind":"message","message":{
        "messageId":"plugin-1","conversationId":"room","title":"Fixture room","category":"chat","bodyStatus":"full",
        "body":"Tangerine telescope appears twice","sourceTime":now,"sender":{"name":"Example Person"},"recipients":[],"isSelf":true
      }}] })).unwrap();
    archive.ingest(&batch, now).unwrap();
}

#[tokio::test]
async fn serves_signed_calls_on_the_socket_and_refuses_unsigned_ones() {
    // Short: macOS caps a socket path at 104 bytes.
    let root =
        PathBuf::from("/tmp").join(format!("pgr-{}", &Uuid::new_v4().simple().to_string()[..8]));
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    seeded_archive(&data);
    let socket = root.join("p.sock");

    let node = Node {
        key: SigningKey::from_bytes(&[7u8; 32]),
        token: "test-plugin-token".into(),
    };
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pager-collector"))
        .arg("tracon")
        .arg("--socket")
        .arg(&socket)
        .arg("--data")
        .arg(&data)
        .env_clear()
        .env("TRACON_CONTRACT", "1")
        .env("TRACON_PLUGIN_TOKEN", &node.token)
        .env(
            "TRACON_NODE_KEY",
            hex::encode(node.key.verifying_key().to_bytes()),
        )
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for(&socket).await;

    let (init, session) = post(
        &socket,
        None,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}),
    )
    .await;
    assert!(init.unwrap()["result"]["serverInfo"].is_object());
    let session = session.as_deref();
    post(
        &socket,
        session,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;

    let (list, _) = post(
        &socket,
        session,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let mut listed: Vec<String> = list.unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, pager_collector::mcp::tool_names());

    let args = json!({"query":"telescope"});
    let now = chrono::Utc::now().timestamp_millis();
    let call = |id: u64, meta: Option<Value>| {
        let mut params = Map::new();
        params.insert("name".into(), json!("search_messages"));
        params.insert("arguments".into(), args.clone());
        if let Some(meta) = meta {
            params.insert("_meta".into(), json!({"tracon": meta}));
        }
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params})
    };

    let (signed, _) = post(
        &socket,
        session,
        &call(3, Some(node.context("search_messages", &args, now))),
    )
    .await;
    let signed = signed.unwrap();
    let messages = &signed["result"]["structuredContent"]["messages"];
    assert_eq!(messages.as_array().map(Vec::len), Some(1), "{signed}");

    let (unsigned, _) = post(&socket, session, &call(4, None)).await;
    assert!(unsigned.unwrap()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no Tracon caller context"));

    // Signed for other arguments: check 3.
    let other = node.context("search_messages", &json!({"query":"other"}), now);
    let (wrong, _) = post(&socket, session, &call(5, Some(other))).await;
    assert!(wrong.unwrap()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("check 3"));

    child.kill().await.unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn refuses_to_start_outside_tracon() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_pager-collector"))
        .args([
            "tracon",
            "--socket",
            "/tmp/pgr-never.sock",
            "--data",
            "/tmp/pgr-never",
        ])
        .env_clear()
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TRACON_CONTRACT is not set"));
}
