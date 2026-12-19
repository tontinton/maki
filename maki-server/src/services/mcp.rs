use std::collections::HashMap;
use std::iter;
use std::path::Path;

use maki_agent::mcp::config::{RawHttpFields, RawStdioFields, RawTransport};
use maki_agent::mcp::{self, McpHandle};
use maki_config::{MAX_SERVER_NAME_LEN, ProjectConfig};
use maki_protocol::{McpServerConfig, NameValue};
use tracing::warn;

const MCP_CONFIG_ERROR: &str = "MCP config error";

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

/// The servers a client brings, under the names it gave them, made valid
/// `mcp.toml` names. A transport maki cannot speak is dropped like a broken
/// `mcp.toml` entry: losing one server beats losing the session.
fn injected(servers: &[McpServerConfig]) -> Vec<(String, RawTransport)> {
    servers
        .iter()
        .filter_map(|server| match server {
            McpServerConfig::Http { name, url, headers } => Some((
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
            } => Some((
                server_name(name),
                RawTransport::Stdio(RawStdioFields {
                    command: iter::once(command.to_string_lossy().into_owned())
                        .chain(args.iter().cloned())
                        .collect(),
                    environment: pairs(env),
                }),
            )),
            McpServerConfig::Sse { name, .. } => {
                warn!(server = %name, "ignoring injected SSE MCP server, only http and stdio are supported");
                None
            }
            McpServerConfig::Unknown(raw) => {
                warn!(%raw, "ignoring injected MCP server of an unknown transport");
                None
            }
        })
        .collect()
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

    #[test_case("kan.dev/mcp", "kan-dev-mcp" ; "punctuation_becomes_dashes")]
    #[test_case("local", "local" ; "valid_name_kept")]
    fn injected_names_follow_mcp_toml(name: &str, expected: &str) {
        assert_eq!(server_name(name), expected);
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
