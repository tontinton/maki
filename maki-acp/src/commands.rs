//! Slash commands over ACP. Clients only offer what the agent advertised, and
//! send a pick back as plain prompt text.

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, SessionUpdate,
    UnstructuredCommandInput,
};
use maki_protocol::CommandInfo;

/// The full list, since each update replaces whatever the client had.
pub fn available_commands(commands: Vec<CommandInfo>) -> SessionUpdate {
    let available = commands
        .into_iter()
        .map(|command| {
            let input = command.hint.map(|hint| {
                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(hint))
            });
            AvailableCommand::new(command.name, command.description).input(input)
        })
        .collect();
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(available))
}
