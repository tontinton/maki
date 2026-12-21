use maki_agent::mcp::McpSnapshotReader;
use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Result as LuaResult, Table};

pub struct McpSnapshotSlot(pub McpSnapshotReader);

/// Lists skills published by connected MCP servers.
///
/// @return (table) Array of `{ server, name, description, uri, dynamic }`.
/// @example
/// local skills = maki.mcp.list_skills()
#[lua_fn]
fn list_skills(lua: &Lua) -> LuaResult<Table> {
    let out = lua.create_table()?;
    let Some(slot) = lua.app_data_ref::<McpSnapshotSlot>() else {
        return Ok(out);
    };
    let snap = slot.0.load();
    for (i, skill) in snap.skills.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("server", skill.server.as_str())?;
        entry.set("name", skill.name.as_str())?;
        entry.set("description", skill.description.as_str())?;
        entry.set("uri", skill.uri.as_str())?;
        entry.set("dynamic", skill.dynamic)?;
        out.raw_set(i + 1, entry)?;
    }
    Ok(out)
}

lua_table! {
    /// Inspect connected MCP servers and published skills.
    "maki.mcp" => pub(crate) fn create_mcp_table(), DOCS [
        list_skills,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use maki_agent::mcp::{McpSkillInfo, McpSnapshot};

    #[test]
    fn list_skills_empty_without_slot() {
        let lua = Lua::new();
        let mcp = create_mcp_table(&lua).unwrap();
        let f: mlua::Function = mcp.get("list_skills").unwrap();
        let result: Table = f.call(()).unwrap();
        assert_eq!(result.raw_len(), 0);
    }

    #[test]
    fn list_skills_returns_snapshot_entries() {
        let lua = Lua::new();
        let reader = McpSnapshotReader::from_snapshot(McpSnapshot {
            skills: vec![
                McpSkillInfo {
                    server: "mcphub".into(),
                    name: "review".into(),
                    description: "Review a branch".into(),
                    uri: "skill://mcphub/review/SKILL.md".into(),
                    files: vec![],
                    dynamic: false,
                },
                McpSkillInfo {
                    server: "other".into(),
                    name: "deploy".into(),
                    description: "Deploy service".into(),
                    uri: "skill://other/deploy/SKILL.md".into(),
                    files: vec![],
                    dynamic: true,
                },
            ],
            ..Default::default()
        });
        lua.set_app_data(McpSnapshotSlot(reader));

        let mcp = create_mcp_table(&lua).unwrap();
        let f: mlua::Function = mcp.get("list_skills").unwrap();
        let result: Table = f.call(()).unwrap();
        assert_eq!(result.raw_len(), 2);

        let first: Table = result.get(1).unwrap();
        assert_eq!(first.get::<String>("server").unwrap(), "mcphub");
        assert_eq!(first.get::<String>("name").unwrap(), "review");
        assert_eq!(
            first.get::<String>("description").unwrap(),
            "Review a branch"
        );
        assert_eq!(
            first.get::<String>("uri").unwrap(),
            "skill://mcphub/review/SKILL.md"
        );
        assert!(!first.get::<bool>("dynamic").unwrap());

        let second: Table = result.get(2).unwrap();
        assert_eq!(second.get::<String>("server").unwrap(), "other");
        assert_eq!(second.get::<String>("name").unwrap(), "deploy");
        assert!(second.get::<bool>("dynamic").unwrap());
    }
}
