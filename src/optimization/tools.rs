//! A temporary loopback MCP endpoint for one optimizer. It has no board or
//! acceptance tools. Only the study task can mutate state or launch replays.

use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};

pub(super) struct Call {
    pub name: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<Value>>,
}

#[derive(Clone)]
pub(super) struct Endpoint {
    pub(super) dir: PathBuf,
    pub(super) tx: mpsc::Sender<Call>,
}

pub(super) fn router(dir: PathBuf, tx: mpsc::Sender<Call>) -> Router {
    Router::new()
        .route("/mcp", post(handle))
        .layer(middleware::from_fn(|req, next| crate::web::guard(vec!["127.0.0.1".into()], req, next)))
        .with_state(Endpoint { dir, tx })
}

fn tools() -> Value {
    let run = json!({"type":"integer","minimum":1});
    let string = json!({"type":"string"});
    let tool = |name: &str, description: &str, properties: Value, required: Vec<&str>| {
        json!({
            "name":name,"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        })
    };
    json!([
        tool(
            "start_pipeline",
            "Snapshot current checkout and replay the issue asynchronously. One active replay at a time. Set baseline=true to explicitly replay the original environment instead.",
            json!({"hypothesis":string,"baseline":{"type":"boolean"}}),
            vec!["hypothesis"]
        ),
        tool(
            "get_metrics",
            "Get budget, historical costs and trial summaries. Specify run for step metrics, transcript and workspace paths.",
            json!({"run":run}),
            vec![]
        ),
        tool(
            "wait_for_run",
            "Wait up to 40 seconds for a run. Repeat only while running. Returns metrics and paths, never file contents.",
            json!({"run":run}),
            vec!["run"]
        ),
        tool(
            "assess_run",
            "Record your quality verdict and brief supporting evidence after inspecting outputs.",
            json!({"run":run,"verdict":{"type":"string","enum":["Better","Equivalent","Worse","Failed","Inconclusive"]},"evidence":string}),
            vec!["run", "verdict", "evidence"]
        ),
        tool(
            "submit_optimization",
            "Finish the study. Select an assessed successful run, or 0 to keep the original environment. Report evidence, tradeoffs, limitations and any persistent VM changes.",
            json!({"run":{"type":"integer","minimum":0},"report":string,"changes":{"type":"array","items":string}}),
            vec!["run", "report", "changes"]
        )
    ])
}

async fn handle(State(endpoint): State<Endpoint>, Json(msg): Json<Value>) -> Response {
    let Some(id) = msg.get("id") else { return StatusCode::ACCEPTED.into_response() };
    let params = &msg["params"];
    let result = match msg["method"].as_str() {
        Some("initialize") => {
            let mut init = crate::mcp::initialize(params);
            init["instructions"] =
                json!("Manage this optimization study. Inspect evidence selectively with local file tools.");
            init
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools()}),
        Some("tools/call") => {
            let response = endpoint.call(params).await;
            let failed = response.is_err();
            let text = match response {
                Ok(v) => v.to_string(),
                Err(e) => format!("{e:#}").chars().take(1000).collect(),
            };
            json!({"content":[{"type":"text","text":text}],"isError":failed})
        }
        _ => {
            return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unknown method"}}))
                .into_response();
        }
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

impl Endpoint {
    pub(super) async fn call(&self, params: &Value) -> Result<Value> {
        let name = params["name"].as_str().context("missing tool name")?;
        let args = &params["arguments"];
        if matches!(name, "get_metrics" | "wait_for_run") {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
            loop {
                let s = read(&self.dir)?;
                let mut metrics = json!({"spent":s.spent,"budget":s.request.budget,"max_runs":s.request.runs,
                    "optimizer_cost":"added on session exit","phase":s.phase});
                if let Some(n) = args["run"].as_u64() {
                    let t = s.trial(n as usize)?;
                    if name == "wait_for_run" && t.running && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    let data = self.dir.join(format!("run-{n}"));
                    metrics["trial"] = json!({"run":n,"running":t.running,"successful":t.successful,"cost":t.cost,
                        "seconds":t.seconds,"commit":t.commit,"assessment":t.assessment.chars().take(500).collect::<String>(),
                        "workspace":data.join("worktrees").join(&s.request.issue),
                        "transcripts":data.join("items").join(&s.request.issue).join("runs"),"diff":data.join("solution.diff"),
                        "steps":step_metrics(&t.steps)});
                } else {
                    ensure!(name == "get_metrics", "specify run");
                    metrics["history"] = json!(self.dir.join("historical-metrics.json"));
                    metrics["runs"] = json!(s.trials.iter().enumerate().map(|(i,t)|json!({
                        "run":i+1,"running":t.running,"successful":t.successful,"cost":t.cost,"seconds":t.seconds,
                        "baseline":t.baseline
                    })).collect::<Vec<_>>());
                }
                return Ok(metrics);
            }
        }
        let s = read(&self.dir)?;
        ensure!(!s.trials.last().is_some_and(|t| t.running), "Replay active. Use wait_for_run.");
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(Call { name: name.into(), args: args.clone(), reply })
            .map_err(|_| anyhow::anyhow!("study busy"))?;
        rx.await.context("study ended")?
    }
}

pub(super) fn step_metrics(runs: &[Run]) -> Value {
    json!(
        runs.iter()
            .map(|r| json!({"step":r.step,"model":r.model,"cost":r.cost_usd,"tokens":r.tokens,
        "seconds":r.ended.map(|end|(end-r.started).num_seconds()),"failed":r.failed}))
            .collect::<Vec<_>>()
    )
}
