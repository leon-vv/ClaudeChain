use std::convert::Infallible;
use std::path::{Component, Path as FsPath};
use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::config;
use crate::generate;
use crate::git;
use crate::orchestrator::{self, App, MessageMode};
use crate::store::Layout;
use crate::workspace::{self, Workspace};

type Ws = Arc<Workspace>;

/// Which open repository a request is about: the browser tab passes its id
/// as `?repo=<id>`. Without it, the most recently opened one is used.
#[derive(Deserialize, Default)]
struct RepoQuery {
    repo: Option<String>,
}

fn repo_param(parts: &Parts) -> Option<String> {
    Query::<RepoQuery>::try_from_uri(&parts.uri)
        .ok()
        .and_then(|q| q.0.repo)
        .filter(|r| !r.is_empty())
}

/// The app for the request's repository (see `RepoQuery`); fails when it
/// isn't open.
pub struct Cur(Arc<App>);

impl FromRequestParts<Ws> for Cur {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, ws: &Ws) -> Result<Self, ApiError> {
        let id = repo_param(parts);
        ws.resolve(id.as_deref())
            .await?
            .map(Cur)
            .ok_or_else(|| anyhow::anyhow!("this repository is not open").into())
    }
}

pub struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": format!("{:#}", self.0)});
        // Lets the UI offer to fix a folder that needs `git init` or a first commit.
        if let Some(setup) = self.0.downcast_ref::<workspace::RepoSetup>() {
            body["code"] = json!(setup.code());
        }
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

// Fetch on the server so remote browsers need neither Tailscale nor CORS access.
async fn llama_models(State(ws): State<Ws>) -> ApiResult<Json<Vec<String>>> {
    let url = ws.account.llama_url();
    let result = crate::codex::llama_models(&url).await.as_ref().and_then(llama_ids);
    match result {
        Some(ids) => Ok(Json(ids)),
        None if !ws.account.llama_url_configured() => Ok(Json(vec![])),
        None => Err(anyhow::anyhow!(
            "Could not list llama.cpp models. Check the llama.cpp server URL in Settings and curl."
        )
        .into()),
    }
}

#[derive(Deserialize)]
struct LlamaUrl {
    url: String,
}

async fn put_llama_url(State(ws): State<Ws>, Json(l): Json<LlamaUrl>) -> ApiResult<Json<Value>> {
    let raw = l.url.trim();
    if raw.chars().any(char::is_whitespace) {
        return Err(anyhow::anyhow!("llama.cpp server URL must not contain spaces or newlines").into());
    }
    let url = if raw.is_empty() {
        String::new()
    } else if raw.contains("://") {
        if !raw.starts_with("http://") && !raw.starts_with("https://") {
            return Err(anyhow::anyhow!("llama.cpp server URL must start with http:// or https://").into());
        }
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    ws.account.set_llama_url(Some(&url));
    let account = orchestrator::account_json(&ws.account);
    let _ = ws.events.send(orchestrator::Envelope::global(orchestrator::UiEvent::Limits { account: account.clone() }));
    Ok(Json(account))
}

// Discovered models are only offered in pickers; they are not added to the
// saved pipeline model list.
async fn openrouter_models(State(ws): State<Ws>) -> ApiResult<Json<Vec<String>>> {
    let key = ws.account.openrouter_key();
    let result = crate::openrouter::models(key.as_deref()).await;
    match result.as_ref().and_then(crate::openrouter::ids) {
        Some(ids) => Ok(Json(ids)),
        None if key.is_none() && std::env::var_os("CLAUDECHAIN_OPENROUTER_URL").is_none() => Ok(Json(vec![])),
        None => Err(anyhow::anyhow!(
            "Could not list OpenRouter models. Check network access, the API key and CLAUDECHAIN_OPENROUTER_URL."
        )
        .into()),
    }
}

#[derive(Deserialize)]
struct OpenRouterKey {
    api_key: String,
}

async fn put_openrouter_key(State(ws): State<Ws>, Json(k): Json<OpenRouterKey>) -> ApiResult<Json<Value>> {
    let key = k.api_key.trim();
    if key.chars().any(char::is_whitespace) {
        return Err(anyhow::anyhow!("OpenRouter API key must not contain spaces or newlines").into());
    }
    ws.account.set_openrouter_key(Some(key));
    let account = orchestrator::account_json(&ws.account);
    let _ = ws.events.send(orchestrator::Envelope::global(orchestrator::UiEvent::Limits { account: account.clone() }));
    Ok(Json(account))
}

fn llama_ids(response: &Value) -> Option<Vec<String>> {
    let data = response.get("data")?.as_array()?;
    Some(data.iter().filter_map(|m| m.get("id")?.as_str())
        .map(str::trim).filter(|id| !id.is_empty() && !id.starts_with('-'))
        .map(|id| format!("llama:{id}")).collect())
}

pub fn router(ws: Ws, allowed_hosts: Vec<String>) -> Router {
    Router::new()
        .route("/", get(|| static_file("text/html; charset=utf-8", include_str!("../static/index.html"))))
        .route("/optimization.js", get(|| static_file("text/javascript", include_str!("../static/optimization.js"))))
        .route("/app.js", get(|| static_file("text/javascript", include_str!("../static/app.js"))))
        .route("/resources.js", get(|| static_file("text/javascript", include_str!("../static/resources.js"))))
        .route("/style.css", get(|| static_file("text/css", include_str!("../static/style.css"))))
        .route("/favicon.svg", get(|| static_file("image/svg+xml", include_str!("../static/favicon.svg"))))
        .route("/api/optimizations", get(studies).post(start_study))
        .route("/api/optimizations/{id}/continue", post(continue_study))
        .route("/api/optimizations/{id}/{action}", post(study_action))
        .route("/api/state", get(state))
        .route("/api/llama/models", get(llama_models))
        .route("/api/openrouter/models", get(openrouter_models))
        .route("/api/settings/openrouter", put(put_openrouter_key))
        .route("/api/settings/llama", put(put_llama_url))
        .route("/api/events", get(events))
        .route("/api/workspace", post(open_workspace))
        .route("/api/pipelines", post(add_pipeline))
        .route("/api/pipelines/rename", post(rename_pipeline))
        .route("/api/fs", get(list_dir))
        .route("/api/resources", get(resources))
        .route("/api/limits", put(put_limits))
        .route("/api/pause", put(put_pause))
        .route("/api/limits/refresh", post(refresh_limits))
        .route("/api/limits/codex/refresh", post(refresh_codex_limits))
        .route("/api/pipeline", put(put_pipeline))
        .route("/api/pipeline/export", get(export_pipeline))
        .route("/api/pipeline/import", post(import_pipeline))
        .route("/api/pipeline/generate", post(generate_pipeline))
        .route("/api/settings", put(put_settings))
        .route("/api/steps/{step}", put(put_step))
        .route("/api/prompts/{id}", get(get_prompt).put(put_prompt))
        .route("/api/items", post(add_item))
        .route("/api/items/{id}", axum::routing::delete(remove_item))
        .route("/api/items/{id}/approve", post(approve))
        .route("/api/items/{id}/move", post(move_item))
        .route("/api/items/{id}/retry", post(retry))
        .route("/api/items/{id}/restart", post(restart))
        .route("/api/items/{id}/stop", post(stop))
        .route("/api/items/{id}/fix-conflicts", post(fix_conflicts))
        .route("/api/items/{id}/message", post(message))
        .route("/api/items/{id}/runs/{n}", get(get_run))
        .route("/api/items/{id}/files", get(list_files))
        .route("/api/items/{id}/file", get(get_file))
        .route("/api/items/{id}/diff", get(get_diff))
        .route("/mcp", post(crate::mcp::handle))
        .layer(middleware::from_fn(move |req, next| guard(allowed_hosts.clone(), req, next)))
        .with_state(ws)
}

/// The API can run agents and read the filesystem, so other websites must not
/// be able to use it through the browser: the Host header must be a local name
/// (against DNS rebinding) and changes need a custom header, which a
/// cross-origin page can't send without a CORS preflight we never approve.
pub(crate) async fn guard(allowed_hosts: Vec<String>, req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let name = host.rsplit_once(':').map_or(host, |(n, port)| if port.chars().all(|c| c.is_ascii_digit()) { n } else { host });
    let host_ok = allowed_hosts.is_empty() || allowed_hosts.iter().any(|a| a == name);
    if !host_ok {
        return (StatusCode::FORBIDDEN, "unexpected Host header").into_response();
    }
    let changes = !matches!(*req.method(), Method::GET | Method::HEAD);
    if changes && req.headers().get("x-claudechain").is_none() {
        return (StatusCode::FORBIDDEN, "missing x-claudechain header").into_response();
    }
    next.run(req).await
}

async fn static_file(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "no-cache")], body)
}

async fn studies(Cur(app): Cur) -> ApiResult<Json<Value>> {
    Ok(Json(crate::optimization::list(&app)?))
}

async fn start_study(Cur(app): Cur, Json(request): Json<crate::optimization::Request>) -> ApiResult<Json<Value>> {
    Ok(Json(crate::optimization::start(app, request).await?))
}

async fn continue_study(Cur(app): Cur, Path(id): Path<String>, Json(r): Json<crate::optimization::FollowUp>) -> ApiResult<Json<Value>> {
    Ok(Json(crate::optimization::follow_up(app,&id,r)?))
}

async fn study_action(Cur(app): Cur, Path((id, action)): Path<(String,String)>) -> ApiResult<Json<Value>> {
    crate::optimization::action(&app, &id, &action).await?;
    Ok(Json(json!({"ok":true})))
}

async fn state(State(ws): State<Ws>, Query(q): Query<RepoQuery>) -> Json<Value> {
    let id = q.repo.filter(|r| !r.is_empty());
    let app = match ws.resolve(id.as_deref()).await {
        Ok(app) => app,
        Err(e) => {
            tracing::warn!("could not reopen repository {id:?}: {e:#}");
            None
        }
    };
    let recent = ws.recent();
    let open = ws.open_repos();
    let Some(app) = app else {
        return Json(json!({
            "id": null,
            "repo": null,
            "open": open,
            "recent": recent,
            "home": workspace::home_dir(),
            "account": orchestrator::account_json(&ws.account),
        }));
    };
    // `step` is named for TOML's [[step]] tables; the API calls it `steps`.
    let mut pipeline = json!(app.pipeline());
    if let Some(obj) = pipeline.as_object_mut() {
        let steps = obj.remove("step").unwrap_or_default();
        obj.insert("steps".into(), steps);
    }
    let items: Vec<_> = app.items.lock().unwrap().values().cloned().collect();
    let known = workspace::pipelines(&app.layout.repo, &app.layout.data);
    let live = ws.apps();
    let pipelines: Vec<Value> = known
        .pipelines
        .iter()
        .map(|p| {
            let running = live.iter().find(|a| a.layout.repo == app.layout.repo && a.layout.data == p.data).map_or(0, |a| a.agents().len());
            let id = workspace::repo_id(&app.layout.repo, &p.data);
            json!({"id": id, "name": p.name, "data": p.data, "missing": !p.data.is_dir(), "running": running})
        })
        .collect();
    Json(json!({
        "id": app.id,
        "repo": app.layout.repo,
        "data": app.layout.data,
        "main": app.layout.main,
        "default_data": workspace::default_data_dir(&app.layout.repo),
        "open": open,
        "recent": recent,
        "home": workspace::home_dir(),
        "account": orchestrator::account_json(&ws.account),
        "pipeline": pipeline,
        "pipeline_name": known.name,
        "pipelines": pipelines,
        "items": items,
    }))
}

/// Live updates for one repository (`?repo=<id>`, else the default one)
/// plus the events that concern every tab.
async fn events(State(ws): State<Ws>, Query(q): Query<RepoQuery>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let id = q.repo.filter(|r| !r.is_empty()).or_else(|| ws.app(None).map(|a| a.id.clone()));
    let stream = BroadcastStream::new(ws.events.subscribe()).filter_map(move |msg| match msg {
        Ok(env) if env.is_for(id.as_deref()) => Some(Ok(Event::default().json_data(env.event).unwrap_or_default())),
        Ok(_) => None,
        // The browser fell behind; it reloads the full state.
        Err(BroadcastStreamRecvError::Lagged(_)) => Some(Ok(Event::default().data(r#"{"kind":"resync"}"#))),
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct OpenWorkspace {
    repo: String,
    data: Option<String>,
    main: Option<String>,
    /// Run `git init` / create an empty first commit if needed (user confirmed).
    #[serde(default)]
    init: bool,
}

async fn open_workspace(State(ws): State<Ws>, Json(o): Json<OpenWorkspace>) -> ApiResult<Json<Value>> {
    let data = o.data.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(FsPath::new);
    let id = ws.open(FsPath::new(o.repo.trim()), data, o.main.as_deref(), o.init).await?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct AddPipeline {
    name: String,
    data: String,
}

async fn add_pipeline(Cur(app): Cur, State(ws): State<Ws>, Json(p): Json<AddPipeline>) -> ApiResult<Json<Value>> {
    let id = ws.add_pipeline(&app, &p.name, FsPath::new(p.data.trim())).await?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct RenamePipeline {
    name: String,
}

async fn rename_pipeline(Cur(app): Cur, State(ws): State<Ws>, Json(p): Json<RenamePipeline>) -> ApiResult<Json<Value>> {
    ws.rename_pipeline(&app, &p.name).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct DirQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    hidden: bool,
}

async fn list_dir(Query(q): Query<DirQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(workspace::list_dir(&q.path, q.hidden)?)))
}

/// System load, history, and CPU/memory of each running agent's process
/// tree: the agents of every pipeline of the tab's repository (`data` and
/// `pipeline` say which one; see `RepoQuery`).
async fn resources(State(ws): State<Ws>, Query(q): Query<RepoQuery>) -> Json<Value> {
    let mut agents: Vec<Value> = vec![];
    if let Some(cur) = ws.app(q.repo.as_deref().filter(|r| !r.is_empty())) {
        for app in ws.apps().into_iter().filter(|a| a.layout.repo == cur.layout.repo) {
            let name = workspace::pipelines(&app.layout.repo, &app.layout.data).name;
            for a in app.agents() {
                let usage = ws.monitor.tree(a.pid);
                agents.push(json!({"agent": a, "usage": usage, "data": app.layout.data, "pipeline": name}));
            }
        }
    }
    Json(json!({
        "system": ws.monitor.latest(),
        "history": ws.monitor.history(),
        "agents": agents,
        "server": ws.monitor.tree(std::process::id()),
    }))
}

#[derive(Deserialize)]
struct LimitSettings {
    pause_above: Option<f64>,
}

async fn put_limits(State(ws): State<Ws>, Json(l): Json<LimitSettings>) -> ApiResult<Json<Value>> {
    ws.account.set_pause_above(l.pause_above);
    let account = orchestrator::account_json(&ws.account);
    let _ = ws.events.send(orchestrator::Envelope::global(orchestrator::UiEvent::Limits { account: account.clone() }));
    Ok(Json(account))
}

/// Reads Codex's plan usage from its session logs again.
async fn refresh_codex_limits(State(ws): State<Ws>) -> ApiResult<Json<Value>> {
    let w = ws.clone();
    let _ = tokio::task::spawn_blocking(move || w.refresh_codex_limits()).await;
    let account = orchestrator::account_json(&ws.account);
    ws.emit_limits();
    Ok(Json(account))
}

/// Drops the recorded plan usage so runs held back by it start again.
async fn refresh_limits(State(ws): State<Ws>) -> ApiResult<Json<Value>> {
    ws.account.forget_limits();
    let account = orchestrator::account_json(&ws.account);
    let _ = ws.events.send(orchestrator::Envelope::global(orchestrator::UiEvent::Limits { account: account.clone() }));
    // Plan limits are account-wide, so every open repository may resume.
    for app in ws.apps() {
        app.wake();
    }
    Ok(Json(account))
}

#[derive(Deserialize)]
struct PauseSettings {
    paused: bool,
}

/// Pauses or resumes picking up queued items. Also ends the hold that follows
/// stopping an item, since the human has now decided how the queue goes on.
async fn put_pause(State(ws): State<Ws>, Json(p): Json<PauseSettings>) -> ApiResult<Json<Value>> {
    ws.account.set_manual_paused(p.paused);
    ws.account.set_hold_for(None);
    let account = orchestrator::account_json(&ws.account);
    let _ = ws.events.send(orchestrator::Envelope::global(orchestrator::UiEvent::Limits { account: account.clone() }));
    // Pausing is account-wide, so every open repository may resume.
    for app in ws.apps() {
        app.wake();
    }
    Ok(Json(account))
}

async fn put_pipeline(Cur(app): Cur, Json(p): Json<config::Pipeline>) -> ApiResult<Json<Value>> {
    app.replace_pipeline(p)?;
    Ok(Json(json!({})))
}

async fn export_pipeline(Cur(app): Cur) -> ApiResult<Json<Value>> {
    let text = config::export_bundle(&app.layout.data, &app.pipeline())?;
    Ok(Json(json!({"text": text})))
}

#[derive(Deserialize)]
struct ImportRequest {
    text: String,
    /// Only parse and validate; return a summary without changing anything.
    #[serde(default)]
    dry_run: bool,
}

async fn import_pipeline(Cur(app): Cur, Json(r): Json<ImportRequest>) -> ApiResult<Json<Value>> {
    let bundle = config::parse_bundle(&r.text)?;
    let steps: Vec<Value> = bundle
        .pipeline
        .steps
        .iter()
        .map(|s| json!({"id": s.id, "name": s.name, "model": s.model, "tools": s.tools, "permission_mode": s.permission_mode}))
        .collect();
    if !r.dry_run {
        app.import_pipeline(bundle)?;
    }
    Ok(Json(json!({"steps": steps})))
}

#[derive(Deserialize)]
struct GenerateRequest {
    prompt: String,
    model: String,
    /// Models the generated steps may use (the editor's list); defaults to
    /// the pipeline's.
    #[serde(default)]
    models: Option<Vec<String>>,
}

/// Asks Claude for a pipeline draft; nothing is saved here.
async fn generate_pipeline(Cur(app): Cur, Json(r): Json<GenerateRequest>) -> ApiResult<Json<Value>> {
    let models = r.models.filter(|m| !m.is_empty()).unwrap_or_else(|| app.pipeline().models);
    let g = generate::generate(&app.claude, &app.layout.repo, &r.model, &r.prompt, &models).await?;
    Ok(Json(json!(g)))
}

#[derive(Deserialize)]
struct Settings {
    max_iterations: u32,
}

async fn put_settings(Cur(app): Cur, Json(s): Json<Settings>) -> ApiResult<Json<Value>> {
    app.update_pipeline(|p| {
        p.max_iterations = s.max_iterations;
        Ok(())
    })?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
#[derive(Default)]
struct StepUpdate {
    name: Option<String>,
    model: Option<String>,
    /// Thinking level; an empty string resets it to Claude's default.
    effort: Option<String>,
    max_workers: Option<usize>,
    require_approval: Option<bool>,
}

/// Applies the fields present in `u` to `s`. Fails on an empty name.
fn apply_step_update(s: &mut config::Step, u: StepUpdate) -> anyhow::Result<()> {
    if let Some(n) = u.name {
        let n = n.trim();
        if n.is_empty() {
            anyhow::bail!("step name cannot be empty");
        }
        s.name = n.to_string();
    }
    if let Some(m) = u.model {
        s.model = m;
    }
    if let Some(e) = u.effort {
        let e = e.trim();
        if e.is_empty() {
            s.effort = None;
        } else if config::EFFORT_LEVELS.contains(&e) {
            s.effort = Some(e.to_string());
        } else {
            anyhow::bail!("unknown effort '{e}': use one of {}", config::EFFORT_LEVELS.join(", "));
        }
    }
    if let Some(w) = u.max_workers {
        s.max_workers = w;
    }
    if let Some(a) = u.require_approval {
        s.require_approval = a;
    }
    Ok(())
}

async fn put_step(Cur(app): Cur, Path(step): Path<String>, Json(u): Json<StepUpdate>) -> ApiResult<Json<Value>> {
    app.update_pipeline(|p| {
        let s = p.step_mut(&step).ok_or_else(|| anyhow::anyhow!("unknown step '{step}'"))?;
        apply_step_update(s, u)
    })?;
    Ok(Json(json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llama_discovery_preserves_server_ids() {
        let response = json!({"data": [{"id":"org/Qwen:Q4"}, {}, {"id":" "}, {"id":"-x"}, {"id":"second"}]});
        assert_eq!(llama_ids(&response).unwrap(), ["llama:org/Qwen:Q4", "llama:second"]);
        assert_eq!(llama_ids(&json!({"error":"offline"})), None);
    }

    #[test]
    fn openrouter_discovery_preserves_server_ids() {
        let response = json!({"data": [{"id":"anthropic/claude-sonnet-4"}, {}, {"id":" "}, {"id":"-x"}, {"id":"bad id"}]});
        assert_eq!(
            crate::openrouter::ids(&response).unwrap(),
            ["openrouter:anthropic/claude-sonnet-4"]
        );
        assert_eq!(crate::openrouter::ids(&json!({"error":"offline"})), None);
    }

    fn step() -> config::Step {
        config::Step {
            context: Default::default(),
            id: "review".into(),
            name: "Review".into(),
            model: "claude-opus-5-5".into(),
            effort: None,
            max_workers: 1,
            require_approval: false,
            allowed_targets: vec!["next".into()],
            tools: vec!["Write".into()],
            permission_mode: "dontAsk".into(),
        }
    }

    fn update(name: Option<&str>) -> StepUpdate {
        StepUpdate { name: name.map(Into::into), ..Default::default() }
    }

    #[test]
    fn rename_trims_and_keeps_id() {
        let mut s = step();
        apply_step_update(&mut s, update(Some("  Code review "))).unwrap();
        assert_eq!(s.name, "Code review");
        assert_eq!(s.id, "review");
        assert_eq!(s.model, "claude-opus-5-5");
    }

    #[test]
    fn rename_rejects_empty() {
        let mut s = step();
        assert!(apply_step_update(&mut s, update(Some("   "))).is_err());
        assert_eq!(s.name, "Review");
    }

    #[test]
    fn update_without_name_leaves_name() {
        let mut s = step();
        apply_step_update(&mut s, StepUpdate { max_workers: Some(3), ..Default::default() }).unwrap();
        assert_eq!(s.name, "Review");
        assert_eq!(s.max_workers, 3);
    }

    #[test]
    fn effort_set_clear_and_reject() {
        let mut s = step();
        apply_step_update(&mut s, StepUpdate { effort: Some("high".into()), ..Default::default() }).unwrap();
        assert_eq!(s.effort.as_deref(), Some("high"));
        assert!(apply_step_update(&mut s, StepUpdate { effort: Some("extreme".into()), ..Default::default() }).is_err());
        assert_eq!(s.effort.as_deref(), Some("high"));
        apply_step_update(&mut s, StepUpdate { effort: Some(String::new()), ..Default::default() }).unwrap();
        assert_eq!(s.effort, None);
    }
}

fn check_prompt_id(app: &App, id: &str) -> ApiResult<()> {
    if id != "general" && id != config::CONFLICT_STEP && app.pipeline().step(id).is_none() {
        return Err(anyhow::anyhow!("unknown prompt '{id}'").into());
    }
    Ok(())
}

async fn get_prompt(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    check_prompt_id(&app, &id)?;
    Ok(Json(json!({"text": config::read_prompt(&app.layout.data, &id)})))
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

async fn put_prompt(Cur(app): Cur, Path(id): Path<String>, Json(t): Json<Text>) -> ApiResult<Json<Value>> {
    check_prompt_id(&app, &id)?;
    config::write_prompt(&app.layout.data, &id, &t.text)?;
    Ok(Json(json!({})))
}

async fn add_item(Cur(app): Cur, Json(t): Json<Text>) -> ApiResult<Json<Value>> {
    let item = app.add_item(&t.text).await?;
    Ok(Json(json!(item)))
}

async fn remove_item(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.remove_item(&id).await?;
    Ok(Json(json!({})))
}

async fn approve(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.approve(&id)?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Move {
    step: String,
    note: Option<String>,
}

async fn move_item(Cur(app): Cur, Path(id): Path<String>, Json(m): Json<Move>) -> ApiResult<Json<Value>> {
    app.move_item(&id, &m.step, m.note)?;
    Ok(Json(json!({})))
}

async fn retry(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.retry(&id)?;
    Ok(Json(json!({})))
}

async fn restart(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.restart_item(&id).await?;
    Ok(Json(json!({})))
}

async fn stop(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    app.stop(&id)?;
    // Keep other queued items from taking the free slot while the human deals
    // with the stopped one; released through `PUT /api/pause`.
    if !app.account.manual_paused() {
        app.account.set_hold_for(Some(id));
        app.emit_account();
    }
    Ok(Json(json!({})))
}

/// Starts the merge-conflict agent for the item's pull request.
async fn fix_conflicts(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let run = app.fix_conflicts(&id)?;
    Ok(Json(json!({ "run": run })))
}

#[derive(Deserialize)]
struct Message {
    text: String,
    mode: MessageMode,
    run: Option<u32>,
}

async fn message(Cur(app): Cur, Path(id): Path<String>, Json(m): Json<Message>) -> ApiResult<Json<Value>> {
    let delivered = app.send_message(&id, m.run, m.mode, m.text)?;
    Ok(Json(json!({ "delivered": delivered })))
}

fn read_opt(path: &FsPath) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

async fn get_run(Cur(app): Cur, Path((id, n)): Path<(String, u32)>) -> ApiResult<Json<Value>> {
    let run = {
        let items = app.items.lock().unwrap();
        let item = items.get(&id).ok_or_else(|| anyhow::anyhow!("no item '{id}'"))?;
        item.run(n).cloned().ok_or_else(|| anyhow::anyhow!("no run {n}"))?
    };
    let l: &Layout = &app.layout;
    let dir = l.run_dir(&id, n, &run.step);
    let input: Value = read_opt(&dir.join("input.json"))
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let events: Vec<Value> = read_opt(&dir.join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    Ok(Json(json!({
        "run": run,
        "input": input,
        "events": events,
        "message": read_opt(&l.message_file(&id, n, &run.step)),
        "transition": read_opt(&l.transition_file(&id, n, &run.step)),
        "stderr": read_opt(&dir.join("stderr.log")).filter(|s| !s.trim().is_empty()),
    })))
}

async fn list_files(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let root = app.layout.item_dir(&id);
    let mut files = vec![];
    collect_files(&root, &root, &mut files)?;
    files.sort();
    Ok(Json(json!(files)))
}

fn collect_files(root: &FsPath, dir: &FsPath, out: &mut Vec<String>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.display().to_string());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

async fn get_file(Cur(app): Cur, Path(id): Path<String>, Query(q): Query<FileQuery>) -> ApiResult<Json<Value>> {
    let rel = FsPath::new(&q.path);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(anyhow::anyhow!("invalid path").into());
    }
    let text = std::fs::read_to_string(app.layout.item_dir(&id).join(rel))?;
    Ok(Json(json!({"text": text})))
}

async fn get_diff(Cur(app): Cur, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let base = app.items.lock().unwrap().get(&id).and_then(|i| i.base_commit.clone());
    let text = git::diff(&app.layout.worktree(&id), base.as_deref()).await?;
    Ok(Json(json!({"text": text})))
}
