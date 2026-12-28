//! Owns all state: the pipeline, the work items and the running agents.
//! A scheduler loop starts queued items whenever a step has a free worker.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use crate::account::Account;
use crate::antigravity;
use crate::codex;
use crate::config::{self, CONFLICT_STEP, Pipeline, Provider, Step};
use crate::git;
use crate::openrouter;
use crate::runner::{self, Backend, RunControl, RunSpec};
use crate::store::{self, Item, Layout, Note, PendingResume, Run, SavedStatus, Status, TokenMeter, Transition};

/// Events pushed to the browser over SSE.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiEvent {
    Item { item: Box<Item> },
    ItemRemoved { id: String },
    Pipeline,
    /// Plan usage, the pause threshold, or the paused state changed.
    Limits { account: Value },
    /// A repository was opened, so the list of open/recent ones changed.
    Workspace,
    RunEvent { item: String, run: u32, event: Value },
}

/// A `UiEvent` on the shared channel, with the id of the repository it
/// belongs to. `None` is for everyone (account limits, the repo list).
#[derive(Debug, Clone)]
pub struct Envelope {
    pub repo: Option<String>,
    pub event: UiEvent,
}

impl Envelope {
    pub fn global(event: UiEvent) -> Self {
        Self { repo: None, event }
    }

    /// Whether a browser tab looking at repository `repo` wants this event.
    pub fn is_for(&self, repo: Option<&str>) -> bool {
        self.repo.is_none() || self.repo.as_deref() == repo
    }
}

pub struct App {
    /// Stable id of this repository + data directory (see `workspace::repo_id`).
    pub id: String,
    pub layout: Layout,
    pub claude: String,
    /// The Codex CLI, for steps on OpenAI models.
    pub codex: String,
    /// The Antigravity CLI, for steps on Gemini and `agy:` models.
    pub agy: String,
    pub pipeline: RwLock<Pipeline>,
    pub items: Mutex<BTreeMap<String, Item>>,
    running: Mutex<HashMap<String, RunControl>>,
    pub events: broadcast::Sender<Envelope>,
    wake: Notify,
    /// Set when the app is replaced (other main branch); the scheduler stops.
    closed: AtomicBool,
    pub(crate) study: Mutex<Option<(String, Arc<AtomicBool>)>>,
    pub account: Arc<Account>,
    /// Last reason the scheduler held runs back, to notice changes.
    paused: Mutex<Option<String>>,
}

/// A running agent, for the Resources page.
#[derive(Debug, Clone, Serialize)]
pub struct Agent {
    pub item: String,
    pub title: String,
    pub step: String,
    pub run: u32,
    pub pid: u32,
}

/// Account-level usage info as sent to the UI.
pub fn account_json(account: &Account) -> Value {
    json!({
        "limits": account.limits(),
        "codex_limits": account.codex_limits(),
        "pause_above": account.pause_above(),
        "paused": account.paused_reason(),
        "manual_paused": account.manual_paused(),
        "hold": account.hold_for(),
        "openrouter_configured": account.openrouter_configured(),
        "llama_url": account.llama_url(),
    })
}

/// What the human wants to do with a message typed in the run inspector.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageMode {
    /// Pick the best delivery: live while the agent runs, otherwise continue
    /// the run's session, otherwise keep it for the next run.
    Auto,
    /// Deliver into the running agent's session.
    Live,
    /// Resume a finished run's session with this message.
    Continue,
    /// Keep for the next run of this item.
    Note,
}

impl App {
    pub fn new(
        id: String,
        layout: Layout,
        claude: String,
        codex: String,
        agy: String,
        events: broadcast::Sender<Envelope>,
        account: Arc<Account>,
    ) -> Result<Arc<Self>> {
        let pipeline = config::load_or_init(&layout.data)?;
        let mut items = store::load_items(&layout)?;
        // Runs from before token tracking: count their tokens from the transcript.
        for item in items.values_mut() {
            let mut changed = false;
            for run in item.runs.iter_mut().filter(|r| r.tokens.is_none() && r.ended.is_some()) {
                let events = layout.run_dir(&item.id, run.n, &run.step).join("events.jsonl");
                let Ok(text) = std::fs::read_to_string(events) else { continue };
                let mut meter = TokenMeter::default();
                for line in text.lines() {
                    if let Ok(ev) = serde_json::from_str::<Value>(line) {
                        meter.observe(&ev);
                    }
                }
                run.tokens = Some(meter.total());
                changed = true;
            }
            if changed {
                store::save_item(&layout, item)?;
            }
        }
        // Agents don't survive a restart: requeue whatever was running.
        for item in items.values_mut() {
            if item.status == Status::Running {
                if let Some(run) = item.runs.last_mut().filter(|r| r.ended.is_none()) {
                    run.ended = Some(Utc::now());
                    run.failed = true;
                    run.outcome = Some("Interrupted (ClaudeChain restarted)".into());
                }
                if item.conflict_restore.is_some() {
                    // A merge-conflict run: the item goes back to where it was.
                    item.restore_after_conflict_run();
                } else {
                    item.status = Status::Queued;
                    item.approved = true;
                }
                store::save_item(&layout, item)?;
            }
        }
        Ok(Arc::new(Self {
            id,
            layout,
            claude,
            codex,
            agy,
            pipeline: RwLock::new(pipeline),
            items: Mutex::new(items),
            running: Mutex::new(HashMap::new()),
            events,
            wake: Notify::new(),
            closed: AtomicBool::new(false),
            study: Mutex::new(None),
            account,
            paused: Mutex::new(None),
        }))
    }

    pub fn pipeline(&self) -> Pipeline {
        self.pipeline.read().unwrap().clone()
    }

    fn emit(&self, ev: UiEvent) {
        // Account limits are shared by all repositories.
        let repo = if matches!(ev, UiEvent::Limits { .. }) { None } else { Some(self.id.clone()) };
        let _ = self.events.send(Envelope { repo, event: ev });
    }

    /// Applies `f` to an item, saves it and notifies the UI and scheduler.
    pub fn update_item<T>(&self, id: &str, f: impl FnOnce(&mut Item) -> Result<T>) -> Result<T> {
        let mut items = self.items.lock().unwrap();
        let item = items.get_mut(id).ok_or_else(|| anyhow!("no item '{id}'"))?;
        let out = f(item)?;
        store::save_item(&self.layout, item)?;
        self.emit(UiEvent::Item { item: Box::new(item.clone()) });
        drop(items);
        self.wake.notify_one();
        Ok(out)
    }

    /// Like `update_item`, but only in memory (for frequent live updates);
    /// the item is saved when its run finishes.
    fn update_item_live(&self, id: &str, f: impl FnOnce(&mut Item)) {
        let mut items = self.items.lock().unwrap();
        if let Some(item) = items.get_mut(id) {
            f(item);
            self.emit(UiEvent::Item { item: Box::new(item.clone()) });
        }
    }

    pub fn agents(&self) -> Vec<Agent> {
        let running = self.running.lock().unwrap();
        let items = self.items.lock().unwrap();
        running
            .iter()
            .filter_map(|(id, control)| {
                let item = items.get(id)?;
                let run = item.runs.last()?;
                Some(Agent {
                    item: id.clone(),
                    title: item.title.clone(),
                    step: run.step.clone(),
                    run: run.n,
                    pid: control.pid.load(std::sync::atomic::Ordering::Relaxed),
                })
            })
            .filter(|a| a.pid != 0)
            .collect()
    }

    /// Stores the latest CPU/memory of each running agent's process tree
    /// (including sub-processes) on its run. Called after every sysmon
    /// sample; kept in memory and saved with the run when it finishes, so
    /// finished runs keep their last values. When the tree is gone (or on
    /// systems without /proc) the previous value is left as is.
    pub fn record_usage(&self, monitor: &crate::sysmon::Monitor) {
        let now = Utc::now();
        for agent in self.agents() {
            let Some(tree) = monitor.tree(agent.pid) else { continue };
            self.update_item_live(&agent.item, |i| {
                if let Some(r) = i.run_mut(agent.run).filter(|r| r.ended.is_none()) {
                    r.usage.get_or_insert_with(Default::default).record(tree.cpu, tree.rss, tree.processes, now);
                }
            });
        }
    }

    /// Ids of all items with the directories that hold their data (the item
    /// folder and the worktree), for measuring disk usage.
    pub fn item_dirs(&self) -> Vec<(String, Vec<std::path::PathBuf>)> {
        let items = self.items.lock().unwrap();
        items
            .keys()
            .map(|id| (id.clone(), vec![self.layout.item_dir(id), self.layout.worktree(id)]))
            .collect()
    }

    /// Stores the measured disk usage per item (in memory; saved with the
    /// item the next time it is saved). Only emits items whose value changed.
    pub fn record_disk(&self, sizes: Vec<(String, u64)>) {
        for (id, bytes) in sizes {
            let changed = self.items.lock().unwrap().get(&id).is_some_and(|i| i.disk != Some(bytes));
            if changed {
                self.update_item_live(&id, |i| i.disk = Some(bytes));
            }
        }
    }

    /// Makes the scheduler look for work now instead of at its next tick.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub fn emit_account(&self) {
        self.emit(UiEvent::Limits { account: account_json(&self.account) });
    }

    pub fn update_pipeline(&self, f: impl FnOnce(&mut Pipeline) -> Result<()>) -> Result<()> {
        let mut p = self.pipeline.write().unwrap();
        let mut next = p.clone();
        f(&mut next)?;
        config::save(&self.layout.data, &next)?;
        *p = next;
        drop(p);
        self.emit(UiEvent::Pipeline);
        self.wake.notify_one();
        Ok(())
    }

    // ---- Adding and removing items -------------------------------------

    /// Adds an item from a GitHub issue reference or from pasted issue text.
    pub async fn add_item(&self, input: &str) -> Result<Item> {
        let input = input.trim();
        if input.is_empty() {
            bail!("empty issue");
        }
        let (id, number, title, url, body) = if let Some(r) = git::issue_ref(input) {
            let issue = git::fetch_issue(&self.layout.repo, &r)
                .await
                .with_context(|| format!("gh issue view {r}"))?;
            let labels: Vec<_> = issue.labels.iter().map(|l| l.name.as_str()).collect();
            let mut body = format!("# #{} {}\n\n{}\n", issue.number, issue.title, issue.url);
            if !labels.is_empty() {
                body.push_str(&format!("\nLabels: {}\n", labels.join(", ")));
            }
            body.push_str(&format!("\n{}\n", issue.body));
            (format!("issue-{}", issue.number), Some(issue.number), issue.title, Some(issue.url), body)
        } else {
            let title = input.lines().next().unwrap_or("").trim_start_matches('#').trim();
            let title: String = title.chars().take(120).collect();
            let items = self.items.lock().unwrap();
            let n = (1..).find(|n| !items.contains_key(&format!("item-{n}"))).unwrap();
            (format!("item-{n}"), None, title, None, format!("{input}\n"))
        };

        let first = self.pipeline().steps[0].id.clone();
        let now = Utc::now();
        // Pipelines other than the default one share the repository, so their
        // branches get the data folder's name to keep item ids from colliding.
        let branch = match self.layout.data.file_name().map(|n| n.to_string_lossy().to_string()) {
            Some(dir) if self.layout.data != crate::workspace::default_data_dir(&self.layout.repo) => {
                let dir: String = dir.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
                let dir = dir.trim_matches('-');
                if dir.is_empty() { format!("claudechain/{id}") } else { format!("claudechain/{dir}-{id}") }
            }
            _ => format!("claudechain/{id}"),
        };
        let item = Item {
            branch,
            id: id.clone(),
            number,
            title,
            url,
            created: now,
            step: first,
            status: Status::Queued,
            status_detail: None,
            since: now,
            iteration: 0,
            approved: false,
            runs: vec![],
            pending_notes: vec![],
            pending_resume: None,
            base_commit: None,
            pr_url: None,
            disk: None,
            conflict_restore: None,
        };
        {
            let mut items = self.items.lock().unwrap();
            if items.contains_key(&id) {
                bail!("{id} is already in the pipeline");
            }
            store::write_atomic(&self.layout.issue_md(&id), body.as_bytes())?;
            std::fs::create_dir_all(self.layout.item_dir(&id).join("messages"))?;
            store::save_item(&self.layout, &item)?;
            items.insert(id.clone(), item.clone());
        }
        self.emit(UiEvent::Item { item: Box::new(item.clone()) });
        self.wake.notify_one();
        Ok(item)
    }

    /// Removes an item from the board. Its folder is moved to `archive/`;
    /// the worktree is removed but the branch is kept.
    pub async fn remove_item(&self, id: &str) -> Result<()> {
        self.halt(id, "Removing…").await?;
        let item = self.items.lock().unwrap().remove(id).ok_or_else(|| anyhow!("no item '{id}'"))?;
        if let Some(c) = self.running.lock().unwrap().remove(id) {
            drop(c);
        }
        if let Err(e) = git::remove_worktree(&self.layout.repo, &self.layout.worktree(id)).await {
            tracing::warn!("removing worktree for {id}: {e}");
        }
        let archive = self.layout.data.join("archive");
        std::fs::create_dir_all(&archive)?;
        let target = archive.join(format!("{}-{}", item.id, Utc::now().format("%Y%m%d%H%M%S")));
        std::fs::rename(self.layout.item_dir(id), target)?;
        self.emit(UiEvent::ItemRemoved { id: id.to_string() });
        Ok(())
    }

    /// Stops the item's agent (if any) and waits until its run has really
    /// finished, then parks the item as needing the human (with `detail`)
    /// so the scheduler won't start a new run while it is being removed or
    /// restarted.
    async fn halt(&self, id: &str, detail: &str) -> Result<()> {
        // ~30 s: the runner kills the process on stop, so this is plenty.
        for _ in 0..300 {
            {
                let mut items = self.items.lock().unwrap();
                let item = items.get_mut(id).ok_or_else(|| anyhow!("no item '{id}'"))?;
                if item.status != Status::Running {
                    item.set_status(Status::NeedsHuman, Some(detail.to_string()));
                    store::save_item(&self.layout, item)?;
                    self.emit(UiEvent::Item { item: Box::new(item.clone()) });
                    return Ok(());
                }
            }
            // The run may still be starting (no control registered yet), so
            // keep sending the stop signal until it has ended.
            self.stop(id).ok();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("{id} did not stop in time; try again")
    }

    /// Restarts an item from scratch: stops its agent, deletes its runs and
    /// messages (only `issue.md` is kept), removes its worktree and local
    /// branch (both are re-created from the main branch on the next run; a
    /// pushed branch or PR on GitHub is left alone) and queues it at the
    /// first step.
    pub async fn restart_item(&self, id: &str) -> Result<()> {
        self.halt(id, "Restarting…").await?;
        let branch = self.items.lock().unwrap().get(id).map(|i| i.branch.clone()).ok_or_else(|| anyhow!("no item '{id}'"))?;
        git::remove_worktree(&self.layout.repo, &self.layout.worktree(id))
            .await
            .context("removing worktree")?;
        git::delete_branch(&self.layout.repo, &branch).await.context("deleting branch")?;
        let dir = self.layout.item_dir(id);
        for sub in ["runs", "messages"] {
            let path = dir.join(sub);
            if path.exists() {
                std::fs::remove_dir_all(&path).with_context(|| format!("removing {}", path.display()))?;
            }
        }
        std::fs::create_dir_all(dir.join("messages"))?;
        let first = self.pipeline().steps[0].id.clone();
        self.update_item(id, |item| {
            item.reset(&first);
            Ok(())
        })
    }

    // ---- Human controls ----------------------------------------------

    pub fn approve(&self, id: &str) -> Result<()> {
        self.update_item(id, |item| {
            if item.status != Status::AwaitingApproval {
                bail!("{id} is not waiting for approval");
            }
            item.approved = true;
            item.set_status(Status::Queued, None);
            Ok(())
        })
    }

    /// Manually moves an item to a step (or "done"), with an optional note.
    pub fn move_item(&self, id: &str, step: &str, note: Option<String>) -> Result<()> {
        let pipeline = self.pipeline();
        if step != "done" && pipeline.step(step).is_none() {
            bail!("unknown step '{step}'");
        }
        self.update_item(id, |item| {
            if item.status == Status::Running {
                bail!("{id} is running; stop it first");
            }
            item.pending_resume = None;
            if let Some(text) = note.filter(|t| !t.trim().is_empty()) {
                item.pending_notes.push(Note { at: Utc::now(), text });
            }
            if step == "done" {
                item.set_status(Status::Done, Some("Marked done by the human".into()));
            } else {
                item.enter_step(step);
                // A human decided this move, so skip the approval gate.
                item.approved = true;
            }
            Ok(())
        })
    }

    pub fn retry(&self, id: &str) -> Result<()> {
        self.update_item(id, |item| {
            if item.status == Status::Running {
                bail!("{id} is already running");
            }
            let step = item.step.clone();
            item.pending_resume = None;
            item.enter_step(&step);
            item.approved = true;
            Ok(())
        })
    }

    pub fn stop(&self, id: &str) -> Result<()> {
        let mut running = self.running.lock().unwrap();
        let control = running.get_mut(id).ok_or_else(|| anyhow!("{id} is not running"))?;
        if let Some(stop) = control.stop.take() {
            let _ = stop.send(());
        }
        Ok(())
    }

    /// Starts an agent that merges the main branch into the item's branch,
    /// resolves the conflicts and pushes to the item's pull request. The run
    /// is recorded with step `CONFLICT_STEP` and doesn't move the item: when
    /// it ends the item returns to the status it had. It starts right away
    /// (a direct request from the human), so it ignores the pause, the plan
    /// limit and step worker limits. Returns the run number.
    pub fn fix_conflicts(self: &Arc<Self>, id: &str) -> Result<u32> {
        let model = self.pipeline().conflicts.model;
        let n = self.update_item(id, |item| {
            if item.status == Status::Running {
                bail!("{id} is running; wait until it finishes or stop it first");
            }
            if item.pr_url.is_none() {
                bail!("{id} has no pull request yet");
            }
            let n = item.next_run_number();
            item.conflict_restore = Some(SavedStatus { status: item.status, detail: item.status_detail.clone(), since: item.since });
            item.runs.push(Run {
                n,
                step: CONFLICT_STEP.into(),
                model,
                started: Utc::now(),
                ended: None,
                resumed_from: None,
                session_id: None,
                cost_usd: None,
                tokens: None,
                usage: None,
                transition: None,
                outcome: None,
                failed: false,
            });
            item.set_status(Status::Running, Some("Fixing merge conflicts".into()));
            Ok(n)
        })?;
        let app = self.clone();
        let id = id.to_string();
        tokio::spawn(async move { app.execute(id, n, false).await });
        Ok(n)
    }

    /// Delivers a message from the human. Returns how it was delivered
    /// (`live`, `continue` or `note`).
    pub fn send_message(&self, id: &str, run: Option<u32>, mode: MessageMode, text: String) -> Result<&'static str> {
        if text.trim().is_empty() {
            bail!("empty message");
        }
        match mode {
            MessageMode::Auto => {
                // Live while the agent process is running.
                let text = {
                    let running = self.running.lock().unwrap();
                    match running.get(id) {
                        Some(control) => match control.messages.send(text) {
                            Ok(()) => return Ok("live"),
                            Err(e) => e.0,
                        },
                        None => text,
                    }
                };
                // Otherwise resume the run's session if it has one.
                let resumable = {
                    let items = self.items.lock().unwrap();
                    items.get(id).is_some_and(|item| {
                        item.status != Status::Running
                            && run
                                .or(item.runs.last().map(|r| r.n))
                                .and_then(|n| item.run(n))
                                .is_some_and(|r| r.session_id.is_some() && r.step != CONFLICT_STEP)
                    })
                };
                if resumable {
                    self.send_message(id, run, MessageMode::Continue, text)
                } else {
                    self.send_message(id, run, MessageMode::Note, text)
                }
            }
            MessageMode::Live => {
                let running = self.running.lock().unwrap();
                let control = running.get(id).ok_or_else(|| anyhow!("{id} is not running"))?;
                control.messages.send(text).map_err(|_| anyhow!("the agent has finished"))?;
                Ok("live")
            }
            MessageMode::Note => self.update_item(id, |item| {
                item.pending_notes.push(Note { at: Utc::now(), text });
                Ok(())
            })
            .map(|()| "note"),
            MessageMode::Continue => self.update_item(id, |item| {
                if item.status == Status::Running {
                    bail!("{id} is running; send the message live instead");
                }
                let n = run.or(item.runs.last().map(|r| r.n)).ok_or_else(|| anyhow!("no run to continue"))?;
                let r = item.run(n).ok_or_else(|| anyhow!("no run {n}"))?;
                if r.session_id.is_none() {
                    bail!("run {n} has no session to resume");
                }
                if r.step == CONFLICT_STEP {
                    bail!("a merge-conflict run can't be continued; press Fix conflicts again");
                }
                let step = r.step.clone();
                item.enter_step(&step);
                item.approved = true;
                // Several messages sent before the resume starts are combined.
                let message = match item.pending_resume.take() {
                    Some(p) if p.from_run == n => format!("{}\n\n{text}", p.message),
                    _ => text,
                };
                item.pending_resume = Some(PendingResume { from_run: n, message });
                Ok(())
            })
            .map(|()| "continue"),
        }
    }

    // ---- Scheduling ------------------------------------------------------

    /// Stops scheduling so this app can be replaced (e.g. by one with another
    /// main branch). Fails while agents are running.
    pub fn close(&self) -> Result<()> {
        if self.study.lock().unwrap().is_some() {
            bail!("stop the optimization first");
        }
        let items = self.items.lock().unwrap();
        let running: Vec<_> = items.values().filter(|i| i.status == Status::Running).map(|i| i.id.as_str()).collect();
        if !running.is_empty() {
            bail!("agents are still running ({}); stop them first", running.join(", "));
        }
        self.closed.store(true, Ordering::SeqCst);
        drop(items);
        self.wake.notify_one();
        Ok(())
    }

    /// Replaces the whole pipeline (steps, transitions, settings) from the UI.
    pub fn replace_pipeline(&self, next: Pipeline) -> Result<()> {
        self.replace_pipeline_with_prompts(next, None, &[])
    }

    /// Replaces the pipeline and its prompts from a shared pipeline file.
    pub fn import_pipeline(&self, bundle: config::Bundle) -> Result<()> {
        self.replace_pipeline_with_prompts(bundle.pipeline, bundle.general_prompt.as_deref(), &bundle.prompts)
    }

    /// Validates `next`, checks no unfinished item loses its step, then writes
    /// the given prompts (stubs for steps without a prompt file) and swaps the
    /// pipeline in. Nothing is written when a check fails.
    fn replace_pipeline_with_prompts(&self, next: Pipeline, general: Option<&str>, prompts: &[(String, String)]) -> Result<()> {
        next.validate()?;
        for (id, _) in prompts {
            if next.step(id).is_none() {
                bail!("prompt for unknown step '{id}'");
            }
        }
        {
            // Every unfinished item must still have a step to be in.
            let items = self.items.lock().unwrap();
            let orphans: Vec<_> = items
                .values()
                .filter(|i| i.status != Status::Done && next.step(&i.step).is_none())
                .map(|i| format!("{} ({})", i.id, i.step))
                .collect();
            if !orphans.is_empty() {
                bail!("these items are in a step you removed; move them first: {}", orphans.join(", "));
            }
        }
        if let Some(text) = general {
            config::write_prompt(&self.layout.data, "general", text)?;
        }
        for (id, text) in prompts {
            config::write_prompt(&self.layout.data, id, text)?;
        }
        for step in &next.steps {
            if !config::prompt_path(&self.layout.data, &step.id).exists() {
                config::write_prompt(&self.layout.data, &step.id, &config::stub_prompt(&step.name))?;
            }
        }
        self.update_pipeline(|p| {
            *p = next;
            Ok(())
        })
    }

    pub async fn scheduler(self: Arc<Self>) {
        while !self.closed.load(Ordering::SeqCst) {
            self.schedule();
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
        }
    }

    fn schedule(self: &Arc<Self>) {
        let pipeline = self.pipeline();
        // Hold back new runs while the plan usage is above the threshold.
        let paused = self.account.paused_reason();
        if *self.paused.lock().unwrap() != paused {
            if let Some(why) = &paused {
                tracing::info!("holding new runs: {why}");
            }
            *self.paused.lock().unwrap() = paused.clone();
            self.emit_account();
        }
        // The human paused new runs from the toolbar.
        let manual = self.account.manual_paused();
        // The human stopped an item: only that one may start until they decide.
        let mut hold = self.account.hold_for();
        let mut to_start = vec![];
        {
            let mut items = self.items.lock().unwrap();
            if self.closed.load(Ordering::SeqCst) {
                return;
            }
            if let Some(h) = &hold
                && !items.contains_key(h)
            {
                // The held item was removed (or belongs to another repository).
                self.account.set_hold_for(None);
                hold = None;
                self.emit_account();
            }
            for step in &pipeline.steps {
                // Merge-conflict runs don't take a step's worker slot.
                let mut busy = items
                    .values()
                    .filter(|i| i.status == Status::Running && i.step == step.id && i.conflict_restore.is_none())
                    .count();
                let mut queue: Vec<&mut Item> = items
                    .values_mut()
                    .filter(|i| i.step == step.id && matches!(i.status, Status::Queued | Status::AwaitingApproval))
                    .collect();
                queue.sort_by_key(|i| i.since);
                for item in queue {
                    let gated = step.require_approval && !item.approved && item.pending_resume.is_none();
                    let changed = match (item.status, gated) {
                        (Status::Queued, true) => {
                            item.set_status(Status::AwaitingApproval, None);
                            true
                        }
                        (Status::AwaitingApproval, false) => {
                            item.set_status(Status::Queued, None);
                            true
                        }
                        _ => false,
                    };
                    let held_back = manual || hold.as_ref().is_some_and(|h| *h != item.id);
                    if item.status == Status::Queued && busy < step.max_workers && paused.is_none() && !held_back {
                        busy += 1;
                        let n = Self::begin_run(item, step);
                        to_start.push((item.id.clone(), n));
                    } else if !changed {
                        continue;
                    }
                    if let Err(e) = store::save_item(&self.layout, item) {
                        tracing::error!("saving {}: {e:#}", item.id);
                    }
                    self.emit(UiEvent::Item { item: Box::new(item.clone()) });
                }
            }
        }
        for (id, n) in to_start {
            let app = self.clone();
            tokio::spawn(async move { app.execute(id, n, false).await });
        }
    }

    // ---- Running one agent ---------------------------------------------

    fn begin_run(item: &mut Item, step: &Step) -> u32 {
        let n = item.next_run_number();
        item.runs.push(Run {
            n,
            step: step.id.clone(),
            model: step.model.clone(),
            started: Utc::now(),
            ended: None,
            resumed_from: item.pending_resume.as_ref().map(|r| r.from_run),
            session_id: None,
            cost_usd: None,
            tokens: None,
            usage: None,
            transition: None,
            outcome: None,
            failed: false,
        });
        item.set_status(Status::Running, None);
        n
    }

    /// Drive one step on a private replay App without starting a board scheduler.
    pub(crate) async fn replay_step(self: &Arc<Self>, id: &str, step: &Step) -> Result<()> {
        let n = self.update_item(id, |item| Ok(Self::begin_run(item, step)))?;
        self.clone().execute(id.to_string(), n, true).await;
        Ok(())
    }

    async fn execute(self: Arc<Self>, id: String, n: u32, replay: bool) {
        let result = self.clone().execute_inner(&id, n, replay).await;
        let pipeline = self.pipeline();
        self.running.lock().unwrap().remove(&id);
        let finish = self.update_item(&id, |item| {
            if item.run(n).is_some_and(|r| r.step == CONFLICT_STEP) {
                finish_conflict_run(&self.layout, item, n, result);
            } else {
                finish_run(&self.layout, &pipeline, item, n, result);
            }
            Ok(())
        });
        if let Err(e) = finish {
            tracing::error!("finishing {id} run {n}: {e:#}");
        }
    }

    async fn execute_inner(self: Arc<Self>, id: &str, n: u32, replay: bool) -> Result<runner::RunResult> {
        let pipeline = self.pipeline();
        let item = self.items.lock().unwrap().get(id).cloned().ok_or_else(|| anyhow!("item vanished"))?;
        let run = item.run(n).cloned().ok_or_else(|| anyhow!("run vanished"))?;
        let conflict = run.step == CONFLICT_STEP;
        let step = if conflict {
            pipeline.conflicts.as_step()
        } else {
            pipeline.step(&run.step).cloned().ok_or_else(|| anyhow!("unknown step {}", run.step))?
        };

        let worktree = self.layout.worktree(id);
        let head = git::ensure_worktree(&self.layout.repo, &worktree, &item.branch, &self.layout.main)
            .await
            .context("creating git worktree")?;
        if item.base_commit.is_none() {
            self.update_item(id, |i| {
                i.base_commit = Some(head);
                Ok(())
            })?;
        }

        let run_dir = self.layout.run_dir(id, n, &step.id);
        std::fs::create_dir_all(&run_dir)?;
        std::fs::create_dir_all(self.layout.item_dir(id).join("messages"))?;

        let resume = item.pending_resume.clone().filter(|r| r.from_run == run.resumed_from.unwrap_or(0));
        let resume_session = resume
            .as_ref()
            .and_then(|r| item.run(r.from_run))
            .and_then(|r| r.session_id.clone());
        // Notes are meant for the item's next pipeline run, so a merge-conflict
        // run leaves them alone.
        let notes = if conflict { vec![] } else { item.pending_notes.clone() };

        let system_prompt = stage_instructions(&self.layout, &step, replay);
        let prompt = match &resume {
            _ if conflict => conflict_prompt(&self.layout, &item, n),
            Some(r) => resume_prompt(&self.layout, &pipeline, &item, &step, n, r, &notes),
            None => initial_prompt(&self.layout, &pipeline, &item, &step, n, &notes),
        };

        let provider = config::provider(&step.model);
        let mut run_env = Vec::new();
        let mut openrouter_price = None;
        let (program, args) = match provider {
            Provider::Codex => {
                let mut args = self.codex_args(id, &step, &system_prompt, resume_session.as_deref());
                if let Some(model) = config::llama_model(&step.model) {
                    codex::add_llama_catalog(&mut args, model, &self.account.llama_url(), &run_dir)
                        .await
                        .context("preparing llama.cpp model catalog")?;
                }
                (self.codex.clone(), args)
            }
            Provider::OpenRouter => {
                let model = config::openrouter_model(&step.model).context("expected a model ID after openrouter:")?;
                let key = self.account.openrouter_key().context(
                    "OpenRouter API key is not set; add it in Settings (gear icon, top right)",
                )?;
                let models = openrouter::models(Some(&key))
                    .await
                    .context("reading OpenRouter models (check network access and CLAUDECHAIN_OPENROUTER_URL)")?;
                let mut args = self.codex_args(id, &step, &system_prompt, resume_session.as_deref());
                openrouter::add_catalog(&mut args, model, &models, &run_dir)?;
                openrouter_price = openrouter::price(model, &models);
                run_env.push((openrouter::KEY_ENV.to_string(), key));
                (self.codex.clone(), args)
            }
            Provider::Antigravity => (self.agy.clone(), self.agy_args(id, &step, resume_session.as_deref())),
            Provider::Claude => (self.claude.clone(), self.claude_args(id, &step, &system_prompt, resume_session.as_deref())),
        };

        let input = json!({
            "step": step.id,
            "provider": provider.name(),
            "model": step.model,
            "effort": step.effort,
            "tools": step.tools,
            "context": step.context,
            "permission_mode": step.permission_mode,
            "cwd": worktree,
            "resume_session": resume_session,
            "notes": notes,
            "system_prompt": system_prompt,
            "prompt": prompt,
            "command": std::iter::once(program.clone()).chain(args.iter().cloned()).collect::<Vec<_>>(),
        });
        store::write_atomic(&run_dir.join("input.json"), serde_json::to_string_pretty(&input)?.as_bytes())?;

        // The notes and resume request are now consumed by this run.
        if !conflict {
            self.update_item(id, |i| {
                i.pending_notes.clear();
                i.pending_resume = None;
                Ok(())
            })?;
        }

        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        self.running
            .lock()
            .unwrap()
            .insert(id.to_string(), RunControl { messages: msg_tx, stop: Some(stop_tx), pid: pid.clone() });

        let spec = RunSpec {
            program,
            args,
            backend: match provider {
                Provider::Claude => Backend::Claude,
                Provider::Codex => {
                    Backend::Codex(codex::Translator::new(&step.model, &step.permission_mode, codex::price(&step.model)))
                }
                Provider::OpenRouter => {
                    Backend::Codex(codex::Translator::new(&step.model, &step.permission_mode, openrouter_price))
                }
                Provider::Antigravity => Backend::Antigravity(antigravity::Translator::new(&step.model)),
            },
            cwd: worktree,
            // `agy` has no system prompt flag: it goes in front of the prompt.
            initial_prompt: if provider == Provider::Antigravity {
                antigravity::initial_prompt(&system_prompt, &prompt, resume_session.is_some())
            } else {
                prompt
            },
            events_path: run_dir.join("events.jsonl"),
            stderr_path: run_dir.join("stderr.log"),
            pid,
            env: run_env,
        };
        let item_id = id.to_string();
        let app = self.clone();
        let mut session_recorded = false;
        let mut meter = TokenMeter::default();
        runner::run(spec, msg_rx, stop_rx, move |event| {
            if meter.observe(event) {
                let tokens = meter.total();
                app.update_item_live(&item_id, |i| {
                    if let Some(r) = i.run_mut(n) {
                        r.tokens = Some(tokens);
                    }
                });
            }
            if event["type"] == "rate_limit_event"
                && let Some(info) = event.get("rate_limit_info")
                && app.account.record_limits(info)
            {
                app.emit_account();
                app.wake.notify_one();
            }
            if !session_recorded
                && let Some(sid) = event.get("session_id").and_then(Value::as_str) {
                    session_recorded = true;
                    let sid = sid.to_string();
                    let _ = app.update_item(&item_id, |i| {
                        if let Some(r) = i.run_mut(n) {
                            r.session_id = Some(sid);
                        }
                        Ok(())
                    });
                }
            app.emit(UiEvent::RunEvent { item: item_id.clone(), run: n, event: event.clone() });
        })
        .await
    }

    fn claude_args(&self, id: &str, step: &Step, system_prompt: &str, resume_session: Option<&str>) -> Vec<String> {
        let tools = step.tools.join(",");
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            // Only the built-in tools: no MCP servers from the user's own config.
            "--strict-mcp-config",
            "--model",
            &step.model,
            "--permission-mode",
            &step.permission_mode,
            "--tools",
            &tools,
            "--allowedTools",
            &tools,
            if step.context.system_prompt_mode == config::SystemPromptMode::Append { "--append-system-prompt" } else { "--system-prompt" },
            system_prompt,
            "--add-dir",
        ]
        .map(String::from)
        .to_vec();
        args.push(self.layout.item_dir(id).display().to_string());
        claude_context_args(&mut args, &self.layout.worktree(id), &step.context);
        if let Some(effort) = &step.effort {
            args.push("--effort".into());
            args.push(effort.clone());
        }
        if let Some(sid) = resume_session {
            args.push("--resume".into());
            args.push(sid.into());
        }
        args
    }

    /// `codex exec` arguments. Codex has no tool allow list; the permission
    /// mode picks the sandbox. Besides the worktree (its working directory)
    /// the agent may write to the item folder, the repository's .git (commits
    /// from a worktree write there) and Cargo's home (build locks, downloads).
    fn codex_args(&self, id: &str, step: &Step, system_prompt: &str, resume_session: Option<&str>) -> Vec<String> {
        let mut roots = vec![self.layout.item_dir(id), self.layout.repo.join(".git")];
        if let Some(cargo) = std::env::var_os("CARGO_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cargo")))
        {
            roots.push(cargo);
        }
        let mut args = codex::args(
            &codex::Invocation {
                model: &step.model,
                effort: step.effort.as_deref(),
                permission_mode: &step.permission_mode,
                system_prompt,
                writable_roots: &roots,
                resume: resume_session,
            },
            &self.account.llama_url(),
        );
        if !step.context.repository_instructions {
            args.splice(1..1, ["-c".into(), "project_doc_max_bytes=0".into()]);
        }
        args
    }
}

impl App {
    /// `agy` arguments. Like Codex it has no tool allow list; the permission
    /// mode picks its mode and sandbox. The item folder is added so the agent
    /// can write its message and transition files.
    fn agy_args(&self, id: &str, step: &Step, resume_session: Option<&str>) -> Vec<String> {
        let item_dir = self.layout.item_dir(id);
        antigravity::args(&antigravity::Invocation {
            model: &step.model,
            effort: step.effort.as_deref(),
            permission_mode: &step.permission_mode,
            add_dirs: &[item_dir.as_path()],
            resume: resume_session,
        })
    }
}

/// Records the run's outcome and moves the item according to its transition.
fn finish_run(layout: &Layout, pipeline: &Pipeline, item: &mut Item, n: u32, result: Result<runner::RunResult>) {
    let step_id = item.run(n).map(|r| r.step.clone()).unwrap_or_else(|| item.step.clone());
    let transition_path = layout.transition_file(&item.id, n, &step_id);
    let parsed = std::fs::read_to_string(&transition_path)
        .ok()
        .map(|t| serde_json::from_str::<Transition>(&t).map_err(|e| format!("invalid transition.json: {e}")));
    let transition = parsed.as_ref().and_then(|t| t.as_ref().ok()).cloned();

    let mut cost = None;
    let mut session = None;
    // Decide where the item goes: Ok(Some(step)), Ok(None) = done, Err(reason) = human.
    let decision: Result<Option<String>, String> = match result {
        Err(e) => Err(format!("Agent could not run: {e:#}")),
        Ok(res) => {
            for text in &res.undelivered {
                item.pending_notes.push(Note { at: Utc::now(), text: text.clone() });
            }
            cost = res.cost_usd;
            session = res.session_id.clone();
            if res.stopped {
                Err("Stopped by the human".into())
            } else {
                match parsed {
                    Some(Ok(t)) => resolve_target(pipeline, &step_id, &t),
                    Some(Err(e)) => Err(e),
                    None => Err(missing_transition(&res)),
                }
            }
        }
    };

    if let Some(pr) = transition.as_ref().and_then(|t| t.pr_url.clone()) {
        item.pr_url = Some(pr);
    }
    let from_idx = pipeline.step_index(&step_id).unwrap_or(0);
    let outcome = match &decision {
        Ok(None) => "→ done".to_string(),
        Ok(Some(to)) => format!("→ {}", pipeline.step(to).map_or(to.as_str(), |s| &s.name)),
        Err(why) => format!("→ human: {why}"),
    };
    if let Some(run) = item.run_mut(n) {
        run.ended = Some(Utc::now());
        run.cost_usd = cost.or(run.cost_usd);
        if session.is_some() {
            run.session_id = session;
        }
        run.failed = decision.is_err();
        run.outcome = Some(outcome);
        run.transition = transition.clone();
    }

    let summary = transition.map(|t| t.summary).filter(|s| !s.is_empty());
    match decision {
        Ok(None) => item.set_status(Status::Done, summary),
        Ok(Some(to)) => {
            let backward = pipeline.step_index(&to).is_some_and(|i| i <= from_idx);
            if backward {
                item.iteration += 1;
            }
            item.enter_step(&to);
            if backward && item.iteration > pipeline.max_iterations {
                item.set_status(
                    Status::NeedsHuman,
                    Some(format!("Iteration limit ({}) reached; last: {}", pipeline.max_iterations, summary.unwrap_or_default())),
                );
            } else {
                item.status_detail = summary;
            }
        }
        Err(why) => {
            let detail = match summary {
                Some(s) if why.starts_with("Agent asked") => format!("{why}: {s}"),
                _ => why,
            };
            item.set_status(Status::NeedsHuman, Some(detail));
        }
    }
}

/// Why a run that wrote no transition file failed.
fn missing_transition(res: &runner::RunResult) -> String {
    let mut why = "Agent finished without writing transition.json".to_string();
    if res.is_error || res.exit.is_some() {
        why = format!("Agent failed ({})", res.exit.as_deref().unwrap_or("error result"));
    }
    if let Some(text) = res.result_text.as_deref().filter(|t| !t.is_empty()) {
        let short: String = text.chars().take(300).collect();
        why.push_str(&format!(": {short}"));
    }
    why
}

/// Records the outcome of a merge-conflict run and puts the item back in the
/// status it had before the run (the run never moves the item).
fn finish_conflict_run(layout: &Layout, item: &mut Item, n: u32, result: Result<runner::RunResult>) {
    let parsed = std::fs::read_to_string(layout.transition_file(&item.id, n, CONFLICT_STEP))
        .ok()
        .map(|t| serde_json::from_str::<Transition>(&t).map_err(|e| format!("invalid transition.json: {e}")));
    let transition = parsed.as_ref().and_then(|t| t.as_ref().ok()).cloned();
    let summary = transition.as_ref().map(|t| t.summary.clone()).filter(|s| !s.is_empty());

    let mut cost = None;
    let mut session = None;
    let decision: Result<(), String> = match result {
        Err(e) => Err(format!("Agent could not run: {e:#}")),
        Ok(res) => {
            for text in &res.undelivered {
                item.pending_notes.push(Note { at: Utc::now(), text: text.clone() });
            }
            cost = res.cost_usd;
            session = res.session_id.clone();
            if res.stopped {
                Err("Stopped by the human".into())
            } else {
                match parsed {
                    Some(Ok(t)) => match t.to.as_str() {
                        "done" | "next" => Ok(()),
                        "human" => Err("Agent asked for a human".into()),
                        other => Err(format!("Agent chose transition '{other}' (allowed: done, human)")),
                    },
                    Some(Err(e)) => Err(e),
                    None => Err(missing_transition(&res)),
                }
            }
        }
    };

    if let Some(pr) = transition.as_ref().and_then(|t| t.pr_url.clone()) {
        item.pr_url = Some(pr);
    }
    let outcome = match (&decision, &summary) {
        (Ok(()), Some(s)) => format!("Conflicts fixed: {s}"),
        (Ok(()), None) => "Conflicts fixed".to_string(),
        (Err(why), Some(s)) if why.starts_with("Agent asked") => format!("→ human: {why}: {s}"),
        (Err(why), _) => format!("→ human: {why}"),
    };
    if let Some(run) = item.run_mut(n) {
        run.ended = Some(Utc::now());
        run.cost_usd = cost.or(run.cost_usd);
        if session.is_some() {
            run.session_id = session;
        }
        run.failed = decision.is_err();
        run.outcome = Some(outcome);
        run.transition = transition;
    }
    item.restore_after_conflict_run();
}

fn resolve_target(pipeline: &Pipeline, from: &str, t: &Transition) -> Result<Option<String>, String> {
    let step = pipeline.step(from).ok_or("step no longer exists")?;
    if !step.allowed_targets.iter().any(|a| a == &t.to) {
        return Err(format!(
            "Agent chose transition '{}', which is not allowed from {} (allowed: {})",
            t.to,
            step.name,
            step.allowed_targets.join(", ")
        ));
    }
    match t.to.as_str() {
        "human" => Err("Agent asked for a human".into()),
        "next" => Ok(pipeline.next_step(from).map(|s| s.id.clone())),
        other => Ok(Some(other.to_string())),
    }
}

fn claude_context_args(args: &mut Vec<String>, worktree: &std::path::Path, context: &config::StepContext) {
    if context.exclude_dynamic_sections && context.system_prompt_mode == config::SystemPromptMode::Append {
        args.push("--exclude-dynamic-system-prompt-sections".into());
    }
    let mut settings = json!({});
    if !context.auto_memory {
        settings["autoMemoryEnabled"] = json!(false);
    }
    if !context.repository_instructions {
        // Limit exclusions to this worktree. Leave managed settings and user policy alone.
        let paths = ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", ".claude/rules/**"]
            .map(|name| format!("{}/**/{name}", worktree.display()));
        settings["claudeMdExcludes"] = json!(paths);
    }
    if settings != json!({}) {
        args.extend(["--settings".into(), settings.to_string()]);
    }
}

fn stage_instructions(layout: &Layout, step: &Step, replay: bool) -> String {
    let c = &step.context;
    let mut parts = Vec::new();
    if config::provider(&step.model) == Provider::Claude && c.system_prompt_mode == config::SystemPromptMode::Custom {
        parts.push(c.custom_system_prompt.trim().to_owned());
    }
    if c.general_prompt {
        parts.push(config::read_prompt(&layout.data, "general").trim().to_owned());
    } else {
        parts.push(r#"Work only in this worktree. Follow human notes. Write a Markdown handoff to the message file, then write the transition file as JSON {"to":"next","summary":"one line"}. Choose an allowed target, using human if blocked. Do not publish unless explicitly instructed."#.into());
    }
    parts.push(format!("# Step: {}\n\n{}", step.name, config::read_prompt(&layout.data, &step.id).trim()));
    if replay {
        parts.push("LOCAL BENCHMARK ONLY. Never publish, push, access remote services or other worktrees. Simulate external actions locally. No PRs or issue updates.".into());
    }
    parts.join("\n\n")
}

fn describe_targets(pipeline: &Pipeline, step: &Step) -> String {
    step.allowed_targets
        .iter()
        .map(|t| match t.as_str() {
            "next" => match pipeline.next_step(&step.id) {
                Some(s) => format!("- `\"next\"`: on to {}", s.name),
                None => "- `\"next\"`: the item is done".into(),
            },
            "human" => "- `\"human\"`: stop and ask the human".into(),
            id => format!("- `\"{id}\"`: send to {}", pipeline.step(id).map_or(id, |s| &s.name)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn output_section(layout: &Layout, pipeline: &Pipeline, item: &Item, step: &Step, n: u32) -> String {
    format!(
        "## Your output\n\n- Message file: `{}`\n- Transition file: `{}`\n\nAllowed transitions:\n{}\n",
        layout.message_file(&item.id, n, &step.id).display(),
        layout.transition_file(&item.id, n, &step.id).display(),
        describe_targets(pipeline, step),
    )
}

fn notes_section(notes: &[Note]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut s = "## Notes from the human for this run\n\n".to_string();
    for note in notes {
        s.push_str(&format!("- ({}) {}\n", note.at.format("%Y-%m-%d %H:%M"), note.text.trim()));
    }
    s.push('\n');
    s
}

/// The item's message files, oldest first, as a Markdown list.
fn messages_list(layout: &Layout, item: &Item, mode: config::MessageIndex) -> String {
    let mut messages: Vec<String> = std::fs::read_dir(layout.item_dir(&item.id).join("messages"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    messages.sort_by_key(|name| name.split('-').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0));
    if mode == config::MessageIndex::Last && messages.len() > 1 {
        messages.drain(..messages.len()-1);
    }
    if messages.is_empty() {
        "(none yet: you are the first agent on this item)".to_string()
    } else {
        messages.iter().map(|m| format!("- `messages/{m}`")).collect::<Vec<_>>().join("\n")
    }
}

fn initial_prompt(layout: &Layout, pipeline: &Pipeline, item: &Item, step: &Step, n: u32, notes: &[Note]) -> String {
    let dir = layout.item_dir(&item.id);
    let c = &step.context;
    let mut text = format!("# Work item {}", item.id);
    let mut read = Vec::new();
    if c.issue {
        text.push_str(&format!(": {}\n\n- Issue: {}", item.title, item.url.as_deref().unwrap_or("(pasted text, no GitHub issue)")));
        read.push("the issue");
    }
    text.push_str(&format!(
        "\n- Step: {} (`{}`), run {n}, iteration {} of max {}\n\
         - Working directory: `{}` (git worktree, branch `{}`, created from `{}`)\n\
         - Work item folder: `{}`\n",
        step.name, step.id, item.iteration, pipeline.max_iterations, layout.worktree(&item.id).display(),
        item.branch, layout.main, dir.display(),
    ));
    if c.issue {
        text.push_str(&format!("- Issue text: `{}/issue.md`\n", dir.display()));
    }
    text.push('\n');
    if c.previous_messages != config::MessageIndex::None {
        let last = c.previous_messages == config::MessageIndex::Last;
        let heading = if last { "Latest message in the work item folder" } else { "Earlier messages (oldest first, in the work item folder)" };
        text.push_str(&format!("## {heading}\n\n{}\n\n", messages_list(layout, item, c.previous_messages)));
        read.push(if last { "the latest message if present" } else { "the relevant earlier messages" });
    }
    if c.pipeline_history {
        text.push_str("## Pipeline history\n\n");
        let mut prior = item.runs.iter().filter(|r| r.n < n).peekable();
        if prior.peek().is_none() {
            text.push_str("(this is the first run)\n");
        }
        for r in prior {
            let name = pipeline.step(&r.step).map_or(r.step.as_str(), |s| &s.name);
            text.push_str(&format!("- run {} {}: {}\n", r.n, name, r.outcome.as_deref().unwrap_or("(unfinished)")));
        }
        text.push('\n');
    }
    text.push_str(&notes_section(notes));
    text.push_str(&output_section(layout, pipeline, item, step, n));
    if !read.is_empty() {
        text.push_str(&format!("\nStart by reading {}.", read.join(" and ")));
    }
    text
}

/// First message of a merge-conflict run (see `App::fix_conflicts`).
fn conflict_prompt(layout: &Layout, item: &Item, n: u32) -> String {
    let dir = layout.item_dir(&item.id);
    format!(
        "# Work item {id}: {title}\n\n\
         - Task: fix the merge conflicts of this item's pull request (run {n}). This is not a \
         pipeline step: the item stays where it is.\n\
         - Pull request: {pr}\n\
         - Main branch to merge in: `{main}`\n\
         - Working directory: `{wt}` (git worktree, branch `{branch}`)\n\
         - Work item folder: `{dir}`\n\
         - Issue text: `{dir}/issue.md`\n\n\
         ## Earlier messages (oldest first, in the work item folder)\n\n{messages}\n\n\
         ## Your output\n\n- Message file: `{message}`\n- Transition file: `{transition}`\n\n\
         Allowed transitions:\n\
         - `\"done\"`: the main branch is merged in, conflicts are resolved, committed and pushed\n\
         - `\"human\"`: stop and ask the human\n\n\
         Start by checking `git status` in the working directory.",
        id = item.id,
        title = item.title,
        pr = item.pr_url.as_deref().unwrap_or("(unknown)"),
        main = layout.main,
        wt = layout.worktree(&item.id).display(),
        branch = item.branch,
        dir = dir.display(),
        messages = messages_list(layout, item, config::MessageIndex::All),
        message = layout.message_file(&item.id, n, CONFLICT_STEP).display(),
        transition = layout.transition_file(&item.id, n, CONFLICT_STEP).display(),
    )
}

fn resume_prompt(
    layout: &Layout,
    pipeline: &Pipeline,
    item: &Item,
    step: &Step,
    n: u32,
    resume: &PendingResume,
    notes: &[Note],
) -> String {
    format!(
        "Message from the human supervising this pipeline:\n\n{}\n\n---\n\n\
         This continues your earlier run as run {n}. Act on the message above, then write a \
         new message file and transition file at these new paths (the old ones are kept as history).\n\n{}{}",
        resume.message.trim(),
        notes_section(notes),
        output_section(layout, pipeline, item, step, n),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(name: &str) -> (Layout, Pipeline, Item) {
        let root = std::env::temp_dir().join(format!("claudechain-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let layout = Layout { repo: root.clone(), data: root.join("data"), main: "main".into() };
        let pipeline = config::load_or_init(&layout.data).unwrap();
        let now = Utc::now();
        let item = Item {
            id: "item-1".into(),
            number: None,
            title: "t".into(),
            url: None,
            branch: "claudechain/item-1".into(),
            created: now,
            step: "build_test".into(),
            status: Status::Running,
            status_detail: None,
            since: now,
            iteration: 0,
            approved: false,
            runs: vec![],
            pending_notes: vec![],
            pending_resume: None,
            base_commit: None,
            pr_url: None,
            disk: None,
            conflict_restore: None,
        };
        (layout, pipeline, item)
    }

    fn start_run(layout: &Layout, item: &mut Item, step: &str, transition: Option<&str>) -> u32 {
        let n = item.next_run_number();
        item.step = step.into();
        item.status = Status::Running;
        item.runs.push(Run {
            n,
            step: step.into(),
            model: "m".into(),
            started: Utc::now(),
            ended: None,
            resumed_from: None,
            session_id: None,
            cost_usd: None,
            tokens: None,
            usage: None,
            transition: None,
            outcome: None,
            failed: false,
        });
        if let Some(t) = transition {
            store::write_atomic(&layout.transition_file(&item.id, n, step), t.as_bytes()).unwrap();
        }
        n
    }

    fn ok() -> Result<runner::RunResult> {
        Ok(runner::RunResult::default())
    }

    #[test]
    fn selected_context_retains_handoff_and_replay_rules() {
        let (layout, pipeline, mut item) = setup("context");
        let mut step = pipeline.step("build_test").unwrap().clone();
        item.title = "Original issue title".into();
        for n in [999, 1000] {
            store::write_atomic(&layout.message_file(&item.id, n, "triage"), b"prior").unwrap();
        }
        let notes = [Note { at: Utc::now(), text: "Check the build".into() }];
        let render = |step: &Step| initial_prompt(&layout, &pipeline, &item, step, 1001, &notes);
        let full = render(&step);
        assert!(full.contains("999-triage.md") && full.contains("1000-triage.md"));
        assert!(full.contains("Original issue title") && full.contains("Pipeline history"));
        step.context = config::StepContext {
            issue: false,
            pipeline_history: false,
            general_prompt: false,
            previous_messages: config::MessageIndex::Last,
            ..Default::default()
        };
        let reduced = render(&step);
        assert!(!reduced.contains("999-triage.md") && reduced.contains("1000-triage.md"));
        assert!(!reduced.contains("Original issue title") && !reduced.contains("issue.md"));
        assert!(!reduced.contains("Pipeline history"));
        step.context.previous_messages = config::MessageIndex::None;
        let minimal = render(&step);
        assert!(!minimal.contains("triage.md"));
        for required in ["Check the build", "transition.json", "1001-build_test.md", "Allowed transitions"] {
            assert!(minimal.contains(required));
        }
        assert!(stage_instructions(&layout, &step, true).contains("LOCAL BENCHMARK ONLY"));
        assert!(!stage_instructions(&layout, &step, false).contains("LOCAL BENCHMARK ONLY"));
    }

    #[test]
    fn claude_settings_are_scoped_to_the_stage() {
        let mut args = vec![];
        let work = std::path::Path::new("/repo/work");
        let mut context = config::StepContext::default();
        claude_context_args(&mut args, work, &context);
        assert!(args.is_empty());
        context.auto_memory = false;
        context.repository_instructions = false;
        context.exclude_dynamic_sections = true;
        claude_context_args(&mut args, work, &context);
        assert_eq!(args[0], "--exclude-dynamic-system-prompt-sections");
        let settings: Value = serde_json::from_str(&args[2]).unwrap();
        assert_eq!(settings["autoMemoryEnabled"], false);
        assert_eq!(settings["claudeMdExcludes"][0], "/repo/work/**/CLAUDE.md");
        context.system_prompt_mode = config::SystemPromptMode::Replace;
        args.clear();
        claude_context_args(&mut args, work, &context);
        assert_eq!(args[0], "--settings");
    }

    #[test]
    fn next_moves_forward() {
        let (layout, pipeline, mut item) = setup("forward");
        let n = start_run(&layout, &mut item, "build_test", Some(r#"{"to":"next","summary":"green"}"#));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!((item.step.as_str(), item.status), ("pull_request", Status::Queued));
        assert_eq!(item.iteration, 0);
        assert_eq!(item.status_detail.as_deref(), Some("green"));
        assert!(!item.run(n).unwrap().failed);
    }

    #[test]
    fn backward_move_counts_iterations_up_to_the_limit() {
        let (layout, mut pipeline, mut item) = setup("backward");
        pipeline.max_iterations = 1;
        let t = r#"{"to":"implementation","summary":"tests fail"}"#;
        let n = start_run(&layout, &mut item, "build_test", Some(t));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!((item.step.as_str(), item.status, item.iteration), ("implementation", Status::Queued, 1));

        let n = start_run(&layout, &mut item, "build_test", Some(t));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!((item.status, item.iteration), (Status::NeedsHuman, 2));
        assert!(item.status_detail.as_deref().unwrap().contains("Iteration limit"));
    }

    #[test]
    fn disallowed_or_missing_transition_needs_human() {
        let (layout, pipeline, mut item) = setup("invalid");
        let n = start_run(&layout, &mut item, "build_test", Some(r#"{"to":"triage"}"#));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!(item.status, Status::NeedsHuman);
        assert!(item.run(n).unwrap().failed);

        let n = start_run(&layout, &mut item, "build_test", None);
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!(item.status, Status::NeedsHuman);
        assert!(item.status_detail.as_deref().unwrap().contains("without writing transition.json"));

        let n = start_run(&layout, &mut item, "build_test", Some("not json"));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert!(item.status_detail.as_deref().unwrap().contains("invalid transition.json"));
    }

    #[test]
    fn human_transition_and_stop() {
        let (layout, pipeline, mut item) = setup("human");
        let n = start_run(&layout, &mut item, "triage", Some(r#"{"to":"human","summary":"unclear"}"#));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!(item.status, Status::NeedsHuman);
        assert_eq!(item.status_detail.as_deref(), Some("Agent asked for a human: unclear"));

        let n = start_run(&layout, &mut item, "triage", Some(r#"{"to":"next"}"#));
        let stopped = runner::RunResult { stopped: true, ..Default::default() };
        finish_run(&layout, &pipeline, &mut item, n, Ok(stopped));
        assert_eq!(item.status, Status::NeedsHuman);
        assert_eq!(item.step, "triage");
    }

    #[test]
    fn next_from_last_step_is_done_and_records_pr() {
        let (layout, pipeline, mut item) = setup("done");
        let t = r#"{"to":"next","summary":"opened","pr_url":"https://github.com/o/r/pull/1"}"#;
        let n = start_run(&layout, &mut item, "pull_request", Some(t));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        assert_eq!(item.status, Status::Done);
        assert_eq!(item.pr_url.as_deref(), Some("https://github.com/o/r/pull/1"));
    }

    #[test]
    fn reset_forgets_progress_but_keeps_identity() {
        let (layout, pipeline, mut item) = setup("reset");
        let t = r#"{"to":"next","summary":"s","pr_url":"https://github.com/o/r/pull/1"}"#;
        let n = start_run(&layout, &mut item, "pull_request", Some(t));
        finish_run(&layout, &pipeline, &mut item, n, ok());
        item.iteration = 2;
        item.base_commit = Some("abc".into());
        item.pending_notes.push(Note { at: Utc::now(), text: "x".into() });
        let first = pipeline.steps[0].id.clone();
        item.reset(&first);
        assert!(item.runs.is_empty());
        assert!(item.pending_notes.is_empty());
        assert!(item.pending_resume.is_none());
        assert!(item.base_commit.is_none());
        assert!(item.pr_url.is_none());
        assert_eq!(item.iteration, 0);
        assert!(!item.approved);
        assert_eq!(item.step, first);
        assert_eq!(item.status, Status::Queued);
        assert_eq!(item.id, "item-1");
        assert_eq!(item.branch, "claudechain/item-1");
        assert_eq!(item.next_run_number(), 1);
    }

    #[test]
    fn conflict_run_restores_status_and_records_outcome() {
        let (layout, _pipeline, mut item) = setup("conflict");
        item.status = Status::Done;
        item.status_detail = Some("opened".into());
        item.step = "pull_request".into();
        let since = item.since;
        let n = item.next_run_number();
        item.conflict_restore = Some(SavedStatus { status: item.status, detail: item.status_detail.clone(), since });
        item.runs.push(Run {
            n,
            step: CONFLICT_STEP.into(),
            model: "m".into(),
            started: Utc::now(),
            ended: None,
            resumed_from: None,
            session_id: None,
            cost_usd: None,
            tokens: None,
            usage: None,
            transition: None,
            outcome: None,
            failed: false,
        });
        item.set_status(Status::Running, None);
        store::write_atomic(&layout.transition_file(&item.id, n, CONFLICT_STEP), br#"{"to":"done","summary":"merged"}"#).unwrap();
        finish_conflict_run(&layout, &mut item, n, ok());
        assert_eq!((item.status, item.step.as_str()), (Status::Done, "pull_request"));
        assert_eq!(item.status_detail.as_deref(), Some("opened"));
        assert_eq!(item.since, since);
        assert!(item.conflict_restore.is_none());
        let run = item.run(n).unwrap();
        assert!(!run.failed && run.ended.is_some());
        assert_eq!(run.outcome.as_deref(), Some("Conflicts fixed: merged"));

        // A run asking for the human fails but still leaves the item alone.
        let n = item.next_run_number();
        item.conflict_restore = Some(SavedStatus { status: item.status, detail: None, since });
        item.runs.push(Run { n, ended: None, transition: None, outcome: None, ..item.runs[0].clone() });
        item.set_status(Status::Running, None);
        store::write_atomic(&layout.transition_file(&item.id, n, CONFLICT_STEP), br#"{"to":"human","summary":"tricky"}"#).unwrap();
        finish_conflict_run(&layout, &mut item, n, ok());
        assert_eq!(item.status, Status::Done);
        let run = item.run(n).unwrap();
        assert!(run.failed);
        assert_eq!(run.outcome.as_deref(), Some("→ human: Agent asked for a human: tricky"));
    }

    #[test]
    fn issue_refs() {
        assert_eq!(git::issue_ref("#12").as_deref(), Some("12"));
        assert_eq!(git::issue_ref(" 7 ").as_deref(), Some("7"));
        assert!(git::issue_ref("https://github.com/o/r/issues/3").is_some());
        assert!(git::issue_ref("Fix the thing\n\nbody").is_none());
        assert!(git::issue_ref("#").is_none());
    }
}
