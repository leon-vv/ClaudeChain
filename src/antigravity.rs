//! Runs agents through the Antigravity CLI (`agy`), for Gemini models and for
//! any model written as `agy:<model>` (see `config::provider`).
//!
//! `agy --input-format stream-json --output-format stream-json` reads user
//! messages as NDJSON on stdin (one turn per message) and prints its own
//! events: `init`, `step_update` (agent responses with text deltas and usage,
//! tool steps) and `result`. `Translator` turns them into the Claude
//! stream-json shapes the rest of ClaudeChain understands; the raw events are
//! kept in events.jsonl next to the translated ones.
//!
//! Differences from Claude: `agy` has no system prompt flag, so the system
//! prompt is put in front of the first user message (`initial_prompt`). It has
//! no per-tool allow list; the permission mode picks its mode and sandbox
//! (`mode_args`). It reports token usage but no cost.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use serde_json::{Value, json};

/// Prefix that sends a model to Antigravity whatever its name, e.g.
/// `agy:claude-sonnet-4-6`. Stripped before the model is passed to `agy`.
pub const MODEL_PREFIX: &str = "agy:";

/// The model id `agy --model` expects: without `MODEL_PREFIX`.
pub fn model_id(model: &str) -> &str {
    let m = model.trim();
    m.strip_prefix(MODEL_PREFIX).unwrap_or(m)
}

/// What `args` needs to build an `agy` command line.
pub struct Invocation<'a> {
    pub model: &'a str,
    pub effort: Option<&'a str>,
    /// The step's Claude permission mode, mapped by `mode_args`.
    pub permission_mode: &'a str,
    /// Directories outside the working directory the agent may use.
    pub add_dirs: &'a [&'a Path],
    /// Conversation id of an earlier run to continue.
    pub resume: Option<&'a str>,
}

/// `agy` flags for a Claude permission mode. Print mode can't answer
/// permission prompts, so every mode except "plan" auto-approves tools; only
/// "bypassPermissions" also drops `agy`'s terminal sandbox.
pub fn mode_args(permission_mode: &str) -> &'static [&'static str] {
    match permission_mode {
        "plan" => &["--mode", "plan"],
        "bypassPermissions" => &["--dangerously-skip-permissions"],
        _ => &["--dangerously-skip-permissions", "--sandbox"],
    }
}

/// Arguments for `agy`. The prompt and any later human messages are sent on
/// stdin as stream-json (`user_message`); `-p=` (an empty print prompt) puts
/// it in print mode. Slash commands are disabled so a prompt starting with
/// "/" is taken literally.
pub fn args(inv: &Invocation) -> Vec<String> {
    let mut a: Vec<String> = [
        "-p=",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--disable-slash-commands",
        "--model",
        model_id(inv.model),
    ]
    .map(String::from)
    .to_vec();
    a.extend(mode_args(inv.permission_mode).iter().map(|s| s.to_string()));
    for dir in inv.add_dirs {
        a.push("--add-dir".into());
        a.push(dir.display().to_string());
    }
    if let Some(effort) = inv.effort {
        a.push("--effort".into());
        a.push(effort.into());
    }
    if let Some(id) = inv.resume {
        a.push("--conversation".into());
        a.push(id.into());
    }
    a
}

/// The first message of a run. A resumed conversation already has the
/// system prompt, so it is only added to new ones.
pub fn initial_prompt(system_prompt: &str, prompt: &str, resumed: bool) -> String {
    if resumed {
        prompt.to_string()
    } else {
        format!("<system-instructions>\n{system_prompt}\n</system-instructions>\n\n{prompt}")
    }
}

/// One user message as an `agy` stream-json input line.
pub fn user_message(text: &str) -> String {
    json!({"event": "user", "message": {"role": "user", "content": text}}).to_string()
}

/// Turns `agy` stream-json events into Claude stream-json events.
pub struct Translator {
    model: String,
    started: Instant,
    /// Text deltas of agent responses still being written, by step index.
    text: HashMap<u64, String>,
    /// Tool steps whose tool_use event was already sent.
    open_tools: HashSet<u64>,
    last_message: Option<String>,
    session: Option<String>,
}

impl Translator {
    pub fn new(model: &str) -> Self {
        Self {
            model: model_id(model).into(),
            started: Instant::now(),
            text: HashMap::new(),
            open_tools: HashSet::new(),
            last_message: None,
            session: None,
        }
    }

    /// The Claude-shaped events for one `agy` event (often none).
    pub fn translate(&mut self, ev: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        match ev["event"].as_str().unwrap_or("") {
            "init" => {
                let id = ev["conversation_id"].as_str().unwrap_or_default().to_string();
                out.push(tag(json!({
                    "type": "system",
                    "subtype": "init",
                    "session_id": id,
                    "model": self.model,
                    "permissionMode": format!("antigravity {}", ev["init"]["permission_mode"].as_str().unwrap_or("")),
                    "tools": ev["init"]["tools"],
                })));
                self.session = Some(id);
            }
            "step_update" => self.step(&ev["step_update"], &mut out),
            "result" => out.push(self.result(&ev["result"])),
            "error" => {
                let msg = ev["error"]["message"].as_str().or(ev["message"].as_str()).unwrap_or("error");
                out.push(warning(&format!("Antigravity: {msg}")));
            }
            _ => {}
        }
        out
    }

    fn step(&mut self, s: &Value, out: &mut Vec<Value>) {
        if self.session.is_none() {
            self.session = s["conversation_id"].as_str().map(String::from);
        }
        let index = s["step_index"].as_u64().unwrap_or(0);
        let state = s["state"].as_str().unwrap_or("");
        let finished = state != "ACTIVE";
        match s["step_type"].as_str().unwrap_or("") {
            "agent_response" => {
                if let Some(delta) = s["text_delta"].as_str() {
                    self.text.entry(index).or_default().push_str(delta);
                }
                if !finished {
                    return;
                }
                let text = self.text.remove(&index).unwrap_or_default();
                let content = if text.trim().is_empty() { vec![] } else { vec![json!({"type": "text", "text": text.clone()})] };
                if !content.is_empty() {
                    self.last_message = Some(text);
                }
                let mut msg = json!({"id": format!("agy-{index}"), "role": "assistant", "content": content});
                if s.get("usage").is_some_and(Value::is_object) {
                    msg["usage"] = usage(&s["usage"]);
                }
                if msg["content"].as_array().is_some_and(|c| !c.is_empty()) || msg.get("usage").is_some() {
                    out.push(tag(json!({"type": "assistant", "message": msg})));
                }
            }
            "tool" => {
                let info = &s["tool_info"];
                let raw = s["tool_name"].as_str().or(info["name"].as_str()).unwrap_or("tool");
                let id = format!("agy-tool-{index}");
                if !self.open_tools.contains(&index) {
                    let (name, input) = tool_call(raw, &info["parameters"]);
                    out.push(tag(json!({"type": "assistant", "message": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": id, "name": name, "input": input}
                    ]}})));
                    self.open_tools.insert(index);
                }
                if !finished {
                    return;
                }
                self.open_tools.remove(&index);
                let (content, is_error) = tool_output(raw, state, info);
                out.push(tag(json!({
                    "type": "user",
                    "message": {"role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": content,
                        "is_error": is_error,
                    }]},
                })));
            }
            _ => {}
        }
    }

    fn result(&self, r: &Value) -> Value {
        let is_error = r["status"].as_str() != Some("SUCCESS");
        let text = if is_error {
            r["error"].as_str().filter(|e| !e.is_empty()).or(r["response"].as_str()).unwrap_or("Antigravity run failed")
        } else {
            r["response"].as_str().or(self.last_message.as_deref()).unwrap_or_default()
        };
        let session = r["conversation_id"].as_str().map(String::from).or_else(|| self.session.clone());
        let duration_ms = r["duration_seconds"]
            .as_f64()
            .map(|s| (s * 1000.0).round() as u64)
            .unwrap_or_else(|| self.started.elapsed().as_millis() as u64);
        tag(json!({
            "type": "result",
            "subtype": if is_error { "error" } else { "success" },
            "is_error": is_error,
            "result": text,
            "session_id": session,
            "num_turns": r["num_turns"].as_u64().unwrap_or(1).max(1),
            "duration_ms": duration_ms,
            "total_cost_usd": Value::Null,
            "usage": usage(&r["usage"]),
        }))
    }
}

/// `agy` usage as Claude usage. Like Claude, `agy` counts cache reads apart
/// from input; thinking tokens are reported apart from output and are added
/// to it, as Claude counts them.
fn usage(u: &Value) -> Value {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    json!({
        "input_tokens": n("input_tokens"),
        "cache_read_input_tokens": n("cache_read_tokens"),
        "cache_creation_input_tokens": 0,
        "output_tokens": n("output_tokens") + n("thinking_tokens"),
    })
}

/// Claude tool name and input for an `agy` tool, so the UI shows familiar
/// names. The original parameters are kept; unknown tools keep their name.
fn tool_call(name: &str, params: &Value) -> (String, Value) {
    let mut input = if params.is_object() { params.clone() } else { json!({}) };
    let path = params["Path"].as_str().or(params["AbsolutePath"].as_str()).or(params["TargetFile"].as_str());
    let claude = match name {
        "run_command" => {
            input["command"] = params["CommandLine"].clone();
            "Bash"
        }
        "read_file" | "view_file" => "Read",
        "write_file" | "write_to_file" => "Write",
        "replace_file_content" | "multi_replace_file_content" | "edit_file" | "sed_file" => "Edit",
        "grep_search" => "Grep",
        "find_by_name" => "Glob",
        "list_dir" => "LS",
        "search_web" => "WebSearch",
        "read_url_content" => "WebFetch",
        other => return (other.to_string(), input),
    };
    if let Some(p) = path {
        input["file_path"] = p.into();
    }
    (claude.to_string(), input)
}

/// Result text of a finished tool step and whether it failed. Commands
/// report their exit code inside the output text.
fn tool_output(name: &str, state: &str, info: &Value) -> (String, bool) {
    let failed = state != "DONE";
    let text = match &info["output"] {
        Value::String(s) => s.clone(),
        Value::Null => if failed { state.to_lowercase() } else { "done".into() },
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    let exit_error = name == "run_command" && exit_code(&text).is_some_and(|c| c != 0);
    (text, failed || exit_error)
}

/// The N in "Command exited with code N".
fn exit_code(text: &str) -> Option<i64> {
    let rest = &text[text.find("exited with code ")? + "exited with code ".len()..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '-')).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn warning(text: &str) -> Value {
    tag(crate::runner::local_event("antigravity_error", text))
}

/// Marks translated events so the UI can tell them apart.
fn tag(mut ev: Value) -> Value {
    ev["source"] = "antigravity".into();
    ev
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(t: &mut Translator, lines: &str) -> Vec<Value> {
        lines.lines().flat_map(|l| t.translate(&serde_json::from_str(l).unwrap())).collect()
    }

    /// Recorded from `agy` 1.5.18 (tool list shortened).
    const RUN: &str = r#"{"event":"init","conversation_id":"596dd46f","init":{"cwd":"/tmp/agyprobe","tools":["run_command","view_file"],"permission_mode":"always-proceed"}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":1,"state":"DONE","step_type":"agent_response","duration_seconds":1.49,"usage":{"input_tokens":10117,"output_tokens":46,"thinking_tokens":16,"cache_read_tokens":0,"total_tokens":10163}}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/agyprobe/in.txt"}}}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","duration_seconds":0.017,"tool_info":{"name":"read_file","parameters":{"Path":"/tmp/agyprobe/in.txt"},"output":"1 lines, 6 bytes"}}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":7,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls"}}}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":7,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.098,"tool_info":{"name":"run_command","parameters":{"CommandLine":"ls"},"output":"Created At: 2026-11-26T23:08:13-08:00\nCompleted At: 2026-11-26T23:08:13-08:00\nCommand exited with code 0.\n\nCommand output:\nin.txt\tout.txt\r\n"}}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":8,"state":"ACTIVE","step_type":"agent_response","text_delta":"Read in.txt "}}
{"event":"step_update","step_update":{"conversation_id":"596dd46f","step_index":8,"state":"DONE","step_type":"agent_response","text_delta":"and ran `ls`.","duration_seconds":5.36,"usage":{"input_tokens":2193,"output_tokens":73,"thinking_tokens":10,"cache_read_tokens":8528,"total_tokens":2266}}}
{"event":"result","result":{"conversation_id":"596dd46f","status":"SUCCESS","response":"Read in.txt and ran `ls`.","duration_seconds":11.81,"num_turns":1,"usage":{"input_tokens":16868,"output_tokens":284,"thinking_tokens":109,"cache_read_tokens":24800,"total_tokens":17152}}}"#;

    #[test]
    fn translates_a_run() {
        let mut t = Translator::new("agy:gemini-3.8-flash-low");
        let out = run(&mut t, RUN);
        assert_eq!(out[0]["type"], "system");
        assert_eq!(out[0]["session_id"], "596dd46f");
        assert_eq!(out[0]["model"], "gemini-3.8-flash-low");
        // An agent response without text still reports its usage.
        assert_eq!(out[1]["message"]["id"], "agy-1");
        assert_eq!(out[1]["message"]["usage"]["output_tokens"], 62);
        assert_eq!(out[2]["message"]["content"][0]["name"], "Read");
        assert_eq!(out[2]["message"]["content"][0]["input"]["file_path"], "/tmp/agyprobe/in.txt");
        assert_eq!(out[3]["message"]["content"][0]["tool_use_id"], "agy-tool-2");
        assert_eq!(out[3]["message"]["content"][0]["content"], "1 lines, 6 bytes");
        assert_eq!(out[4]["message"]["content"][0]["input"]["command"], "ls");
        assert_eq!(out[5]["message"]["content"][0]["is_error"], false);
        assert_eq!(out[6]["message"]["content"][0]["text"], "Read in.txt and ran `ls`.");
        assert_eq!(out[6]["message"]["usage"]["cache_read_input_tokens"], 8528);
        let result = out.last().unwrap();
        assert_eq!(out.len(), 8);
        assert_eq!(result["type"], "result");
        assert_eq!(result["is_error"], false);
        assert_eq!(result["result"], "Read in.txt and ran `ls`.");
        assert_eq!(result["session_id"], "596dd46f");
        assert_eq!(result["duration_ms"], 11810);
        assert_eq!(result["usage"]["input_tokens"], 16868);
        assert_eq!(result["usage"]["cache_read_input_tokens"], 24800);
        assert_eq!(result["usage"]["output_tokens"], 393);
        assert!(result["total_cost_usd"].is_null());
        assert!(out.iter().all(|e| e["source"] == "antigravity"));
    }

    #[test]
    fn token_meter_counts_translated_events() {
        let mut t = Translator::new("gemini-3.8-flash-low");
        let mut meter = crate::store::TokenMeter::default();
        for ev in run(&mut t, RUN) {
            meter.observe(&ev);
        }
        let total = meter.total();
        assert_eq!((total.input, total.output, total.cache_read), (16868, 393, 24800));
    }

    #[test]
    fn failed_command_and_error_result() {
        let mut t = Translator::new("m");
        let out = run(
            &mut t,
            r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":3,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"false"},"output":"Command exited with code 1.\n"}}}
{"event":"result","result":{"conversation_id":"c1","status":"ERROR","response":"","error":"stream input message is missing the \"event\" field","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"finished_reason":"error"}}"#,
        );
        // The tool_use is sent even when the ACTIVE update was missed.
        assert_eq!(out[0]["message"]["content"][0]["name"], "Bash");
        assert_eq!(out[1]["message"]["content"][0]["is_error"], true);
        assert_eq!(out[2]["is_error"], true);
        assert_eq!(out[2]["result"], "stream input message is missing the \"event\" field");
        assert_eq!(out[2]["session_id"], "c1");
        assert_eq!(out[2]["num_turns"], 1);
    }

    #[test]
    fn builds_args() {
        let item = Path::new("/data/items/item-1");
        let a = args(&Invocation {
            model: "agy:claude-sonnet-4-6",
            effort: Some("high"),
            permission_mode: "dontAsk",
            add_dirs: &[item],
            resume: Some("abc"),
        });
        assert_eq!(a[0], "-p=");
        let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
        assert_eq!(a[pos("--model") + 1], "claude-sonnet-4-6");
        assert_eq!(a[pos("--input-format") + 1], "stream-json");
        assert_eq!(a[pos("--add-dir") + 1], "/data/items/item-1");
        assert_eq!(a[pos("--effort") + 1], "high");
        assert_eq!(a[pos("--conversation") + 1], "abc");
        assert!(a.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(a.contains(&"--sandbox".to_string()));

        let plan = args(&Invocation { model: "gemini-4-hydrogen-high", effort: None, permission_mode: "plan", add_dirs: &[], resume: None });
        assert!(!plan.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(plan.contains(&"plan".to_string()));
        assert!(!plan.contains(&"--conversation".to_string()));
        let bypass = mode_args("bypassPermissions");
        assert!(!bypass.contains(&"--sandbox"));
    }

    #[test]
    fn prompt_and_messages() {
        assert!(initial_prompt("SYS", "do it", false).starts_with("<system-instructions>\nSYS\n"));
        assert!(initial_prompt("SYS", "do it", false).ends_with("do it"));
        assert_eq!(initial_prompt("SYS", "do it", true), "do it");
        let m: Value = serde_json::from_str(&user_message("hi")).unwrap();
        assert_eq!(m["event"], "user");
        assert_eq!(m["message"]["content"], "hi");
        assert_eq!(exit_code("Command exited with code 127.\n"), Some(127));
        assert_eq!(exit_code("no code"), None);
    }
}
