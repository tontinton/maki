use std::collections::{HashMap, HashSet};
use std::iter;
use std::path::Path;

use maki_agent::mcp::config::{RawHttpFields, RawStdioFields, RawTransport};
use maki_agent::mcp::{self, McpHandle};
use maki_config::{MAX_SERVER_NAME_LEN, ProjectConfig};
use maki_protocol::{ApiError, McpServerConfig, NameValue, RejectCode};
use serde_json::Value;
use tracing::warn;

const MCP_CONFIG_ERROR: &str = "MCP config error";
const NAME_FIELD: &str = "name";
const TRANSPORT_FIELD: &str = "type";
const UNSPOKEN_TRANSPORT: &str = "maki speaks only stdio and http to MCP server";
const NAME_TAKEN: &str = "another MCP server of the session is named";

/// When [`start`] returns, and who hears of a broken config.
#[derive(Debug, Clone, Copy)]
pub enum McpStartup {
    /// As soon as the config is read: the first prompt waits for the tools.
    Background,
    /// Once every server is ready, so the tools a session advertises at open
    /// name theirs too (the SDK's `init` message lists them). Config errors
    /// go to stderr as well, the one place a headless run shows them.
    Ready,
}

/// MCP is per session: the frontend picks the cwd and may bring its own
/// servers, named as its client likes.
pub async fn start(
    cwd: &Path,
    servers: &[McpServerConfig],
    project_config: ProjectConfig,
    startup: McpStartup,
) -> Option<McpHandle> {
    let (handle, errors) = mcp::start_with_extra(cwd, project_config, injected(servers)).await;
    if !errors.is_empty() {
        warn!(%errors, "MCP config errors");
        if matches!(startup, McpStartup::Ready) {
            eprintln!("{MCP_CONFIG_ERROR}: {errors}");
        }
    }
    if let (McpStartup::Ready, Some(handle)) = (startup, &handle) {
        handle.ready().await;
    }
    handle
}

/// Refuses the servers a client brings that maki would not run as asked:
/// one of a transport it cannot speak, or one whose `mcp.toml` name another
/// of them has. A client is told at open instead of finding a tool missing.
pub fn check(servers: &[McpServerConfig]) -> Result<(), ApiError> {
    let mut names = HashSet::new();
    for server in servers {
        let (name, _) = transport(server).map_err(invalid)?;
        if !names.insert(name) {
            return Err(invalid(format!("{NAME_TAKEN} {}", configured_name(server))));
        }
    }
    Ok(())
}

/// The servers a client brings, under the names it gave them, made valid
/// `mcp.toml` names. The host refused any other at open (see [`check`]),
/// so one that gets here anyway is dropped like a broken `mcp.toml` entry.
fn injected(servers: &[McpServerConfig]) -> Vec<(String, RawTransport)> {
    servers
        .iter()
        .filter_map(|server| {
            transport(server)
                .inspect_err(|refused| warn!(%refused, "ignoring injected MCP server"))
                .ok()
        })
        .collect()
}

/// The server's `mcp.toml` name and transport, or why maki cannot run it.
fn transport(server: &McpServerConfig) -> Result<(String, RawTransport), String> {
    match server {
        McpServerConfig::Http { name, url, headers } => Ok((
            server_name(name),
            RawTransport::Http(RawHttpFields {
                url: url.clone(),
                headers: pairs(headers),
                oauth: None,
                ca_file: None,
            }),
        )),
        McpServerConfig::Stdio {
            name,
            command,
            args,
            env,
        } => Ok((
            server_name(name),
            RawTransport::Stdio(RawStdioFields {
                command: iter::once(command.to_string_lossy().into_owned())
                    .chain(args.iter().cloned())
                    .collect(),
                environment: pairs(env),
            }),
        )),
        McpServerConfig::Sse { .. } | McpServerConfig::Unknown(_) => {
            Err(format!("{UNSPOKEN_TRANSPORT} {}", configured_name(server)))
        }
    }
}

/// The name as the client gave it, with the transport of one this build
/// cannot read, so a refusal names the server the client knows.
fn configured_name(server: &McpServerConfig) -> String {
    match server {
        McpServerConfig::Http { name, .. }
        | McpServerConfig::Stdio { name, .. }
        | McpServerConfig::Sse { name, .. } => name.clone(),
        McpServerConfig::Unknown(raw) => {
            let field = |key| raw.get(key).and_then(Value::as_str).unwrap_or_default();
            format!("{} ({})", field(NAME_FIELD), field(TRANSPORT_FIELD))
        }
    }
}

fn invalid(message: String) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message,
    }
}

fn pairs(values: &[NameValue]) -> HashMap<String, String> {
    values
        .iter()
        .map(|pair| (pair.name.clone(), pair.value.clone()))
        .collect()
}

/// Clients name their servers freely, maki names them like `mcp.toml` does.
fn server_name(name: &str) -> String {
    name.chars()
        .take(MAX_SERVER_NAME_LEN)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const NAME: &str = "local";
    const COMMAND: &str = "/usr/bin/server";
    const ARG: &str = "--stdio";
    const URL: &str = "https://mcp.example.com";
    const DOTTED: &str = "kan.dev";
    const DASHED: &str = "kan-dev";

    #[test_case("kan.dev/mcp", "kan-dev-mcp" ; "punctuation_becomes_dashes")]
    #[test_case("local", "local" ; "valid_name_kept")]
    fn injected_names_follow_mcp_toml(name: &str, expected: &str) {
        assert_eq!(server_name(name), expected);
    }

    fn stdio(name: &str) -> McpServerConfig {
        McpServerConfig::Stdio {
            name: name.into(),
            command: COMMAND.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    fn http(name: &str) -> McpServerConfig {
        McpServerConfig::Http {
            name: name.into(),
            url: URL.into(),
            headers: Vec::new(),
        }
    }

    fn sse(name: &str) -> McpServerConfig {
        McpServerConfig::Sse {
            name: name.into(),
            url: URL.into(),
            headers: Vec::new(),
        }
    }

    #[test_case(vec![sse(NAME)], UNSPOKEN_TRANSPORT, NAME ; "unspoken_transport")]
    #[test_case(vec![McpServerConfig::Unknown(serde_json::json!({"type": "ws", "name": NAME}))], UNSPOKEN_TRANSPORT, NAME ; "unknown_transport")]
    #[test_case(vec![stdio(NAME), http(NAME)], NAME_TAKEN, NAME ; "same_name")]
    #[test_case(vec![stdio(DOTTED), http(DASHED)], NAME_TAKEN, DASHED ; "same_mcp_toml_name")]
    fn check_refuses_what_maki_would_not_run(
        servers: Vec<McpServerConfig>,
        reason: &str,
        named: &str,
    ) {
        let Err(ApiError::Rejected { code, message }) = check(&servers) else {
            panic!("{reason}");
        };
        assert_eq!(code, RejectCode::InvalidValue);
        assert!(message.starts_with(reason), "{message}");
        assert!(message.contains(named), "{message}");
    }

    #[test]
    fn check_takes_what_maki_runs() {
        assert_eq!(check(&[stdio(NAME), http(DASHED)]), Ok(()));
    }

    #[test]
    fn injected_keeps_what_maki_speaks() {
        let servers = [
            McpServerConfig::Stdio {
                name: NAME.into(),
                command: COMMAND.into(),
                args: vec![ARG.into()],
                env: Vec::new(),
            },
            McpServerConfig::Sse {
                name: NAME.into(),
                url: URL.into(),
                headers: Vec::new(),
            },
        ];
        let kept = injected(&servers);
        let [(name, RawTransport::Stdio(stdio))] = kept.as_slice() else {
            panic!("only the stdio server is kept: {}", kept.len());
        };
        assert_eq!(name, NAME);
        assert_eq!(stdio.command, [COMMAND, ARG]);
    }
}
