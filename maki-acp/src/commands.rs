//! Slash commands over ACP. Clients only offer what the agent advertised, and
//! send a pick back as plain prompt text.

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, SessionUpdate,
    UnstructuredCommandInput,
};
use maki_protocol::CommandInfo;

/// The full list, since each update replaces whatever the client had. Those of
/// plugins open windows, which no editor draws.
pub fn available_commands(commands: Vec<CommandInfo>) -> SessionUpdate {
    let available = commands
        .into_iter()
        .filter(|command| !command.plugin)
        .map(|command| {
            let input = command.hint.map(|hint| {
                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(hint))
            });
            AvailableCommand::new(command.name, command.description).input(input)
        })
        .collect();
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(available))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTED: &str = "compact";
    const OF_A_PLUGIN: &str = "memory";
    const NO_LIST: &str = "the commands go out as their list";

    #[test]
    fn commands_of_plugins_are_not_advertised() {
        let command = |name: &str, plugin| CommandInfo {
            name: name.into(),
            plugin,
            ..CommandInfo::default()
        };
        let update = available_commands(vec![command(HOSTED, false), command(OF_A_PLUGIN, true)]);
        let SessionUpdate::AvailableCommandsUpdate(update) = update else {
            panic!("{NO_LIST}");
        };
        let listed = update.available_commands.iter();
        let names: Vec<&str> = listed.map(|command| command.name.as_str()).collect();
        assert_eq!(names, [HOSTED]);
    }
}
