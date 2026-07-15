use crate::config::{Provider, Settings};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

// ── OpenAI-compatible (Grok / OpenAI / custom) ─────────────────────────────

#[derive(Serialize)]
struct OpenAiChatRequest {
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
struct OpenAiChatResponse {
    choices: Vec<OpenAiChoice>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessageBody,
}

#[derive(Deserialize)]
struct OpenAiMessageBody {
    content: Option<String>,
}

// ── Anthropic Messages ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    temperature: f32,
    system: String,
    messages: Vec<ChatMessage>,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicBlock>,
}

#[derive(Deserialize)]
struct AnthropicBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: Option<String>,
}

// ── Gemini generateContent ─────────────────────────────────────────────────

#[derive(Serialize)]
struct GeminiRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    contents: Vec<GeminiContent>,
    #[serde(rename = "generationConfig")]
    generation_config: GeminiGenConfig,
}

#[derive(Serialize)]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiPart {
    text: String,
}

#[derive(Serialize)]
struct GeminiGenConfig {
    temperature: f32,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
    error: Option<GeminiError>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: Option<GeminiContentResp>,
}

#[derive(Deserialize)]
struct GeminiContentResp {
    parts: Option<Vec<GeminiPartResp>>,
}

#[derive(Deserialize)]
struct GeminiPartResp {
    text: Option<String>,
}

#[derive(Deserialize)]
struct GeminiError {
    message: Option<String>,
}

/// Chat completion via the configured provider.
pub fn chat(settings: &Settings, system: &str, user: &str) -> Result<String> {
    match settings.provider {
        Provider::Grok | Provider::OpenAI | Provider::Custom => chat_openai(settings, system, user),
        Provider::Anthropic => chat_anthropic(settings, system, user),
        Provider::Gemini => chat_gemini(settings, system, user),
    }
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

fn chat_openai(settings: &Settings, system: &str, user: &str) -> Result<String> {
    let base = settings.api_base.trim_end_matches('/');
    let url = format!("{base}/chat/completions");

    let body = OpenAiChatRequest {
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
        .map_err(|e| anyhow!("LLM request failed ({}): {e}", settings.provider.as_str()))?;

    let status = resp.status();
    let text = resp
        .into_string()
        .context("failed to read LLM response body")?;

    if status != 200 {
        return Err(anyhow!(
            "LLM HTTP {status} ({}): {text}",
            settings.provider.as_str()
        ));
    }

    let parsed: OpenAiChatResponse =
        serde_json::from_str(&text).context("failed to parse OpenAI-compatible JSON response")?;
    parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("LLM returned empty content"))
}

fn chat_anthropic(settings: &Settings, system: &str, user: &str) -> Result<String> {
    let base = settings.api_base.trim_end_matches('/');
    // Accept either https://api.anthropic.com or …/v1
    let url = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };

    let body = AnthropicRequest {
        model: settings.model.clone(),
        max_tokens: 16_384,
        temperature: 0.1,
        system: system.into(),
        messages: vec![ChatMessage {
            role: "user".into(),
            content: user.into(),
        }],
    };

    let resp = ureq::post(&url)
        .set("x-api-key", &settings.api_key)
        .set("anthropic-version", "2023-06-01")
        .set("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| anyhow!("LLM request failed (anthropic): {e}"))?;

    let status = resp.status();
    let text = resp
        .into_string()
        .context("failed to read Anthropic response body")?;

    if status != 200 {
        return Err(anyhow!("LLM HTTP {status} (anthropic): {text}"));
    }

    let parsed: AnthropicResponse =
        serde_json::from_str(&text).context("failed to parse Anthropic JSON response")?;
    let content = parsed
        .content
        .into_iter()
        .filter(|b| b.block_type == "text")
        .filter_map(|b| b.text)
        .collect::<Vec<_>>()
        .join("");

    if content.trim().is_empty() {
        return Err(anyhow!("Anthropic returned empty content"));
    }
    Ok(content)
}

fn chat_gemini(settings: &Settings, system: &str, user: &str) -> Result<String> {
    let base = settings.api_base.trim_end_matches('/');
    // model may be bare ("gemini-2.0-flash") or already "models/…"
    let model = settings.model.trim();
    let model_path = if model.starts_with("models/") {
        model.to_string()
    } else {
        format!("models/{model}")
    };
    let url = format!("{base}/{model_path}:generateContent");

    let body = GeminiRequest {
        system_instruction: if system.trim().is_empty() {
            None
        } else {
            Some(GeminiContent {
                role: None,
                parts: vec![GeminiPart {
                    text: system.into(),
                }],
            })
        },
        contents: vec![GeminiContent {
            role: Some("user".into()),
            parts: vec![GeminiPart {
                text: user.into(),
            }],
        }],
        generation_config: GeminiGenConfig { temperature: 0.1 },
    };

    let resp = ureq::post(&url)
        .set("x-goog-api-key", &settings.api_key)
        .set("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| anyhow!("LLM request failed (gemini): {e}"))?;

    let status = resp.status();
    let text = resp
        .into_string()
        .context("failed to read Gemini response body")?;

    if status != 200 {
        return Err(anyhow!("LLM HTTP {status} (gemini): {text}"));
    }

    let parsed: GeminiResponse =
        serde_json::from_str(&text).context("failed to parse Gemini JSON response")?;

    if let Some(err) = parsed.error {
        return Err(anyhow!(
            "Gemini error: {}",
            err.message.unwrap_or_else(|| text.clone())
        ));
    }

    let content = parsed
        .candidates
        .into_iter()
        .flatten()
        .next()
        .and_then(|c| c.content)
        .and_then(|c| c.parts)
        .into_iter()
        .flatten()
        .filter_map(|p| p.text)
        .collect::<Vec<_>>()
        .join("");

    if content.trim().is_empty() {
        return Err(anyhow!("Gemini returned empty content"));
    }
    Ok(content)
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
