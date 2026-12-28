# ClaudeChain

ClaudeChain is a local web application that runs software tasks through a
configurable pipeline of coding agents. Each step of the pipeline is a separate
agent run with its own prompt, model, thinking level, tools and worker limit.
Agents communicate only through files, and each agent decides where the work
goes next: forward, back to an earlier step, or to a human for review.

Agents run on [Claude Code](https://claude.com/claude-code), the
[Codex CLI](https://github.com/openai/codex) or the Antigravity CLI (`agy`),
chosen per step by model, so a single pipeline can mix Claude, OpenAI and
Gemini models with models served by llama.cpp.

![ClaudeChain board](docs/screenshot.png)

## Why a pipeline?

A single long agent session that plans, implements, tests and reviews a change
carries its entire history into every request. ClaudeChain splits that work
into short, focused runs, which lowers cost and keeps quality predictable:

- **Right-sized models.** Each step picks its own model and thinking level.
  Routine work such as triage, running tests or opening a pull request can use
  a small, fast model, while the expensive model is reserved for the steps that
  need it.
- **Short contexts.** Every step starts a fresh session that sees only the task
  and the messages earlier steps wrote for it, not their full transcripts.
  Requests stay small, and the model is not distracted by stale context.
- **Better prompt caching.** All runs of a step share the same general prompt,
  step prompt and tool set, so the start of each request is identical across
  tasks and is served from the prompt cache.
- **Minimal tool surface.** Steps receive only the tools they need (Codex and
  Antigravity steps get a sandbox instead), and your personal MCP servers are not loaded, which keeps tool definitions out of the
  context and limits what each agent can do.
- **Bounded loops.** Steps may send work back for another iteration, but a
  per-pipeline `max_iterations` limit hands the task to a human instead of
  letting it loop indefinitely. An auto-pause threshold stops new runs before
  your plan limits are reached.

## Features

- **Parallel by design.** Many tasks run concurrently, each in its own git
  worktree. Several repositories can be open at once, and each repository can
  have several pipelines, all running at the same time and sharing one account
  and its usage limits.
- **Any task source.** Add a GitHub issue (URL or `#123`) or describe a task in
  plain text.
- **Pipeline editor.** Add, reorder and configure steps from presets or from
  scratch, or generate a pipeline from a description. Pipelines can be exported
  to and imported from a single TOML file.
- **Full visibility.** Inspect any run: live transcript, exact input, output
  files and branch diff. Chat with a running agent or resume a finished
  session.
- **Human in the loop.** Steps can require approval, and any agent can hand a
  task to you when it is stuck.
- **Usage tracking.** Plan usage and limits, token usage per run, API-equivalent
  cost estimates and system load.
- **MCP server.** Other agents can watch and drive the board (see below).

## Requirements

- Rust (2024 edition), `git`, and the GitHub CLI `gh`, logged in.
- At least one agent CLI, logged in:
  - The [Claude Code](https://claude.com/claude-code) `claude` CLI. Agents
    always use this login (`ANTHROPIC_*` environment variables are removed),
    so with a subscription, runs count against your plan.
  - The [Codex CLI](https://github.com/openai/codex) `codex`, for steps that
    use OpenAI models (`gpt-*`, `o3`, `o4-mini`, or any model containing
    `codex`).
  - The Antigravity CLI `agy`, for steps that use Gemini models (`gemini-*`)
    or any model written as `agy:<model>`.
  - For OpenRouter models (`openrouter:<model ID>`), the Codex CLI plus an
    OpenRouter API key entered from the settings gear (top right).

Costs shown in the UI are API-equivalent estimates, not actual charges.

## Getting started

```bash
cargo run --release
```

Open http://127.0.0.1:7878 and select a repository. Its pipelines, prompts and
tasks are stored in `<repo>/.claudechain`, which is added to
`.git/info/exclude`. Recently opened repositories are remembered in
`~/.config/claudechain/state.json`.

Each browser tab shows one repository and pipeline, identified in the URL
(`?repo=<id>`), so tabs survive a reload and can be bookmarked. Repositories
that no tab shows keep running their agents until the server stops.

| Option             | Description                                    |
| ------------------ | ---------------------------------------------- |
| `--repo <path>`    | Repository to open (default: the most recent)  |
| `--data <dir>`     | Data directory (default: `<repo>/.claudechain`)|
| `--port <port>`    | Port to listen on (default `7878`)             |
| `--host <host>`    | Address to bind to (default `127.0.0.1`)       |
| `--claude <path>`  | Path to the `claude` CLI                       |
| `--codex <path>`   | Path to the `codex` CLI                        |
| `--agy <path>`     | Path to the `agy` (Antigravity) CLI            |

### OpenAI models (Codex)

Steps whose model is an OpenAI model (`gpt-*`, `o3`, `o4-mini`, anything with
`codex`) run through the [Codex CLI](https://github.com/openai/codex)
(`codex exec --json`) instead of Claude Code. Codex must be installed and logged
in; use `--codex <path>` if it is not on your `PATH`. To use a model, add its id
to the pipeline's model list.

Codex runs differ from Claude runs in a few ways:

- **Permissions.** Codex has no per-tool allow list, so the step's permission
  mode picks a sandbox instead: `plan` is read-only, `bypassPermissions` has
  full access, and every other mode is workspace-write with network access.
  Workspace-write can also write to the item folder, the repository's `.git`
  and `~/.cargo`.
- **Configuration.** Your `~/.codex/config.toml` is ignored, so no plugins or
  MCP servers are loaded.
- **Messages.** Messages sent while a Codex agent runs are kept for its next
  run.
- **Limits.** Codex's 5-hour and weekly limits are read from its session logs
  (`~/.codex/sessions`). The switch next to "Plan usage" on the Resources page
  chooses whether that page and the toolbar show Claude's or Codex's limits.
  Auto-pause always uses Claude's.
- **Cost.** Codex reports no cost. The API-equivalent cost is estimated from a
  built-in table of OpenAI API prices (`codex::price`), with cache writes at
  the 30-minute price. Models missing from the table show no cost. Token counts
  are split into uncached input, cached input and output, as for Claude.
- **Pipeline generation** always uses Claude.

### llama.cpp via Codex

Use a recent llama-server with streaming Responses API support and a model
configured for tool calling. Install the Codex CLI on the ClaudeChain machine.
Set the server address from the settings gear in the top right (default
`http://127.0.0.1:8080`); a bare host:port gets `http://` added. The
`CLAUDECHAIN_LLAMA_URL` environment variable is used as a fallback when no
address is saved in settings.

On page load, ClaudeChain uses `curl` to discover models from `/v1/models`.
Select a `llama:<model ID>` entry on the board or in the pipeline editor.
Reload the page after changing the server address or switching models on the
server. Discovery leaves the saved model list unchanged. You can also add IDs
manually, for example `llama:org/Qwen:Q4`. Start with one worker and default
effort. The endpoint can include `/v1` and stays outside exported pipelines.

For each llama.cpp run, ClaudeChain writes `model_catalog.json` in the run
directory and passes it to Codex. The catalog uses the model ID and, when
reported by the server, its runtime context window and image input support.
This leaves your personal Codex configuration unchanged.

Codex runs tools locally with the same sandbox and resume behavior as OpenAI
steps. Prompts, repository context and tool output go to the configured server.
Use a trusted private connection. This setup expects a server without API key
authentication. Local runs have no price estimate and cannot be used for
budgeted optimization.

### OpenRouter models

ClaudeChain can run any model offered by [OpenRouter](https://openrouter.ai)
through the Codex CLI's custom provider support. Open the settings gear in the
top right and paste an OpenRouter API key; it is stored only on this
machine in `~/.config/claudechain/state.json` (owner-only permissions), is
never included in pipeline files or exports, and is not sent back to the
browser. As a fallback, the server's `OPENROUTER_API_KEY` environment variable
is used when no key is saved.

On page load, ClaudeChain uses `curl` to discover models from
`https://openrouter.ai/api/v1/models`. Select an `openrouter:<model ID>` entry
on the board or in the pipeline editor, or add one manually (for example
`openrouter:anthropic/claude-sonnet-4`). Discovery leaves the saved model list
unchanged. Set `CLAUDECHAIN_OPENROUTER_URL` to use a proxy or custom
OpenAI-compatible endpoint; it stays outside exported pipelines.

OpenRouter runs use Codex's sandbox, resume behavior, item folder access and
deferred mid-run messages, and write a per-run `model_catalog.json` from
OpenRouter's model metadata. The API key is passed to the Codex process only and
is excluded from the agent's shell environment. Costs are estimated from
OpenRouter's per-token prices; models without pricing show no cost and cannot be
used for budgeted optimization. Pipeline generation still uses Claude.

### Gemini models (Antigravity)

Steps whose model starts with `gemini` (for example `gemini-4-hydrogen-high`)
run through the Antigravity CLI (`agy --output-format stream-json`). To run any
other model Antigravity offers, such as its Claude or GPT-OSS models, prefix it
with `agy:`, for example `agy:claude-sonnet-4-6`; the prefix is removed before
the model is passed to `agy`. `agy models` lists the models. `agy` must be
installed and logged in; use `--agy <path>` if it is not on your `PATH`.

Antigravity runs differ from Claude runs in a few ways:

- **Permissions.** `agy` has no per-tool allow list and print mode cannot ask
  for permission, so the step's permission mode picks its flags: `plan` runs
  in `agy`'s plan mode, `bypassPermissions` auto-approves every tool, and every
  other mode auto-approves tools inside `agy`'s terminal sandbox (`--sandbox`).
  The item folder is added with `--add-dir`.
- **System prompt.** `agy` has no system prompt option, so the general and step
  prompts are put in front of the first message of a run, inside
  `<system-instructions>` tags.
- **Configuration.** `agy` has no option to skip your own settings, so MCP
  servers and plugins you configured for `agy` are loaded. `GEMINI_API_KEY`
  and `GOOGLE_API_KEY` are removed from the agent's environment, so `agy` uses
  its own login.
- **Messages.** Messages sent while an Antigravity agent runs are delivered as
  for Claude; `agy` answers them in another turn.
- **Cost and limits.** `agy` reports token counts but no cost, so its runs show
  no cost. Its plan limits are not shown.
- **Pipeline generation** always uses Claude.

## How it works

### Runs and transitions

Each run starts the agent CLI non-interactively in the task's worktree, with
the step's prompt, permission mode and tools. When it finishes, the agent
writes a message for the next step and a `transition.json`
(`{"to": "next" | "<step id>" | "human", ...}`), and ClaudeChain moves the task
accordingly. A missing transition, a manual stop, or exceeding
`max_iterations` hands the task to you. Running agents stop with the server and
are requeued on the next start.

### Worktrees and branches

Every task gets its own git worktree on a dedicated branch,
`claudechain/<id>`, created from the repository's main branch. All steps of a
task work in that same worktree, so changes accumulate on one branch that can
be reviewed, pushed or turned into a pull request. Tasks never touch your main
checkout or each other, which is what makes running them in parallel safe.
Pipelines other than the first include their folder name in the branch
(`claudechain/<folder>-<id>`) so that branch names don't collide. If a task's
branch falls behind and conflicts with main, a dedicated merge-conflict agent
can resolve it.

### Data layout

```
<repo>/.claudechain/
  pipeline.toml        steps and their settings
  prompts/             general.md plus one prompt per step
  items/<id>/          task description, state, messages/ and runs/
  worktrees/<id>/      git worktree on branch claudechain/<id>
  pipelines.json       this pipeline's name and the list of all pipelines
```

Each additional pipeline is its own data directory with the same layout.
Switching between pipelines in the UI never interrupts running agents.

## Stage instructions and context

In **Edit pipeline details…**, expand **System prompt and context** on a stage.
All fields are optional. The following example matches the defaults and can
also be used inside an exported pipeline bundle, after the stage’s other fields.

```toml
[step.context]
system_prompt_mode = "append"
custom_system_prompt = ""
general_prompt = true
issue = true
previous_messages = "all"
pipeline_history = true
repository_instructions = true
auto_memory = true
exclude_dynamic_sections = false
```

- **All providers** always receive the stage prompt, human notes and output paths.
  Turning off the general prompt retains the essential file handoff instructions.
  Review your general prompt for project rules before omitting it. The issue
  switch controls the title, URL, file reference and initial reading instruction.
  Set `previous_messages` to `"all"`, `"last"` or `"none"` to change the list
  of message files. These switches change the opening prompt. Files remain
  accessible and other prompts can still instruct the agent to read them.
- **Claude** supports `"append"` (keep the CLI default), `"replace"`
  (ClaudeChain instructions alone) and `"custom"` (your base prompt followed
  by ClaudeChain instructions). With append mode, `exclude_dynamic_sections`
  moves machine-specific details into the first message for potential cache
  reuse. It does not remove those details. Auto memory can be disabled
  separately. Tool selection is per stage. Include Write or Bash for handoffs.
  Bash can execute arbitrary commands even if it is the only tool.
- With project instructions off, ClaudeChain requests exclusions for the
  Claude instruction files, AGENTS.md and rules inside the Claude worktree.
  For Codex it sets `project_doc_max_bytes=0`. User and managed settings
  may still apply. Codex and Antigravity manage their own tool sets and
  base prompts. New settings apply to new sessions, not existing history.

## Pipeline optimization

Open **Optimization** in the repository and pipeline you want to improve. Choose
a completed issue with its starting commit and solution still available. Describe
the objective, choose a Claude or priced Codex model, and set a run limit and
an API-equivalent dollar budget. For example, try “Reduce build log tokens while
keeping all tests and the implementation model.” The optional model lock checks
the step with ID `implementation` before replay. Other natural-language
constraints depend on the optimizer and your review.

- One optimizer session plans the experiments and assesses its own results.
  It can use historical measurements, run a fresh baseline, repeat candidates,
  or finish early. One run is enough to try a change using historical evidence.
  In the prompt, describe the evidence you care about and any tolerances.
  The verdict is the optimizer’s judgment and does not guarantee correctness.
- The optimizer gets five MCP tools on a temporary loopback endpoint for
  this study only. `start_pipeline` snapshots the environment and starts
  an asynchronous replay. `wait_for_run` and `get_metrics` return timings,
  costs, token counts and paths to evidence. `assess_run` records a verdict
  with supporting evidence. `submit_optimization` recommends a completed
  candidate rated Better or Equivalent, or keeps the current environment.
  The optimizer uses local file tools to inspect artifacts selectively.
  ClaudeChain never injects full solution diffs into the initial prompt.
  Run workspaces stay available until the optimizer exits, then are removed.
- Replays run in temporary shallow repositories with no configured remote.
  They stop before approval gates and steps named `pull_request`, `publish`
  or `deploy`. Other steps still run their configured tools. **Use a trusted
  VM.** A replay is not a security sandbox. Custom commands can access the
  network or change files outside the checkout. Full VM access explicitly
  enables the optimizer's permissions bypass. Machine changes, including
  installed tools and caches, persist across trials and after rejection.
- The run count is a hard limit. The dollar budget uses reported costs
  before each replay and step. An in-flight step can exceed it and the
  optimizer’s own cost is only added when its single session exits. Missing
  step costs block further runs. Unpriced models and Antigravity are
  unsupported. Stop cancels the optimizer and active replay. A server
  restart interrupts the study.
- Expand each experiment for step metrics and the quality assessment. Review
  the pipeline comparison and full Git diff before accepting. With a clean
  checkout of the configured main branch, **Accept optimization** applies
  the tested environment changes on top of current main in one local commit
  and imports the bundle into the selected pipeline. The default bundle is
  `claudechain-pipeline.toml`. Check it for private prompts before sharing.
  The commit message includes any reported VM changes. Git cannot undo them.
  Rejection leaves main and the active pipeline untouched.
- Study records, reference and candidate diffs, and agent transcripts stay
  under `<data>/optimizations/<study-id>/`. The optimizer branch is retained
  for inspection at `optimization/<study-id>`. See `optimizer-log/events.jsonl`
  for the optimizer transcript. Trials use separate item files and never replace board runs.

### Continuing an optimization

Before accepting or rejecting a study, expand **Continue conversation**.
For example, ask “Keep the documentation and revert the model switch, then
test once.” The optimizer starts at the recommended commit, even if a later
trial was discarded. Each prompt has a new run allowance and dollar budget.
Use **0** runs for questions or **1** to test a revision. The history keeps
prior reports, trial numbers and cumulative spend. A failed or cancelled
follow-up leaves the previous recommendation available.

**Optimizer effort** applies to the optimizer only. Default leaves the effort
flag unset. The available levels mirror the pipeline editor and model support
varies. Each follow-up starts with the previous effort setting.

ClaudeChain resumes the provider session when available. Choose **Use a fresh
session** if that session has expired. Saved reports, diffs and transcripts
remain available, but past replay workspaces have been removed. Follow-up
logs use `optimizer-log-N/`. For a study interrupted by a server restart,
**Resume interrupted optimization** uses its surviving checkout. Costs from
an interrupted agent may be missing. Full VM access carries over and requires
confirmation when sending the prompt.

## MCP server

ClaudeChain serves a basic [MCP](https://modelcontextprotocol.io) endpoint at
`/mcp` (Streamable HTTP, JSON responses), so an agent can watch and drive the
board. Add it to Claude Code with:

```bash
claude mcp add --transport http claudechain http://127.0.0.1:7878/mcp --header "X-ClaudeChain: 1"
```

The `X-ClaudeChain` header is required for every POST (see the cross-site
protection in `src/web.rs`). Available tools: `list_repos`, `board` (text
overview of all items per step: status, iteration, last run, PR),
`list_items`, `list_steps`, `get_item`, `get_run_message`, `add_item`,
`approve`, `move_item`, `retry`, `stop` and `send_message`.

Every tool takes an optional `repo` argument (a repository id from
`list_repos`, its path or its directory name). Without it, `board` and
`list_items` cover all open repositories, item tools find the repository that
has the item, and `add_item`/`list_steps` work when exactly one repository is
open.

## Security

ClaudeChain has no authentication: anyone who can reach the server can run
agents on your machine. By default it listens on localhost only, rejects
non-local `Host` headers and requires an `X-ClaudeChain` header on every
change, so other websites cannot drive it from your browser. To use it from
another machine, prefer an SSH tunnel (`ssh -L 7878:127.0.0.1:7878 host`) over
`--host 0.0.0.0`.

Agents run with the permission mode configured per step (default `dontAsk`).
Claude agents get only the tools granted to that step. Codex agents have no
tool list: they run in a sandbox chosen by the permission mode, and in the
default workspace-write sandbox they can use the network. Antigravity agents
have no tool list either: they auto-approve every tool, inside `agy`'s terminal
sandbox unless the mode is `bypassPermissions`. Only import pipeline files you trust:
their prompts and tools determine what the agents do.

## License

MIT. See [LICENSE](LICENSE).
