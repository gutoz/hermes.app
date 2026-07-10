use crate::config::Settings;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
}

#[derive(Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: MessageBody,
}

#[derive(Deserialize)]
struct MessageBody {
    content: Option<String>,
}

/// OpenAI-compatible chat completions (xAI, OpenAI, etc.).
pub fn chat(settings: &Settings, system: &str, user: &str) -> Result<String> {
    let url = format!(
        "{}/chat/completions",
        settings.api_base.trim_end_matches('/')
    );

    let body = ChatRequest {
        model: settings.model.clone(),
        messages: vec![
            ChatMessage {
                role: "system".into(),
                content: system.into(),
            },
            ChatMessage {
                role: "user".into(),
                content: user.into(),
            },
        ],
        temperature: 0.1,
    };

    let resp = ureq::post(&url)
        .set("Authorization", &format!("Bearer {}", settings.api_key))
        .set("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| anyhow!("LLM request failed: {e}"))?;

    let status = resp.status();
    let text = resp
        .into_string()
        .context("failed to read LLM response body")?;

    if status != 200 {
        return Err(anyhow!("LLM HTTP {status}: {text}"));
    }

    let parsed: ChatResponse =
        serde_json::from_str(&text).context("failed to parse LLM JSON response")?;
    parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("LLM returned empty content"))
}

/// Ask for pure JSON; strip markdown fences if the model wraps them.
pub fn chat_json(settings: &Settings, system: &str, user: &str) -> Result<serde_json::Value> {
    let raw = chat(settings, system, user)?;
    let cleaned = strip_json_fences(&raw);
    serde_json::from_str(cleaned).with_context(|| {
        format!(
            "LLM did not return valid JSON. First 400 chars:\n{}",
            cleaned.chars().take(400).collect::<String>()
        )
    })
}

fn strip_json_fences(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```json") {
        if let Some(end) = rest.rfind("```") {
            return rest[..end].trim();
        }
    }
    if let Some(rest) = t.strip_prefix("```") {
        if let Some(end) = rest.rfind("```") {
            return rest[..end].trim();
        }
    }
    t
}

#[allow(dead_code)]
pub fn json_pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| json!({}).to_string())
}
