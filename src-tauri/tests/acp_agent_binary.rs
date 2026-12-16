//! End-to-end: drive the real `caret acp` binary through Caret's own ACP client (`AgentConn`, the same client
//! used for Claude Code/Codex/…) against a local fake OpenAI-compatible LLM server. No API keys, no T3 needed:
//! this proves the agent half of ACP that T3 Code will spawn. Run with `cargo test --test acp_agent_binary`.
use caret_lib::acp::client::AgentConn;
use caret_lib::acp::protocol::{IncomingHandler, RpcError};
use caret_lib::acp::AcpAgentConfig;
use caret_lib::core::settings::{ModelConfig, ProviderConfig, ProviderKind, Settings};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Capture(Arc<Mutex<Vec<Value>>>);

#[async_trait::async_trait]
impl IncomingHandler for Capture {
    async fn on_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        if method == "session/request_permission" {
            self.0.lock().unwrap().push(json!({ "_permission": params }));
            return Ok(json!({ "outcome": { "outcome": "selected", "optionId": "allow" } }));
        }
        Err(RpcError::method_not_found(method))
    }
    async fn on_notification(&self, _method: &str, params: Value) {
        if let Some(u) = params.get("update") { self.0.lock().unwrap().push(u.clone()); }
    }
}

/// Minimal OpenAI-compatible SSE server: title requests get a title, everything else gets "pong".
async fn fake_llm_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf: Vec<u8> = vec![];
                let mut chunk = [0u8; 8192];
                // Read headers, then the content-length body.
                let mut header_end = None;
                while header_end.is_none() {
                    match sock.read(&mut chunk).await { Ok(0) | Err(_) => return, Ok(n) => buf.extend_from_slice(&chunk[..n]) }
                    header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                }
                let he = header_end.unwrap();
                let head = String::from_utf8_lossy(&buf[..he]).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                while buf.len() < he + len {
                    match sock.read(&mut chunk).await { Ok(0) | Err(_) => break, Ok(n) => buf.extend_from_slice(&chunk[..n]) }
                }
                let body = String::from_utf8_lossy(&buf[he..]).to_string();
                let text = if body.contains("concise 3-6 word title") { "Test Title" } else { "pong" };
                let sse = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
                let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}", sse.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    port
}

fn chunk_text(v: &Value) -> String {
    v.get("content").and_then(|c| c.get("text")).and_then(|t| t.as_str()).unwrap_or("").to_string()
}

#[tokio::test]
async fn caret_binary_as_acp_agent_through_caret_client() {
    let bin = env!("CARGO_BIN_EXE_caret");
    let unique = format!("caret-acp-e2e-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
    let root = std::env::temp_dir().join(unique);
    let ws = root.join("ws");
    let home = root.join("home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(ws.join("a.txt"), "hello\n").unwrap();

    let port = fake_llm_server().await;
    // A Caret home whose only provider/model is the fake local server.
    let mut settings = Settings::default();
    settings.providers = vec![ProviderConfig { id: "local".into(), kind: ProviderKind::OpenaiCompatible, name: "Local fake".into(), base_url: Some(format!("http://127.0.0.1:{port}/v1")), api_key_ref: None, enabled: true, ..Default::default() }];
    settings.models = vec![ModelConfig { id: "fake-model".into(), provider_id: "local".into(), model: "fake-model".into(), display_name: "Fake Model".into(), enabled: true, is_default: Some(true), ..Default::default() }];
    std::fs::write(home.join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();

    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let handler: Arc<dyn IncomingHandler> = Arc::new(Capture(captured.clone()));
    let mut env_map = BTreeMap::new();
    env_map.insert("CARET_HOME".to_string(), home.to_string_lossy().to_string());
    let config = AcpAgentConfig { id: "caret".into(), name: "Caret".into(), command: bin.to_string(), args: vec!["acp".into()], env: Some(env_map), enabled: true, source: "test".into(), description: None, icon: None, install_hint: None, website: None, based_on: None };
    let log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|l| eprintln!("{l}"));
    let conn = AgentConn::connect(config, ws.clone(), handler, log).await.expect("caret acp handshake");
    assert_eq!(conn.init.protocol_version, 1);
    assert!(conn.init.agent_capabilities.load_session);

    let run = async {
        let new = conn.new_session(&ws, vec![]).await.expect("session/new");
        let opts = new.config_options.clone().unwrap_or_default();
        assert!(opts.iter().any(|o| o.id == "model" && o.options.iter().any(|c| c.value == "fake-model")), "models advertised: {opts:?}");
        conn.set_config_option(&new.session_id, "model", &json!("fake-model")).await.expect("set model");
        let res = conn.prompt(&new.session_id, vec![json!({ "type": "text", "text": "ping" })]).await.expect("prompt");
        assert_eq!(res.stop_reason, "end_turn");
        // session/load replays the transcript
        captured.lock().unwrap().clear();
        conn.load_session(&new.session_id, &ws, vec![]).await.expect("session/load");
        new.session_id
    };
    let sid = tokio::time::timeout(Duration::from_secs(90), run).await.expect("e2e timeout");
    let _ = sid;
    let seen = captured.lock().unwrap().clone();
    assert!(seen.iter().any(|v| v["sessionUpdate"] == "agent_message_chunk" && chunk_text(v).contains("pong")), "load replay streamed pong: {seen:?}");
    conn.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
    let _: PathBuf = ws.clone();
}
