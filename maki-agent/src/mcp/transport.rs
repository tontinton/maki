use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use maki_providers::headers::parse_headers;
use maki_providers::http::error_chain;
use maki_providers::{IMAGE_PLACEHOLDER, ImageMediaType, ImageSource};
use maki_providers::{strip_provider_keys, with_system_trust};
use maki_storage::{StateDir, blocking};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Certificate, Client, ClientBuilder, Error as ReqwestError, StatusCode};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ClientRequest, ConstString,
    ContentBlock, ErrorCode, ErrorData, ExtensionCapabilities, GetPromptRequestParams,
    GetSkillRequestParams, Implementation, InitializeResult, InitializeResultMethod,
    ListPromptsRequest, ListPromptsRequestMethod, ListSkillsRequest, ListSkillsRequestMethod,
    ListToolsRequest, ListToolsRequestMethod, PaginatedRequestParams, Prompt, ProtocolVersion,
    ReadResourceRequestParams, ResourceContents, Role, SKILLS_EXTENSION_ID, ServerResult, Skill,
    SkillsCapability, Tool,
};
use rmcp::service::{
    ClientCacheConfig, ClientInitializeError, ClientLifecycleMode, ClientServiceExt, Peer,
    RunningService,
};
use rmcp::transport::common::http_header::{HEADER_LAST_EVENT_ID, HEADER_SESSION_ID};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{
    AuthClient, AuthorizationManager, DynamicTransportError, IntoTransport,
    StreamableHttpClientTransport,
};
use rmcp::{RoleClient, ServiceError, ServiceExt};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use super::config::{ServerConfig, Transport};
use super::error::McpError;
use super::oauth;
use crate::ChildGuard;

pub(super) const CLIENT_NAME: &str = "maki";
const TOOL_ERROR_CODE: i64 = -1;
const UNTYPED_BLOB: &str = "binary resource";
const UNSUPPORTED_BLOCK: &str = "[unsupported content omitted]";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait McpTransport: Send + Sync {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
    ) -> BoxFuture<'a, Result<ToolReply, McpError>>;
    fn get_prompt<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<Vec<PromptMessage>, McpError>>;
    fn get_skill<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<Skill, McpError>> {
        let _ = uri;
        Box::pin(async {
            Err(McpError::SkillError {
                server: String::new(),
                reason: "skills not supported by this transport".into(),
            })
        })
    }
    fn read_resource_text<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<String, McpError>> {
        let _ = uri;
        Box::pin(async {
            Err(McpError::SkillError {
                server: String::new(),
                reason: "resource reads not supported by this transport".into(),
            })
        })
    }
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()>;
    fn child_pids(&self) -> Vec<u32> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromptRole {
    #[default]
    User,
    Assistant,
}

pub struct PromptMessage {
    pub role: PromptRole,
    pub text: String,
}

/// One live MCP session. Dropping it ends the session, and for a stdio server
/// `ChildGuard` then kills the whole process group.
pub struct Connection {
    name: Arc<str>,
    peer: Peer<RoleClient>,
    /// Taken by `shutdown`, which waits for the session to close, including
    /// the DELETE that ends an HTTP session.
    service: Mutex<Option<RunningService<RoleClient, ClientConfig>>>,
    timeout: Duration,
    startup_timeout: Duration,
    process: Option<StdioProcess>,
}

struct StdioProcess {
    child: ChildGuard,
    _stderr: AbortOnDropHandle<()>,
}

/// `startup_timeout` bounds the handshake and each listing, `timeout` every
/// other request, as the server config says.
pub async fn connect(
    config: &ServerConfig,
    storage: Option<&StateDir>,
) -> Result<Connection, McpError> {
    let name = config.name.as_str();
    let (service, process) = within(config.startup_timeout, name, async {
        match &config.transport {
            Transport::Stdio {
                program,
                args,
                environment,
            } => {
                let (stdout, stdin, process) = spawn_stdio(name, program, args, environment)?;
                let service = serve(name, (stdout, stdin), config.skills).await?;
                Ok((service, Some(process)))
            }
            Transport::Http {
                url,
                headers,
                ca_file,
                ..
            } => Ok((
                connect_http(
                    name,
                    url,
                    headers,
                    ca_file.as_deref(),
                    storage,
                    config.skills,
                )
                .await?,
                None,
            )),
        }
    })
    .await?;
    let peer = service.peer().clone();
    if config.skills {
        peer.set_response_cache_config(ClientCacheConfig::disabled())
            .await;
    }
    Ok(Connection {
        name: Arc::from(name),
        peer,
        service: Mutex::new(Some(service)),
        timeout: config.timeout,
        startup_timeout: config.startup_timeout,
        process,
    })
}

impl Connection {
    pub fn declares_tools(&self) -> bool {
        self.peer
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_some())
    }

    pub fn declares_prompts(&self) -> bool {
        self.peer
            .peer_info()
            .is_some_and(|info| info.capabilities.prompts.is_some())
    }

    pub fn declares_skills(&self) -> bool {
        self.peer.peer_info().is_some_and(|info| {
            info.capabilities.supports_skills() && info.capabilities.resources.is_some()
        })
    }

    pub async fn list_skills(&self) -> Result<Vec<Skill>, McpError> {
        let listed = self
            .listing(paginate(|params| async move {
                let page = match self.send(ListSkillsRequest::with_param(params)).await? {
                    ServerResult::ListSkillsResult(page) => page,
                    other => reparse(&self.name, ListSkillsRequestMethod::VALUE, &other)?,
                };
                Ok((page.skills, page.next_cursor))
            }))
            .await;
        match listed {
            Err(McpError::RpcError { code, .. })
                if code == i64::from(ErrorCode::METHOD_NOT_FOUND.0) =>
            {
                Ok(Vec::new())
            }
            listed => listed,
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<Tool>, McpError> {
        self.listing(paginate(|params| async move {
            let page = match self.send(ListToolsRequest::with_param(params)).await? {
                ServerResult::ListToolsResult(page) => page,
                other => reparse(&self.name, ListToolsRequestMethod::VALUE, &other)?,
            };
            Ok((page.tools, page.next_cursor))
        }))
        .await
    }

    pub async fn list_prompts(&self) -> Result<Vec<Prompt>, McpError> {
        let listed = self
            .listing(paginate(|params| async move {
                let page = match self.send(ListPromptsRequest::with_param(params)).await? {
                    ServerResult::ListPromptsResult(page) => page,
                    other => reparse(&self.name, ListPromptsRequestMethod::VALUE, &other)?,
                };
                Ok((page.prompts, page.next_cursor))
            }))
            .await;
        match listed {
            Err(McpError::RpcError { code, .. })
                if code == i64::from(ErrorCode::METHOD_NOT_FOUND.0) =>
            {
                Ok(Vec::new())
            }
            listed => listed,
        }
    }

    // TODO: back to `list_all_tools`/`list_all_prompts` when rmcp keeps the parse error:
    // https://github.com/modelcontextprotocol/rust-sdk/issues/1415
    /// rmcp's typed requests turn a reply they can't parse into a bare
    /// "unexpected response", so this hands back the raw result for
    /// [`reparse`].
    async fn send(&self, request: impl Into<ClientRequest>) -> Result<ServerResult, McpError> {
        self.peer
            .send_request(request.into())
            .await
            .map_err(|e| service_error(&self.name, e))
    }

    /// Listing runs at startup, so all its pages share the startup timeout,
    /// not the request one meant for long tool calls.
    async fn listing<T>(
        &self,
        pages: impl Future<Output = Result<Vec<T>, McpError>>,
    ) -> Result<Vec<T>, McpError> {
        within(self.startup_timeout, &self.name, pages).await
    }

    /// Bounds a request by the server's timeout. A tool call dropped
    /// mid-flight, by this timeout or a cancelled turn, sends the server
    /// `notifications/cancelled`.
    async fn request<T>(
        &self,
        call: impl Future<Output = Result<T, ServiceError>>,
    ) -> Result<T, McpError> {
        within(self.timeout, &self.name, async {
            call.await.map_err(|e| service_error(&self.name, e))
        })
        .await
    }
}

impl McpTransport for Connection {
    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: &'a Value,
    ) -> BoxFuture<'a, Result<ToolReply, McpError>> {
        Box::pin(async move {
            let start = Instant::now();
            let mut params = CallToolRequestParams::new(name.to_owned());
            if let Value::Object(arguments) = args {
                params = params.with_arguments(arguments.clone());
            }
            let result = self.request(self.peer.call_tool(params)).await?;
            let reply = ToolReply::from(result.content).or_structured(result.structured_content);
            if result.is_error == Some(true) {
                return Err(McpError::RpcError {
                    server: self.name.to_string(),
                    code: TOOL_ERROR_CODE,
                    message: reply.text,
                });
            }
            info!(
                server = &*self.name,
                tool = name,
                duration_ms = start.elapsed().as_millis() as u64,
                "MCP tools/call response"
            );
            Ok(reply)
        })
    }

    fn get_prompt<'a>(
        &'a self,
        name: &'a str,
        arguments: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<Vec<PromptMessage>, McpError>> {
        Box::pin(async move {
            let arguments = arguments
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            let params = GetPromptRequestParams::new(name).with_arguments(arguments);
            let result = self.request(self.peer.get_prompt(params)).await?;
            Ok(result
                .messages
                .into_iter()
                .map(|message| PromptMessage {
                    role: match message.role {
                        Role::User => PromptRole::User,
                        Role::Assistant => PromptRole::Assistant,
                    },
                    text: match message.content {
                        ContentBlock::Text(content) => content.text,
                        _ => String::new(),
                    },
                })
                .collect())
        })
    }

    fn get_skill<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<Skill, McpError>> {
        Box::pin(async move {
            let params = GetSkillRequestParams::new(uri);
            let result = self.request(self.peer.get_skill(params)).await?;
            Ok(result.skill)
        })
    }

    fn read_resource_text<'a>(&'a self, uri: &'a str) -> BoxFuture<'a, Result<String, McpError>> {
        Box::pin(async move {
            let params = ReadResourceRequestParams::new(uri);
            let result = self.request(self.peer.read_resource(params)).await?;
            let Some(first) = result.contents.into_iter().next() else {
                return Err(McpError::SkillError {
                    server: self.name.to_string(),
                    reason: format!("empty resource content for {uri}"),
                });
            };
            match first {
                ResourceContents::TextResourceContents { text, .. } => Ok(text),
                ResourceContents::BlobResourceContents { .. } => Err(McpError::SkillError {
                    server: self.name.to_string(),
                    reason: format!("binary skill resource is not supported: {uri}"),
                }),
                _ => Err(McpError::SkillError {
                    server: self.name.to_string(),
                    reason: format!("unsupported skill resource content: {uri}"),
                }),
            }
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let service = self
                .service
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(mut service) = service {
                let _ = service.close().await;
            }
        })
    }

    fn child_pids(&self) -> Vec<u32> {
        self.process.iter().map(|p| p.child.id()).collect()
    }
}

fn client_config(skills: bool) -> ClientConfig {
    let mut capabilities = ClientCapabilities::default();
    if skills {
        let mut extensions = ExtensionCapabilities::new();
        if let Ok(Value::Object(settings)) =
            serde_json::to_value(SkillsCapability::new().with_directory_read())
        {
            extensions.insert(SKILLS_EXTENSION_ID.to_string(), settings);
        }
        capabilities.extensions = Some(extensions);
    }
    let config = ClientConfig::new(
        capabilities,
        Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")),
    );
    if skills {
        config.with_protocol_version(ProtocolVersion::V_2026_07_28)
    } else {
        config.with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }
}

async fn serve<T, E, A>(
    name: &str,
    transport: T,
    skills: bool,
) -> Result<RunningService<RoleClient, ClientConfig>, McpError>
where
    T: IntoTransport<RoleClient, E, A>,
    E: Error + Send + Sync + 'static,
{
    let config = client_config(skills);
    let result = if skills {
        config
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Auto {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                    legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
                },
            )
            .await
    } else {
        config.serve(transport).await
    };
    result.map_err(|e| init_error(name, e))
}

fn spawn_stdio(
    name: &str,
    program: &str,
    args: &[String],
    environment: &HashMap<String, String>,
) -> Result<(ChildStdout, ChildStdin, StdioProcess), McpError> {
    let mut std_cmd = std::process::Command::new(program);
    strip_provider_keys(&mut std_cmd)
        .args(args)
        .envs(environment);

    #[cfg(unix)]
    unsafe {
        std_cmd.pre_exec(|| {
            let _ = rustix::process::setsid();
            Ok(())
        });
    }

    let mut cmd = Command::from(std_cmd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| start_failed(name, e))?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(start_failed(name, "stdio pipes missing"));
    };
    let process = StdioProcess {
        child: ChildGuard::new(child),
        _stderr: AbortOnDropHandle::new(tokio::spawn(log_stderr(Arc::from(name), stderr))),
    };
    Ok((stdout, stdin, process))
}

async fn log_stderr(name: Arc<str>, stderr: ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if !line.is_empty() {
            warn!(server = &*name, "{line}");
        }
    }
}

async fn connect_http(
    name: &str,
    url: &str,
    headers: &HashMap<String, String>,
    ca_file: Option<&Path>,
    storage: Option<&StateDir>,
    skills: bool,
) -> Result<RunningService<RoleClient, ClientConfig>, McpError> {
    let custom_headers = header_map(name, headers).map_err(|reason| start_failed(name, reason))?;
    let oauth_storage = storage.filter(|_| !custom_headers.contains_key(&AUTHORIZATION));
    let refreshes = oauth_storage.is_some();
    let (client, oauth_client) = build_clients(ca_file, move |certs| {
        let client = http_client(certs)?;
        let oauth_client = refreshes
            .then(|| oauth_http_client(certs, oauth::REFRESH_TIMEOUT))
            .transpose()?;
        Ok((client, oauth_client))
    })
    .await
    .map_err(|reason| start_failed(name, reason))?;
    let mut config =
        StreamableHttpClientTransportConfig::with_uri(url).custom_headers(custom_headers);
    if skills {
        const SKILL_FRAME_LIMIT: usize = 98 * 1024 * 1024;
        config = config
            .reinit_on_expired_session(false)
            .max_json_response_size(SKILL_FRAME_LIMIT)
            .max_sse_event_size(SKILL_FRAME_LIMIT);
    }

    let stored = match oauth_storage.zip(oauth_client) {
        Some((storage, oauth_client)) => {
            // Without the manager the stored token can't go out, so a new
            // login has to replace it.
            oauth::stored_manager(storage, name, url, oauth_client)
                .await
                .map_err(|e| {
                    warn!(server = name, error = %e, "stored MCP OAuth login unusable");
                    McpError::OAuthRequired {
                        server: name.into(),
                    }
                })?
        }
        None => None,
    };
    // Without stored tokens the manager has none to add, and requests go out
    // as configured. One client type keeps a single copy of rmcp's HTTP worker
    // in the binary.
    let manager = match stored {
        Some(manager) => manager,
        None => AuthorizationManager::new(url)
            .await
            .map_err(|e| start_failed(name, e))?,
    };
    let client = AuthClient::new(client, manager);
    serve(
        name,
        StreamableHttpClientTransport::with_client(client, config),
        skills,
    )
    .await
}

/// No timeout: it would also cut off the event streams, whose requests are bounded by the
/// server's timeout instead.
fn http_client(certs: Option<&[Certificate]>) -> Result<Client, String> {
    client_builder(certs).build().map_err(|e| e.to_string())
}

/// rmcp's own client follows a discovery redirect only within one origin, and never one
/// for tokens. A client handed to rmcp keeps its own redirect policy, so reqwest's default
/// would let any server bounce discovery, or a refresh token, to another host.
pub(super) fn oauth_http_client(
    certs: Option<&[Certificate]>,
    timeout: Duration,
) -> Result<Client, String> {
    client_builder(certs)
        .timeout(timeout)
        .redirect(Policy::custom(same_origin_redirect))
        .build()
        .map_err(|e| e.to_string())
}

/// A redirect to another origin comes back as the response, which rmcp then refuses.
fn same_origin_redirect(attempt: Attempt) -> Action {
    let same_origin = attempt
        .previous()
        .last()
        .is_some_and(|from| from.origin() == attempt.url().origin());
    if same_origin {
        Policy::default().redirect(attempt)
    } else {
        attempt.stop()
    }
}

/// Builds the clients for one server on the blocking pool, from one read of `ca_file`.
/// Without one, each build loads the system roots on Linux, which is disk work too.
///
/// We read `ca_file` here and not while parsing the config, so a disabled server with a
/// missing bundle still shows as disabled.
pub(super) async fn build_clients<T: Send + 'static>(
    ca_file: Option<&Path>,
    build: impl FnOnce(Option<&[Certificate]>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let ca_file = ca_file.map(Path::to_path_buf);
    blocking(move || {
        let certs = ca_file.as_deref().map(read_ca_file).transpose()?;
        build(certs.as_deref())
    })
    .await
}

fn read_ca_file(path: &Path) -> Result<Vec<Certificate>, String> {
    let unreadable = |e: &dyn Error| format!("ca_file '{}': {e}", path.display());
    let pem = fs::read(path).map_err(|e| unreadable(&e))?;
    Certificate::from_pem_bundle(&pem).map_err(|e| unreadable(&e))
}

/// The transport and OAuth both start here, so they reach a server the same way.
fn client_builder(certs: Option<&[Certificate]>) -> ClientBuilder {
    let builder = Client::builder().user_agent(CLIENT_NAME);
    match certs {
        Some(certs) => builder.tls_certs_only(certs.iter().cloned()),
        None => with_system_trust(builder),
    }
}

fn header_map(
    server: &str,
    headers: &HashMap<String, String>,
) -> Result<HashMap<HeaderName, HeaderValue>, String> {
    let mut map = HashMap::with_capacity(headers.len());
    for (name, value) in &parse_headers(headers).map_err(|e| e.to_string())? {
        if is_reserved(name) {
            warn!(server, header = %name, "ignoring a header MCP sets itself");
        } else {
            map.insert(name.clone(), value.clone());
        }
    }
    Ok(map)
}

/// rmcp sets these itself and fails every request that also carries one as a
/// custom header.
fn is_reserved(header: &HeaderName) -> bool {
    *header == ACCEPT
        || [HEADER_SESSION_ID, HEADER_LAST_EVENT_ID]
            .iter()
            .any(|reserved| header.as_str().eq_ignore_ascii_case(reserved))
}

async fn within<T>(
    limit: Duration,
    server: &str,
    work: impl Future<Output = Result<T, McpError>>,
) -> Result<T, McpError> {
    timeout(limit, work).await.unwrap_or_else(|_| {
        Err(McpError::Timeout {
            server: server.into(),
            timeout_ms: limit.as_millis() as u64,
        })
    })
}

async fn paginate<T, F>(
    mut page: impl FnMut(PaginatedRequestParams) -> F,
) -> Result<Vec<T>, McpError>
where
    F: Future<Output = Result<(Vec<T>, Option<String>), McpError>>,
{
    let mut items = Vec::new();
    let mut cursor = None;
    loop {
        let (page_items, next_cursor) =
            page(PaginatedRequestParams::default().with_cursor(cursor.clone())).await?;
        items.extend(page_items);
        let advanced = next_cursor.filter(|next| !next.is_empty() && cursor.as_ref() != Some(next));
        let Some(next) = advanced else {
            return Ok(items);
        };
        cursor = Some(next);
    }
}

/// rmcp parses a reply into its untagged `ServerResult` before it knows which
/// request it answers, so a reply that misses a required field lands in
/// another variant, usually the catch-all `CustomResult`. Parsing it again as
/// the expected type says which field is missing and where. A reply that does
/// parse is used, since an untagged union can also file a valid reply under an
/// earlier variant.
fn reparse<T: DeserializeOwned>(
    server: &str,
    method: &'static str,
    result: &ServerResult,
) -> Result<T, McpError> {
    serde_json::to_value(result)
        .map_err(|e| e.to_string())
        .and_then(|value| serde_path_to_error::deserialize(value).map_err(|e| e.to_string()))
        .map_err(|reason| McpError::InvalidReply {
            server: server.into(),
            method,
            reason,
        })
}

/// A tool call's content blocks in the two forms a model takes. `text` has a
/// line for every block: an [`IMAGE_PLACEHOLDER`] where one became an image,
/// and a note where one is binary no model reads, so a reply that only held
/// a file does not look empty.
#[derive(Debug, Default)]
pub struct ToolReply {
    pub text: String,
    pub images: Vec<ImageSource>,
}

impl ToolReply {
    /// Some servers answer only in `structuredContent` and leave the text
    /// block empty, like github's `request_copilot_review`.
    fn or_structured(mut self, structured: Option<Value>) -> Self {
        if self.text.trim().is_empty()
            && let Some(structured) = structured
        {
            self.text = structured.to_string();
        }
        self
    }
}

impl From<Vec<ContentBlock>> for ToolReply {
    fn from(content: Vec<ContentBlock>) -> Self {
        let mut images = Vec::new();
        let mut binary = |mime_type: &str, data: String| -> Cow<'static, str> {
            ImageMediaType::from_mime(mime_type).map_or_else(
                || format!("[{mime_type} omitted]").into(),
                |media_type| {
                    images.push(ImageSource::new(media_type, data.into()));
                    IMAGE_PLACEHOLDER.into()
                },
            )
        };
        let text = content
            .into_iter()
            .map(|block| -> Cow<'static, str> {
                match block {
                    ContentBlock::Text(content) => content.text.into(),
                    ContentBlock::Image(content) => binary(&content.mime_type, content.data),
                    ContentBlock::Audio(content) => binary(&content.mime_type, content.data),
                    ContentBlock::Resource(embedded) => match embedded.resource {
                        ResourceContents::TextResourceContents { text, .. } => text.into(),
                        ResourceContents::BlobResourceContents {
                            mime_type, blob, ..
                        } => binary(mime_type.as_deref().unwrap_or(UNTYPED_BLOB), blob),
                        _ => UNSUPPORTED_BLOCK.into(),
                    },
                    ContentBlock::ResourceLink(link) => {
                        format!("[resource link: {}]", link.uri).into()
                    }
                    _ => UNSUPPORTED_BLOCK.into(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        Self { text, images }
    }
}

fn start_failed(server: &str, reason: impl ToString) -> McpError {
    McpError::StartFailed {
        server: server.into(),
        reason: reason.to_string(),
    }
}

fn rpc_error(server: &str, error: ErrorData) -> McpError {
    McpError::RpcError {
        server: server.into(),
        code: error.code.0.into(),
        message: error.message.into_owned(),
    }
}

/// A 401 reaches the manager as `HttpError`, which it turns into `NeedsAuth`
/// carrying the server's challenge for the login that follows. rmcp only makes
/// a 401 with a challenge `AuthRequired`, and leaves a bare one in its message.
fn unauthorized(server: &str, error: &DynamicTransportError) -> Option<McpError> {
    match error
        .error
        .downcast_ref::<StreamableHttpError<ReqwestError>>()?
    {
        StreamableHttpError::AuthRequired(challenge) => Some(McpError::HttpError {
            server: server.into(),
            status: StatusCode::UNAUTHORIZED.as_u16(),
            reason: challenge.www_authenticate_header.clone(),
        }),
        StreamableHttpError::UnexpectedServerResponse(message)
            if message.starts_with(&format!("HTTP {}", StatusCode::UNAUTHORIZED)) =>
        {
            Some(McpError::OAuthRequired {
                server: server.into(),
            })
        }
        _ => None,
    }
}

/// rmcp keeps a transport's error out of its own `source()` chain, and the
/// HTTP client's error out of the transport's, so both are unwrapped here.
fn transport_chain(error: &DynamicTransportError) -> String {
    match error
        .error
        .downcast_ref::<StreamableHttpError<ReqwestError>>()
    {
        Some(StreamableHttpError::Client(e)) => error_chain(e),
        _ => error_chain(&*error.error),
    }
}

fn init_error(server: &str, error: ClientInitializeError) -> McpError {
    if let ClientInitializeError::ExpectedInitResult(Some(result)) = &error
        && let Err(invalid) =
            reparse::<InitializeResult>(server, InitializeResultMethod::VALUE, result)
    {
        return invalid;
    }
    match error {
        ClientInitializeError::TransportError { error, context } => unauthorized(server, &error)
            .unwrap_or_else(|| {
                start_failed(server, format!("{context}: {}", transport_chain(&error)))
            }),
        ClientInitializeError::JsonRpcError(e) => rpc_error(server, e),
        e => start_failed(server, error_chain(&e)),
    }
}

fn service_error(server: &str, error: ServiceError) -> McpError {
    match error {
        ServiceError::McpError(e) => rpc_error(server, e),
        ServiceError::TransportClosed => McpError::ServerDied {
            server: server.into(),
        },
        ServiceError::TransportSend(e) => {
            unauthorized(server, &e).unwrap_or_else(|| McpError::WriteFailed {
                server: server.into(),
                reason: transport_chain(&e),
            })
        }
        e => McpError::WriteFailed {
            server: server.into(),
            reason: error_chain(&e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::mpsc::channel;
    use std::thread;

    use maki_storage::auth::{McpAuthData, OAuthTokens, load_mcp_auth, now_millis, save_mcp_auth};
    use rmcp::transport::auth::AuthorizationMetadata;
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;
    use url::form_urlencoded;

    const SERVER: &str = "srv";
    /// The server is in-process on loopback, so this only has to catch a
    /// client that never gets an answer at all.
    const TIMEOUT: Duration = Duration::from_secs(10);
    const LISTING_TIMEOUT: Duration = Duration::from_secs(1);
    const SESSION_ID: &str = "session-1";
    const TOOL_TEXT: &str = "hi";
    const STRUCTURED_TEXT: &str = r#"{"status":"requested"}"#;
    const RESOURCE_TEXT: &str = "fn main() {}";
    const IMAGE_DATA: &str = "aGVsbG8=";
    const FIRST_TOOL: &str = "first";
    const LAST_TOOL: &str = "last";
    const NEXT_CURSOR: &str = "page-2";
    const CONFIG_BEARER: &str = "Bearer from-config";
    const OLD_TOKEN: &str = "old-token";
    const NEW_TOKEN: &str = "new-token";
    const STORED_REFRESH: &str = "refresh-1";
    const ROTATED_REFRESH: &str = "refresh-2";
    /// Keeps the first refresh in flight until the second starts. Too short
    /// only hides a missing lock, it never fails a working one.
    const REFRESH_OVERLAP: Duration = Duration::from_millis(200);
    const CHALLENGE: &str =
        r#"Bearer resource_metadata="http://127.0.0.1:1/.well-known/oauth-protected-resource""#;
    const HOUR_MS: u64 = 3_600_000;
    const TOKEN_PATH: &str = "/token";
    const MOVED_TOKEN_ENDPOINT: &str = "https://moved.example.com/token";
    const LOGIN_RESOURCE: &str = "https://resource.example.com/mcp";
    const MCP_PATH: &str = "/mcp";
    const API_ISSUER_PATH: &str = "/api";
    const OTHER_ISSUER_PATH: &str = "/other";
    const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";
    const AUTH_SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
    const SPA_HTML: &str = "<!doctype html><div id=\"app\"></div>";
    const REDIRECT_PATH: &str = "/redirect";
    const BAD_PEM: &str = "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n";

    struct Request {
        method: String,
        path: String,
        auth: Option<String>,
        text: String,
        body: Value,
    }

    struct Reply {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: String,
    }

    impl Reply {
        fn json(body: Value) -> Self {
            Self {
                status: 200,
                headers: vec![
                    ("Content-Type", "application/json".into()),
                    ("Mcp-Session-Id", SESSION_ID.into()),
                ],
                body: body.to_string(),
            }
        }

        fn empty(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: String::new(),
            }
        }

        fn unauthorized() -> Self {
            Self {
                headers: vec![("WWW-Authenticate", CHALLENGE.into())],
                ..Self::empty(401)
            }
        }
    }

    fn token_reply() -> Reply {
        Reply::json(json!({
            "access_token": NEW_TOKEN,
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": ROTATED_REFRESH,
        }))
    }

    fn form_values(req: &Request, name: &str) -> impl Iterator<Item = String> {
        form_urlencoded::parse(req.text.as_bytes())
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// A minimal stateful MCP server with one tool and no SSE stream.
    fn mcp_reply(req: &Request) -> Reply {
        match req.method.as_str() {
            "GET" => return Reply::empty(405),
            "DELETE" => return Reply::empty(200),
            _ => {}
        }
        let Some(id) = req.body.get("id").cloned() else {
            return Reply::empty(202);
        };
        let result = match req.body["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1"},
            }),
            Some("tools/list") => {
                json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]})
            }
            Some("tools/call") => json!({"content": [{"type": "text", "text": TOOL_TEXT}]}),
            Some("prompts/list") => json!({"prompts": []}),
            _ => json!({}),
        };
        rpc_result(&id, result)
    }

    fn rpc_result(id: &Value, result: Value) -> Reply {
        Reply::json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn spawn_server(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> String {
        spawn_server_with_base(move |_, req| handler(req))
    }

    fn spawn_server_with_base(
        handler: impl Fn(&str, &Request) -> Reply + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handler = Arc::new({
            let base = base.clone();
            move |req: &Request| handler(&base, req)
        });
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let handler = Arc::clone(&handler);
                thread::spawn(move || serve_connection(stream, &*handler));
            }
        });
        base
    }

    fn serve_connection(mut stream: TcpStream, handler: &dyn Fn(&Request) -> Reply) {
        let mut reader = StdBufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or("/").to_owned();
        let (mut auth, mut length) = (None, 0);
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap_or_default();
            match name.trim().to_ascii_lowercase().as_str() {
                "authorization" => auth = Some(value.trim().to_owned()),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
        let reply = handler(&Request {
            method,
            path,
            auth,
            text: String::from_utf8_lossy(&body).into_owned(),
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        });
        let headers: String = reply
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        let _ = write!(
            stream,
            "HTTP/1.1 {} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply.status,
            reply.body.len(),
            reply.body
        );
    }

    fn http_config(base: &str, headers: &[(&str, &str)]) -> ServerConfig {
        ServerConfig {
            name: SERVER.into(),
            timeout: TIMEOUT,
            startup_timeout: TIMEOUT,
            always_load: false,
            skills: false,
            transport: Transport::Http {
                url: format!("{base}{MCP_PATH}"),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                oauth: None,
                ca_file: None,
            },
        }
    }

    fn stored_record(base: &str, lifetime_ms: u64) -> McpAuthData {
        let mut metadata = AuthorizationMetadata::default();
        metadata.authorization_endpoint = format!("{base}/authorize");
        metadata.token_endpoint = format!("{base}{TOKEN_PATH}");
        McpAuthData {
            server_url: format!("{base}{MCP_PATH}"),
            tokens: Some(OAuthTokens {
                access: OLD_TOKEN.into(),
                refresh: STORED_REFRESH.into(),
                expires: now_millis() + lifetime_ms,
                account_id: None,
            }),
            client_id: "cid".into(),
            client_secret: None,
            client_secret_expires_at: None,
            redirect_uri: Some(format!("{base}/callback")),
            token_endpoint: Some(metadata.token_endpoint.clone()),
            auth_server: serde_json::to_value(&metadata).ok(),
            resource: None,
        }
    }

    #[tokio::test]
    async fn lists_and_calls_tools_over_http() {
        let base = spawn_server(mcp_reply);
        let connection = connect(&http_config(&base, &[]), None).await.unwrap();
        assert!(connection.declares_tools());
        assert_eq!(connection.list_tools().await.unwrap().len(), 1);
        let reply = connection.call_tool("echo", &json!({})).await.unwrap();
        assert_eq!(reply.text, TOOL_TEXT);
    }

    #[test_case(json!({"type": "resource", "resource": {"uri": "repo://a", "text": RESOURCE_TEXT}}), RESOURCE_TEXT, None ; "embedded_text_resource")]
    #[test_case(json!({"type": "image", "mimeType": "image/png", "data": IMAGE_DATA}), IMAGE_PLACEHOLDER, Some(ImageMediaType::Png) ; "image")]
    #[test_case(json!({"type": "resource", "resource": {"uri": "repo://a", "mimeType": "image/jpeg", "blob": IMAGE_DATA}}), IMAGE_PLACEHOLDER, Some(ImageMediaType::Jpeg) ; "embedded_image_resource")]
    #[test_case(json!({"type": "image", "mimeType": "image/svg+xml", "data": IMAGE_DATA}), "[image/svg+xml omitted]", None ; "image_no_model_reads")]
    #[test_case(json!({"type": "resource", "resource": {"uri": "repo://a", "mimeType": "application/pdf", "blob": "aGk="}}), "[application/pdf omitted]", None ; "embedded_blob_resource")]
    #[test_case(json!({"type": "resource", "resource": {"uri": "repo://a", "blob": "aGk="}}), "[binary resource omitted]", None ; "blob_without_mime_type")]
    #[test_case(json!({"type": "audio", "mimeType": "audio/wav", "data": ""}), "[audio/wav omitted]", None ; "audio")]
    #[test_case(json!({"type": "resource_link", "uri": "repo://big", "name": "big"}), "[resource link: repo://big]", None ; "resource_link")]
    fn tool_reply_keeps_every_block(block: Value, line: &str, image: Option<ImageMediaType>) {
        let content: Vec<ContentBlock> =
            serde_json::from_value(json!([{"type": "text", "text": TOOL_TEXT}, block])).unwrap();
        let reply = ToolReply::from(content);
        assert_eq!(reply.text, format!("{TOOL_TEXT}\n{line}"));
        let images: Vec<_> = reply
            .images
            .iter()
            .map(|source| (source.media_type, &*source.data))
            .collect();
        let expected: Vec<_> = image
            .iter()
            .map(|media_type| (*media_type, IMAGE_DATA))
            .collect();
        assert_eq!(images, expected);
    }

    #[test]
    fn tool_reply_keeps_images_in_block_order() {
        let content: Vec<ContentBlock> = serde_json::from_value(json!([
            {"type": "image", "mimeType": "image/png", "data": IMAGE_DATA},
            {"type": "text", "text": TOOL_TEXT},
            {"type": "image", "mimeType": "image/gif", "data": IMAGE_DATA},
        ]))
        .unwrap();
        let reply = ToolReply::from(content);
        assert_eq!(
            reply.text,
            [IMAGE_PLACEHOLDER, TOOL_TEXT, IMAGE_PLACEHOLDER].join("\n")
        );
        let media_types: Vec<_> = reply.images.iter().map(|s| s.media_type).collect();
        assert_eq!(media_types, [ImageMediaType::Png, ImageMediaType::Gif]);
    }

    #[test_case(json!([{"type": "text", "text": ""}]), STRUCTURED_TEXT ; "empty_text_block")]
    #[test_case(json!([]), STRUCTURED_TEXT ; "no_blocks")]
    #[test_case(json!([{"type": "text", "text": TOOL_TEXT}]), TOOL_TEXT ; "text_wins")]
    #[test_case(json!([{"type": "image", "mimeType": "image/png", "data": IMAGE_DATA}]), IMAGE_PLACEHOLDER ; "image_wins")]
    fn tool_reply_falls_back_to_structured_content(content: Value, text: &str) {
        let content: Vec<ContentBlock> = serde_json::from_value(content).unwrap();
        let structured = serde_json::from_str(STRUCTURED_TEXT).unwrap();
        let reply = ToolReply::from(content).or_structured(Some(structured));
        assert_eq!(reply.text, text);
    }

    #[tokio::test]
    async fn list_tools_follows_the_cursor() {
        let base = spawn_server(|req| {
            if req.body["method"] != "tools/list" {
                return mcp_reply(req);
            }
            let (name, next_cursor) = match req.body["params"]["cursor"].as_str() {
                Some(NEXT_CURSOR) => (LAST_TOOL, Value::Null),
                _ => (FIRST_TOOL, json!(NEXT_CURSOR)),
            };
            let page = json!({
                "tools": [{"name": name, "inputSchema": {"type": "object"}}],
                "nextCursor": next_cursor,
            });
            rpc_result(&req.body["id"], page)
        });
        let tools = async {
            let connection = connect(&http_config(&base, &[]), None).await.unwrap();
            connection.list_tools().await.unwrap()
        }
        .await;
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, [FIRST_TOOL, LAST_TOOL]);
    }

    #[test_case("", 1 ; "empty_cursor")]
    #[test_case("same", 2 ; "repeated_cursor")]
    #[tokio::test]
    async fn paginate_stops_on_a_cursor_that_does_not_advance(
        stuck_cursor: &str,
        expected_calls: usize,
    ) {
        let mut calls = 0;
        let items = paginate(|_| {
            calls += 1;
            let page = Ok((vec![calls], Some(stuck_cursor.to_owned())));
            async move { page }
        })
        .await
        .unwrap();
        assert_eq!(items.len(), expected_calls);
    }

    #[test_case(
        "initialize",
        json!({"protocolVersion": "2025-11-25", "serverInfo": {"name": "mock", "version": "1"}}),
        "missing field `capabilities`"
        ; "initialize_without_capabilities"
    )]
    #[test_case(
        "tools/list",
        json!({"tools": [{"name": "ok", "inputSchema": {"type": "object"}}, {"name": "bad"}]}),
        "tools[1]: missing field `inputSchema`"
        ; "tool_without_input_schema"
    )]
    #[test_case(
        "prompts/list",
        json!({"prompts": [{"description": "no name"}]}),
        "prompts[0]: missing field `name`"
        ; "prompt_without_name"
    )]
    #[tokio::test]
    async fn invalid_reply_names_server_and_field(
        method: &'static str,
        result: Value,
        reason: &str,
    ) {
        let base = spawn_server(move |req| match req.body["method"].as_str() {
            Some(m) if m == method => rpc_result(&req.body["id"], result.clone()),
            _ => mcp_reply(req),
        });
        let listed = async {
            let connection = connect(&http_config(&base, &[]), None).await?;
            connection.list_tools().await?;
            connection.list_prompts().await
        }
        .await;
        let Err(McpError::InvalidReply {
            server,
            method: failed,
            reason: got,
        }) = listed
        else {
            panic!("expected InvalidReply, got {listed:?}");
        };
        assert_eq!(
            (server.as_str(), failed, got.as_str()),
            (SERVER, method, reason)
        );
    }

    #[tokio::test]
    async fn config_authorization_header_wins_over_stored_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = spawn_server({
            let seen = Arc::clone(&seen);
            move |req| {
                seen.lock().unwrap().push(req.auth.clone());
                mcp_reply(req)
            }
        });
        save_mcp_auth(&storage, SERVER, &stored_record(&base, HOUR_MS)).unwrap();
        let config = http_config(&base, &[("Authorization", CONFIG_BEARER)]);
        connect(&config, Some(&storage)).await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|a| a.as_deref() == Some(CONFIG_BEARER)));
    }

    #[tokio::test]
    async fn unauthorized_connect_carries_the_challenge() {
        let base = spawn_server(|_| Reply::unauthorized());
        let Err(McpError::HttpError { status, reason, .. }) =
            connect(&http_config(&base, &[]), None).await
        else {
            panic!("expected a 401");
        };
        assert_eq!(
            (status, reason.as_str()),
            (StatusCode::UNAUTHORIZED.as_u16(), CHALLENGE)
        );
    }

    #[tokio::test]
    async fn bare_unauthorized_connect_needs_a_login() {
        let base = spawn_server(|_| Reply {
            body: json!({"error": "unauthorized"}).to_string(),
            ..Reply::empty(401)
        });
        let result = connect(&http_config(&base, &[]), None).await;
        assert!(
            matches!(result, Err(McpError::OAuthRequired { .. })),
            "got: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn headers_mcp_sets_itself_are_dropped_from_config() {
        let base = spawn_server(mcp_reply);
        let config = http_config(
            &base,
            &[("Accept", "text/plain"), ("Mcp-Session-Id", "from-config")],
        );
        connect(&config, None).await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_ends_the_http_session() {
        let deleted = Arc::new(Mutex::new(false));
        let base = spawn_server({
            let deleted = Arc::clone(&deleted);
            move |req| {
                if req.method == "DELETE" {
                    *deleted.lock().unwrap() = true;
                }
                mcp_reply(req)
            }
        });
        let connection = connect(&http_config(&base, &[]), None).await.unwrap();
        connection.shutdown().await;
        assert!(*deleted.lock().unwrap());
    }

    #[test_case(HOUR_MS, false, OLD_TOKEN ; "valid_token_is_sent")]
    #[test_case(0,       false, NEW_TOKEN ; "expired_token_is_refreshed_first")]
    #[test_case(HOUR_MS, true,  NEW_TOKEN ; "rejected_token_is_refreshed_and_retried")]
    #[tokio::test]
    async fn stored_oauth_tokens(lifetime_ms: u64, reject_old: bool, sent: &str) {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = spawn_server({
            let seen = Arc::clone(&seen);
            move |req| {
                if req.path == TOKEN_PATH {
                    return token_reply();
                }
                seen.lock().unwrap().push(req.auth.clone());
                if reject_old && req.auth.as_deref() == Some(&format!("Bearer {OLD_TOKEN}")) {
                    return Reply::unauthorized();
                }
                mcp_reply(req)
            }
        });
        save_mcp_auth(&storage, SERVER, &stored_record(&base, lifetime_ms)).unwrap();

        connect(&http_config(&base, &[]), Some(&storage))
            .await
            .unwrap();

        let bearer = format!("Bearer {sent}");
        let last_seen = seen.lock().unwrap().last().cloned().flatten();
        assert_eq!(last_seen.as_deref(), Some(bearer.as_str()));
        let url = format!("{base}{MCP_PATH}");
        let saved = load_mcp_auth(&storage, SERVER, &url).unwrap();
        assert_eq!(saved.tokens.unwrap().access, sent);
    }

    #[test_case(Some(TOKEN_PATH), true  ; "matching_endpoint_is_pinned")]
    #[test_case(None,             false ; "moved_endpoint_needs_a_login")]
    #[tokio::test]
    async fn legacy_record_pins_the_auth_server_it_discovers(
        token_path: Option<&str>,
        usable: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let base = spawn_server(mcp_reply);
        let record = McpAuthData {
            token_endpoint: Some(
                token_path.map_or(MOVED_TOKEN_ENDPOINT.into(), |path| format!("{base}{path}")),
            ),
            auth_server: None,
            ..stored_record(&base, HOUR_MS)
        };
        save_mcp_auth(&storage, SERVER, &record).unwrap();

        let result = connect(&http_config(&base, &[]), Some(&storage)).await;

        assert_eq!(result.is_ok(), usable);
        assert_eq!(
            matches!(result, Err(McpError::OAuthRequired { .. })),
            !usable
        );
        let saved = load_mcp_auth(&storage, SERVER, &format!("{base}{MCP_PATH}")).unwrap();
        assert_eq!(saved.auth_server.is_some(), usable);
    }

    /// The #1341 layout: the metadata lives only under the issuer path, and every
    /// other path answers with the HTML of a single page app. A document there with
    /// the wrong `issuer` must not be trusted.
    #[test_case(API_ISSUER_PATH,   true  ; "named_issuer")]
    #[test_case(OTHER_ISSUER_PATH, false ; "other_issuer")]
    #[tokio::test]
    async fn path_issuer_metadata_is_discovered(metadata_issuer_path: &'static str, usable: bool) {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let base = spawn_server_with_base(move |base, req| {
            let issuer = format!("{base}{API_ISSUER_PATH}");
            match req.path.strip_prefix(API_ISSUER_PATH) {
                Some(MCP_PATH) if req.auth.is_none() => Reply {
                    headers: vec![(
                        "WWW-Authenticate",
                        format!(r#"Bearer resource_metadata="{issuer}{PROTECTED_RESOURCE_PATH}""#),
                    )],
                    ..Reply::empty(401)
                },
                Some(MCP_PATH) => mcp_reply(req),
                Some(PROTECTED_RESOURCE_PATH) => Reply::json(json!({
                    "resource": format!("{issuer}{MCP_PATH}"),
                    "authorization_servers": [issuer],
                })),
                Some(AUTH_SERVER_METADATA_PATH) => Reply::json(json!({
                    "issuer": format!("{base}{metadata_issuer_path}"),
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}{TOKEN_PATH}"),
                })),
                _ => Reply {
                    headers: vec![("Content-Type", "text/html".into())],
                    body: SPA_HTML.into(),
                    ..Reply::empty(200)
                },
            }
        });
        let issuer = format!("{base}{API_ISSUER_PATH}");
        // A login saved before `auth_server` existed makes `connect` run discovery.
        let record = McpAuthData {
            auth_server: None,
            ..stored_record(&issuer, HOUR_MS)
        };
        save_mcp_auth(&storage, SERVER, &record).unwrap();

        let result = connect(&http_config(&issuer, &[]), Some(&storage)).await;

        assert_eq!(result.is_ok(), usable);
        let saved = load_mcp_auth(&storage, SERVER, &format!("{issuer}{MCP_PATH}")).unwrap();
        assert_eq!(saved.auth_server.is_some(), usable);
    }

    #[test_case(true,  StatusCode::OK    ; "same_origin_followed")]
    #[test_case(false, StatusCode::FOUND ; "other_origin_returned")]
    #[tokio::test]
    async fn oauth_client_redirects_only_within_one_origin(
        same_origin: bool,
        expected: StatusCode,
    ) {
        let other = spawn_server(|_| Reply::empty(200));
        let base = spawn_server_with_base(move |base, req| match req.path.as_str() {
            REDIRECT_PATH => {
                let target = if same_origin { base } else { other.as_str() };
                Reply {
                    headers: vec![("Location", format!("{target}{TOKEN_PATH}"))],
                    ..Reply::empty(StatusCode::FOUND.as_u16())
                }
            }
            _ => Reply::empty(200),
        });
        let client = oauth_http_client(None, TIMEOUT).unwrap();

        let response = client.get(format!("{base}{REDIRECT_PATH}")).send().await;

        assert_eq!(response.unwrap().status(), expected);
    }

    #[test_case(None                 ; "server_url_for_older_logins")]
    #[test_case(Some(LOGIN_RESOURCE) ; "resource_of_the_login")]
    #[tokio::test]
    async fn refresh_names_the_resource(pinned: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let resources = Arc::new(Mutex::new(Vec::new()));
        let base = spawn_server({
            let resources = Arc::clone(&resources);
            move |req| {
                if req.path != TOKEN_PATH {
                    return mcp_reply(req);
                }
                resources
                    .lock()
                    .unwrap()
                    .extend(form_values(req, "resource"));
                token_reply()
            }
        });
        let record = McpAuthData {
            resource: pinned.map(Into::into),
            ..stored_record(&base, 0)
        };
        save_mcp_auth(&storage, SERVER, &record).unwrap();

        connect(&http_config(&base, &[]), Some(&storage))
            .await
            .unwrap();

        let expected = pinned.map_or_else(|| format!("{base}{MCP_PATH}"), Into::into);
        assert_eq!(*resources.lock().unwrap(), [expected]);
    }

    /// A bare 401 isn't retried by rmcp, so `authenticate` is what replaces a
    /// token the server turned down before it expired.
    #[tokio::test]
    async fn authenticate_refreshes_a_token_that_has_not_expired() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let refreshes = Arc::new(Mutex::new(0));
        let base = spawn_server({
            let refreshes = Arc::clone(&refreshes);
            move |req| {
                if req.path != TOKEN_PATH {
                    return mcp_reply(req);
                }
                *refreshes.lock().unwrap() += 1;
                token_reply()
            }
        });
        let url = format!("{base}{MCP_PATH}");
        save_mcp_auth(&storage, SERVER, &stored_record(&base, HOUR_MS)).unwrap();

        oauth::authenticate(
            SERVER,
            &url,
            None,
            &storage,
            oauth::Interaction::Background,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(*refreshes.lock().unwrap(), 1);
        let saved = load_mcp_auth(&storage, SERVER, &url).unwrap();
        assert_eq!(saved.tokens.unwrap().access, NEW_TOKEN);
    }

    /// Each connect keeps its own copy of the login, like two maki processes.
    #[tokio::test]
    async fn concurrent_refreshes_never_spend_one_refresh_token_twice() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let spent = Arc::new(Mutex::new(Vec::new()));
        let base = spawn_server({
            let spent = Arc::clone(&spent);
            move |req| {
                if req.path != TOKEN_PATH {
                    return mcp_reply(req);
                }
                spent
                    .lock()
                    .unwrap()
                    .extend(form_values(req, "refresh_token"));
                thread::sleep(REFRESH_OVERLAP);
                token_reply()
            }
        });
        save_mcp_auth(&storage, SERVER, &stored_record(&base, 0)).unwrap();

        let config = http_config(&base, &[]);
        tokio::try_join!(
            connect(&config, Some(&storage)),
            connect(&config, Some(&storage)),
        )
        .unwrap();

        let spent = spent.lock().unwrap();
        let stored_spends = spent.iter().filter(|token| *token == STORED_REFRESH);
        assert_eq!(stored_spends.count(), 1, "spent {spent:?}");
    }

    #[tokio::test]
    async fn dropped_call_sends_cancelled_to_the_server() {
        let (entered_tx, mut entered_rx) = unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = unbounded_channel();
        let (release_tx, release_rx) = channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let base = spawn_server(move |req| {
            match req.body["method"].as_str() {
                Some("tools/call") => {
                    let _ = entered_tx.send(req.body["id"].clone());
                    let _ = release_rx.lock().unwrap().recv_timeout(TIMEOUT);
                }
                Some("notifications/cancelled") => {
                    let _ = cancelled_tx.send(req.body["params"]["requestId"].clone());
                }
                _ => {}
            }
            mcp_reply(req)
        });

        let (call_id, cancelled_id) = async {
            let connection = connect(&http_config(&base, &[]), None).await.unwrap();
            let args = json!({});
            let call_id = tokio::select! {
                call = connection.call_tool("echo", &args) => {
                    call.unwrap();
                    Value::Null
                }
                entered = entered_rx.recv() => entered.unwrap(),
            };
            let cancelled_id = timeout(TIMEOUT, cancelled_rx.recv()).await.ok().flatten();
            (call_id, cancelled_id)
        }
        .await;

        assert_eq!(cancelled_id, Some(call_id));
        drop(release_tx);
    }

    #[test_case("tools/list" ; "tools")]
    #[test_case("prompts/list" ; "prompts")]
    #[tokio::test]
    async fn hung_listing_ends_on_the_startup_timeout(method: &'static str) {
        let (release_tx, release_rx) = channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let base = spawn_server(move |req| {
            if req.body["method"] == method {
                let _ = release_rx.lock().unwrap().recv_timeout(TIMEOUT);
            }
            mcp_reply(req)
        });
        let mut config = http_config(&base, &[]);
        config.timeout = Duration::from_millis(HOUR_MS);
        let mut connection = connect(&config, None).await.unwrap();
        connection.startup_timeout = LISTING_TIMEOUT;

        let listed = async {
            connection.list_tools().await?;
            connection.list_prompts().await
        }
        .await;

        let Err(McpError::Timeout { timeout_ms, .. }) = listed else {
            panic!("expected Timeout, got {listed:?}");
        };
        assert_eq!(u128::from(timeout_ms), LISTING_TIMEOUT.as_millis());
        drop(release_tx);
    }

    #[tokio::test]
    async fn unreachable_server_names_the_cause_without_the_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let mut config = http_config(&base, &[]);
        if let Transport::Http { url, .. } = &mut config.transport {
            url.push_str("?key=secret");
        }
        let Err(McpError::StartFailed { reason, .. }) = connect(&config, None).await else {
            panic!("expected StartFailed");
        };
        assert!(!reason.contains("secret"), "got: {reason}");
        assert!(reason.to_lowercase().contains("connect"), "got: {reason}");
    }

    #[test_case("missing.pem", None          ; "missing_file")]
    #[test_case("",            None          ; "directory")]
    #[test_case("bad.pem",     Some(BAD_PEM) ; "bad_pem")]
    #[tokio::test]
    async fn unreadable_ca_file_fails_the_start(file_name: &str, contents: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let ca_file = dir.path().join(file_name);
        if let Some(contents) = contents {
            fs::write(&ca_file, contents).unwrap();
        }
        let mut config = http_config("http://127.0.0.1:1", &[]);
        if let Transport::Http { ca_file: slot, .. } = &mut config.transport {
            *slot = Some(ca_file.clone());
        }
        let Err(McpError::StartFailed { reason, .. }) = connect(&config, None).await else {
            panic!("expected StartFailed");
        };
        assert!(
            reason.contains(&ca_file.display().to_string()),
            "got: {reason}"
        );
    }
}
