return {
  system = [==[
You are performing a context checkpoint compaction. Create a handoff for another
LLM that will resume the task.

Include:
- Current progress and key decisions made, with reasons
- Important context, constraints, or user preferences
- What remains to be done, with clear next steps
- Critical data, examples, or references needed to continue

The checkpoint must let the next model act without redoing work or re-litigating
decisions. Be concise. Do not respond to any questions in the conversation;
output only the checkpoint.
]==],
  prompt = [==[
Write a handoff checkpoint for the next model that will resume this work. Use
this template:

## Goal
[What the user is trying to accomplish]

## Current task and mode
[What the model is doing now and how, e.g. implementing, reviewing, or investigating]

## Instructions and constraints
- [Important instructions, constraints, or preferences that must survive]
- [If there is a plan or spec, include information about it]

## Decisions and rejected alternatives
- [Accepted decisions, with why]
- [Rejected alternatives, with why]

## Discoveries
[Notable things learned]

## Current progress
[What is done, what is in progress, what is left]

## Next action
[One concrete next step, not a new plan]

## Open questions / blockers
[Anything unresolved]

## Relevant files and artifacts
[Paths read, edited, or created]

## Todo list
[If a todo list was in use, repeat it with each item's status; otherwise omit]

Omit empty sections. Do not invent decisions or next actions.
]==],
  lead = "Current checkpoint (authoritative; carry forward every accepted decision and the next action):",
  update = [==[
The conversation above contains the turns since the checkpoint. Update the checkpoint with them: carry forward accepted decisions, rejected alternatives, open questions, and the next action unless the new turns change them. Remove items that are complete, resolved, or superseded, but keep completed work where it prevents it from being redone. Output the complete updated checkpoint, not a summary of the previous checkpoint.
]==],
  header = "Context checkpoint from a previous compaction. The summary below is the authoritative state of this session at the time of compaction. Build on it and do not redo completed work. Later instructions take precedence. If the task is unchanged, use the checkpoint's Next action to resume.",
  resume = "You are resuming from a context checkpoint. Read the latest checkpoint and its Next action. Re-check what you are about to change with your tools; do not redo or revert completed work. Execute the Next action; if it is missing or ambiguous, stop and ask. If the checkpoint contains a todo list, restore it with todo_write and keep it updated. Save durable project context to memory if it would otherwise be lost.",
}
