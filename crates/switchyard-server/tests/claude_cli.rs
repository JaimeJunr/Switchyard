// SPDX-License-Identifier: Apache-2.0
#![cfg(unix)]

use serde_json::{Value, json};
use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
use tokio::process::Command;

#[tokio::test]
async fn authenticated_route_executes_isolated_cli_and_translates_quota()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("routes.toml");
    fs::write(
        &config,
        r#"schema_version = 1
[llm_clients.stub]
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[targets.stub]
id = "stub"
llm_client = "stub"
[routes.stub]
id = "demo"
type = "passthrough"
target = "stub"
"#,
    )?;
    let credentials = dir.path().join(".credentials.json");
    fs::write(&credentials, json!({"claudeAiOauth":{
        "accessToken":"fixture-access", "refreshToken":"fixture-refresh", "expiresAt":4102444800000_u64
    }}).to_string())?;
    let cli = dir.path().join("claude");
    fs::write(
        &cli,
        r#"#!/bin/sh
set -eu
test -z "${ANTHROPIC_API_KEY:-}" && test -z "${SWITCHYARD_API_KEY:-}" || exit 2
test "${CLAUDE_CODE_OAUTH_TOKEN:-}" = fixture-access
test "$CLAUDE_CONFIG_DIR" = "$PWD"
test ! -e "$CLAUDE_CONFIG_DIR/.credentials.json"
test "$CLAUDE_CODE_MAX_OUTPUT_TOKENS" = 64
test "$(find . -maxdepth 0 -perm 0700)" = "."
case "$*" in *--model\ claude-opus-5-5*) ;; *) exit 3;; esac
case "$(cat)" in
 *PARTIAL*)
   echo '{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"first"}}}'
   echo '{"type":"assistant","error":"rate_limit"}'
   exit 1;;
 *BROKEN*) exit 2;;
 *REJECT*)
   echo '{"type":"assistant","error":"rate_limit","message":{"model":"<synthetic>"}}'
   exit 1;;
 *REQUEST*)
   echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"reply"}}}'
   echo '{"type":"result","subtype":"success","is_error":false,"result":"reply","stop_reason":"end_turn","usage":{"input_tokens":8,"cache_read_input_tokens":2,"output_tokens":1}}';;
 *) exit 4;;
esac
"#,
    )?;
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700))?;
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let base = format!("http://127.0.0.1:{port}");
    let _server = Command::new(env!("CARGO_BIN_EXE_switchyard-server"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("CLAUDE_CODE_CREDENTIALS_PATH", &credentials)
        .env("SWITCHYARD_API_KEY", "fixture")
        .env("ANTHROPIC_API_KEY", "unused")
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let http = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while http.get(format!("{base}/health")).send().await.is_err() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    let post = |key: &str, model: &str, prompt: &str| {
        http.post(format!("{base}/v1/claude-code/chat/completions"))
            .bearer_auth(key)
            .json(
                &json!({"model":model,"messages":[{"role":"user","content":prompt}],
            "stream":true,"stream_options":{"include_usage":true},"max_tokens":64}),
            )
            .send()
    };
    let model = "anthropic/claude-opus-5.5";
    assert_eq!(post("wrong", model, "REQUEST").await?.status(), 401);
    assert_eq!(
        post("fixture", "other/claude", "REQUEST").await?.status(),
        400
    );
    let denied = post("fixture", model, "REJECT").await?;
    assert_eq!(denied.status(), 429);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "claude_quota_exceeded"
    );
    let success = post("fixture", model, "REQUEST")
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(success.contains("\"content\":\"reply\""));
    assert!(success.contains("\"prompt_tokens\":10"));
    assert!(success.contains("\"completion_tokens\":1"));
    assert!(success.contains("[DONE]"));
    let partial = post("fixture", model, "PARTIAL")
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(partial.contains("\"content\":\"first\""));
    assert!(partial.contains("\"code\":\"claude_quota_exceeded\""));
    assert!(!partial.contains("[DONE]"));
    assert_eq!(post("fixture", model, "BROKEN").await?.status(), 502);
    Ok(())
}
