//! Drives the `agy` (Antigravity) CLI one turn per process.
//!
//! ```text
//! agy --output-format stream-json [--model <id>] [--mode <mode>] --print=<prompt>
//! agy --output-format stream-json --conversation <id> [...]       --print=<prompt>
//! ```
//!
//! prints newline-delimited JSON on stdout and exits when the turn settles:
//! an `init` event naming the conversation, `step_update` events as each step
//! (`user_input`, `agent_response`, a tool call…) goes `ACTIVE` then `DONE`,
//! and a closing `result` with the turn's status and token accounting.
//! `--conversation` continues the conversation the previous turn named, so
//! from the transcript's point of view the session is persistent.
//!
//! The prompt must be *attached to the flag* (`--print=<prompt>`): a detached
//! one is read as the flag's value and silently dropped, which is exactly what
//! `--print <prompt>` looks like to the CLI's own parser.
//!
//! There is nobody to ask: print mode "soft-denies" any tool confirmation it
//! would otherwise have shown (measured: `run_command` under `--mode
//! accept-edits` fails with `state: "ERROR"` and the turn ends with an empty
//! reply; `--sandbox` does not lift it). So the session's [`PermissionMode`] is
//! mapped onto the CLI's own `--mode` / `--dangerously-skip-permissions` up
//! front — see [`mode_args`] — and a denial that still happens comes back as a
//! [`HarnessEvent::PermissionRequest`], the way opencode's does. Approving it
//! retries the turn with `--dangerously-skip-permissions`: once for "Allow",
//! from then on for "Allow always".
//!
//! The model id carries its own reasoning effort (`gemini-3.1-pro-high`,
//! `…-low`), so there is no separate effort variant to pick.

use crate::agents::AgentId;
use crate::runner::{Runner, TurnRequest, TurnTranslator};
use crate::{
    Harness, HarnessEvent, PermissionDecision, PermissionMode, SessionId, TurnProgress, TurnUsage,
};
use anyhow::{Context as _, Result};
use async_channel::Receiver;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct AntigravityOptions {
    /// Binary to run. Left as `agy` it is resolved the way the agent registry
    /// resolves it (env override → `PATH` → login shell → install dirs).
    pub program: PathBuf,
    /// Working directory the agent operates in.
    pub cwd: PathBuf,
    /// Human name of the project `cwd` belongs to. Folded into every turn's
    /// prompt so "what folder am I in" answers with this project. `None`
    /// derives it from `cwd`.
    pub project_name: Option<String>,
    /// Model to run, from `agy models`. `None` keeps the CLI default.
    pub model: Option<String>,
    /// Continue this conversation instead of starting a new one.
    pub conversation: Option<String>,
    /// What the agent may do without asking, since nothing here can ask.
    pub permission_mode: PermissionMode,
}

impl Default for AntigravityOptions {
    fn default() -> Self {
        Self {
            program: PathBuf::from("agy"),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project_name: None,
            model: None,
            conversation: None,
            permission_mode: PermissionMode::default(),
        }
    }
}

pub struct AntigravityRun {
    runner: Runner,
    mode: Arc<Mutex<PermissionMode>>,
    /// Set by an "Allow" on a denied turn: the retry that follows runs with
    /// every permission approved, and the flag clears as it starts.
    approve_next: Arc<AtomicBool>,
}

impl AntigravityRun {
    pub fn spawn(options: AntigravityOptions) -> Result<Self> {
        log::info!(
            "antigravity spawn cwd={} model={:?} conversation={}",
            options.cwd.display(),
            options.model,
            options.conversation.is_some(),
        );
        let program = resolve_program(&options.program)?;
        let mode = Arc::new(Mutex::new(options.permission_mode));
        let approve_next = Arc::new(AtomicBool::new(false));
        let project_name = options
            .project_name
            .clone()
            .unwrap_or_else(|| crate::project_display_name(&options.cwd));
        let translator = AntigravityTranslator {
            program,
            cwd: options.cwd,
            project_name,
            model: options.model,
            conversation: options.conversation,
            mode: mode.clone(),
            approve_next: approve_next.clone(),
            tools: Vec::new(),
            init_model: None,
            ready_sent: false,
            turn: TurnAcc::default(),
            seen_tools: HashSet::new(),
            requests: HashSet::new(),
            last_tool: None,
            texts: HashMap::new(),
            settled: false,
        };
        Ok(Self {
            runner: Runner::spawn(translator),
            mode,
            approve_next,
        })
    }
}

fn resolve_program(program: &Path) -> Result<PathBuf> {
    if program.as_os_str() == "agy" {
        let desc = AgentId::Antigravity.descriptor();
        crate::agents::resolve_executable(desc)
            .with_context(|| format!("agy is not installed: {}", desc.install_hint))
    } else {
        Ok(program.to_path_buf())
    }
}

#[async_trait]
impl Harness for AntigravityRun {
    fn backend_name(&self) -> &'static str {
        "Antigravity"
    }

    fn agent_id(&self) -> AgentId {
        AgentId::Antigravity
    }

    fn session_id(&self) -> Option<SessionId> {
        self.runner.session_id()
    }

    fn events(&self) -> Receiver<HarnessEvent> {
        self.runner.events()
    }

    async fn send(&mut self, text: String, images: Vec<PathBuf>) -> Result<()> {
        log::debug!(
            "antigravity send ({} chars, {} image(s))",
            text.len(),
            images.len()
        );
        self.runner.send(text, images);
        Ok(())
    }

    async fn interrupt(&mut self) -> Result<()> {
        log::debug!("antigravity interrupt");
        self.runner.interrupt();
        Ok(())
    }

    async fn respond_permission(
        &mut self,
        _request_id: &str,
        _decision: PermissionDecision,
    ) -> Result<()> {
        // This wire never asks live: a denial arrives after the fact, and
        // approving it means retrying the turn (see `approve_next_turn` and
        // `approve_always`), not answering mid-turn.
        Ok(())
    }

    async fn approve_next_turn(&mut self) -> Result<()> {
        log::info!("antigravity approve next turn");
        self.approve_next.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn approve_always(&mut self) -> Result<()> {
        log::info!("antigravity approve always");
        if let Ok(mut slot) = self.mode.lock() {
            *slot = PermissionMode::BypassPermissions;
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        log::info!("antigravity shutdown");
        self.runner.shutdown();
        Ok(())
    }

    /// Takes effect on the next turn: the mode is a launch flag, so a turn
    /// already running keeps the one it started with.
    async fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<()> {
        if let Ok(mut slot) = self.mode.lock() {
            *slot = mode;
        }
        Ok(())
    }
}

/// Default context window for Antigravity frontier models when the CLI does not
/// report one on the wire. Matches `models::parse_antigravity`.
const ANTIGRAVITY_CONTEXT_WINDOW: u64 = 1_000_000;

/// Metadata held when `result` announces a failure without an error message,
/// so `end_turn` can pair it with the real explanation from `stderr` (such as
/// `AGY_ERROR` JSON) and settle the turn once.
struct DeferredFailure {
    status: String,
    duration_ms: Option<u64>,
    usage: TurnUsage,
}

/// Per-turn accounting, reset when the turn settles.
#[derive(Default)]
struct TurnAcc {
    started: Option<Instant>,
    /// Whether any assistant text reached the transcript this turn, so the
    /// closing `result`'s `response` is only used as a fallback.
    spoke: bool,
    /// Accumulated assistant prose for this turn, used only to detect when a
    /// buggy `result.response` echoes the reply already in the transcript.
    spoken_text: String,
    /// Whether a concrete, non-retryable `HarnessEvent::Error` was already
    /// emitted mid-turn.
    error_emitted: bool,
    /// Last concrete error emitted mid-turn, to avoid duplicating the same
    /// text when `result` settles.
    last_error: Option<String>,
    /// Number of transient/retry error steps seen this turn (for `Retrying`
    /// status progress). Cleared if the turn ends with `SUCCESS`.
    retry_count: u32,
    /// Error step indices already handled so `ACTIVE` + `DONE` never double-emit.
    seen_error_steps: HashSet<u64>,
    /// Whether a step already gave a live context reading, so the turn's own
    /// usage — a sum over every step — doesn't overwrite it.
    context_seen: bool,
    /// Running sum of per-step usage across `agent_response` steps, kept as a
    /// fallback if the turn fails or is interrupted before `result` arrives.
    step_usage: TurnUsage,
    /// Pending failed `result` waiting for `end_turn`'s `stderr`.
    deferred_failure: Option<DeferredFailure>,
    /// Last few non-JSON stdout lines, kept in case the CLI prints an error to
    /// stdout and exits non-zero with empty stderr.
    unparsed_lines: Vec<String>,
}

struct AntigravityTranslator {
    program: PathBuf,
    cwd: PathBuf,
    project_name: String,
    model: Option<String>,
    conversation: Option<String>,
    mode: Arc<Mutex<PermissionMode>>,
    approve_next: Arc<AtomicBool>,
    /// What `init` advertised, for the `Ready` event.
    tools: Vec<String>,
    /// The model `init` says is running, for the `Ready` event — which is not
    /// `model`, the flag, when the session runs on the CLI's default.
    init_model: Option<String>,
    ready_sent: bool,
    turn: TurnAcc,
    seen_tools: HashSet<String>,
    /// Tool calls already raised as permission requests this turn.
    requests: HashSet<String>,
    /// The most recent tool call, as the transcript knows it — what a denial
    /// the CLI only reports at the end (`denied_actions`) is attributed to.
    last_tool: Option<(String, String, Value)>,
    /// Text of each in-flight `agent_response` step, by step index, so the
    /// step's `DONE` can settle it as one message.
    texts: HashMap<u64, String>,
    /// Whether the closing `result` has already settled this turn, so the
    /// process exiting afterwards isn't reported as a second turn ending.
    settled: bool,
}

/// The CLI flags for one permission mode. Nothing can answer a confirmation in
/// print mode — the CLI soft-denies it, and the model reports the refusal as
/// prose — so what the mode allows has to be decided before the turn starts.
///
/// `Manual` ("always ask before making changes") has nothing to ask, so it
/// takes the CLI's default mode, which is exactly the one that denies whatever
/// would need a confirmation. `Auto` shares `AcceptEdits`' footing: edits go
/// through, nothing riskier is waved on.
fn mode_args(mode: PermissionMode) -> Vec<String> {
    match mode {
        PermissionMode::Plan => vec!["--mode".into(), "plan".into()],
        PermissionMode::Manual => Vec::new(),
        PermissionMode::Auto | PermissionMode::AcceptEdits => {
            vec!["--mode".into(), "accept-edits".into()]
        }
        PermissionMode::BypassPermissions => vec!["--dangerously-skip-permissions".into()],
    }
}

impl AntigravityTranslator {
    /// Ends the turn: one `TurnEnded` carrying whatever the turn accumulated,
    /// and the accounting reset behind it. Called once per turn — either by
    /// `result` on the wire or, when that never came, by the process exiting —
    /// and the `settled` flag is what keeps it to once.
    fn settle(
        &mut self,
        result: Option<String>,
        is_error: bool,
        duration_ms: Option<u64>,
        usage: TurnUsage,
    ) -> Vec<HarnessEvent> {
        let turn = std::mem::take(&mut self.turn);
        self.settled = true;
        self.texts.clear();
        let mut usage = if usage.is_reported() {
            usage
        } else {
            turn.step_usage
        };
        if usage.is_reported() && usage.context_window == 0 {
            usage.context_window = ANTIGRAVITY_CONTEXT_WINDOW;
        }
        let mut events = Vec::new();
        // The turn's usage sums every model call in it, so it only stands in
        // for the context reading when no step gave a live one.
        if usage.is_reported() && !turn.context_seen {
            events.push(HarnessEvent::ContextUpdate {
                context_tokens: usage.total_tokens(),
                context_window: usage.context_window,
            });
        }
        events.push(HarnessEvent::TurnEnded {
            result,
            is_error,
            duration_ms: duration_ms.unwrap_or_else(|| {
                turn.started
                    .map(|s| s.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
                    .unwrap_or(0)
            }),
            // The CLI reports tokens, not money.
            cost_usd: 0.0,
            usage,
        });
        events
    }

    fn capture_conversation(&mut self, value: &Value) {
        if self.conversation.is_none()
            && let Some(id) = value
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            self.conversation = Some(id.to_string());
        }
    }

    fn translate_init(&mut self, value: &Value) -> Vec<HarnessEvent> {
        if let Some(id) = value
            .get("conversation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.conversation = Some(id.to_string());
        }
        self.init_model = value
            .get("init")
            .and_then(|init| init.get("model"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(tools) = value
            .get("init")
            .and_then(|init| init.get("tools"))
            .and_then(Value::as_array)
        {
            self.tools = tools
                .iter()
                .filter_map(|tool| {
                    tool.as_str()
                        .or_else(|| tool.get("name").and_then(Value::as_str))
                        .map(str::to_string)
                })
                .collect();
        }
        Vec::new()
    }

    fn translate_step(&mut self, step: &Value) -> Vec<HarnessEvent> {
        self.capture_conversation(step);
        let index = step.get("step_index").and_then(Value::as_u64).unwrap_or(0);
        let state = match step.get("state").and_then(Value::as_str) {
            Some(state) if state.eq_ignore_ascii_case("done") => StepState::Done,
            // A tool the CLI refused or that failed ends in `ERROR`, never `DONE`.
            Some(state) if state.eq_ignore_ascii_case("error") => StepState::Error,
            _ => StepState::Active,
        };
        let kind = step
            .get("step_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let delta = step.get("text_delta").and_then(Value::as_str).unwrap_or("");

        // The prompt echoed back: already in the transcript.
        if kind == "user_input" {
            return Vec::new();
        }
        if kind == "agent_response" {
            return self.translate_response(index, state, delta, step);
        }
        if kind.contains("think") || kind.contains("reason") {
            return if delta.is_empty() {
                Vec::new()
            } else {
                vec![HarnessEvent::ThinkingDelta {
                    text: delta.to_string(),
                }]
            };
        }
        if kind.contains("error") {
            return self.translate_error_step(index, state, delta, step);
        }
        // Anything else carrying a `tool_info` is a tool call; a step type
        // that is neither (a checkpoint, say) contributes nothing.
        match step.get("tool_info") {
            Some(info) if info.is_object() => self.translate_tool(index, state, &kind, info),
            _ => Vec::new(),
        }
    }

    fn translate_error_step(
        &mut self,
        index: u64,
        state: StepState,
        delta: &str,
        step: &Value,
    ) -> Vec<HarnessEvent> {
        let extracted = extract_step_error(delta, step);
        // An active error step with no message yet will be followed by DONE/ERROR.
        if state == StepState::Active && extracted.is_none() {
            return Vec::new();
        }
        if !self.turn.seen_error_steps.insert(index) {
            return Vec::new();
        }

        match extracted {
            // `agy` emits `ERROR_MESSAGE` steps during transient server retries
            // (HTTP 503 capacity, connection resets) often without carrying the
            // detail on the `step_update` frame, and then recovers cleanly.
            // Surface those as live `Retrying` progress rather than spamming
            // dozens of permanent "Antigravity reported an error" cards; if the
            // turn truly fails, `result.error` or `stderr` reports the real cause.
            None => {
                self.turn.retry_count = self.turn.retry_count.saturating_add(1);
                vec![HarnessEvent::Progress {
                    progress: Some(TurnProgress::Retrying {
                        attempt: self.turn.retry_count,
                        max_retries: 0,
                        retry_at_ms: crate::unix_now_ms(),
                        reason: "Antigravity is retrying after a transient error".to_string(),
                    }),
                }]
            }
            Some(message) if is_transient_retry_error(&message) => {
                self.turn.retry_count = self.turn.retry_count.saturating_add(1);
                let attempt = parse_retry_attempt(&message).unwrap_or(self.turn.retry_count);
                vec![HarnessEvent::Progress {
                    progress: Some(TurnProgress::Retrying {
                        attempt,
                        max_retries: 0,
                        retry_at_ms: crate::unix_now_ms(),
                        reason: clean_retry_reason(&message),
                    }),
                }]
            }
            Some(message) => {
                let clean = format_agy_error_text(&message);
                self.turn.error_emitted = true;
                self.turn.last_error = Some(clean.clone());
                vec![HarnessEvent::Error { message: clean }]
            }
        }
    }

    fn translate_response(
        &mut self,
        index: u64,
        state: StepState,
        delta: &str,
        step: &Value,
    ) -> Vec<HarnessEvent> {
        let done = state != StepState::Active;
        let mut events = Vec::new();
        if !delta.is_empty() {
            self.texts.entry(index).or_default().push_str(delta);
            events.push(HarnessEvent::AssistantDelta {
                text: delta.to_string(),
            });
        }
        if done {
            // The step's own usage is one model call: its prompt *is* the
            // conversation so far, which is what the context meter shows.
            // (The closing `result` sums every call, and would read as several
            // windows' worth after one multi-step turn.)
            let step_usage = step.get("usage").map(turn_usage).unwrap_or_default();
            if step_usage.is_reported() {
                self.turn.context_seen = true;
                accumulate_usage(&mut self.turn.step_usage, step_usage);
                events.push(HarnessEvent::ContextUpdate {
                    context_tokens: step_usage.total_tokens(),
                    context_window: ANTIGRAVITY_CONTEXT_WINDOW,
                });
            }
            // Settled text drops the newline the CLI closes every reply with.
            let text = self.texts.remove(&index).unwrap_or_default();
            let text = text.trim_end();
            if !text.is_empty() {
                self.turn.spoke = true;
                if !self.turn.spoken_text.is_empty() {
                    self.turn.spoken_text.push('\n');
                }
                self.turn.spoken_text.push_str(text);
                events.push(HarnessEvent::AssistantMessage {
                    text: text.to_string(),
                });
            }
            // A `agent_response` / `PLANNER_RESPONSE` step can itself end in
            // `ERROR` (for example a mid-stream disconnect or 400).
            if state == StepState::Error
                && let Some(err) = extract_step_error("", step)
            {
                if is_transient_retry_error(&err) {
                    self.turn.retry_count = self.turn.retry_count.saturating_add(1);
                    let attempt = parse_retry_attempt(&err).unwrap_or(self.turn.retry_count);
                    events.push(HarnessEvent::Progress {
                        progress: Some(TurnProgress::Retrying {
                            attempt,
                            max_retries: 0,
                            retry_at_ms: crate::unix_now_ms(),
                            reason: clean_retry_reason(&err),
                        }),
                    });
                } else {
                    let clean = format_agy_error_text(&err);
                    self.turn.error_emitted = true;
                    self.turn.last_error = Some(clean.clone());
                    events.push(HarnessEvent::Error { message: clean });
                }
            }
        }
        events
    }

    fn translate_tool(
        &mut self,
        index: u64,
        state: StepState,
        kind: &str,
        info: &Value,
    ) -> Vec<HarnessEvent> {
        let id =
            string_field(info, &["id", "tool_call_id"]).unwrap_or_else(|| format!("step-{index}"));
        let raw_name = string_field(info, &["name", "tool_name", "canonical_name"])
            .unwrap_or_else(|| kind.to_string());
        let raw_input = ["parameters", "params", "args", "input"]
            .iter()
            .find_map(|key| info.get(*key))
            .cloned()
            .unwrap_or(Value::Null);
        let (name, input) = normalize_tool_call(&raw_name, raw_input);
        self.last_tool = Some((id.clone(), name.clone(), input.clone()));

        let mut events = Vec::new();
        if self.seen_tools.insert(id.clone()) {
            events.push(HarnessEvent::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            });
        }
        if state == StepState::Active {
            return events;
        }
        // A refusal hasn't failed — nothing ran, and the permission table
        // below is the actual UI for it. A red "denied" card under every
        // request would read as an accusation.
        let denied = is_permission_denial(info);
        events.push(HarnessEvent::ToolResult {
            id: id.clone(),
            output: if denied {
                "Waiting for approval — nothing ran yet.".to_string()
            } else {
                tool_output(info)
            },
            is_error: !denied && (state == StepState::Error || tool_failed(info)),
        });
        if denied && self.requests.insert(id.clone()) {
            events.push(permission_request(id, name, input));
        }
        events
    }

    fn translate_result(&mut self, value: &Value) -> Vec<HarnessEvent> {
        let result = value.get("result").unwrap_or(&Value::Null);
        self.capture_conversation(result);
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let response = result.get("response").and_then(Value::as_str).unwrap_or("");
        let result_error =
            extract_value_error(result.get("error")).map(|e| format_agy_error_text(&e));
        // Only an explicit non-success status (or an explicit `result.error`)
        // means the turn failed. Transient error steps earlier in the turn do
        // not poison a turn whose closing `result` reports `SUCCESS`.
        let status_failed = !status.is_empty() && status != "success";
        let failed = status_failed
            || result_error.is_some()
            || (status.is_empty() && self.turn.error_emitted);
        let usage = result.get("usage").map(turn_usage).unwrap_or_default();
        let duration_ms = result
            .get("duration_seconds")
            .and_then(Value::as_f64)
            .map(|seconds| (seconds * 1000.0).round().max(0.0) as u64);

        let mut events = Vec::new();
        // The CLI also lists what it refused. Usually a tool step already said
        // so; when one only finished quietly (`--sandbox` does this), the
        // request is raised here, against the last call, so the refusal is
        // never just an empty reply.
        let refused = result
            .get("denied_actions")
            .and_then(Value::as_array)
            .is_some_and(|actions| !actions.is_empty());
        if refused && self.requests.is_empty() {
            if let Some((id, name, input)) = self.last_tool.clone() {
                self.requests.insert(id.clone());
                events.push(permission_request(id, name, input));
            }
        }
        // A turn whose steps never carried the reply still has it here.
        if !failed && !self.turn.spoke && !response.is_empty() {
            events.push(HarnessEvent::AssistantMessage {
                text: response.trim_end().to_string(),
            });
        }

        if failed {
            // Priority 1: explicit `result.error` — ALWAYS surface it (unless
            // identical to a mid-turn Error already shown), even if the
            // assistant spoke earlier in the turn before failing.
            if let Some(err) = result_error {
                let duplicate = self.turn.last_error.as_deref() == Some(err.as_str());
                let msg = if duplicate { None } else { Some(err) };
                events.extend(self.settle(msg, true, duration_ms, usage));
                return events;
            }
            // Priority 2: a concrete mid-turn error was already shown; settle
            // cleanly without inventing a second notice.
            if self.turn.error_emitted {
                events.extend(self.settle(None, true, duration_ms, usage));
                return events;
            }
            // Priority 3: `response` carries the failure message (and does not
            // merely echo prose the assistant already streamed).
            let trimmed_response = response.trim();
            if !trimmed_response.is_empty() {
                let duplicates_spoken = self.turn.spoke
                    && (trimmed_response == self.turn.spoken_text.trim()
                        || self.turn.spoken_text.trim().ends_with(trimmed_response));
                let msg = if duplicates_spoken {
                    None
                } else {
                    Some(format_agy_error_text(trimmed_response))
                };
                events.extend(self.settle(msg, true, duration_ms, usage));
                return events;
            }
            // Priority 4: `result` said ERROR with no `error` and no `response`.
            // Hold settlement until `end_turn` so `stderr` (`AGY_ERROR` JSON or
            // `error:` lines) provides the real reason in a single `TurnEnded`.
            self.turn.deferred_failure = Some(DeferredFailure {
                status: if status.is_empty() {
                    "error".to_string()
                } else {
                    status
                },
                duration_ms,
                usage,
            });
            return events;
        }

        events.extend(self.settle(None, false, duration_ms, usage));
        events
    }
}

/// The token accounting of a step or `result`. `agy`'s `output_tokens` already
/// includes `thinking_tokens` (verified live: `input_tokens + output_tokens ==
/// total_tokens`), so `thinking_tokens` is only folded in if a future/older
/// build reports `output_tokens` exclusively smaller than `thinking_tokens`.
fn turn_usage(usage: &Value) -> TurnUsage {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let input = count("input_tokens");
    let raw_output = count("output_tokens");
    let thinking = count("thinking_tokens");
    let cache_read = count("cache_read_tokens");
    let total = usage.get("total_tokens").and_then(Value::as_u64);
    let output = match total {
        // When `input + raw_output == total` (or `raw_output >= thinking`),
        // `output_tokens` already includes thinking tokens.
        Some(t) if input.saturating_add(raw_output) == t => raw_output,
        _ if thinking > 0 && raw_output < thinking => raw_output.saturating_add(thinking),
        _ => raw_output,
    };
    TurnUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        context_window: ANTIGRAVITY_CONTEXT_WINDOW,
        ..Default::default()
    }
}

fn accumulate_usage(acc: &mut TurnUsage, step: TurnUsage) {
    acc.input_tokens = acc.input_tokens.saturating_add(step.input_tokens);
    acc.output_tokens = acc.output_tokens.saturating_add(step.output_tokens);
    acc.cache_creation_tokens = acc
        .cache_creation_tokens
        .saturating_add(step.cache_creation_tokens);
    acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(step.cache_read_tokens);
    if step.context_window > 0 {
        acc.context_window = step.context_window;
    }
}

/// Extracts an error string from any of the shapes `agy` uses on `error`
/// fields: bare string, `{ message }`, `{ short_error }`, `{ detail }`.
fn extract_value_error(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    for key in ["short_error", "message", "error", "detail", "reason"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_step_error(delta: &str, step: &Value) -> Option<String> {
    let trimmed_delta = delta.trim();
    if !trimmed_delta.is_empty() {
        return Some(trimmed_delta.to_string());
    }
    for key in ["error", "error_info", "error_message", "message"] {
        if let Some(msg) = extract_value_error(step.get(key)) {
            return Some(msg);
        }
    }
    if let Some(info) = step.get("tool_info")
        && let Some(msg) = error_message(info)
    {
        return Some(msg);
    }
    None
}

fn is_transient_retry_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("api error (attempt ")
        || lower.contains("no capacity available")
        || lower.contains("retrying")
        || lower.contains("connection reset by peer")
        || (lower.contains("http 503")
            || lower.contains("code 503")
            || lower.contains("unavailable"))
}

fn parse_retry_attempt(message: &str) -> Option<u32> {
    let marker = "attempt ";
    let lower = message.to_ascii_lowercase();
    let idx = lower.find(marker)?;
    let rest = &message[idx + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn clean_retry_reason(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("no capacity available") {
        return "model capacity unavailable (HTTP 503)".to_string();
    }
    if lower.contains("connection reset") {
        return "connection reset".to_string();
    }
    if lower.contains("503") || lower.contains("unavailable") {
        return "service temporarily unavailable".to_string();
    }
    let first = message.lines().next().unwrap_or(message).trim();
    if first.chars().count() > 90 {
        format!("{}…", first.chars().take(89).collect::<String>())
    } else {
        first.to_string()
    }
}

/// Parses an `AGY_ERROR: {...}` JSON object into a concise, human-readable
/// two-line string (`<human message>\n<STATUS> (code <N>)`), dropping raw JSON
/// noise like `error_id` and `retryable`.
fn parse_agy_error_json(json_str: &str) -> Option<String> {
    let val: Value = serde_json::from_str(json_str.trim()).ok()?;
    let short = val
        .get("short_error")
        .or_else(|| val.get("message"))
        .and_then(Value::as_str)?
        .trim();
    if short.is_empty() {
        return None;
    }
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    let code = val.get("error_code").and_then(Value::as_i64);
    let code_kind = val.get("code_kind").and_then(Value::as_str).unwrap_or("");

    // Strip redundant leading `"RESOURCE_EXHAUSTED (code 429): "` from the
    // headline and move the status/code onto a clean detail line.
    let (headline, detail) = if let Some((_, rest)) = short.split_once("): ")
        && !status.is_empty()
        && short.starts_with(status)
    {
        let tag = match code {
            Some(c) if code_kind.eq_ignore_ascii_case("http") => format!("{status} (HTTP {c})"),
            Some(c) => format!("{status} (code {c})"),
            None => status.to_string(),
        };
        (rest.trim().to_string(), Some(tag))
    } else {
        let tag = match (status.is_empty(), code) {
            (false, Some(c)) if !short.contains(status) => Some(format!("{status} (code {c})")),
            _ => None,
        };
        (short.to_string(), tag)
    };

    Some(match detail {
        Some(tag) => format!("{headline}\n{tag}"),
        None => headline,
    })
}

/// Cleans an Antigravity error message from `result.error`, a step, or `stderr`.
fn format_agy_error_text(raw: &str) -> String {
    for line in raw.lines().rev() {
        if let Some(json_part) = line.trim().strip_prefix("AGY_ERROR:")
            && let Some(parsed) = parse_agy_error_json(json_part)
        {
            return parsed;
        }
    }
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("error:") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

/// Turns `agy`'s `stderr` on a failed exit into a clear, user-facing error.
/// Prefers structured `AGY_ERROR` JSON or `error:` lines over raw CLI noise
/// (such as `root agent idle; waiting for 1 background task(s)`), falling back
/// to `runner::exit_message` when `stderr` has no structured marker.
fn format_agy_stderr(code: Option<i32>, stderr: Option<&str>, unparsed: &[String]) -> String {
    if let Some(tail) = stderr {
        for line in tail.lines().rev() {
            if let Some(json_part) = line.trim().strip_prefix("AGY_ERROR:")
                && let Some(parsed) = parse_agy_error_json(json_part)
            {
                return parsed;
            }
        }
        let error_lines: Vec<&str> = tail
            .lines()
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with("root agent idle;")
                    && !l.starts_with("warning:")
                    && !l.starts_with("AGY_ERROR:")
            })
            .collect();
        if let Some(first_err) = error_lines.iter().position(|l| l.starts_with("error:")) {
            let mut out = Vec::new();
            for (i, line) in error_lines[first_err..].iter().enumerate() {
                if i == 0 {
                    out.push(line.strip_prefix("error:").unwrap_or(line).trim());
                } else {
                    out.push(line);
                }
            }
            let joined = out.join("\n").trim().to_string();
            if !joined.is_empty() {
                return joined;
            }
        }
    }

    if let Some(code) = code {
        if stderr.is_none() && !unparsed.is_empty() {
            let joined = unparsed.join("\n");
            return crate::runner::exit_message("agy", code, Some(&joined));
        }
        crate::runner::exit_message("agy", code, stderr)
    } else if let Some(tail) = stderr {
        tail.trim().to_string()
    } else {
        "Antigravity ended unexpectedly.".to_string()
    }
}

/// Where a step is in its life. `Error` is terminal like `Done`, and is how a
/// refused or failed tool ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Active,
    Done,
    Error,
}

fn clean_str(s: &str) -> String {
    let trimmed = s.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
    {
        if trimmed.len() >= 2 {
            return trimmed[1..trimmed.len() - 1].trim().to_string();
        }
    }
    trimmed.to_string()
}

fn pick_field(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .map(clean_str)
        .filter(|text| !text.is_empty())
}

/// The CLI's tools are snake_case with PascalCase parameters
/// (`view_file { AbsolutePath }` or Gemini's `read_file { Path }`); converge
/// the ones whose shape was captured onto the vocabulary the tool cards
/// already speak, rather than teaching the frontend another dialect.
fn normalize_tool_call(name: &str, input: Value) -> (String, Value) {
    let clean_name = name
        .rsplit(':')
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name);
    match clean_name.to_ascii_lowercase().as_str() {
        "view_file" | "read_file" | "read" | "view" => {
            let file_path = pick_field(
                &input,
                &[
                    "Path",
                    "path",
                    "file_path",
                    "filePath",
                    "AbsolutePath",
                    "absolute_path",
                    "TargetFile",
                    "target_file",
                    "file",
                ],
            )
            .unwrap_or_default();
            (
                "Read".to_string(),
                serde_json::json!({ "file_path": file_path }),
            )
        }
        "write_to_file" | "write_file" | "write" | "create_file" | "create" => {
            let file_path = pick_field(
                &input,
                &[
                    "Path",
                    "path",
                    "TargetFile",
                    "target_file",
                    "file_path",
                    "filePath",
                    "AbsolutePath",
                    "absolute_path",
                    "file",
                ],
            )
            .unwrap_or_default();
            let mut val = serde_json::json!({ "file_path": file_path });
            if let Some(content) =
                pick_field(&input, &["Content", "content", "text", "body", "code"])
            {
                val["content"] = Value::String(content);
            }
            ("Write".to_string(), val)
        }
        "replace_file_content"
        | "multi_replace_file_content"
        | "edit_file"
        | "edit"
        | "multiedit"
        | "apply_patch"
        | "patch" => {
            let file_path = pick_field(
                &input,
                &[
                    "Path",
                    "path",
                    "TargetFile",
                    "target_file",
                    "file_path",
                    "filePath",
                    "AbsolutePath",
                    "absolute_path",
                    "file",
                ],
            )
            .unwrap_or_default();
            // Multi-edit calls (`edit_file { Edits: [...] }` or
            // `multi_replace_file_content { ReplacementChunks: [...] }`) carry
            // an array of hunks; normalize onto `MultiEdit` so the diff viewer
            // renders every hunk instead of an empty edit.
            if let Some(chunks) = ["Edits", "edits", "ReplacementChunks", "replacement_chunks"]
                .iter()
                .find_map(|key| input.get(*key).and_then(Value::as_array))
                .filter(|arr| !arr.is_empty())
            {
                let edits: Vec<Value> = chunks
                    .iter()
                    .map(|chunk| {
                        let old_string = pick_field(
                            chunk,
                            &[
                                "Target",
                                "target",
                                "TargetContent",
                                "target_content",
                                "old_string",
                                "oldString",
                                "old_text",
                                "oldText",
                            ],
                        )
                        .unwrap_or_default();
                        let new_string = pick_field(
                            chunk,
                            &[
                                "Replacement",
                                "replacement",
                                "ReplacementContent",
                                "replacement_content",
                                "new_string",
                                "newString",
                                "new_text",
                                "newText",
                            ],
                        )
                        .unwrap_or_default();
                        serde_json::json!({
                            "old_string": old_string,
                            "new_string": new_string,
                        })
                    })
                    .collect();
                return (
                    "MultiEdit".to_string(),
                    serde_json::json!({ "file_path": file_path, "edits": edits }),
                );
            }
            let mut val = serde_json::json!({ "file_path": file_path });
            if let Some(old_string) = pick_field(
                &input,
                &[
                    "Target",
                    "target",
                    "TargetContent",
                    "target_content",
                    "old_string",
                    "oldString",
                    "old_text",
                    "oldText",
                ],
            ) {
                val["old_string"] = Value::String(old_string);
            }
            if let Some(new_string) = pick_field(
                &input,
                &[
                    "Replacement",
                    "replacement",
                    "ReplacementContent",
                    "replacement_content",
                    "new_string",
                    "newString",
                    "new_text",
                    "newText",
                    "diff",
                    "patch",
                ],
            ) {
                val["new_string"] = Value::String(new_string);
            }
            ("Edit".to_string(), val)
        }
        "run_command" | "bash" | "exec" | "shell" | "command" | "terminal" => {
            let command = pick_field(&input, &["CommandLine", "command_line", "command", "cmd"])
                .unwrap_or_default();
            (
                "Bash".to_string(),
                serde_json::json!({ "command": command }),
            )
        }
        "grep_search" => {
            let mut val = input.clone();
            if let Some(obj) = val.as_object_mut() {
                if let Some(pattern) = pick_field(&input, &["Query", "query", "Pattern", "pattern"])
                {
                    obj.insert("pattern".into(), Value::String(pattern));
                }
                if let Some(path) = pick_field(&input, &["SearchPath", "search_path", "path"]) {
                    obj.insert("path".into(), Value::String(path));
                }
            }
            ("Grep".to_string(), val)
        }
        "find_by_name" => {
            let mut val = input.clone();
            if let Some(obj) = val.as_object_mut() {
                if let Some(pattern) = pick_field(&input, &["Pattern", "pattern"]) {
                    obj.insert("pattern".into(), Value::String(pattern));
                }
                if let Some(path) =
                    pick_field(&input, &["SearchDirectory", "search_directory", "path"])
                {
                    obj.insert("path".into(), Value::String(path));
                }
            }
            ("Glob".to_string(), val)
        }
        "list_dir" => {
            let mut val = input.clone();
            if let Some(obj) = val.as_object_mut()
                && let Some(path) = pick_field(&input, &["DirectoryPath", "directory_path", "path"])
            {
                obj.insert("path".into(), Value::String(path));
            }
            ("list_dir".to_string(), val)
        }
        _ => (name.to_string(), input),
    }
}

/// A tool's error text: the CLI sends `{ "type": …, "message": … }`, though a
/// bare string is read too.
fn error_message(info: &Value) -> Option<String> {
    let error = info.get("error")?;
    error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Whether a tool failed because print mode refused it rather than because it
/// broke. Measured wording: `permission check failed for unsandboxed "echo
/// hi": user denied permission to run command…`.
fn is_permission_denial(info: &Value) -> bool {
    error_message(info).is_some_and(|message| {
        let lower = message.to_lowercase();
        lower.contains("permission") && (lower.contains("denied") || lower.contains("check failed"))
    })
}

fn permission_request(id: String, name: String, input: Value) -> HarnessEvent {
    let (patterns, always_patterns) = crate::permission_patterns(&name, &input);
    HarnessEvent::PermissionRequest {
        request_id: id,
        tool_name: name,
        input,
        patterns,
        always_patterns,
        // The CLI offers no rules of its own: "always" can only mean
        // `--dangerously-skip-permissions` from now on.
        suggestions: Vec::new(),
        description: None,
        blocked_path: None,
    }
}

fn string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// What the card shows: the tool's output — with the CRLFs a shell's terminal
/// writes turned back into newlines — or, when it printed none, why it failed.
fn tool_output(info: &Value) -> String {
    let output = match info.get("output").or_else(|| info.get("result")) {
        Some(Value::String(text)) => text.replace("\r\n", "\n"),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    if output.is_empty() {
        error_message(info).unwrap_or_default()
    } else {
        output
    }
}

fn tool_failed(info: &Value) -> bool {
    info.get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || info
            .get("error")
            .is_some_and(|error| !error.is_null() && error.as_str() != Some(""))
}

impl TurnTranslator for AntigravityTranslator {
    fn build(&mut self, text: &str, images: &[PathBuf]) -> TurnRequest {
        let mut args = vec!["--output-format".to_string(), "stream-json".to_string()];
        if let Some(conversation) = &self.conversation {
            args.push("--conversation".to_string());
            args.push(conversation.clone());
        }
        // On a resume too: a session switched onto another model mid-
        // conversation is resumed on purpose to change exactly that.
        if let Some(model) = &self.model {
            args.push("--model".to_string());
            args.push(model.clone());
        }
        // A denied turn the user just approved is retried with everything
        // approved, once; the mode takes over again afterwards.
        if self.approve_next.swap(false, Ordering::SeqCst) {
            args.push("--dangerously-skip-permissions".to_string());
        } else {
            let mode = self.mode.lock().map(|guard| *guard).unwrap_or_default();
            args.extend(mode_args(mode));
        }

        // `agy` has no system-prompt flag, so the project fact travels in the
        // prompt itself on every turn. It has no image flag either: a path
        // mentioned with `@` is how its own prompt attaches a file.
        let mut prompt = crate::wrap_turn_with_project(&self.project_name, &self.cwd, text);
        for image in images {
            prompt.push_str(&format!("\n@{}", image.display()));
        }
        // Attached to the flag, never detached — see the module doc.
        args.push(format!("--print={prompt}"));

        self.turn = TurnAcc {
            started: Some(Instant::now()),
            ..TurnAcc::default()
        };
        self.seen_tools.clear();
        self.requests.clear();
        self.last_tool = None;
        self.texts.clear();
        self.settled = false;
        TurnRequest {
            program: self.program.clone(),
            args,
            cwd: self.cwd.clone(),
        }
    }

    fn push_line(&mut self, line: &str) -> Vec<HarnessEvent> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                log::debug!("antigravity unparsed line: {line} ({error})");
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    self.turn.unparsed_lines.push(trimmed.to_string());
                    if self.turn.unparsed_lines.len() > 8 {
                        self.turn.unparsed_lines.remove(0);
                    }
                }
                return Vec::new();
            }
        };
        match value.get("event").and_then(Value::as_str) {
            Some("init") => self.translate_init(&value),
            Some("step_update") => match value.get("step_update") {
                Some(step) => self.translate_step(step),
                None => Vec::new(),
            },
            Some("result") => self.translate_result(&value),
            Some("error") => {
                let raw = extract_value_error(value.get("error"))
                    .or_else(|| extract_value_error(Some(&value)))
                    .unwrap_or_else(|| "Antigravity reported an error".to_string());
                let clean = format_agy_error_text(&raw);
                self.turn.error_emitted = true;
                self.turn.last_error = Some(clean.clone());
                vec![HarnessEvent::Error { message: clean }]
            }
            _ => Vec::new(),
        }
    }

    fn end_turn(
        &mut self,
        interrupted: bool,
        exit: Option<i32>,
        stderr: Option<&str>,
    ) -> Vec<HarnessEvent> {
        // Once `translate_result` settled the turn, never emit a second
        // `TurnEnded` when the process exits (even on non-zero exit: `agy`
        // exits 1 or 3 after already emitting its `result` error envelope).
        if self.settled {
            return Vec::new();
        }
        // A `result` with `status: "ERROR"` and no inline error detail waited
        // for `stderr` so we can surface the real cause (e.g. `AGY_ERROR` JSON)
        // in one clean `TurnEnded`.
        if let Some(deferred) = self.turn.deferred_failure.take() {
            let message = if interrupted {
                "Interrupted.".to_string()
            } else if stderr.is_some() || !self.turn.unparsed_lines.is_empty() {
                format_agy_stderr(exit, stderr, &self.turn.unparsed_lines)
            } else {
                format!(
                    "Antigravity ended the turn with status `{}`.",
                    deferred.status
                )
            };
            return self.settle(Some(message), true, deferred.duration_ms, deferred.usage);
        }
        let usage = TurnUsage::default();
        if interrupted {
            self.settle(Some("Interrupted.".to_string()), true, None, usage)
        } else if let Some(code) = exit.filter(|code| *code != 0) {
            // stdout says nothing when the CLI fails before the turn starts —
            // a conversation that no longer exists, a login that lapsed, quota
            // exhausted. stderr (often with `AGY_ERROR`) says why.
            let message = format_agy_stderr(Some(code), stderr, &self.turn.unparsed_lines);
            self.settle(Some(message), true, None, usage)
        } else if self.turn.error_emitted {
            // Already surfaced as an error notice mid-turn; settle quietly.
            self.settle(None, true, None, usage)
        } else {
            self.settle(None, false, None, usage)
        }
    }

    fn take_ready(&mut self) -> Option<HarnessEvent> {
        if self.ready_sent {
            return None;
        }
        let session_id = self.conversation.clone()?;
        self.ready_sent = true;
        Some(HarnessEvent::Ready {
            session_id,
            model: self.model.clone().or_else(|| self.init_model.clone()),
            cwd: Some(self.cwd.clone()),
            tools: self.tools.clone(),
        })
    }

    fn session_id(&self) -> Option<SessionId> {
        self.conversation.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translator() -> AntigravityTranslator {
        AntigravityTranslator {
            program: PathBuf::from("agy"),
            cwd: PathBuf::from("/tmp/Arka"),
            project_name: "Arka".to_string(),
            model: Some("gemini-3.1-pro-high".into()),
            conversation: None,
            mode: Arc::new(Mutex::new(PermissionMode::Auto)),
            approve_next: Arc::new(AtomicBool::new(false)),
            tools: Vec::new(),
            init_model: None,
            ready_sent: false,
            turn: TurnAcc::default(),
            seen_tools: HashSet::new(),
            requests: HashSet::new(),
            last_tool: None,
            texts: HashMap::new(),
            settled: false,
        }
    }

    fn step(index: u64, state: &str, kind: &str, delta: &str) -> String {
        serde_json::json!({
            "event": "step_update",
            "step_update": {
                "step_index": index, "state": state,
                "step_type": kind, "text_delta": delta,
            },
        })
        .to_string()
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    #[test]
    fn the_prompt_is_attached_to_the_flag() {
        // Detached, the CLI takes the prompt as the flag's value and drops it.
        let mut t = translator();
        let req = t.build("what folder am I in", &[]);
        let prompt = req.args.last().unwrap();
        assert!(prompt.starts_with("--print="), "{prompt}");
        assert!(prompt.contains("what folder am I in"), "{prompt}");
        assert!(!req.args.iter().any(|a| a == "--print"));
        assert_eq!(arg_after(&req.args, "--output-format"), Some("stream-json"));
    }

    #[test]
    fn every_turn_carries_its_project() {
        let mut t = translator();
        let req = t.build("hi", &[]);
        let prompt = req.args.last().unwrap();
        assert!(prompt.contains("Arka"), "{prompt}");
        assert!(prompt.contains("/tmp/Arka"), "{prompt}");
    }

    #[test]
    fn build_starts_fresh_then_resumes_with_the_model_riding_along() {
        let mut t = translator();
        let first = t.build("hi", &[]);
        assert!(!first.args.iter().any(|a| a == "--conversation"));
        assert_eq!(
            arg_after(&first.args, "--model"),
            Some("gemini-3.1-pro-high")
        );

        t.conversation = Some("conv-1".into());
        let second = t.build("again", &[]);
        assert_eq!(arg_after(&second.args, "--conversation"), Some("conv-1"));
        assert_eq!(
            arg_after(&second.args, "--model"),
            Some("gemini-3.1-pro-high")
        );
    }

    #[test]
    fn the_default_model_passes_no_flag() {
        let mut t = translator();
        t.model = None;
        assert!(!t.build("hi", &[]).args.iter().any(|a| a == "--model"));
    }

    #[test]
    fn modes_map_onto_the_clis_own() {
        let flags = |mode| {
            let mut t = translator();
            *t.mode.lock().unwrap() = mode;
            t.build("hi", &[]).args
        };
        assert_eq!(
            arg_after(&flags(PermissionMode::Plan), "--mode"),
            Some("plan")
        );
        assert_eq!(
            arg_after(&flags(PermissionMode::Auto), "--mode"),
            Some("accept-edits")
        );
        assert_eq!(
            arg_after(&flags(PermissionMode::AcceptEdits), "--mode"),
            Some("accept-edits")
        );
        // Manual has nobody to ask: the default mode is the one that denies.
        let manual = flags(PermissionMode::Manual);
        assert!(!manual.iter().any(|a| a == "--mode"));
        assert!(!manual.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(
            flags(PermissionMode::BypassPermissions)
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );
    }

    #[test]
    fn images_are_mentioned_in_the_prompt() {
        let mut t = translator();
        let req = t.build("look", &[PathBuf::from("/tmp/shot.png")]);
        assert!(req.args.last().unwrap().contains("@/tmp/shot.png"));
    }

    #[test]
    fn init_arms_ready_once_with_the_conversation() {
        let mut t = translator();
        assert!(
            t.push_line(
                r#"{"event":"init","conversation_id":"c-9","init":{"cwd":"/tmp","tools":["view_file","run_command"],"permission_mode":"default"}}"#
            )
            .is_empty()
        );
        assert_eq!(t.session_id().as_deref(), Some("c-9"));
        match t.take_ready() {
            Some(HarnessEvent::Ready {
                session_id, tools, ..
            }) => {
                assert_eq!(session_id, "c-9");
                assert_eq!(tools, vec!["view_file", "run_command"]);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(t.take_ready().is_none());
    }

    #[test]
    fn the_echoed_prompt_is_not_a_second_user_message() {
        let mut t = translator();
        assert!(
            t.push_line(&step(0, "DONE", "user_input", "hello"))
                .is_empty()
        );
    }

    #[test]
    fn a_reply_streams_then_settles_as_one_message() {
        let mut t = translator();
        t.build("hi", &[]);
        let mut events = t.push_line(&step(1, "ACTIVE", "agent_response", "Hel"));
        events.extend(t.push_line(&step(1, "ACTIVE", "agent_response", "lo")));
        events.extend(t.push_line(&step(1, "DONE", "agent_response", "")));
        assert!(matches!(&events[0], HarnessEvent::AssistantDelta { text } if text == "Hel"));
        assert!(matches!(&events[1], HarnessEvent::AssistantDelta { text } if text == "lo"));
        assert!(matches!(&events[2], HarnessEvent::AssistantMessage { text } if text == "Hello"));
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn the_result_settles_the_turn_with_its_accounting() {
        let mut t = translator();
        t.build("hi", &[]);
        t.push_line(&step(1, "ACTIVE", "agent_response", "Hello"));
        t.push_line(&step(1, "DONE", "agent_response", ""));
        let events = t.push_line(
            r#"{"event":"result","result":{"status":"success","response":"Hello","duration_seconds":2.5,"num_turns":1,"usage":{"input_tokens":100,"output_tokens":20,"thinking_tokens":30,"cache_read_tokens":400,"total_tokens":550}}}"#,
        );
        // The reply already reached the transcript, so `response` adds nothing.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, HarnessEvent::AssistantMessage { .. }))
        );
        match events.last() {
            Some(HarnessEvent::TurnEnded {
                is_error,
                duration_ms,
                usage,
                ..
            }) => {
                assert!(!is_error);
                assert_eq!(*duration_ms, 2500);
                assert_eq!(usage.input_tokens, 100);
                assert_eq!(usage.output_tokens, 50);
                assert_eq!(usage.cache_read_tokens, 400);
            }
            other => panic!("unexpected {other:?}"),
        }
        // The process exiting afterwards is not a second turn ending.
        assert!(t.end_turn(false, Some(0), None).is_empty());
    }

    #[test]
    fn a_reply_only_in_the_result_still_reaches_the_transcript() {
        let mut t = translator();
        t.build("hi", &[]);
        let events = t.push_line(
            r#"{"event":"result","result":{"status":"success","response":"Only here"}}"#,
        );
        assert!(
            matches!(&events[0], HarnessEvent::AssistantMessage { text } if text == "Only here")
        );
    }

    #[test]
    fn a_failed_result_is_an_error_turn_saying_why() {
        let mut t = translator();
        t.build("hi", &[]);
        let events = t.push_line(
            r#"{"event":"result","result":{"status":"error","response":"quota exhausted"}}"#,
        );
        match events.last() {
            Some(HarnessEvent::TurnEnded {
                is_error, result, ..
            }) => {
                assert!(is_error);
                assert_eq!(result.as_deref(), Some("quota exhausted"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_failed_status_after_assistant_spoke_does_not_duplicate_reply_as_error_notice() {
        let mut t = translator();
        t.build("hi", &[]);
        // The assistant streams or settles a response during the turn:
        t.push_line(
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"I finished the task.\n"}}"#,
        );
        // Then result arrives with status "error" and the duplicate full response:
        let events = t.push_line(
            r#"{"event":"result","result":{"status":"error","response":"I finished the task.\n"}}"#,
        );
        match events.last() {
            Some(HarnessEvent::TurnEnded {
                is_error, result, ..
            }) => {
                assert!(is_error);
                // Must NOT duplicate "I finished the task" as an error message!
                assert_eq!(result.as_deref(), None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Lines captured from `agy 1.x` (see the module doc): a file read.
    const VIEW_ACTIVE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"view_file","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/tmp/p/note.txt"}}}}"#;
    const VIEW_DONE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"tool","tool_name":"view_file","duration_seconds":0.007,"tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/tmp/p/note.txt"},"output":"2 lines, 27 bytes"}}}"#;
    /// …and a shell command refused under `--mode accept-edits`.
    const RUN_ACTIVE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hi"}}}}"#;
    const RUN_DENIED: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ERROR","step_type":"tool","tool_name":"run_command","duration_seconds":0.09,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hi"},"error":{"type":"TOOL_ERROR","message":"permission check failed for unsandboxed \"echo hi\": user denied permission to run command:\necho hi\nDo not attempt to circumvent this denial"}}}}"#;
    const RESULT_DENIED: &str = r#"{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"","duration_seconds":3.1,"num_turns":1,"usage":{"input_tokens":11988,"output_tokens":113,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":12101},"denied_actions":[{"action":"command","display_name":"RunCommand"}]}}"#;

    #[test]
    fn a_file_read_is_a_read_call_then_its_result() {
        let mut t = translator();
        t.build("hi", &[]);
        let mut events = t.push_line(VIEW_ACTIVE);
        events.extend(t.push_line(VIEW_DONE));
        assert_eq!(events.len(), 2, "one call, one result: {events:?}");
        match (&events[0], &events[1]) {
            (
                HarnessEvent::ToolUse { id, name, input },
                HarnessEvent::ToolResult {
                    id: result_id,
                    output,
                    is_error,
                },
            ) => {
                assert_eq!(id, "step-2");
                assert_eq!(result_id, id);
                // The cards already know `Read { file_path }`.
                assert_eq!(name, "Read");
                assert_eq!(input["file_path"], "/tmp/p/note.txt");
                assert_eq!(output, "2 lines, 27 bytes");
                assert!(!is_error);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn the_known_tools_speak_the_cards_vocabulary() {
        let (name, input) = normalize_tool_call(
            "run_command",
            serde_json::json!({ "CommandLine": "ls -la" }),
        );
        assert_eq!(
            (name.as_str(), input["command"].as_str()),
            ("Bash", Some("ls -la"))
        );
        let (name, input) = normalize_tool_call(
            "write_to_file",
            serde_json::json!({ "TargetFile": "/tmp/out.txt" }),
        );
        assert_eq!(
            (name.as_str(), input["file_path"].as_str()),
            ("Write", Some("/tmp/out.txt"))
        );
        let (name, _) = normalize_tool_call(
            "replace_file_content",
            serde_json::json!({ "TargetFile": "/tmp/out.txt" }),
        );
        assert_eq!(name, "Edit");
        // Gemini models in Antigravity speak read_file, write_file, edit_file:
        let (name, input) = normalize_tool_call(
            "read_file",
            serde_json::json!({ "Path": "/tmp/gemini.txt" }),
        );
        assert_eq!(
            (name.as_str(), input["file_path"].as_str()),
            ("Read", Some("/tmp/gemini.txt"))
        );
        let (name, input) = normalize_tool_call(
            "default_api:read_file",
            serde_json::json!({ "Path": "/tmp/gemini.txt" }),
        );
        assert_eq!(
            (name.as_str(), input["file_path"].as_str()),
            ("Read", Some("/tmp/gemini.txt"))
        );
        let (name, input) = normalize_tool_call(
            "write_file",
            serde_json::json!({ "Path": "/tmp/new.ts", "Content": "console.log('hi');" }),
        );
        assert_eq!(
            (
                name.as_str(),
                input["file_path"].as_str(),
                input["content"].as_str()
            ),
            ("Write", Some("/tmp/new.ts"), Some("console.log('hi');"))
        );
        let (name, input) = normalize_tool_call(
            "edit_file",
            serde_json::json!({
                "Path": "/tmp/existing.ts",
                "Target": "const a = 1;",
                "Replacement": "const a = 2;"
            }),
        );
        assert_eq!(
            (
                name.as_str(),
                input["file_path"].as_str(),
                input["old_string"].as_str(),
                input["new_string"].as_str()
            ),
            (
                "Edit",
                Some("/tmp/existing.ts"),
                Some("const a = 1;"),
                Some("const a = 2;")
            )
        );
        // One nobody captured keeps its own name and arguments.
        let (name, input) =
            normalize_tool_call("search_web", serde_json::json!({ "query": "rust" }));
        assert_eq!(
            (name.as_str(), input["query"].as_str()),
            ("search_web", Some("rust"))
        );
    }

    #[test]
    fn shell_output_loses_its_terminal_line_endings() {
        let info = serde_json::json!({ "output": "./out.txt\r\n./note.txt\r\n" });
        assert_eq!(tool_output(&info), "./out.txt\n./note.txt\n");
    }

    #[test]
    fn a_refused_command_becomes_a_permission_request_not_a_red_card() {
        let mut t = translator();
        t.build("run it", &[]);
        let mut events = t.push_line(RUN_ACTIVE);
        events.extend(t.push_line(RUN_DENIED));
        // ToolUse, a neutral ToolResult, and the request — in that order.
        assert!(matches!(&events[0], HarnessEvent::ToolUse { name, .. } if name == "Bash"));
        match &events[1] {
            HarnessEvent::ToolResult {
                output, is_error, ..
            } => {
                assert!(!is_error, "a refusal is not a failure");
                assert!(output.contains("Waiting for approval"), "{output}");
            }
            other => panic!("unexpected {other:?}"),
        }
        match &events[2] {
            HarnessEvent::PermissionRequest {
                request_id,
                tool_name,
                input,
                patterns,
                ..
            } => {
                assert_eq!(request_id, "step-2");
                assert_eq!(tool_name, "Bash");
                assert_eq!(input["command"], "echo hi");
                assert_eq!(patterns, &vec!["echo hi".to_string()]);
            }
            other => panic!("unexpected {other:?}"),
        }
        // The result then lists the same refusal: no second request.
        let end = t.push_line(RESULT_DENIED);
        assert!(
            !end.iter()
                .any(|e| matches!(e, HarnessEvent::PermissionRequest { .. }))
        );
        assert!(matches!(
            end.last(),
            Some(HarnessEvent::TurnEnded {
                is_error: false,
                ..
            })
        ));
    }

    #[test]
    fn a_refusal_only_the_result_reports_is_still_raised() {
        // `--sandbox` finished the step quietly (no `ERROR`) and left the
        // refusal to `denied_actions`; the last call is what it was about.
        let mut t = translator();
        t.build("run it", &[]);
        t.push_line(RUN_ACTIVE);
        let done = RUN_ACTIVE.replace("ACTIVE", "DONE");
        t.push_line(&done);
        let end = t.push_line(RESULT_DENIED);
        assert!(
            end.iter().any(|e| matches!(
                e,
                HarnessEvent::PermissionRequest { tool_name, .. } if tool_name == "Bash"
            )),
            "{end:?}"
        );
    }

    #[test]
    fn an_ordinary_tool_failure_is_a_red_card() {
        let mut t = translator();
        t.build("hi", &[]);
        let failed = serde_json::json!({"event":"step_update","step_update":{
            "step_index": 5, "state": "ERROR", "step_type": "tool",
            "tool_info": {"name": "view_file", "parameters": {"AbsolutePath": "/nope"},
                          "error": {"type": "TOOL_ERROR", "message": "no such file"}}
        }})
        .to_string();
        let events = t.push_line(&failed);
        assert_eq!(events.len(), 2, "{events:?}");
        match &events[1] {
            HarnessEvent::ToolResult {
                output, is_error, ..
            } => {
                assert!(is_error);
                assert_eq!(output, "no such file");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn allow_once_retries_with_everything_approved_for_one_turn_only() {
        let mut t = translator();
        let plain = t.build("hi", &[]).args;
        assert_eq!(arg_after(&plain, "--mode"), Some("accept-edits"));
        assert!(!plain.iter().any(|a| a == "--dangerously-skip-permissions"));

        t.approve_next.store(true, Ordering::SeqCst);
        let retry = t.build("hi", &[]).args;
        assert!(retry.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(!retry.iter().any(|a| a == "--mode"));

        // The turn after that is back on the session's own mode.
        let after = t.build("hi", &[]).args;
        assert_eq!(arg_after(&after, "--mode"), Some("accept-edits"));
    }

    #[test]
    fn the_context_reading_is_the_last_call_not_the_turns_sum() {
        // Captured: a tool turn whose two model calls moved 11,907 and 12,259
        // prompt tokens; the result sums them to 24,166.
        let mut t = translator();
        t.build("read it", &[]);
        let first = r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":11907,"output_tokens":103,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":12010}}}"#;
        let second = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":12259,"output_tokens":83,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":12342}}}"#;
        let result = r#"{"event":"result","result":{"status":"SUCCESS","response":"x\n","duration_seconds":6.0,"usage":{"input_tokens":24166,"output_tokens":186,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":24352}}}"#;
        let mut events = t.push_line(first);
        events.extend(t.push_line(second));
        events.extend(t.push_line(result));
        let readings: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::ContextUpdate { context_tokens, .. } => Some(*context_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(readings, vec![12010, 12342], "never the 24,352 sum");
        // The turn itself still reports what it moved in total.
        match events.last() {
            Some(HarnessEvent::TurnEnded { usage, .. }) => assert_eq!(usage.input_tokens, 24166),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn the_newline_the_cli_closes_a_reply_with_is_dropped() {
        let mut t = translator();
        t.build("hi", &[]);
        t.push_line(&step(3, "ACTIVE", "agent_response", "It is pelican."));
        let events = t.push_line(&step(3, "DONE", "agent_response", "\n"));
        assert!(matches!(
            events.last(),
            Some(HarnessEvent::AssistantMessage { text }) if text == "It is pelican."
        ));
    }

    #[test]
    fn a_reply_with_only_a_newline_adds_nothing() {
        // The empty `agent_response` before a tool call carries usage, no text.
        let mut t = translator();
        t.build("hi", &[]);
        let events = t.push_line(&step(1, "DONE", "agent_response", "\n"));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, HarnessEvent::AssistantMessage { .. }))
        );
    }

    #[test]
    fn a_bad_exit_says_what_stderr_said() {
        let mut t = translator();
        t.build("hi", &[]);
        let events = t.end_turn(false, Some(1), Some("Print mode: auth error"));
        match events.last() {
            Some(HarnessEvent::TurnEnded {
                is_error, result, ..
            }) => {
                assert!(is_error);
                assert_eq!(
                    result.as_deref(),
                    Some("agy exited with status 1:\nPrint mode: auth error")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn an_interrupt_settles_as_interrupted() {
        let mut t = translator();
        t.build("hi", &[]);
        match t.end_turn(true, None, None).last() {
            Some(HarnessEvent::TurnEnded {
                is_error, result, ..
            }) => {
                assert!(is_error);
                assert_eq!(result.as_deref(), Some("Interrupted."));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn an_interrupt_after_the_result_adds_nothing() {
        let mut t = translator();
        t.build("hi", &[]);
        t.push_line(r#"{"event":"result","result":{"status":"SUCCESS","response":"x"}}"#);
        assert!(t.end_turn(true, None, None).is_empty());
    }

    #[test]
    fn unparseable_lines_contribute_nothing() {
        let mut t = translator();
        assert!(t.push_line("not json at all").is_empty());
        assert!(t.push_line(r#"{"event":"something_new"}"#).is_empty());
    }

    #[test]
    fn result_error_field_is_surfaced_even_after_assistant_spoke_and_not_duplicated_on_exit() {
        let mut t = translator();
        t.build("hi", &[]);
        t.push_line(&step(1, "ACTIVE", "agent_response", "Checking files..."));
        t.push_line(&step(1, "DONE", "agent_response", "\n"));
        let events = t.push_line(
            r#"{"event":"result","result":{"conversation_id":"c-1","status":"ERROR","response":"","error":"Individual quota reached. Resets in 2h.","duration_seconds":1.2,"usage":{"input_tokens":500,"output_tokens":10,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":510}}}"#,
        );
        match events.last() {
            Some(HarnessEvent::TurnEnded {
                is_error, result, ..
            }) => {
                assert!(is_error);
                assert_eq!(
                    result.as_deref(),
                    Some("Individual quota reached. Resets in 2h.")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        // Non-zero exit afterwards must NOT emit a second TurnEnded.
        assert!(
            t.end_turn(false, Some(3), Some("error: Individual quota reached"))
                .is_empty()
        );
    }

    #[test]
    fn empty_error_result_defers_to_end_turn_and_formats_agy_error_json() {
        let mut t = translator();
        t.build("hi", &[]);
        // Empty error step emits live Retrying progress, not a blind error card.
        let step_events = t.push_line(
            r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"error_message"}}"#,
        );
        assert!(matches!(
            step_events.as_slice(),
            [HarnessEvent::Progress {
                progress: Some(TurnProgress::Retrying { .. })
            }]
        ));
        // Result has status ERROR with empty error & response -> waits for stderr.
        let res_events = t.push_line(
            r#"{"event":"result","result":{"status":"ERROR","response":"","duration_seconds":4.0,"usage":{"input_tokens":100,"output_tokens":0}}}"#,
        );
        assert!(res_events.is_empty(), "should defer until stderr arrives");

        let stderr = "root agent idle; waiting for 1 background task(s) to finish\n\
            error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h50m43s. (response may be truncated)\n\
            AGY_ERROR: {\"short_error\":\"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h50m43s.\",\"status\":\"RESOURCE_EXHAUSTED\",\"error_code\":429,\"code_kind\":\"http\",\"retryable\":true,\"error_id\":\"abc-1\"}";
        let end = t.end_turn(false, Some(3), Some(stderr));
        match end.last() {
            Some(HarnessEvent::TurnEnded {
                is_error,
                result,
                duration_ms,
                ..
            }) => {
                assert!(is_error);
                assert_eq!(*duration_ms, 4000);
                assert_eq!(
                    result.as_deref(),
                    Some(
                        "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h50m43s.\nRESOURCE_EXHAUSTED (HTTP 429)"
                    )
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn transient_retry_errors_do_not_poison_a_successful_turn() {
        let mut t = translator();
        t.build("hi", &[]);
        let retry = t.push_line(
            r#"{"event":"step_update","step_update":{"step_index":13,"state":"DONE","step_type":"error_message","error":"API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity available for model gemini-4-hydrogen-medium"}}"#,
        );
        assert!(matches!(
            retry.as_slice(),
            [HarnessEvent::Progress {
                progress: Some(TurnProgress::Retrying { attempt: 1, .. })
            }]
        ));
        t.push_line(&step(14, "DONE", "agent_response", "All done!\n"));
        let end = t.push_line(
            r#"{"event":"result","result":{"status":"SUCCESS","response":"All done!\n","duration_seconds":2.0}}"#,
        );
        assert!(matches!(
            end.last(),
            Some(HarnessEvent::TurnEnded {
                is_error: false,
                result: None,
                ..
            })
        ));
    }

    #[test]
    fn thinking_tokens_already_inside_output_tokens_are_not_double_counted() {
        let usage = serde_json::json!({
            "input_tokens": 13639,
            "output_tokens": 46,
            "thinking_tokens": 36,
            "cache_read_tokens": 0,
            "total_tokens": 13685
        });
        let parsed = turn_usage(&usage);
        assert_eq!(parsed.input_tokens, 13639);
        assert_eq!(parsed.output_tokens, 46);
        assert_eq!(parsed.context_window, ANTIGRAVITY_CONTEXT_WINDOW);
    }

    #[test]
    fn multi_edit_preserves_every_hunk() {
        let (name, input) = normalize_tool_call(
            "edit_file",
            serde_json::json!({
                "Path": "/tmp/a.rs",
                "Edits": [
                    { "Target": "foo", "Replacement": "bar" },
                    { "Target": "baz", "Replacement": "qux" }
                ]
            }),
        );
        assert_eq!(name, "MultiEdit");
        assert_eq!(input["file_path"], "/tmp/a.rs");
        assert_eq!(input["edits"].as_array().unwrap().len(), 2);
        assert_eq!(input["edits"][0]["old_string"], "foo");
        assert_eq!(input["edits"][1]["new_string"], "qux");
    }

    /// The whole harness through the runner, against a stand-in CLI that
    /// answers the way `agy` does — plus, `#[ignore]`d, against the real one.
    #[cfg(unix)]
    mod live {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn sandbox(name: &str) -> PathBuf {
            let dir = std::env::temp_dir()
                .join(format!("egant-antigravity-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A CLI that records its argv, one run per line, and prints a short
        /// captured-shape turn.
        fn fake_cli(dir: &Path) -> PathBuf {
            let script = dir.join("fake-agy");
            let log = dir.join("argv.log");
            let body = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n{turn}\n",
                log = log.display(),
                turn = r#"printf '%s\n' '{"event":"init","conversation_id":"conv-7","init":{"model":"m","tools":["view_file"]}}' '{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"yo"}}' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":5,"output_tokens":2}}}' '{"event":"result","result":{"status":"SUCCESS","response":"yo\n","duration_seconds":0.5,"usage":{"input_tokens":5,"output_tokens":2}}}'"#,
            );
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            script
        }

        async fn until(
            rx: &Receiver<HarnessEvent>,
            mut f: impl FnMut(&HarnessEvent) -> bool,
        ) -> Vec<String> {
            let mut kinds = Vec::new();
            while let Ok(event) = rx.recv().await {
                kinds.push(
                    match &event {
                        HarnessEvent::Ready { .. } => "ready",
                        HarnessEvent::AssistantDelta { .. } => "delta",
                        HarnessEvent::AssistantMessage { .. } => "msg",
                        HarnessEvent::ContextUpdate { .. } => "ctx",
                        HarnessEvent::TurnEnded { .. } => "end",
                        HarnessEvent::Exited { .. } => "exited",
                        _ => "other",
                    }
                    .to_string(),
                );
                if f(&event) {
                    break;
                }
            }
            kinds
        }

        #[test]
        fn a_turn_settles_and_the_next_one_resumes_the_conversation() {
            let dir = sandbox("turns");
            let script = fake_cli(&dir);
            futures_lite::future::block_on(async {
                let mut h = AntigravityRun::spawn(AntigravityOptions {
                    program: script,
                    cwd: dir.clone(),
                    model: Some("gemini-3.8-flash-low".into()),
                    ..AntigravityOptions::default()
                })
                .unwrap();
                let rx = h.events();

                h.send("hi".into(), vec![]).await.unwrap();
                let kinds = until(&rx, |e| matches!(e, HarnessEvent::TurnEnded { .. })).await;
                assert_eq!(kinds, ["ready", "delta", "delta", "ctx", "msg", "end"]);
                assert_eq!(h.session_id().as_deref(), Some("conv-7"));

                // A second turn continues it: no second Ready.
                h.send("again".into(), vec![]).await.unwrap();
                let kinds = until(&rx, |e| matches!(e, HarnessEvent::TurnEnded { .. })).await;
                assert_eq!(kinds, ["delta", "delta", "ctx", "msg", "end"]);

                h.shutdown().await.unwrap();
                let kinds = until(&rx, |e| matches!(e, HarnessEvent::Exited { .. })).await;
                assert_eq!(kinds, ["exited"]);

                let argv = std::fs::read_to_string(dir.join("argv.log")).unwrap();
                // A prompt spans lines, so a run is what starts at its first flag.
                let runs: Vec<&str> = argv
                    .split("--output-format")
                    .filter(|run| !run.trim().is_empty())
                    .collect();
                assert_eq!(runs.len(), 2, "one process per turn: {argv}");
                assert!(!runs[0].contains("--conversation"), "{}", runs[0]);
                assert!(runs[1].contains("--conversation conv-7"), "{}", runs[1]);
                assert!(
                    runs[1].contains("--model gemini-3.8-flash-low"),
                    "{}",
                    runs[1]
                );
                assert!(runs[1].contains("--print="), "{}", runs[1]);
            });
        }

        /// Against the real `agy`: costs two short model calls, so it only
        /// runs when asked (`cargo test -- --ignored real_agy`).
        #[test]
        #[ignore = "spends real model calls"]
        fn real_agy_remembers_across_turns() {
            let dir = sandbox("real");
            futures_lite::future::block_on(async {
                let mut h = AntigravityRun::spawn(AntigravityOptions {
                    cwd: dir,
                    model: Some("gemini-3.8-flash-low".into()),
                    ..AntigravityOptions::default()
                })
                .unwrap();
                let rx = h.events();
                h.send(
                    "Remember the word 'quokka'. Reply with just: ok".into(),
                    vec![],
                )
                .await
                .unwrap();
                let mut first = String::new();
                while let Ok(event) = rx.recv().await {
                    match event {
                        HarnessEvent::AssistantMessage { text } => first = text,
                        HarnessEvent::TurnEnded {
                            is_error, result, ..
                        } => {
                            assert!(!is_error, "{result:?}");
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(!first.is_empty(), "the first turn answered");

                h.send(
                    "What word did I ask you to remember? One word.".into(),
                    vec![],
                )
                .await
                .unwrap();
                let mut second = String::new();
                while let Ok(event) = rx.recv().await {
                    match event {
                        HarnessEvent::AssistantMessage { text } => second = text,
                        HarnessEvent::TurnEnded {
                            is_error, result, ..
                        } => {
                            assert!(!is_error, "{result:?}");
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(second.to_lowercase().contains("quokka"), "{second:?}");
                h.shutdown().await.unwrap();
            });
        }
    }
}
