use crate::paths;
use plist::Value;
use std::path::PathBuf;

fn read_dict() -> plist::Dictionary {
    match plist::from_file::<_, Value>(paths::config_path()) {
        Ok(Value::Dictionary(d)) => d,
        _ => plist::Dictionary::new(),
    }
}

fn write_dict(dict: plist::Dictionary) -> Result<(), String> {
    let path = paths::config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    plist::to_file_xml(&path, &Value::Dictionary(dict))
        .map_err(|e| format!("Failed to write config.plist: {e}"))
}

fn get_string(dict: &plist::Dictionary, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Known LLM backends. OpenAI-compatible providers share the same wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Grok,
    OpenAI,
    Anthropic,
    Gemini,
    Custom,
}

impl Provider {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "grok" | "xai" | "x.ai" => Ok(Self::Grok),
            "openai" | "gpt" => Ok(Self::OpenAI),
            "anthropic" | "claude" => Ok(Self::Anthropic),
            "gemini" | "google" => Ok(Self::Gemini),
            "custom" | "openai-compatible" | "compatible" => Ok(Self::Custom),
            other => Err(format!(
                "provider desconhecido: {other}\n\
                 Use: grok | openai | anthropic (claude) | gemini | custom\n\
                 Rode: hermes-cli config --list-providers"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Custom => "custom",
        }
    }

    pub fn default_api_base(self) -> &'static str {
        match self {
            Self::Grok => "https://api.x.ai/v1",
            Self::OpenAI => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Self::Custom => "",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Grok => "grok-2-latest",
            Self::OpenAI => "gpt-4o",
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::Gemini => "gemini-2.0-flash",
            Self::Custom => "",
        }
    }

    /// Human-readable blurb for --list-providers.
    pub fn description(self) -> &'static str {
        match self {
            Self::Grok => "xAI Grok (OpenAI-compatible)",
            Self::OpenAI => "OpenAI ChatGPT",
            Self::Anthropic => "Anthropic Claude (Messages API)",
            Self::Gemini => "Google Gemini (generateContent)",
            Self::Custom => "qualquer API OpenAI-compatible (api_base + model)",
        }
    }

    pub fn all() -> &'static [Provider] {
        &[
            Self::Grok,
            Self::OpenAI,
            Self::Anthropic,
            Self::Gemini,
            Self::Custom,
        ]
    }

    /// Infer provider from stored base URL when `provider` key is missing (legacy config).
    pub fn infer_from_base(api_base: &str) -> Self {
        let b = api_base.to_ascii_lowercase();
        if b.contains("api.x.ai") {
            Self::Grok
        } else if b.contains("api.openai.com") {
            Self::OpenAI
        } else if b.contains("api.anthropic.com") {
            Self::Anthropic
        } else if b.contains("generativelanguage.googleapis.com") || b.contains("googleapis.com") {
            Self::Gemini
        } else if api_base.trim().is_empty() {
            Self::Grok
        } else {
            Self::Custom
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub provider: Provider,
    pub api_key: String,
    pub api_base: String,
    pub model: String,
}

impl Settings {
    pub fn load() -> Result<Self, String> {
        let dict = read_dict();
        let api_key = get_string(&dict, "api_key").ok_or_else(|| {
            "api_key not set. Run: hermes-cli config --provider <nome> --api-key <KEY>".to_string()
        })?;

        let provider = match get_string(&dict, "provider") {
            Some(p) => Provider::parse(&p)?,
            None => {
                let base = get_string(&dict, "api_base").unwrap_or_default();
                Provider::infer_from_base(&base)
            }
        };

        let api_base = get_string(&dict, "api_base")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| provider.default_api_base().to_string());

        let model = get_string(&dict, "model")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| provider.default_model().to_string());

        if provider == Provider::Custom && (api_base.is_empty() || model.is_empty()) {
            return Err(
                "provider=custom exige --api-base e --model. Ex.:\n  \
                 hermes-cli config --provider custom --api-base https://…/v1 --model meu-modelo --api-key …"
                    .into(),
            );
        }

        Ok(Settings {
            provider,
            api_key,
            api_base,
            model,
        })
    }

    pub fn show() {
        let dict = read_dict();
        let path = paths::config_path();
        let base = get_string(&dict, "api_base").unwrap_or_default();
        let provider = get_string(&dict, "provider")
            .and_then(|p| Provider::parse(&p).ok())
            .unwrap_or_else(|| Provider::infer_from_base(&base));

        println!("config: {}", path.display());
        println!("  provider: {}", provider.as_str());
        println!(
            "  api_key:  {}",
            mask_key(get_string(&dict, "api_key").as_deref())
        );
        println!(
            "  api_base: {}",
            get_string(&dict, "api_base")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("(default: {})", provider.default_api_base()))
        );
        println!(
            "  model:    {}",
            get_string(&dict, "model")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("(default: {})", provider.default_model()))
        );
    }

    pub fn list_providers() {
        println!("Providers suportados:\n");
        for p in Provider::all() {
            println!("  {:10}  {}", p.as_str(), p.description());
            if !p.default_api_base().is_empty() {
                println!("              base:  {}", p.default_api_base());
                println!("              model: {}", p.default_model());
            } else {
                println!("              (defina --api-base e --model)");
            }
            println!();
        }
        println!("Exemplos:");
        println!("  hermes-cli config --provider gemini --api-key \"$GEMINI_API_KEY\"");
        println!("  hermes-cli config --provider claude --api-key \"$ANTHROPIC_API_KEY\"");
        println!("  hermes-cli config --provider grok --api-key \"$XAI_API_KEY\"");
        println!("  hermes-cli config --provider openai --model gpt-4o --api-key \"$OPENAI_API_KEY\"");
        println!(
            "  hermes-cli config --provider custom --api-base https://host/v1 --model foo --api-key …"
        );
    }

    /// Set provider and apply its default base URL + model.
    /// Call before `--api-base` / `--model` in the same command if you want overrides.
    pub fn save_provider(provider: &str) -> Result<(), String> {
        let p = Provider::parse(provider)?;
        let mut dict = read_dict();
        dict.insert("provider".to_string(), Value::String(p.as_str().to_string()));
        if !p.default_api_base().is_empty() {
            dict.insert(
                "api_base".to_string(),
                Value::String(p.default_api_base().to_string()),
            );
        }
        if !p.default_model().is_empty() {
            dict.insert(
                "model".to_string(),
                Value::String(p.default_model().to_string()),
            );
        }
        write_dict(dict)?;
        println!(
            "provider={} (api_base={}, model={})",
            p.as_str(),
            if p.default_api_base().is_empty() {
                "(defina com --api-base)"
            } else {
                p.default_api_base()
            },
            if p.default_model().is_empty() {
                "(defina com --model)"
            } else {
                p.default_model()
            }
        );
        println!("salvo em {}", paths::config_path().display());
        Ok(())
    }

    pub fn save_api_key(api_key: &str) -> Result<(), String> {
        let mut dict = read_dict();
        dict.insert("api_key".to_string(), Value::String(api_key.to_string()));
        write_dict(dict)?;
        println!("api_key saved to {}", paths::config_path().display());
        Ok(())
    }

    pub fn save_api_base(api_base: &str) -> Result<(), String> {
        let mut dict = read_dict();
        dict.insert("api_base".to_string(), Value::String(api_base.to_string()));
        write_dict(dict)?;
        println!("api_base saved to {}", paths::config_path().display());
        Ok(())
    }

    pub fn save_model(model: &str) -> Result<(), String> {
        let mut dict = read_dict();
        dict.insert("model".to_string(), Value::String(model.to_string()));
        write_dict(dict)?;
        println!("model saved to {}", paths::config_path().display());
        Ok(())
    }
}

fn mask_key(key: Option<&str>) -> String {
    match key {
        None => "(not set)".into(),
        Some(k) if k.len() <= 8 => "********".into(),
        Some(k) => format!("{}…{}", &k[..4], &k[k.len() - 4..]),
    }
}

#[allow(dead_code)]
pub fn config_path_public() -> PathBuf {
    paths::config_path()
}
