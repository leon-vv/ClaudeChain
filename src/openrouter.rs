//! OpenRouter support: model discovery, per-model Codex metadata and pricing.
//!
//! OpenRouter models run through the Codex CLI as a custom OpenAI-compatible
//! provider (like llama.cpp). `openrouter:<model ID>` selects one. The API key
//! is stored in the user's account state (entered from the settings gear) and
//! passed to Codex only through its environment, never through CLI arguments.

use std::process::Stdio;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::codex;

/// Prefix that selects OpenRouter and is removed before calling Codex.
pub const MODEL_PREFIX: &str = "openrouter:";
/// The environment variable Codex reads the API key from. Passed only for
/// OpenRouter runs and hidden from the agent's shell commands.
pub const KEY_ENV: &str = "CLAUDECHAIN_OPENROUTER_API_KEY";
pub const DEFAULT_URL: &str = "https://openrouter.ai/api/v1";

/// The OpenRouter OpenAI-compatible API base URL, including `/v1`.
pub fn base_url() -> String {
    let url = std::env::var("CLAUDECHAIN_OPENROUTER_URL").unwrap_or_else(|_| DEFAULT_URL.into());
    normalize_url(&url)
}

fn normalize_url(url: &str) -> String {
    let base = url.trim().trim_end_matches('/');
    format!("{}/v1", base.strip_suffix("/v1").unwrap_or(base))
}

/// Fetch `/models` from OpenRouter. The key is only needed for custom
/// endpoints; it is sent through curl's config on stdin so it stays out of
/// the process arguments.
pub async fn models(api_key: Option<&str>) -> Option<Value> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.args([
        "-q",
        "--fail",
        "--silent",
        "--max-time",
        "10",
        "--max-filesize",
        "4194304",
        "--proto",
        "=http,https",
        "--config",
        "-",
        "--url",
    ])
    .arg(format!("{}/models", base_url()))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    if let Some(key) = api_key {
        if let Some(mut stdin) = child.stdin.take() {
            let key = key.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], "");
            let line = format!("header = \"Authorization: Bearer {key}\"\n");
            let _ = stdin.write_all(line.as_bytes()).await;
        }
    } else {
        drop(child.stdin.take());
    }
    let output = child.wait_with_output().await.ok().filter(|o| o.status.success())?;
    serde_json::from_slice(&output.stdout).ok()
}

/// `openrouter:<id>` entries for the model picker, preserving the server's
/// case-sensitive IDs.
pub fn ids(response: &Value) -> Option<Vec<String>> {
    let data = response.get("data")?.as_array()?;
    Some(
        data.iter()
            .filter_map(|m| m.get("id")?.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.starts_with('-') && !id.chars().any(char::is_whitespace))
            .map(|id| format!("{MODEL_PREFIX}{id}"))
            .collect(),
    )
}

fn find_model<'a>(id: &str, models: &'a Value) -> Option<&'a Value> {
    let data = models["data"].as_array()?;
    data.iter().find(|m| m["id"].as_str() == Some(id) || m["canonical_slug"].as_str() == Some(id))
}

/// Write per-run `model_catalog.json` metadata for Codex, using the runtime
/// context window and input modalities reported by OpenRouter.
pub fn add_catalog(
    args: &mut Vec<String>,
    id: &str,
    models: &Value,
    run_dir: &std::path::Path,
) -> Result<()> {
    codex::add_catalog(args, &catalog(id, models), run_dir)
}

fn catalog(id: &str, models: &Value) -> Value {
    let model = find_model(id, models);
    let context = model.and_then(|m| m["context_length"].as_u64()).filter(|n| *n > 0);
    let mut inputs = vec!["text"];
    if model
        .and_then(|m| m["architecture"]["input_modalities"].as_array())
        .is_some_and(|modes| modes.iter().any(|mode| mode == "image"))
    {
        inputs.push("image");
    }
    json!({"models": [{
        "slug": id,
        "display_name": model.and_then(|m| m["name"].as_str()).unwrap_or(id),
        "visibility": "list",
        "priority": 1,
        "supported_in_api": true,
        "supported_reasoning_levels": [],
        "shell_type": "unified_exec",
        "support_verbosity": false,
        "base_instructions": "You are a coding agent. Use the available tools to complete the task in the current repository. Follow the developer instructions and verify your work.",
        "truncation_policy": {"mode": "tokens", "limit": 10000},
        "context_window": context,
        "experimental_supported_tools": [],
        "input_modalities": inputs
    }]})
}

/// Convert OpenRouter's per-token prices (USD strings) into Codex's per-million
/// token `Price`. Missing cache prices fall back to the input price.
pub fn price(id: &str, models: &Value) -> Option<codex::Price> {
    let pricing = &find_model(id, models)?["pricing"];
    let per_million = |key: &str| -> Option<f64> {
        let v = pricing[key]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| pricing[key].as_f64())?;
        (v.is_finite() && v >= 0.0).then_some(v * 1_000_000.0)
    };
    let input = per_million("prompt")?;
    let output = per_million("completion")?;
    let cached_input = per_million("input_cache_read").unwrap_or(input);
    let cache_write = per_million("input_cache_write").unwrap_or(input);
    Some(codex::Price { input, cached_input, cache_write, output })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        json!({"data": [
            {
                "id": "anthropic/claude-sonnet-4",
                "canonical_slug": "anthropic/claude-sonnet-4-20250514",
                "name": "Anthropic: Claude Sonnet 4",
                "context_length": 200000,
                "architecture": {"input_modalities": ["text", "image", "file"]},
                "pricing": {
                    "prompt": "0.000003",
                    "completion": "0.000015",
                    "input_cache_read": "0.0000003",
                    "input_cache_write": "0.00000375"
                }
            },
            {"id": "meta/llama-4", "name": "Llama 4", "pricing": {"prompt": "0", "completion": "0"}},
            {"id": "no-price"},
        ]})
    }

    #[test]
    fn discovery_preserves_ids_and_filters_bad_entries() {
        let response = json!({"data": [
            {"id": "anthropic/claude-sonnet-4"},
            {},
            {"id": " "},
            {"id": "-x"},
            {"id": "bad id"},
            {"id": "meta/llama-4"}
        ]});
        assert_eq!(
            ids(&response).unwrap(),
            ["openrouter:anthropic/claude-sonnet-4", "openrouter:meta/llama-4"]
        );
        assert_eq!(ids(&json!({"error": "offline"})), None);
    }

    #[test]
    fn catalog_uses_model_metadata() {
        let models = fixture();
        let meta = catalog("anthropic/claude-sonnet-4", &models);
        let entry = &meta["models"][0];
        assert_eq!(entry["slug"], "anthropic/claude-sonnet-4");
        assert_eq!(entry["display_name"], "Anthropic: Claude Sonnet 4");
        assert_eq!(entry["context_window"], 200000);
        assert_eq!(entry["input_modalities"], json!(["text", "image"]));

        let alias = catalog("anthropic/claude-sonnet-4-20250514", &models);
        assert_eq!(alias["models"][0]["context_window"], 200000);
        let unknown = catalog("manual/model", &models);
        assert!(unknown["models"][0]["context_window"].is_null());
        assert_eq!(unknown["models"][0]["input_modalities"], json!(["text"]));
    }

    #[test]
    fn pricing_converts_per_token_to_per_million() {
        let p = price("anthropic/claude-sonnet-4", &fixture()).unwrap();
        assert_eq!(p.input, 3.0);
        assert_eq!(p.output, 15.0);
        assert_eq!(p.cached_input, 0.3);
        assert_eq!(p.cache_write, 3.75);
        let free = price("meta/llama-4", &fixture()).unwrap();
        assert_eq!((free.input, free.cached_input, free.cache_write, free.output), (0.0, 0.0, 0.0, 0.0));
        assert!(price("no-price", &fixture()).is_none());
        assert!(price("missing", &fixture()).is_none());
    }

    #[test]
    fn base_url_normalizes_v1() {
        assert_eq!(normalize_url("https://openrouter.ai/api/v1/"), "https://openrouter.ai/api/v1");
        assert_eq!(normalize_url("http://spark:9000/api"), "http://spark:9000/api/v1");
    }
}
