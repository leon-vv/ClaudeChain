//! State that belongs to the user rather than to one repository: recently
//! opened repositories, the latest plan usage reported by Claude Code and by
//! Codex, the OpenRouter API key, and the threshold above which no new agent
//! runs are started. Stored in `~/.config/claudechain/state.json` with
//! owner-only permissions because it can hold the API key.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::write_atomic_private;

const MAX_RECENT: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Recent {
    pub repo: PathBuf,
    pub data: PathBuf,
    /// Main branch chosen for the repository; empty for entries saved
    /// before it could be chosen.
    #[serde(default)]
    pub main: String,
}

/// The `rate_limit_info` of the CLI's latest `rate_limit_event`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Limits {
    pub at: DateTime<Utc>,
    pub info: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    recent: Vec<Recent>,
    #[serde(default)]
    limits: Option<Limits>,
    /// Percentage of any plan window at which new runs are held back.
    #[serde(default)]
    pause_above: Option<f64>,
    /// Set by the human from the toolbar: no new runs start until cleared.
    #[serde(default)]
    manual_pause: bool,
    /// Latest Codex plan usage (from its session logs), in the same
    /// `unifiedWindows` shape as `limits`.
    #[serde(default)]
    codex_limits: Option<Limits>,
    /// OpenRouter API key entered from the settings gear. Kept out of pipeline
    /// files and bundles; never sent back to the browser.
    #[serde(default)]
    openrouter_api_key: Option<String>,
    /// llama.cpp server URL entered from the settings gear. Kept out of
    /// pipeline files and bundles.
    #[serde(default)]
    llama_url: Option<String>,
}

#[cfg_attr(test, derive(Default))]
pub struct Account {
    saved: Mutex<Saved>,
    /// After the human stops an item, only that item may start new runs until
    /// they decide (on closing its details) whether the queue should go on.
    /// Not persisted.
    hold_for: Mutex<Option<String>>,
}

fn state_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("claudechain").join("state.json"))
}

pub fn window_name(key: &str) -> String {
    match key {
        "five_hour" => "5-hour".into(),
        "seven_day" => "weekly".into(),
        other => other.replace('_', " "),
    }
}

impl Account {
    pub fn load() -> Arc<Self> {
        let saved = state_file()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Arc::new(Self { saved: Mutex::new(saved), hold_for: Mutex::new(None) })
    }

    fn save(saved: &Saved) {
        let Some(path) = state_file() else { return };
        let json = serde_json::to_vec_pretty(saved).unwrap_or_default();
        if let Err(e) = write_atomic_private(&path, &json) {
            tracing::warn!("saving {}: {e:#}", path.display());
        }
    }

    pub fn recent(&self) -> Vec<Recent> {
        self.saved.lock().unwrap().recent.clone()
    }

    pub fn remember(&self, entry: Recent) {
        let mut saved = self.saved.lock().unwrap();
        saved.recent.retain(|r| r.repo != entry.repo);
        saved.recent.insert(0, entry);
        saved.recent.truncate(MAX_RECENT);
        Self::save(&saved);
    }

    pub fn limits(&self) -> Option<Limits> {
        self.saved.lock().unwrap().limits.clone()
    }

    /// Records a `rate_limit_info`; returns true when it differs from the last one.
    pub fn record_limits(&self, info: &Value) -> bool {
        let mut saved = self.saved.lock().unwrap();
        let changed = saved.limits.as_ref().is_none_or(|l| &l.info != info);
        saved.limits = Some(Limits { at: Utc::now(), info: info.clone() });
        if changed {
            Self::save(&saved);
        }
        changed
    }

    pub fn codex_limits(&self) -> Option<Limits> {
        self.saved.lock().unwrap().codex_limits.clone()
    }

    /// Records Codex usage reported at `at`; returns true when it is newer
    /// than the recorded one (older readings, e.g. from an older session
    /// log, are ignored).
    pub fn record_codex_limits(&self, at: DateTime<Utc>, info: Value) -> bool {
        let mut saved = self.saved.lock().unwrap();
        if saved.codex_limits.as_ref().is_some_and(|l| l.at >= at) {
            return false;
        }
        saved.codex_limits = Some(Limits { at, info });
        Self::save(&saved);
        true
    }

    pub fn forget_codex_limits(&self) {
        let mut saved = self.saved.lock().unwrap();
        saved.codex_limits = None;
        Self::save(&saved);
    }

    /// Forgets the recorded usage, e.g. after the user reset their limit
    /// outside ClaudeChain. The next agent run reports fresh values.
    pub fn forget_limits(&self) {
        let mut saved = self.saved.lock().unwrap();
        saved.limits = None;
        Self::save(&saved);
    }

    pub fn pause_above(&self) -> Option<f64> {
        self.saved.lock().unwrap().pause_above
    }

    pub fn set_pause_above(&self, value: Option<f64>) {
        let mut saved = self.saved.lock().unwrap();
        saved.pause_above = value.filter(|v| *v > 0.0);
        Self::save(&saved);
    }

    /// The stored OpenRouter key, falling back to `OPENROUTER_API_KEY` from the
    /// server environment when no key was entered in the UI.
    pub fn openrouter_key(&self) -> Option<String> {
        let stored = self.saved.lock().unwrap().openrouter_api_key.clone();
        stored
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .or_else(|| {
                std::env::var("OPENROUTER_API_KEY")
                    .ok()
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
            })
    }

    pub fn openrouter_configured(&self) -> bool {
        self.openrouter_key().is_some()
    }

    /// Sets or clears the stored OpenRouter key (an empty value clears it).
    pub fn set_openrouter_key(&self, key: Option<&str>) {
        let mut saved = self.saved.lock().unwrap();
        saved.openrouter_api_key =
            key.map(str::trim).filter(|k| !k.is_empty()).map(String::from);
        Self::save(&saved);
    }

    /// The llama.cpp server URL from settings, falling back to
    /// `CLAUDECHAIN_LLAMA_URL`, then `http://127.0.0.1:8080`.
    pub fn llama_url(&self) -> String {
        let stored = self.saved.lock().unwrap().llama_url.clone();
        stored
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .or_else(|| {
                std::env::var("CLAUDECHAIN_LLAMA_URL")
                    .ok()
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
            })
            .unwrap_or_else(|| "http://127.0.0.1:8080".into())
    }

    pub fn llama_url_configured(&self) -> bool {
        let stored = self.saved.lock().unwrap().llama_url.clone();
        stored.is_some_and(|u| !u.trim().is_empty())
            || std::env::var("CLAUDECHAIN_LLAMA_URL").is_ok_and(|u| !u.trim().is_empty())
    }

    /// Sets or clears the stored llama.cpp server URL (empty clears to default).
    pub fn set_llama_url(&self, url: Option<&str>) {
        let mut saved = self.saved.lock().unwrap();
        saved.llama_url = url
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(String::from);
        Self::save(&saved);
    }

    pub fn manual_paused(&self) -> bool {
        self.saved.lock().unwrap().manual_pause
    }

    pub fn set_manual_paused(&self, value: bool) {
        let mut saved = self.saved.lock().unwrap();
        if saved.manual_pause != value {
            saved.manual_pause = value;
            Self::save(&saved);
        }
    }

    /// The item that alone may start runs, if the human just stopped one.
    pub fn hold_for(&self) -> Option<String> {
        self.hold_for.lock().unwrap().clone()
    }

    pub fn set_hold_for(&self, id: Option<String>) {
        *self.hold_for.lock().unwrap() = id;
    }

    /// Why new runs should wait, if a plan window is exhausted or above the
    /// pause threshold. Windows whose reset time has passed no longer count.
    pub fn paused_reason(&self) -> Option<String> {
        let saved = self.saved.lock().unwrap();
        let info = &saved.limits.as_ref()?.info;
        let now = Utc::now().timestamp();
        let windows = info["unifiedWindows"].as_object()?;
        for (key, w) in windows {
            let resets = w["resetsAt"].as_i64().unwrap_or(0);
            if resets <= now {
                continue;
            }
            let pct = w["utilization"].as_f64().unwrap_or(0.0) * 100.0;
            if w["status"].as_str() == Some("rejected") {
                return Some(format!("{} limit reached", window_name(key)));
            }
            if let Some(limit) = saved.pause_above
                && pct >= limit
            {
                return Some(format!("{} limit at {pct:.0}% (pausing at {limit:.0}%)", window_name(key)));
            }
        }
        None
    }
}
