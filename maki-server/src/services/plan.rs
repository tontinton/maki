use maki_agent::AgentMode;
use maki_storage::StateDir;
use maki_storage::plans::new_plan_path;

/// Plan mode on a fresh plan file. `None` when the state dir cannot give one.
pub fn plan_mode() -> Option<AgentMode> {
    let storage = StateDir::resolve().ok()?;
    let plan_path = new_plan_path(&storage).ok()?;
    Some(AgentMode::Plan(plan_path))
}
