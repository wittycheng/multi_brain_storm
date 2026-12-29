use crate::model::ProviderKind;
use crate::provider::acp::probe_acp_blocking;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct ModelOption {
    pub id: String,
    pub display_name: String,
    pub efforts: Vec<String>,
}

pub fn discover_models(provider: ProviderKind) -> Vec<ModelOption> {
    discover_models_for_member(provider, None, ".")
}

pub fn discover_models_for_member(
    provider: ProviderKind,
    acp_command: Option<&[String]>,
    cwd: &str,
) -> Vec<ModelOption> {
    if provider == ProviderKind::Acp {
        if let Some(cmd) = acp_command.filter(|c| !c.is_empty()) {
            if let Ok(info) = probe_acp_blocking(cmd, cwd) {
                if !info.models.is_empty() {
                    return info.models;
                }
            }
        }
        return vec![ModelOption {
            id: "default".to_string(),
            display_name: "ACP server default".to_string(),
            efforts: default_efforts(ProviderKind::Acp),
        }];
    }

    let mut out = vec![ModelOption {
        id: "default".to_string(),
        display_name: "CLI default (use native config)".to_string(),
        efforts: default_efforts(provider),
    }];

    match provider {
        ProviderKind::Codex => out.extend(discover_codex_models()),
        ProviderKind::Agy => out.extend(discover_agy_models()),
        ProviderKind::Claude => out.extend(default_claude_models()),
        ProviderKind::Acp => {}
    }
    out
}

pub fn default_efforts(provider: ProviderKind) -> Vec<String> {
    match provider {
        ProviderKind::Codex => vec![
            "default", "low", "medium", "high", "xhigh", "max", "ultra",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        ProviderKind::Agy => vec!["default", "none", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(String::from)
            .collect(),
        ProviderKind::Claude => vec!["default", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(String::from)
            .collect(),
        ProviderKind::Acp => vec!["default".to_string()],
    }
}

fn codex_home() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("CODEX_HOME") {
        Some(PathBuf::from(custom))
    } else {
        dirs::home_dir().map(|h| h.join(".codex"))
    }
}

pub fn discover_codex_models() -> Vec<ModelOption> {
    let mut results = Vec::new();
    if let Some(home) = codex_home() {
        let cache_path = home.join("models_cache.json");
        if let Ok(raw) = fs::read_to_string(&cache_path) {
            results = parse_codex_models_cache(&raw);
        }
        if results.is_empty() {
            if let Ok(cfg) = fs::read_to_string(home.join("config.toml")) {
                if let Some(m) = parse_toml_string_key(&cfg, "model") {
                    results.push(ModelOption {
                        display_name: format!("{m} (from config.toml)"),
                        id: m,
                        efforts: default_efforts(ProviderKind::Codex),
                    });
                }
            }
        }
    }

    if results.is_empty() {
        for (slug, name) in [
            ("gpt-5.4", "GPT-5.4"),
            ("gpt-5.3-codex", "GPT-5.3-Codex"),
            ("o3", "o3"),
        ] {
            results.push(ModelOption {
                id: slug.to_string(),
                display_name: name.to_string(),
                efforts: default_efforts(ProviderKind::Codex),
            });
        }
    }
    results
}

pub fn parse_codex_models_cache(raw: &str) -> Vec<ModelOption> {
    // models_cache.json can occasionally have trailing bytes; decode only the first JSON value.
    let mut stream = serde_json::Deserializer::from_str(raw).into_iter::<Value>();
    let Some(Ok(root)) = stream.next() else {
        return Vec::new();
    };
    let Some(models) = root.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for m in models {
        if m.get("visibility").and_then(|v| v.as_str()) == Some("hide") {
            continue;
        }
        let Some(slug) = m.get("slug").and_then(|v| v.as_str()) else {
            continue;
        };
        let display_name = m
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or(slug)
            .to_string();

        let mut efforts = vec!["default".to_string()];
        if let Some(levels) = m
            .get("supported_reasoning_levels")
            .and_then(|v| v.as_array())
        {
            for lvl in levels {
                if let Some(e) = lvl.get("effort").and_then(|v| v.as_str()) {
                    if !efforts.iter().any(|x| x == e) {
                        efforts.push(e.to_string());
                    }
                }
            }
        }
        if efforts.len() == 1 {
            efforts = default_efforts(ProviderKind::Codex);
        }

        out.push(ModelOption {
            id: slug.to_string(),
            display_name,
            efforts,
        });
    }
    out
}

fn parse_toml_string_key(cfg: &str, key: &str) -> Option<String> {
    for line in cfg.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix(key) {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let val = val.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

pub fn discover_agy_models() -> Vec<ModelOption> {
    let output = Command::new("agy").arg("models").output();
    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_agy_models_output(&text)
}

pub fn parse_agy_models_output(text: &str) -> Vec<ModelOption> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        // Strip any carriage-return spinner prefix if present.
        let clean = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        if clean.is_empty() || clean.starts_with("Fetching ") {
            continue;
        }
        let (id, display_name) = if let Some((left, right)) = clean.split_once('\t') {
            (left.trim(), right.trim())
        } else {
            let mut parts = clean.splitn(2, char::is_whitespace);
            let left = parts.next().unwrap_or("").trim();
            let right = parts.next().unwrap_or(left).trim();
            (left, right)
        };
        if id.is_empty() || id.contains(' ') {
            continue;
        }
        out.push(ModelOption {
            id: id.to_string(),
            display_name: if display_name.is_empty() {
                id.to_string()
            } else {
                display_name.to_string()
            },
            // Agy model IDs generally carry their own effort suffix, while --effort remains optional.
            efforts: default_efforts(ProviderKind::Agy),
        });
    }
    out
}

fn default_claude_models() -> Vec<ModelOption> {
    let efforts = default_efforts(ProviderKind::Claude);
    [
        ("opus", "Claude Opus"),
        ("sonnet", "Claude Sonnet"),
        ("haiku", "Claude Haiku"),
    ]
    .into_iter()
    .map(|(id, name)| ModelOption {
        id: id.to_string(),
        display_name: name.to_string(),
        efforts: efforts.clone(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_tsv_and_ignores_spinner() {
        let sample = "\r⠋ Fetching available models...\rFetching available models...\n\
gemini-2.5-pro\tGemini 2.5 Pro\n\
claude-sonnet-4\tClaude Sonnet 4\n";
        let list = parse_agy_models_output(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "gemini-2.5-pro");
        assert_eq!(list[0].display_name, "Gemini 2.5 Pro");
        assert_eq!(list[1].id, "claude-sonnet-4");
    }

    #[test]
    fn parses_codex_cache_even_with_trailing_data() {
        let sample = r#"{"models":[{"slug":"gpt-5.4","display_name":"GPT-5.4","visibility":"list","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},{"slug":"hidden-1","visibility":"hide"}]}{"extra":true}"#;
        let list = parse_codex_models_cache(sample);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "gpt-5.4");
        assert_eq!(list[0].efforts, vec!["default", "low", "high"]);
    }
}
