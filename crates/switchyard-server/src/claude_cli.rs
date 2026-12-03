// SPDX-License-Identifier: Apache-2.0
//! Ponte privada entre o chat da Constelação e o binário Claude Code.

use super::{ServerState, quota_authorized};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response, Sse, sse::Event},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{convert::Infallible, env, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Chat {
    model: String,
    messages: Vec<Message>,
    max_tokens: u32,
    stream: bool,
    #[serde(rename = "stream_options")]
    _stream_options: Option<Value>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    stop: Option<Vec<String>>,
    response_format: Option<Value>,
}

#[derive(Deserialize, Serialize)]
struct Message {
    role: String,
    content: String,
}

type Failure = (StatusCode, Json<Value>);
fn failure(status: StatusCode, code: &str) -> Failure {
    (status, Json(json!({"error":{"code":code,"message":code}})))
}
fn cli_error() -> Failure {
    failure(StatusCode::BAD_GATEWAY, "claude_cli_error")
}

impl Chat {
    fn cli_model(&self) -> Result<String, Failure> {
        let suffix = self
            .model
            .strip_prefix("anthropic/claude-")
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
            })
            .ok_or_else(|| failure(StatusCode::BAD_REQUEST, "invalid_claude_model"))?;
        Ok(format!("claude-{}", suffix.replace('.', "-")))
    }

    fn validate(&self) -> Result<(), Failure> {
        let roles_valid = self
            .messages
            .iter()
            .all(|m| matches!(m.role.as_str(), "user" | "system" | "assistant"));
        if !self.stream
            || self.max_tokens == 0
            || self.messages.is_empty()
            || !roles_valid
            || self
                .response_format
                .as_ref()
                .is_some_and(|v| v["type"] != "text")
        {
            return Err(failure(StatusCode::BAD_REQUEST, "invalid_cli_request"));
        }
        Ok(())
    }

    fn generation(&self) -> Value {
        let mut extra = json!({"max_tokens": self.max_tokens});
        if let Some(v) = self.temperature {
            extra["temperature"] = json!(v);
        }
        if let Some(v) = self.top_p {
            extra["top_p"] = json!(v);
        }
        if let Some(v) = &self.stop {
            extra["stop_sequences"] = json!(v);
        }
        extra
    }

    async fn write_system_prompt(&self, path: &Path) -> Result<(), Failure> {
        let mut system =
            String::from("Answer the last user message in the supplied JSON chat history.");
        for msg in self.messages.iter().filter(|m| m.role == "system") {
            system.push('\n');
            system.push_str(&msg.content);
        }
        tokio::fs::write(path, system)
            .await
            .map_err(|_| cli_error())
    }
}

pub(super) async fn chat(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(chat): Json<Chat>,
) -> Result<Response, Failure> {
    if !state
        .quota_api_key
        .as_deref()
        .is_some_and(|k| quota_authorized(&headers, k))
    {
        return Err(failure(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let login = state
        .quota_login
        .ok_or_else(|| failure(StatusCode::SERVICE_UNAVAILABLE, "cli_not_configured"))?;
    chat.validate()?;
    let mut run = Run::start(&chat, &chat.cli_model()?, login.path()).await?;
    // Até o primeiro delta ainda podemos devolver HTTP 429 e trocar de provedor.
    let first = run.next().await?;
    Ok(Sse::new(async_stream::stream! {
        let mut chunk = first;
        loop {
            let last = chunk.get("usage").is_some();
            yield Ok::<_, Infallible>(Event::default().data(chunk.to_string()));
            if last { yield Ok(Event::default().data("[DONE]")); break; }
            match run.next().await {
                Ok(next) => chunk = next,
                Err((_,Json(error))) => { yield Ok(Event::default().data(error.to_string())); break; }
            }
        }
    }).into_response())
}

struct Run {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    _dir: tempfile::TempDir,
}

impl Run {
    async fn start(chat: &Chat, model: &str, credentials: &Path) -> Result<Self, Failure> {
        let mut workspace = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            workspace.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = workspace.tempdir().map_err(|_| cli_error())?;
        if !credentials.is_absolute()
            || credentials
                .file_name()
                .is_none_or(|name| name != ".credentials.json")
        {
            return Err(failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "invalid_cli_config_dir",
            ));
        }
        let mut cmd = Command::new("claude");
        cmd.current_dir(dir.path()).env_clear();
        for key in ["PATH", "HOME", "LANG", "TZ"] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        // O prompt de sistema pode conter dados de usuário. Não colocá-lo no argv.
        let system_path = dir.path().join("system.txt");
        chat.write_system_prompt(&system_path).await?;
        cmd.env("CLAUDE_CONFIG_DIR",credentials.parent().ok_or_else(cli_error)?)
            .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", chat.max_tokens.to_string())
            .env("CLAUDE_CODE_EXTRA_BODY",chat.generation().to_string())
            .args(["-p","--restricted","--tools","","--strict-mcp-config","--disable-slash-commands",
                "--settings", r#"{"disableAllHooks":true,"disableClaudeAiConnectors":true,"autoMemoryEnabled":false,"claudeMdExcludes":["**/*"]}"#,
                "--no-session-persistence","--max-turns","1","--include-partial-messages","--output-format","stream-json",
                "--verbose","--model",model,"--system-prompt-file"]).arg(system_path)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|_| cli_error())?;
        let messages: Vec<_> = chat
            .messages
            .iter()
            .filter(|m| m.role != "system")
            .collect();
        // O CLI expande referências @arquivo antes de chamar o modelo.
        let input = serde_json::to_string(&messages)
            .map_err(|_| cli_error())?
            .replace('@', "\\u0040");
        child
            .stdin
            .take()
            .ok_or_else(cli_error)?
            .write_all(input.as_bytes())
            .await
            .map_err(|_| cli_error())?;
        let stdout = child.stdout.take().ok_or_else(cli_error)?;
        Ok(Self {
            child,
            lines: BufReader::new(stdout).lines(),
            _dir: dir,
        })
    }

    async fn next(&mut self) -> Result<Value, Failure> {
        while let Some(line) = self.lines.next_line().await.map_err(|_| cli_error())? {
            let frame: Value = serde_json::from_str(&line).map_err(|_| cli_error())?;
            match frame["type"].as_str() {
                Some("assistant") if frame["error"] == "rate_limit" => {
                    return Err(failure(
                        StatusCode::TOO_MANY_REQUESTS,
                        "claude_quota_exceeded",
                    ));
                }
                Some("assistant") if !frame["error"].is_null() => return Err(cli_error()),
                Some("stream_event") => {
                    let delta = &frame["event"]["delta"];
                    if delta["type"] == "text_delta"
                        && let Some(text) = delta["text"].as_str().filter(|s| !s.is_empty())
                    {
                        return Ok(
                            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
                        );
                    }
                }
                Some("result") => {
                    if frame["is_error"] != false
                        || !self.child.wait().await.map_err(|_| cli_error())?.success()
                    {
                        return Err(cli_error());
                    }
                    return final_chunk(&frame);
                }
                _ => {}
            }
        }
        Err(cli_error())
    }
}

fn final_chunk(frame: &Value) -> Result<Value, Failure> {
    let usage = &frame["usage"];
    let input = usage["input_tokens"].as_u64().ok_or_else(cli_error)?;
    let input = ["cache_read_input_tokens", "cache_creation_input_tokens"]
        .iter()
        .try_fold(input, |n, k| n.checked_add(usage[k].as_u64().unwrap_or(0)))
        .ok_or_else(cli_error)?;
    let output = usage["output_tokens"].as_u64().ok_or_else(cli_error)?;
    let reason = if frame["stop_reason"] == "max_tokens" {
        "length"
    } else {
        "stop"
    };
    Ok(
        json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],"usage":{
        "prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output)}}),
    )
}
