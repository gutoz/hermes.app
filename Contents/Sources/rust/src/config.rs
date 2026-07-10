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

#[derive(Debug, Clone)]
pub struct Settings {
    pub api_key: String,
    pub api_base: String,
    pub model: String,
}

impl Settings {
    pub fn load() -> Result<Self, String> {
        let dict = read_dict();
        let api_key = get_string(&dict, "api_key")
            .ok_or_else(|| "api_key not set. Run: hermes-cli config --api-key <KEY>".to_string())?;
        let api_base = get_string(&dict, "api_base")
            .unwrap_or_else(|| "https://api.x.ai/v1".to_string());
        let model = get_string(&dict, "model").unwrap_or_else(|| "grok-2-latest".to_string());
        Ok(Settings {
            api_key,
            api_base,
            model,
        })
    }

    pub fn show() {
        let dict = read_dict();
        let path = paths::config_path();
        println!("config: {}", path.display());
        println!(
            "  api_key:  {}",
            mask_key(get_string(&dict, "api_key").as_deref())
        );
        println!(
            "  api_base: {}",
            get_string(&dict, "api_base").unwrap_or_else(|| "(default)".into())
        );
        println!(
            "  model:    {}",
            get_string(&dict, "model").unwrap_or_else(|| "(default)".into())
        );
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
