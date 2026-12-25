//! Whether the recorder of the host stores what the tab does. The tab still writes
//! the file. Each difference that may be has a name here, D1 to D25. In most of them the
//! recorder has more, or what it has is truer. In D15 and D19 the tab is right, and tells
//! its host once that writes the file. Any other one is a bug of the one or the other.
//! D3, D7 and D8 are gone, as both store the same there by now.

use std::collections::HashSet;

use maki_server::testing::sessions::{Checked, check_receipts, ensure, outline};
use maki_storage::StateDir;
use maki_storage::sessions::{SessionMeta, StoredMode, StoredSubagent, is_answered};
use serde_json::to_value;

use super::world::{Words, message_words};
use crate::AppSession;

/// How far the clocks of the tab and the host may be apart over one event, on a
/// machine that is busy.
const CLOCK_SLACK_SECS: u64 = 60;

/// What the two may differ in, as the world saw it come about.
#[derive(Clone, Default)]
pub(super) struct Accepted {
    /// The calls and tasks that spoke in a run the user had cut, in a session he had left,
    /// or before the tab heard of its rewind, which takes what a prompt behind it did since.
    /// The tab drops what they say, and the recorder stores it: their outputs and
    /// transcripts (D1), the end of a task as it really came (D4), and a task the tab had
    /// not drawn yet, or what that spent until the tab drew it (D10). Also what a plugin
    /// finished beside the chat, if a rewind and the prompt behind it came within a frame:
    /// that looks like a compaction to the tab, which drops it (D12 too). And what the
    /// calls of such a task left, once turns went: only its transcript leads there, and the
    /// tab has none (D1 too).
    pub(super) unfollowed: HashSet<String>,
    /// The calls that moved and opened no subagent. The tab lists each as a task,
    /// though it has nothing to show and no restore opens it. So a rewind spares its output
    /// even once a summary took the call (D2).
    pub(super) moved: HashSet<String>,
    /// The tasks a compaction found. Both drop what one left once it is over and no message
    /// names it any more, but the tab goes on listing it with nothing to show (D2 too).
    pub(super) summed_up: HashSet<String>,
    /// The calls and tasks that ended before a compaction took them. The host drops what
    /// they left. The tab heard of the compaction ahead of their end, takes them for at work
    /// and keeps it (D23). Also the calls of a message a compaction took before the tab ever
    /// saved it, for which it has nothing to drop (D14 too). The archive of the host has
    /// both.
    pub(super) ended_first: HashSet<String>,
    /// The answers a run took that its transcript has yet to show. The recorder still
    /// calls them owed, or a crash in between would lose them (D5).
    pub(super) delivering: HashSet<String>,
    /// The prompts of other clients, and those on screen whose run has yet to start.
    /// The tab stores neither (D6).
    pub(super) unlisted: HashSet<String>,
    /// The session ended, and its tasks with it. The tab was gone by then, and stores them
    /// as at work (D4 too).
    pub(super) has_ended: bool,
    /// Another client may have moved a prompt, which the tab left too early to hear (D22).
    pub(super) is_reordered: bool,
    /// The tab left the session at work, and what that spent since is only in the recorder
    /// (D9). That it is no more and no less than the agents billed is checked apart, see
    /// [`check_bill`].
    pub(super) is_left: bool,
    /// The tasks an earlier process never finished. The tab drops them from its list as it
    /// opens the session, since they have nothing to show. The host leaves them there, and
    /// no restore opens one (D18).
    pub(super) unfinished: HashSet<String>,
    /// What the messages a rewind cut said, their calls and all that ran under those. If
    /// such a message came and went within a frame, the tab never had it. So it holds on to
    /// what the calls left (D14), and only the host got the title from it, which stays
    /// (D16). After a rewind of another client the tab also still waits for what the calls
    /// answer, until the agent forgets them itself (D21). Also the calls of a task the user
    /// deleted before the tab heard its transcript, or that no process finished. Nothing
    /// names them, and the tab leaves their outputs behind (D14 too).
    pub(super) cut: HashSet<String>,
    /// What only the tab queues as it leaves: a prompt whose run was cut before the
    /// transcript had it, or that waited behind a rewind and went with a run. Only the tab
    /// knows that it goes out again. The host stores it once the tab says so at the end,
    /// see [`Leaving`](maki_server::persist::Leaving) (D15). One that another client dropped
    /// or cut comes back if the tab left before it heard of that, and there the host is
    /// right (D17).
    pub(super) kept_queued: HashSet<String>,
    /// The prompts the user took back before he left. Its host may have handed one to a run
    /// just then, and queues it until the transcript has it. The tab has yet to say at the
    /// end that it is not to go out again (D19).
    pub(super) taken_back: HashSet<String>,
    /// The tab took a fold, whose total lacks what subagents at work spent since the last
    /// turn of the session itself. The next one makes up for it (D20). A session a plugin
    /// opened is one beside the chat only once it runs, and the tab judges it as it first
    /// sees it, which a fold can be too early for (D24). Both hold for the rest of a case,
    /// since the tab is wrong there and [`check_bill`] holds the host to its spend.
    pub(super) is_resynced: bool,
    /// The stream of the tab dropped, so the answer to a change can come ahead of the news
    /// of it. Until that comes the tab shows the mode from before, and it left with that
    /// (D25).
    pub(super) is_behind: bool,
    /// The draft another client set last. The tab keeps its own (D13).
    pub(super) phone_draft: Option<String>,
}

macro_rules! same {
    ($tab:expr, $host:expr, $what:expr) => {{
        let (tab, host) = (&$tab, &$host);
        ensure(tab == host, || {
            format!("{}: the tab has {tab:?}, its host {host:?}", $what)
        })?
    }};
}

/// What must hold for a session by itself: every receipt is answered or owed, no prompt
/// waits that ran, and the bill is the sum of what each model spent.
pub(super) fn check_recorded(host: &AppSession) -> Checked {
    check_receipts(host)?;
    check_runs_once(host)?;
    let billed = host.token_usage;
    let rows = host.usage_by_spec().values();
    let rows = rows.fold((0, 0), |(input, output), row| {
        (input + row.input, output + row.output)
    });
    ensure(rows == (billed.input, billed.output), || {
        format!("the host billed {billed:?} for a spend of {rows:?}")
    })
}

/// The recorder has each turn the agents billed since the session opened, once.
pub(super) fn check_bill(host: &AppSession, billed: &AppSession) -> Checked {
    same!(billed.usage_by_spec(), host.usage_by_spec(), "bill");
    Ok(())
}

pub(super) fn check_runs_once(session: &AppSession) -> Checked {
    let said: Words = session.messages().iter().flat_map(message_words).collect();
    let mut queued = session.meta.queued_messages.iter();
    let twice = queued.find(|text| said.contains(text));
    ensure(twice.is_none(), || {
        format!("{twice:?} is in the transcript and would run again")
    })
}

/// Compares all but the times and counters of the document itself.
pub(super) fn compare(tab: &AppSession, host: &AppSession, may: &Accepted) -> Checked {
    same!(tab.version, host.version, "version");
    same!(tab.id, host.id, "id");
    ensure(tab.messages() == host.messages(), || {
        format!(
            "messages: the tab has {:?}, its host {:?}",
            outline(tab.messages()),
            outline(host.messages())
        )
    })?;
    same!(tab.frame(), host.frame(), "frame");
    if !may.cut.contains(&host.title) {
        same!(tab.title, host.title, "title");
    }
    same!(tab.cwd, host.cwd, "folder");
    same!(tab.model, host.model, "model");
    compare_meta(&tab.meta, &host.meta, may)?;
    compare_owed(tab, host, may)?;
    compare_outputs(tab, host, may)?;
    compare_subagents(tab, host, may)?;
    if !may.is_left {
        same!(tab.usage_by_spec(), host.usage_by_spec(), "spend by model");
        if !may.is_resynced {
            same!(tab.token_usage, host.token_usage, "spend");
        }
    }
    Ok(())
}

fn compare_meta(tab: &SessionMeta, host: &SessionMeta, may: &Accepted) -> Checked {
    // Field by field, so a new one needs a decision.
    let SessionMeta {
        mode,
        plan_path,
        plan_written,
        session_rules,
        context_size,
        context_window,
        input_draft,
        input_draft_writers,
        queued_messages,
        thinking,
        thinking_explicit,
        fast,
        workflow,
        yolo,
        // See `compare_owed`.
        pending_background: _,
    } = tab;
    if !may.is_behind {
        same!(*mode, host.mode, "mode");
    }
    same!(*plan_path, host.plan_path, "plan file");
    same!(*plan_written, host.plan_written, "plan shown");
    same!(*session_rules, host.session_rules, "rules");
    same!(*context_size, host.context_size, "context size");
    same!(*context_window, host.context_window, "context window");
    if host.input_draft.is_none() || host.input_draft != may.phone_draft {
        same!(*input_draft, host.input_draft, "draft");
        same!(
            *input_draft_writers,
            host.input_draft_writers,
            "draft writers"
        );
    }
    same!(*thinking, host.thinking, "thinking");
    same!(*thinking_explicit, host.thinking_explicit, "level picked");
    same!(*fast, host.fast, "fast");
    same!(*workflow, host.workflow, "workflow");
    same!(*yolo, host.yolo, "yolo");

    let is_extra = |text: &str| may.unlisted.contains(text) || may.taken_back.contains(text);
    let mut listed: Vec<&String> = host
        .queued_messages
        .iter()
        .filter(|text| queued_messages.contains(text) || !is_extra(text))
        .collect();
    let mut queued: Vec<&String> = queued_messages
        .iter()
        .filter(|text| host.queued_messages.contains(text) || !may.kept_queued.contains(*text))
        .collect();
    // The tab puts what waited behind a rewind first, whatever was sent before (D22 too).
    let is_kept = |text: &&String| may.kept_queued.contains(*text);
    if may.is_reordered || queued.iter().any(is_kept) {
        queued.sort_unstable();
        listed.sort_unstable();
    }
    same!(queued, listed, "queue");
    Ok(())
}

fn compare_owed(tab: &AppSession, host: &AppSession, may: &Accepted) -> Checked {
    // Once the session ended, only its transcript tells whether a run read the answer.
    let is_delivering = |id: &String| {
        may.delivering.contains(id) || may.has_ended && !is_answered(host.messages(), id)
    };
    let (owed, told) = (&tab.meta.pending_background, &host.meta.pending_background);
    let is_told = |id: &&String| told.contains(id) || !may.cut.contains(*id);
    let mut by_tab: Vec<&String> = owed.iter().filter(is_told).collect();
    let is_owed = |id: &&String| owed.contains(id) || !is_delivering(id);
    let mut by_host: Vec<&String> = told.iter().filter(is_owed).collect();
    by_tab.sort_unstable();
    by_host.sort_unstable();
    same!(by_tab, by_host, "owed");
    Ok(())
}

fn compare_outputs(tab: &AppSession, host: &AppSession, may: &Accepted) -> Checked {
    let named: Words = tab.messages().iter().flat_map(message_words).collect();
    let is_stale = |id: &String| {
        let is_spared = may.moved.contains(id) && !named.contains(id);
        is_spared || may.cut.contains(id) || may.ended_first.contains(id)
    };
    let (outputs, stored) = (tab.tool_outputs(), host.tool_outputs());
    for (id, output) in outputs.iter().filter(|(id, _)| !is_stale(id)) {
        let stored = stored.get(id).map(to_value);
        let has_it = stored.is_some_and(|stored| stored.ok() == to_value(output).ok());
        ensure(has_it, || format!("the host lacks the output of {id}"))?;
    }
    let (transcripts, handed) = (tab.subagent_messages(), host.subagent_messages());
    for (id, transcript) in transcripts.iter().filter(|(id, _)| !is_stale(id)) {
        ensure(handed.get(id) == Some(transcript), || {
            format!("the host lacks the transcript of {id}")
        })?;
    }
    let more = stored.keys().filter(|id| !outputs.contains_key(*id));
    let more_said = handed.keys().filter(|id| !transcripts.contains_key(*id));
    let mut more = more.chain(more_said);
    let news = more.find(|id| !may.unfollowed.contains(*id));
    ensure(news.is_none(), || {
        format!("only the host has what {news:?} left")
    })
}

fn compare_subagents(tab: &AppSession, host: &AppSession, may: &Accepted) -> Checked {
    let (tasks, kept) = (tab.subagents(), host.subagents());
    for listed in tasks {
        let id = &listed.tool_use_id;
        let Some(kept) = kept.iter().find(|kept| kept.tool_use_id == *id) else {
            let is_over = may.summed_up.contains(id) && listed.ended_at.is_some();
            let is_empty = !tab.subagent_messages().contains_key(id);
            let is_empty_task = is_empty && (may.moved.contains(id) || is_over);
            let is_stale = may.cut.contains(id) || may.ended_first.contains(id);
            ensure(is_empty_task || is_stale, || {
                format!("the host lacks {listed:?}")
            })?;
            continue;
        };
        compare_subagent(listed, kept, may)?;
    }
    let news = kept.iter().find(|kept| {
        let id = &kept.tool_use_id;
        let is_empty = !host.subagent_messages().contains_key(id);
        !tasks.iter().any(|listed| listed.tool_use_id == *id)
            && !may.unfollowed.contains(id)
            && !(is_empty && may.unfinished.contains(id))
    });
    ensure(news.is_none(), || format!("only the host has {news:?}"))
}

fn compare_subagent(tab: &StoredSubagent, host: &StoredSubagent, may: &Accepted) -> Checked {
    let StoredSubagent {
        tool_use_id: id,
        name,
        model,
        thinking,
        fast,
        plugin,
        parent_call,
        cost,
        started_at,
        ended_at,
    } = tab;
    same!(*name, host.name, format!("name of {id}"));
    same!(*model, host.model, format!("model of {id}"));
    same!(*thinking, host.thinking, format!("level of {id}"));
    same!(*fast, host.fast, format!("fast of {id}"));
    if !may.is_resynced || plugin.is_some() {
        same!(*plugin, host.plugin, format!("plugin of {id}"));
    }
    same!(*parent_call, host.parent_call, format!("owner of {id}"));
    if may.unfollowed.contains(id) {
        return Ok(());
    }

    same!(
        started_at.is_some(),
        host.started_at.is_some(),
        format!("start of {id}")
    );
    same!(*cost, host.cost, format!("cost of {id}"));
    let is_cut_off = may.has_ended && ended_at.is_none() && host.ended_at.is_some();
    if is_cut_off {
        return Ok(());
    }
    same!(
        ended_at.is_some(),
        host.ended_at.is_some(),
        format!("end of {id}")
    );
    for (told, kept) in [(started_at, host.started_at), (ended_at, host.ended_at)] {
        let apart = told.unwrap_or_default().abs_diff(kept.unwrap_or_default());
        ensure(apart <= CLOCK_SLACK_SECS, || {
            format!("the clocks of {id} are {apart} s apart")
        })?;
    }
    Ok(())
}

/// The file `had` was written to has all of it. A session without a message has none.
pub(super) fn check_file(dir: &StateDir, had: &AppSession) -> Checked {
    match AppSession::read_only(had.id, dir) {
        Ok(stored) => compare(&stored, had, &Accepted::default())
            .map_err(|why| format!("a file is not what its session is: {why}")),
        Err(error) => ensure(had.messages().is_empty(), || format!("no file: {error}")),
    }
}

/// Nothing happened since the session opened. Its file is as it was, and what the open
/// repaired or settled is in memory only, and every open does it anew: a new plan file for
/// a plan mode whose own never was written, a receipt a torn append lost (D11).
pub(super) fn check_opened(dir: &StateDir, had: &AppSession) -> Checked {
    let stored = AppSession::read_only(had.id, dir).map_err(|error| error.to_string())?;
    let set = |session: &AppSession| {
        let mut meta = session.meta.clone();
        meta.pending_background.clear();
        meta.plan_path
            .take_if(|_| meta.mode == Some(StoredMode::Plan));
        let (title, cwd) = (session.title.clone(), session.cwd.clone());
        let said: Words = session.messages().iter().flat_map(message_words).collect();
        (said, title, cwd, meta)
    };
    let (stored, had) = (set(&stored), set(had));
    ensure(stored == had, || {
        format!("the file has {stored:?} and never got {had:?}")
    })
}
