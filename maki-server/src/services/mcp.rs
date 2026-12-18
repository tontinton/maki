use std::path::Path;

use maki_agent::mcp::config::RawTransport;
use maki_agent::mcp::{self, McpHandle};
use maki_config::{MAX_SERVER_NAME_LEN, ProjectConfig};
use tracing::warn;

/// MCP is per session: the frontend picks the cwd and may inject its own
/// servers, named as its client likes. Returns as soon as the config is read,
/// the first prompt waits for the tools.
pub async fn start(
    cwd: &Path,
    injected: Vec<(String, RawTransport)>,
    project_config: ProjectConfig,
) -> Option<McpHandle> {
    let injected = injected
        .into_iter()
        .map(|(name, transport)| (server_name(&name), transport))
        .collect();
    let (handle, errors) = mcp::start_with_extra(cwd, project_config, injected).await;
    if !errors.is_empty() {
        warn!(%errors, "MCP config errors");
    }
    handle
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

    #[test_case("kan.dev/mcp", "kan-dev-mcp" ; "punctuation_becomes_dashes")]
    #[test_case("local", "local" ; "valid_name_kept")]
    fn injected_names_follow_mcp_toml(name: &str, expected: &str) {
        assert_eq!(server_name(name), expected);
    }
}
