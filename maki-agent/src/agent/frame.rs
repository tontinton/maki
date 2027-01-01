//! Every request in a session starts with the same `system` and `tools`. If
//! one byte of that prefix changes, the cache misses from there on, and on
//! Anthropic the model also loses every thinking block it wrote under it (or
//! the request fails with a 400). So we render the prefix once and only ever
//! add to its end. When the date, the model or plan mode changes later, we
//! tell the model in a context update message instead.
//!
//! A new frame is only built when there is nothing left to lose: a new
//! session, a compaction, or a change no message can describe, like other
//! tools or a prompt the host wrote itself.
//!
//! Each update carries the facts it told, so replaying them over the frame's
//! facts, in transcript order, gives what the model holds true, the way it
//! read them. That stays true after a resume, a rewind or a rebuilt frame,
//! and there is no side state to drift out of sync.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use maki_providers::{Message, Model};
use maki_storage::frame::{FactsUpdate, LiveFacts, PlanChange, PromptFacts, StoredFrame};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use strum::IntoEnumIterator;

use super::history::{History, HistorySnapshot, facts_told};
use super::instructions::build_system_prompt;
use crate::mcp::{McpSession, ToolDeferral};
use crate::prompt::{PromptId, ResolvedPrompts, Slot, SlotKind};
use crate::template::{Vars, env_vars};
use crate::tools::{BoxFuture, RequestTools, ToolRegistry};

const UPDATE_OPEN: &str = "<context-update>\nThis changed since the conversation started and replaces what the system prompt says about it.\n\n";
const UPDATE_CLOSE: &str = "\n</context-update>";
pub(crate) const PLAN_ENDED: &str = "Plan mode ended. You may edit files again.";
const INSTRUCTIONS_GONE: &str = "No project instructions apply anymore.";
const FINGERPRINT_BYTES: usize = 16;
pub(crate) const FRAME_REBUILT: &str =
    "The tools or the system prompt changed, so the prompt was rebuilt and its cache starts over.";

/// What a session would start with if it started now, for one model.
#[derive(Clone)]
pub struct RunContext {
    pub system: String,
    pub tools: RequestTools,
    /// What is true now. `system` states the same, except in a fork. `None`
    /// when the host wrote it: we don't know which facts it mentions, so we
    /// never send updates about any.
    pub facts: Option<PromptFacts>,
    /// Prompt text the host wrote itself. We can't describe a change to it in
    /// an update, so a frame is only reused while it stays the same.
    pub authored: String,
}

impl RunContext {
    pub(crate) fn render(
        vars: &Vars,
        instructions: &str,
        slots: &ResolvedPrompts,
        model: &Model,
        tools: RequestTools,
    ) -> Self {
        let slots = slots.for_tools(ToolRegistry::global(), tools.filter());
        let system = build_system_prompt(vars, instructions, &slots, model);
        Self {
            system,
            tools,
            facts: Some(PromptFacts {
                date: vars.apply("{date}").into_owned(),
                cwd: vars.apply("{cwd}").into_owned(),
                model: model.spec(),
                instructions: if slots.renders_instructions(PromptId::System) {
                    instructions.to_owned()
                } else {
                    String::new()
                },
                hints: hint_facts(&slots),
            }),
            authored: String::new(),
        }
        .with_prompt_policy(&slots)
    }

    /// For a prompt the host wrote itself.
    pub fn fixed(system: String, tools: RequestTools) -> Self {
        Self {
            authored: system.clone(),
            system,
            tools,
            facts: None,
        }
    }

    /// For a fork of a live session. The prompt is the origin's, and it may
    /// state an old date, cwd or model. The facts hold this session's, so the
    /// run tells what differs in an update after the transcript.
    pub fn forked(origin: &HistorySnapshot, tools: RequestTools, model: &Model) -> Self {
        let frame = origin.frame.as_deref();
        let system = frame.and_then(StoredFrame::prefix).unwrap_or_default();
        let told = frame.and_then(|frame| facts_told(frame, &origin.messages).prompt);
        let vars = env_vars();
        Self {
            facts: told.map(|told| PromptFacts {
                date: vars.apply("{date}").into_owned(),
                cwd: vars.apply("{cwd}").into_owned(),
                model: model.spec(),
                ..told
            }),
            ..Self::fixed(system.to_owned(), tools)
        }
    }

    pub fn with_prompt_policy(mut self, prompts: &ResolvedPrompts) -> Self {
        let policy = prompts.policy_key();
        if !policy.is_empty() {
            self.authored = json!([self.authored, policy]).to_string();
        }
        self
    }
}

/// The text from `--system-prompt` and `--append-system-prompt`. Every
/// frontend builds its main agent's [`RunContext`] through here, because back
/// when each built its own, all but one forgot the flags. Subagents never see it.
#[derive(Clone, Default, Debug)]
pub struct HostPrompt {
    replace: Option<String>,
    append: Option<String>,
}

impl HostPrompt {
    /// Empty text counts as unset, because the claude-agent-sdk sends
    /// `--system-prompt ""` when its caller gave none.
    pub fn new(replace: Option<&str>, append: Option<&str>) -> Self {
        let set = |text: Option<&str>| text.filter(|text| !text.is_empty()).map(String::from);
        Self {
            replace: set(replace),
            append: set(append),
        }
    }

    pub fn replaces(&self) -> bool {
        self.replace.is_some()
    }

    pub fn appends(&self) -> bool {
        self.append.is_some()
    }

    /// The appended text also goes into `authored`, which feeds the frame
    /// fingerprint, so resuming with other text gets a new frame. Saved
    /// sessions were fingerprinted with this `\n` join, so changing it
    /// rebuilds every resumed frame.
    pub fn context(
        &self,
        vars: &Vars,
        instructions: &str,
        slots: &ResolvedPrompts,
        model: &Model,
        tools: RequestTools,
    ) -> RunContext {
        let mut context = match &self.replace {
            Some(system) => RunContext::fixed(system.clone(), tools).with_prompt_policy(slots),
            None => RunContext::render(vars, instructions, slots, model, tools),
        };
        if let Some(append) = &self.append {
            for text in [&mut context.system, &mut context.authored] {
                text.push('\n');
                text.push_str(append);
            }
        }
        context
    }
}

/// Each frontend brings its own, because only it knows how its prompt and
/// tools are put together.
pub type RunContextBuilder =
    Arc<dyn Fn(&Model, bool) -> BoxFuture<'static, RunContext> + Send + Sync>;

fn hint_facts(slots: &ResolvedPrompts) -> BTreeMap<String, String> {
    let mut hints: BTreeMap<String, String> = BTreeMap::new();
    for slot in Slot::iter() {
        if slot.kind() == SlotKind::Singleton {
            let content = slots.section(PromptId::System, slot);
            if content != PromptId::System.default_section(slot) {
                hints.insert(format!("prompt/{slot}"), content);
            }
            continue;
        }
        for entry in slots.get(PromptId::System, slot) {
            hints
                .entry(format!("{}/{slot}", entry.plugin))
                .and_modify(|content| {
                    content.push('\n');
                    content.push_str(&entry.content);
                })
                .or_insert_with(|| entry.content.clone());
        }
    }
    hints
}

/// Hashes what no update can describe: the base tools, the MCP deferral mode
/// (it shapes every MCP entry) and the host's own prompt text. The hash is the
/// same in every process, so a resumed session can tell if its frame still fits.
pub(crate) fn fingerprint(context: &RunContext, mcp: Option<&McpSession>, model: &Model) -> String {
    let mut hasher = Sha256::new();
    hasher.update(context.tools.definitions().to_string());
    hasher.update([0]);
    hasher.update(&context.authored);
    if mcp.is_some() {
        hasher.update([0]);
        hasher.update(format!("{:?}", ToolDeferral::for_model(model)));
    }
    hasher.finalize()[..FINGERPRINT_BYTES]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The in-memory half of a frame. The first run of a process rebuilds it from
/// the stored half.
pub(crate) struct LiveFrame {
    /// Kept for its filter, which dispatch checks tool names against.
    pub(crate) tools: RequestTools,
    /// What requests carry: the base tools, then the MCP part. It only grows.
    /// A tool whose server went away stays listed and fails at dispatch.
    /// Shared with the published snapshot, so a side request sends the same.
    pub(crate) wire: Arc<Value>,
    /// The model the wire was fitted for, as a spec.
    pub(crate) model: String,
}

impl LiveFrame {
    pub(crate) fn build(tools: RequestTools, mcp: Option<&McpSession>, model: &Model) -> Self {
        let mut wire = tools.definitions().clone();
        if let Some(mcp) = mcp {
            mcp.extend_tools(&mut wire, ToolDeferral::for_model(model));
        }
        Self {
            tools,
            wire: Arc::new(wire),
            model: model.spec(),
        }
    }

    /// Takes the MCP part from the stored frame, not the live servers. Which
    /// servers are up by now is just timing, and the model already saw the old
    /// list.
    pub(crate) fn restore(tools: RequestTools, stored: &StoredFrame, model: &Model) -> Self {
        let mut wire = tools.definitions().clone();
        if let Some(entries) = wire.as_array_mut() {
            entries.extend(stored.mcp_tools.iter().cloned());
        }
        Self {
            tools,
            wire: Arc::new(wire),
            model: model.spec(),
        }
    }

    pub(crate) fn mcp_tools(&self) -> &[Value] {
        let base = self.tools.definitions().as_array().map_or(0, Vec::len);
        self.wire.as_array().map_or(&[], |wire| &wire[base..])
    }

    /// Any model that reuses this frame defers the same way, because the
    /// fingerprint covers `deferral`. So taking it from the current model is
    /// safe. The wire is replaced only when it grew, so its identity tells a
    /// reader whether it is still the array a request went out with.
    pub(crate) fn append_late_tools(
        &mut self,
        mcp: &McpSession,
        deferral: ToolDeferral,
    ) -> &[Value] {
        let before = self.wire.as_array().map_or(0, Vec::len);
        let mut grown = Value::clone(&self.wire);
        mcp.append_late_tools(&mut grown, deferral);
        if grown.as_array().map_or(0, Vec::len) > before {
            self.wire = Arc::new(grown);
        }
        self.wire.as_array().map_or(&[][..], |wire| &wire[before..])
    }
}

/// The base part of a live session's `wire`. Its MCP part is the tail, which
/// the session's `frame` holds too.
pub fn base_tools(wire: &Value, frame: &StoredFrame) -> Value {
    let tools = wire.as_array().map_or(&[][..], Vec::as_slice);
    let base = tools.len().saturating_sub(frame.mcp_tools.len());
    Value::Array(tools[..base].to_vec())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FrameFit {
    Kept,
    /// Nothing was lost: there was no frame, or only the facts of an imported
    /// one, which has no prefix and so no cache.
    Built,
    /// An existing frame was replaced, losing the cache built under it.
    Rebuilt,
}

/// The one place a frame is made. Keeps `history`'s frame while `context` still
/// fits it, else builds a new one from `context`.
///
/// A replaced frame takes facts with it that no update ever stated, like the
/// cwd of the machine a session moved from. The transcript is full of them,
/// and the model reads its tail more than the new prompt, so the new frame
/// inherits them and the next update corrects them.
///
/// It inherits what the old frame stated at its start, before any update.
/// [`History::told`] replays every update in the transcript on top anyway,
/// so this tells the same thing today. A later rewind can cut those updates,
/// and then the frame must not claim the model still heard them.
///
/// Thinking is signed against the prefix it was written under, so a new frame
/// makes every signature in history invalid. An enforcing account answers
/// with a 400, and a lenient one flags each block again on every request. The
/// cache is gone anyway, so the signatures go here and the text stays for the
/// transcript. Only lenient accounts lose anything: the old reasoning they
/// still showed the model.
pub(crate) fn fit_frame(
    history: &mut History,
    context: RunContext,
    mcp: Option<&McpSession>,
    model: &Model,
) -> FrameFit {
    let fingerprint = fingerprint(&context, mcp, model);
    match history
        .frame()
        .filter(|frame| frame.prefix().is_some())
        .cloned()
    {
        Some(stored) if stored.fingerprint == fingerprint => {
            if history.live_frame().is_none() {
                history.adopt_frame(LiveFrame::restore(context.tools, &stored, model));
            } else {
                history.refit_live(model);
            }
            FrameFit::Kept
        }
        stored => {
            let mut frame = build_frame(context, fingerprint, mcp, model);
            if let Some(replaced) = history.frame() {
                frame.keep_stated_facts(replaced);
                frame.stored.inherited =
                    inherited_facts(&replaced.facts_at_start(), frame.stored.facts.as_ref());
            }
            history.unbind_thinking();
            history.set_frame(frame);
            if stored.is_some() {
                FrameFit::Rebuilt
            } else {
                FrameFit::Built
            }
        }
    }
}

/// A frame built but not installed yet, so a compaction can measure its
/// result against the prompt it will really go out under, then install it in
/// the same step that installs the transcript.
pub(crate) struct NewFrame {
    pub stored: StoredFrame,
    pub live: LiveFrame,
}

impl NewFrame {
    /// The same text states the same facts, whatever is true by now. A fork
    /// always reuses the text of its origin, so without this its new frame
    /// would claim today's facts and no update would correct the old ones.
    pub(crate) fn keep_stated_facts(&mut self, replaced: &StoredFrame) {
        if self.stored.prefix() == replaced.prefix() {
            self.stored.facts.clone_from(&replaced.facts);
        }
    }
}

/// What [`fit_frame`] builds when it replaces a frame, without touching
/// history. It inherits no facts, because the transcript it goes with was
/// rewritten.
pub(crate) fn new_frame(context: RunContext, mcp: Option<&McpSession>, model: &Model) -> NewFrame {
    let fingerprint = fingerprint(&context, mcp, model);
    build_frame(context, fingerprint, mcp, model)
}

fn build_frame(
    context: RunContext,
    fingerprint: String,
    mcp: Option<&McpSession>,
    model: &Model,
) -> NewFrame {
    let live = LiveFrame::build(context.tools, mcp, model);
    let stored = StoredFrame::new(
        context.system,
        fingerprint,
        context.facts,
        live.mcp_tools().to_vec(),
    );
    NewFrame { stored, live }
}

/// What the old frame stated at its start that `facts` states otherwise. Instructions and hints
/// stay out: the new prompt states them in full, nothing in the transcript
/// points back at them, and they are large. Plan mode is in no prompt, so
/// updates carry it under any frame.
fn inherited_facts(start: &LiveFacts, facts: Option<&PromptFacts>) -> FactsUpdate {
    let (Some(held), Some(stated)) = (&start.prompt, facts) else {
        return FactsUpdate::default();
    };
    let differs = |held: &String, stated: &String| (held != stated).then(|| held.clone());
    FactsUpdate {
        date: differs(&held.date, &stated.date),
        model: differs(&held.model, &stated.model),
        cwd: differs(&held.cwd, &stated.cwd),
        ..FactsUpdate::default()
    }
}

fn wrap_update(parts: &[String]) -> String {
    format!("{UPDATE_OPEN}{}{UPDATE_CLOSE}", parts.join("\n\n"))
}

fn plan_text(plan_path: &Path, prompts: &ResolvedPrompts) -> String {
    let vars = Vars::new().set("{plan_path}", plan_path.display().to_string());
    prompts.render(PromptId::Plan, &vars, "").trim().to_owned()
}

/// The update entering plan mode sends, exactly as the model reads it.
pub fn plan_mode_update(plan_path: &Path, prompts: &ResolvedPrompts) -> String {
    wrap_update(&[plan_text(plan_path, prompts)])
}

/// The update that brings the model from `told` to `now`, if anything
/// changed. It says only what changed, and stores only that.
pub(crate) fn context_update(
    told: &LiveFacts,
    now: &LiveFacts,
    prompts: &ResolvedPrompts,
) -> Option<Message> {
    let update = told.changes_to(now);
    if update.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(date) = &update.date {
        parts.push(format!("Date is now {date}."));
    }
    if let Some(model) = &update.model {
        parts.push(format!("You are now running as {model}."));
    }
    if let Some(cwd) = &update.cwd {
        parts.push(format!("Working directory is now {cwd}."));
    }
    if let Some(instructions) = &update.instructions {
        parts.push(if instructions.trim().is_empty() {
            INSTRUCTIONS_GONE.to_owned()
        } else {
            format!("Project instructions now read:{instructions}")
        });
    }
    match &update.plan {
        Some(PlanChange::Entered(path)) => parts.push(plan_text(path, prompts)),
        Some(PlanChange::Ended) => parts.push(PLAN_ENDED.to_owned()),
        None => {}
    }
    for (key, content) in &update.hints {
        parts.push(match content {
            Some(content) => format!("Updated `{key}`:\n{}", content.trim()),
            None => format!("`{key}` no longer applies."),
        });
    }
    Some(Message::context_update(wrap_update(&parts), update))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use maki_providers::test_support::isolated_home;
    use maki_providers::{ContentBlock, RequestOptions, Role};

    use super::super::history::SharedMessages;
    use super::*;
    use crate::AgentConfig;
    use crate::mcp::test_support::stub_session;
    use arc_swap::ArcSwap;
    use serde_json::json;
    use test_case::test_case;

    const DATE: &str = "2026-10-02";
    const NEXT_DATE: &str = "2026-10-03";
    const HINT_KEY: &str = "memory/after_instructions";
    const NATIVE_MODEL: &str = "anthropic/claude-opus-5";
    const OTHER_NATIVE_MODEL: &str = "anthropic/claude-sonnet-5";
    const CLIENT_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
    const INSTRUCTIONS: &str = "\n\nProject instructions:\nbe nice";
    const APPEND: &str = "You review the auth module only.";
    const APPENDED: &str = "\nYou review the auth module only.";
    const OTHER_APPEND: &str = "You review the billing module only.";
    const REPLACE: &str = "You are a reviewer.";
    const OUTPUT_BUDGET: u32 = 32_000;
    const REPLY: &str = "done";
    const SIGNATURE: &str = "sig";

    fn facts() -> LiveFacts {
        LiveFacts {
            plan: None,
            prompt: Some(PromptFacts {
                date: DATE.into(),
                cwd: "/repo".into(),
                model: "anthropic/claude-opus-5-5".into(),
                instructions: "\n\nProject instructions:\nbe nice".into(),
                hints: BTreeMap::from([(HINT_KEY.into(), "tags: a, b".into())]),
            }),
        }
    }

    fn prompt(f: &mut LiveFacts) -> &mut PromptFacts {
        f.prompt.as_mut().unwrap()
    }

    #[test]
    fn unchanged_facts_tell_nothing() {
        assert!(context_update(&facts(), &facts(), &ResolvedPrompts::default()).is_none());
    }

    #[test_case(|f: &mut LiveFacts| prompt(f).date = NEXT_DATE.into(), NEXT_DATE ; "date")]
    #[test_case(|f: &mut LiveFacts| prompt(f).model = "openai/gpt-6".into(), "openai/gpt-6" ; "model")]
    #[test_case(|f: &mut LiveFacts| prompt(f).cwd = "/other".into(), "/other" ; "cwd")]
    #[test_case(|f: &mut LiveFacts| f.plan = Some(PathBuf::from("/plans/p.md")), "/plans/p.md" ; "plan_on")]
    #[test_case(|f: &mut LiveFacts| { prompt(f).hints.insert(HINT_KEY.into(), "tags: c".into()); }, "tags: c" ; "hint_changed")]
    #[test_case(|f: &mut LiveFacts| prompt(f).hints.clear(), HINT_KEY ; "hint_removed")]
    #[test_case(|f: &mut LiveFacts| prompt(f).instructions.clear(), INSTRUCTIONS_GONE ; "instructions_gone")]
    fn changed_fact_is_told(change: fn(&mut LiveFacts), says: &str) {
        let mut now = facts();
        change(&mut now);
        let update = context_update(&facts(), &now, &ResolvedPrompts::default()).unwrap();
        let mut heard = facts();
        heard.apply(update.facts_update().unwrap());
        assert_eq!(heard, now);
        assert!(update.first_text_content().unwrap().contains(says));
    }

    fn model(spec: &str) -> Model {
        Model::from_spec(spec).unwrap()
    }

    fn context(tools: &str, authored: &str) -> RunContext {
        RunContext::fixed(
            authored.into(),
            RequestTools::assembled(
                json!([{ "name": tools }]),
                &AgentConfig::default(),
                &model(NATIVE_MODEL),
            ),
        )
    }

    /// A side request sends the published array to share the session's cache,
    /// so it must match the next request's wire after every frame change.
    #[test]
    fn published_tools_are_the_live_wire() {
        let native = model(NATIVE_MODEL);
        let mirror: SharedMessages =
            Arc::new(ArcSwap::from_pointee(HistorySnapshot::new(Vec::new())));
        let mut history = History::new(Vec::new()).with_mirror(Arc::clone(&mirror));
        assert!(mirror.load().tools.is_none());
        let in_sync = |history: &History, spec: &str| {
            let (_, wire) = history.request_prefix().unwrap();
            let published = mirror.load();
            let published = published.tools.as_ref().unwrap();
            assert_eq!((published.model.as_str(), &*published.wire), (spec, wire));
        };

        fit_frame(
            &mut history,
            context("a", ""),
            Some(&stub_session(&[])),
            &native,
        );
        in_sync(&history, NATIVE_MODEL);

        let late = stub_session(&[("stub.alpha", "late tool")]);
        let before = mirror.load().tools.clone().unwrap().wire;
        history.append_late_tools(&late, ToolDeferral::for_model(&native));
        assert_ne!(*before, *history.request_prefix().unwrap().1);
        in_sync(&history, NATIVE_MODEL);

        let switched = model(OTHER_NATIVE_MODEL);
        assert_eq!(
            fit_frame(&mut history, context("a", ""), Some(&late), &switched),
            FrameFit::Kept
        );
        in_sync(&history, OTHER_NATIVE_MODEL);

        history.restart(Vec::new(), new_frame(context("b", ""), None, &native), 0);
        in_sync(&history, NATIVE_MODEL);
    }

    fn thinking_reply() -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: REPLY.into(),
                    signature: Some(SIGNATURE.into()),
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text { text: REPLY.into() },
            ]
            .into(),
            ..Default::default()
        }
    }

    fn late_tools(history: &mut History) -> &'static str {
        let late = stub_session(&[("stub.alpha", "late tool")]);
        history.append_late_tools(&late, ToolDeferral::for_model(&model(NATIVE_MODEL)));
        NATIVE_MODEL
    }

    fn model_switch(history: &mut History) -> &'static str {
        let switched = model(OTHER_NATIVE_MODEL);
        let fit = fit_frame(
            history,
            context("a", ""),
            Some(&stub_session(&[])),
            &switched,
        );
        assert_eq!(fit, FrameFit::Kept);
        OTHER_NATIVE_MODEL
    }

    fn restart(history: &mut History) -> &'static str {
        let messages = history.as_slice().to_vec();
        let frame = new_frame(context("a", ""), None, &model(NATIVE_MODEL));
        history.restart(messages, frame, 0);
        NATIVE_MODEL
    }

    /// What was sent is checked where it is read, against the frame, wire,
    /// model and epoch it went out with, so no edit has to forget it.
    #[test_case(|_: &mut History| NATIVE_MODEL, true ; "untouched")]
    #[test_case(|h: &mut History| { h.push(Message::user(REPLY.into())); NATIVE_MODEL }, true ; "appended")]
    #[test_case(late_tools, false ; "late_tools")]
    #[test_case(model_switch, false ; "model_switch")]
    #[test_case(|h: &mut History| { h.strip_thinking(); NATIVE_MODEL }, false ; "strip_thinking")]
    #[test_case(|h: &mut History| { h.truncate(1); NATIVE_MODEL }, false ; "truncate")]
    #[test_case(restart, false ; "restart")]
    fn sent_prefix_needs_no_reset(change: fn(&mut History) -> &'static str, still_sent: bool) {
        let native = model(NATIVE_MODEL);
        let mut history = History::new(Vec::new());
        fit_frame(
            &mut history,
            context("a", ""),
            Some(&stub_session(&[])),
            &native,
        );
        history.push(Message::user(REPLY.into()));
        history.push(thinking_reply());
        history.note_sent(RequestOptions::default(), OUTPUT_BUDGET, Instant::now());

        let now = change(&mut history);

        assert_eq!(history.sent_prefix(&model(now)).is_some(), still_sent);
    }

    /// A fork sends exactly what its origin sends next, and its own
    /// fingerprint keeps that frame, with or without MCP of its own.
    #[test_case(|_: &mut History| NATIVE_MODEL ; "untouched")]
    #[test_case(late_tools ; "late_mcp_server")]
    #[test_case(restart ; "compacted")]
    fn a_fork_keeps_the_prefix_of_its_origin(change: fn(&mut History) -> &'static str) {
        let native = model(NATIVE_MODEL);
        let mirror: SharedMessages =
            Arc::new(ArcSwap::from_pointee(HistorySnapshot::new(Vec::new())));
        let mut origin = History::new(Vec::new()).with_mirror(Arc::clone(&mirror));
        fit_frame(
            &mut origin,
            context("a", ""),
            Some(&stub_session(&[("stub.early", "early tool")])),
            &native,
        );
        origin.push(Message::user(REPLY.into()));
        origin.push(thinking_reply());
        change(&mut origin);

        let snapshot = mirror.load_full();
        let frame = snapshot.frame.as_ref().unwrap();
        let wire = &snapshot.tools.as_ref().unwrap().wire;
        let base = base_tools(wire, frame);
        assert_eq!(base, *context("a", "").tools.definitions());
        let forked = RunContext::forked(
            &snapshot,
            RequestTools::with_callable(base, Vec::new()),
            &native,
        );
        for mcp in [None, Some(stub_session(&[]))] {
            let mut fork = History::new(snapshot.messages.to_vec()).with_live_frame(
                frame,
                Arc::clone(wire),
                &forked,
                mcp.as_ref(),
                &native,
            );
            let fit = fit_frame(&mut fork, forked.clone(), mcp.as_ref(), &native);
            assert_eq!(fit, FrameFit::Kept);
            assert_eq!(fork.request_prefix(), origin.request_prefix());
            assert_eq!(fork.as_slice(), origin.as_slice());
        }
    }

    /// A compaction drops the updates that corrected the origin's prompt, so
    /// the model is back to what that text says until the next update.
    #[test_case("a", FrameFit::Kept ; "tools_of_its_origin")]
    #[test_case("b", FrameFit::Rebuilt ; "tools_of_its_own")]
    fn a_compacted_fork_holds_what_its_old_prompt_states(tools: &str, fit: FrameFit) {
        let native = model(NATIVE_MODEL);
        let stated = facts();
        let mut origin = History::new(vec![Message::user(REPLY.into())]);
        let started = RunContext {
            facts: stated.prompt.clone(),
            ..context("a", REPLACE)
        };
        fit_frame(&mut origin, started, None, &native);
        let mut moved = stated.clone();
        prompt(&mut moved).cwd = "/worktree".into();
        prompt(&mut moved).instructions.clear();
        origin.push(context_update(&stated, &moved, &ResolvedPrompts::default()).unwrap());

        let forked = RunContext::forked(origin.snapshot(), context(tools, "").tools, &native);
        let mut fork = History::new(origin.as_slice().to_vec()).with_frame(origin.frame().cloned());
        assert_eq!(fit_frame(&mut fork, forked.clone(), None, &native), fit);
        assert_eq!(fork.told().unwrap(), moved);

        fork.restart(Vec::new(), new_frame(forked, None, &native), 0);
        assert_eq!(fork.told().unwrap(), stated);
    }

    #[test]
    fn fingerprint_tracks_tools_authored_text_and_deferral() {
        let _home = isolated_home();
        let native = model(NATIVE_MODEL);
        let base = fingerprint(&context("a", ""), None, &native);
        assert_eq!(base, fingerprint(&context("a", ""), None, &native));
        assert_ne!(base, fingerprint(&context("b", ""), None, &native));
        assert_ne!(
            base,
            fingerprint(&context("a", "custom prompt"), None, &native)
        );
        let mcp = stub_session(&[]);
        assert_ne!(
            fingerprint(&context("a", ""), Some(&mcp), &native),
            fingerprint(&context("a", ""), Some(&mcp), &model(CLIENT_MODEL)),
            "a model without tool search shapes the MCP entries another way"
        );
    }

    fn host_context(host: &HostPrompt) -> RunContext {
        host.context(
            &Vars::new(),
            INSTRUCTIONS,
            &ResolvedPrompts::default(),
            &model(NATIVE_MODEL),
            RequestTools::default(),
        )
    }

    #[test_case(None, Some(APPEND), None, APPENDED ; "append_follows_rendered")]
    #[test_case(Some(REPLACE), None, Some(REPLACE), "" ; "replace")]
    #[test_case(Some(REPLACE), Some(APPEND), Some(REPLACE), APPENDED ; "replace_then_append")]
    #[test_case(Some(""), Some(""), None, "" ; "empty_is_unset")]
    fn host_prompt_composes_system(
        replace: Option<&str>,
        append: Option<&str>,
        base: Option<&str>,
        tail: &str,
    ) {
        let context = host_context(&HostPrompt::new(replace, append));
        let rendered = host_context(&HostPrompt::default());
        let base = base.unwrap_or(&rendered.system);
        assert_eq!(context.system, format!("{base}{tail}"));
    }

    /// The text is not stored with the session, so a resume with other text
    /// has to miss the stored frame and get an announced new one.
    #[test_case(Some(APPEND), true ; "same_text")]
    #[test_case(Some(OTHER_APPEND), false ; "other_text")]
    #[test_case(None, false ; "no_text")]
    fn host_prompt_shapes_fingerprint(append: Option<&str>, same: bool) {
        let native = model(NATIVE_MODEL);
        let started = fingerprint(
            &host_context(&HostPrompt::new(None, Some(APPEND))),
            None,
            &native,
        );
        let resumed = fingerprint(&host_context(&HostPrompt::new(None, append)), None, &native);
        assert_eq!(started == resumed, same);
    }
}
