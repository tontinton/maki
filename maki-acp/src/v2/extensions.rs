//! The `_sh.maki/*` methods: what a maki client does that v2 has no method
//! for (decision 1). Each is versioned in capability `_meta` as
//! `"sh.maki/<key>": version`, where the key is the host feature its
//! command needs. A connection is served one only when its client is a
//! maki peer that advertised it at a version this agent speaks, and the
//! host does its command. Any other client gets `-32601`, as for a method
//! the agent does not have, and a command the host lacks is never offered.
//!
//! `_sh.maki/queue/move` reorders prompts the session holds, so it breaks
//! v2's rule that held prompts run in the order received: a client that
//! sends it asked for that order.
//!
//! Rewinding is v2's own `session/rewind` with `session_rewound`, never an
//! extension. It is not served until the host rewinds.

use agent_client_protocol_schema::v2::{ContentBlock, Meta};
use maki_protocol::{
    AskAnswer, AskId, Attendance, BtwId, Command, HostInfo, QueueItemId,
    SessionId as HostSessionId, ToolCallId, feature,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::connection::RpcError;
use crate::front::parse;
use crate::pump::command_key;
use crate::v2::codec::{self, Peer};
use crate::v2::translate;

pub(super) const STEER: &str = "_sh.maki/steer";
pub(super) const QUEUE_MOVE: &str = "_sh.maki/queue/move";
pub(super) const SUBAGENT_SEND: &str = "_sh.maki/subagent/send";
pub(super) const TOOL_BACKGROUND: &str = "_sh.maki/tool/background";
pub(super) const BTW: &str = "_sh.maki/btw";
pub(super) const SHELL: &str = "_sh.maki/shell";
pub(super) const RELOAD: &str = "_sh.maki/reload";
pub(super) const ATTEND: &str = "_sh.maki/attend";
pub(super) const AUTH_CODE: &str = "_sh.maki/auth/code";
pub(super) const METHODS: &[&str] = &[
    STEER,
    QUEUE_MOVE,
    SUBAGENT_SEND,
    TOOL_BACKGROUND,
    BTW,
    SHELL,
    RELOAD,
    ATTEND,
    AUTH_CODE,
];
const CAPABILITY_PREFIX: &str = "sh.maki/";
/// The wire shape of every extension so far.
const VERSION: u64 = 1;
/// What every host does has no feature key (decision 22), so these name
/// the extension alone.
const QUEUE_MOVE_KEY: &str = "queue_move";
const AUTH_CODE_KEY: &str = "auth_code";
const BTW_ID: &str = "btwId";
const NOT_A_COMMAND: &str = "not an extension a session takes as a command";

struct Extension {
    method: &'static str,
    key: &'static str,
    /// The host lists `key` among its features when it does the command.
    /// Without, every host does it.
    feature: bool,
}

const EXTENSIONS: &[Extension] = &[
    Extension {
        method: STEER,
        key: feature::STEER,
        feature: true,
    },
    Extension {
        method: QUEUE_MOVE,
        key: QUEUE_MOVE_KEY,
        feature: false,
    },
    Extension {
        method: SUBAGENT_SEND,
        key: feature::SUBAGENT_SEND,
        feature: true,
    },
    Extension {
        method: TOOL_BACKGROUND,
        key: feature::BACKGROUND,
        feature: true,
    },
    Extension {
        method: BTW,
        key: feature::BTW,
        feature: true,
    },
    Extension {
        method: SHELL,
        key: feature::SHELL,
        feature: true,
    },
    Extension {
        method: RELOAD,
        key: feature::RELOAD,
        feature: true,
    },
    Extension {
        method: ATTEND,
        key: feature::ATTEND,
        feature: true,
    },
    // Answering is what every host does, and a login paste goes to this
    // process's own login.
    Extension {
        method: AUTH_CODE,
        key: AUTH_CODE_KEY,
        feature: false,
    },
];

impl Extension {
    fn offered(&self, host: &HostInfo) -> bool {
        !self.feature || host.features.contains_key(self.key)
    }

    fn capability(&self) -> String {
        format!("{CAPABILITY_PREFIX}{}", self.key)
    }
}

/// The extension methods one connection is served.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Served(Vec<&'static str>);

impl Served {
    /// Those both sides advertised, for a maki peer, of what the host does.
    pub(crate) fn negotiate(peer: Peer, client: Option<&Meta>, host: &HostInfo) -> Self {
        let (Peer::Maki, Some(client)) = (peer, client) else {
            return Self::default();
        };
        let advertised = |extension: &Extension| {
            client
                .get(&extension.capability())
                .and_then(Value::as_u64)
                .is_some_and(|version| version >= VERSION)
        };
        Self(
            EXTENSIONS
                .iter()
                .filter(|extension| extension.offered(host) && advertised(extension))
                .map(|extension| extension.method)
                .collect(),
        )
    }

    pub(crate) fn serves(&self, method: &str) -> bool {
        self.0.contains(&method)
    }
}

/// The agent's capability `_meta`: the codec's, every host feature as
/// `HostInfo` names it (decision 22), and each extension it offers there.
pub(super) fn advertised(host: &HostInfo) -> Meta {
    let mut meta = codec::advertised();
    meta.extend(
        host.features
            .iter()
            .map(|(key, version)| (format!("{CAPABILITY_PREFIX}{key}"), Value::from(*version))),
    );
    meta.extend(
        EXTENSIONS
            .iter()
            .filter(|extension| extension.offered(host))
            .map(|extension| (extension.capability(), VERSION.into())),
    );
    meta
}

/// The `_meta` of a child's capabilities that offers `_sh.maki/subagent/send`.
pub(super) fn subagent_send() -> Meta {
    let key = format!("{CAPABILITY_PREFIX}{}", feature::SUBAGENT_SEND);
    Meta::from_iter([(key, VERSION.into())])
}

/// A session extension's command, and the answer once the host took it.
pub(super) struct Call {
    /// A root session, or for `subagent/send` the child it names.
    pub(super) session: HostSessionId,
    pub(super) command: Command,
    pub(super) answer: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueMoveParams {
    session_id: String,
    /// The `messageId` the prompt was answered with, its item.
    message_id: String,
    /// The queued prompt it goes right before, last when absent.
    before_message_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentSendParams {
    session_id: String,
    prompt: Vec<ContentBlock>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundParams {
    session_id: String,
    tool_call_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BtwParams {
    session_id: String,
    /// Minted when the client names none.
    btw_id: Option<String>,
    question: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShellParams {
    session_id: String,
    command: String,
    #[serde(default)]
    hide_from_model: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReloadParams {
    session_id: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttendParams {
    session_id: String,
    attendance: Attendance,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthCodeParams {
    /// The session whose `Ask::Auth` the page was, `None` for a page of
    /// this connection's `auth/login`.
    session_id: Option<String>,
    elicitation_id: String,
    code: String,
}

/// Reads one of the extensions a session takes as a plain command:
/// `queue/move`, `subagent/send`, `tool/background`, `btw`, `shell` and
/// `reload`.
pub(super) fn call(method: &str, params: Value) -> Result<Call, RpcError> {
    let done = json!({});
    let (session, command, answer) = match method {
        QUEUE_MOVE => {
            let params: QueueMoveParams = parse(params)?;
            let command = Command::QueueMove {
                item: QueueItemId(params.message_id),
                before: params.before_message_id.map(QueueItemId),
            };
            (params.session_id, command, done)
        }
        SUBAGENT_SEND => {
            let params: SubagentSendParams = parse(params)?;
            let command = Command::SubagentSend {
                child: HostSessionId(params.session_id.clone()),
                input: translate::prompt_input(&params.prompt)?,
            };
            (params.session_id, command, done)
        }
        TOOL_BACKGROUND => {
            let params: BackgroundParams = parse(params)?;
            let command = Command::Background {
                call: ToolCallId(params.tool_call_id),
            };
            (params.session_id, command, done)
        }
        BTW => {
            let params: BtwParams = parse(params)?;
            let id = BtwId(params.btw_id.unwrap_or_else(|| command_key().0));
            let answer = json!({ BTW_ID: id.0 });
            let command = Command::Btw {
                id,
                question: params.question,
            };
            (params.session_id, command, answer)
        }
        SHELL => {
            let params: ShellParams = parse(params)?;
            let command = Command::Shell {
                command: params.command,
                hide_from_model: params.hide_from_model,
            };
            (params.session_id, command, done)
        }
        RELOAD => {
            let params: ReloadParams = parse(params)?;
            let command = Command::Reload {
                force: params.force,
            };
            (params.session_id, command, done)
        }
        other => return Err(RpcError::internal(format!("{NOT_A_COMMAND}: {other}"))),
    };
    Ok(Call {
        session: HostSessionId(session),
        command,
        answer,
    })
}

/// The session and the attendance `_sh.maki/attend` asks for.
pub(super) fn attend(params: Value) -> Result<(HostSessionId, Attendance), RpcError> {
    let params: AttendParams = parse(params)?;
    Ok((HostSessionId(params.session_id), params.attendance))
}

/// Where a `_sh.maki/auth/code` paste goes.
pub(super) enum Paste {
    /// The answer to a session's `Ask::Auth`.
    Ask {
        session: HostSessionId,
        ask: AskId,
        answer: AskAnswer,
    },
    /// Into the `auth/login` that opened the page.
    Login { elicitation: String, code: String },
}

pub(super) fn paste(params: Value) -> Result<Paste, RpcError> {
    let params: AuthCodeParams = parse(params)?;
    Ok(match params.session_id {
        Some(session) => Paste::Ask {
            session: HostSessionId(session),
            ask: AskId(params.elicitation_id),
            answer: AskAnswer::Auth {
                code: Some(params.code),
            },
        },
        None => Paste::Login {
            elicitation: params.elicitation_id,
            code: params.code,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use maki_protocol::testing::FakeHost;
    use maki_protocol::{
        Ask, AskKinds, LoginSite, Origin, PromptInput, Seq, Sequenced, SessionApi, SessionEvent,
        SessionInfo,
    };
    use test_case::test_case;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::connection::{ID, METHOD, METHOD_NOT_FOUND};
    use crate::front::INITIALIZE;
    use crate::server::{Service, serve_on};
    use crate::testing::{RawPeer, StuckMoves, pipe, request};
    use crate::v2::codec::{EVENTS_CAPABILITY, EVENTS_VERSION};

    const V2: u64 = 2;
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CHILD: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
    const CWD: &str = "/work";
    const ITEM: &str = "q-1";
    const OTHER_ITEM: &str = "q-2";
    const CALL: &str = "toolu_01";
    const TEXT: &str = "what does this do";
    const COMMAND: &str = "ls";
    const ASK: &str = "a-1";
    const CODE: &str = "pasted-code";
    const PROVIDER: &str = "openai";
    const URL: &str = "https://auth.openai.com/device";
    const ELICITATION_CREATE: &str = "elicitation/create";
    const ELICITATION_ID: &str = "/params/elicitationId";
    const AGENT: &str = "explore";
    const SESSION_NEW: &str = "session/new";
    const SUBAGENT_UPDATE: &str = "subagent_update";
    const UPDATE_KIND: &str = "/params/update/sessionUpdate";
    const RESULT_SESSION: &str = "/result/sessionId";
    const ERROR_CODE: &str = "/error/code";
    const SERVE_FAILED: &str = "serving ends cleanly at the end of input";

    fn host(features: &[&str]) -> HostInfo {
        HostInfo {
            features: features
                .iter()
                .map(|key| ((*key).to_owned(), 1))
                .collect::<BTreeMap<_, _>>(),
            ..HostInfo::default()
        }
    }

    fn full_host() -> HostInfo {
        let keys: Vec<&str> = EXTENSIONS.iter().map(|extension| extension.key).collect();
        host(&keys)
    }

    fn every_extension() -> Meta {
        EXTENSIONS
            .iter()
            .map(|extension| (extension.capability(), VERSION.into()))
            .collect()
    }

    #[test]
    fn a_maki_peer_gets_what_both_sides_advertised() {
        let served = Served::negotiate(
            Peer::Maki,
            Some(&every_extension()),
            &host(&[feature::STEER]),
        );
        assert_eq!(served, Served(vec![STEER, QUEUE_MOVE, AUTH_CODE]));
    }

    #[test_case(Peer::Plain, Some(every_extension()) ; "plain_peer")]
    #[test_case(Peer::Maki, None ; "maki_peer_that_advertised_nothing")]
    #[test_case(Peer::Maki, Some(Meta::from_iter([(format!("{CAPABILITY_PREFIX}{QUEUE_MOVE_KEY}"), Value::from(0))])) ; "older_than_any_version")]
    fn anyone_else_gets_none(peer: Peer, client: Option<Meta>) {
        let served = Served::negotiate(peer, client.as_ref(), &full_host());
        assert_eq!(served, Served::default());
    }

    #[test]
    fn only_what_the_host_does_is_advertised() {
        let meta = advertised(&host(&[feature::STEER]));
        let steer = format!("{CAPABILITY_PREFIX}{}", feature::STEER);
        let shell = format!("{CAPABILITY_PREFIX}{}", feature::SHELL);
        assert_eq!(meta.get(&steer), Some(&VERSION.into()));
        assert!(meta.contains_key(&format!("{CAPABILITY_PREFIX}{QUEUE_MOVE_KEY}")));
        assert!(!meta.contains_key(&shell));
        assert!(meta.contains_key(codec::EVENTS_CAPABILITY));
    }

    #[derive(Clone, Copy)]
    enum Client {
        /// Reads the codec's extensions and advertised every method.
        Maki,
        /// Advertised every method, but reads no extension.
        Plain,
        /// Reads the codec's extensions, and advertised no method.
        Silent,
    }

    struct Agent {
        peer: RawPeer,
        host: Arc<FakeHost>,
        served: JoinHandle<color_eyre::Result<()>>,
        next_id: u64,
        session: Value,
    }

    impl Agent {
        /// Initialized for `client`, with one session open whose child
        /// runs, on a host with `features`.
        async fn start(client: Client, features: &[&str]) -> Self {
            Self::start_on(client, features, |fake| fake).await
        }

        /// `wrap` is what serves the fake.
        async fn start_on(
            client: Client,
            features: &[&str],
            wrap: fn(Arc<FakeHost>) -> Arc<dyn SessionApi>,
        ) -> Self {
            let info = SessionInfo {
                id: HostSessionId(SESSION.into()),
                cwd: PathBuf::from(CWD),
                history_cwd: None,
                host: host(features),
            };
            let host = Arc::new(FakeHost::new(info, Vec::new()));
            let service = Service {
                host: wrap(host.clone()),
                launch_dir: PathBuf::from(CWD),
                child_env: Vec::new(),
                relay: false,
                background: false,
                home: None,
                login_site: LoginSite::Remote,
            };
            let (reader, writer, peer) = pipe();
            let mut agent = Self {
                peer,
                host,
                served: tokio::spawn(serve_on(service, reader, writer)),
                next_id: 0,
                session: Value::Null,
            };
            let mut meta = match client {
                Client::Silent => Meta::new(),
                Client::Maki | Client::Plain => every_extension(),
            };
            if !matches!(client, Client::Plain) {
                meta.insert(EVENTS_CAPABILITY.into(), EVENTS_VERSION.into());
            }
            let capabilities = json!({"elicitation": {"url": {}}, "_meta": meta});
            let initialize = json!({"protocolVersion": V2, "capabilities": capabilities});
            agent.call(INITIALIZE, initialize).await;
            let opened = agent.call(SESSION_NEW, json!({"cwd": CWD})).await;
            agent.session = opened.pointer(RESULT_SESSION).unwrap().clone();
            agent.host.push(Sequenced {
                seq: Seq(1),
                origin: None,
                by: None,
                event: SessionEvent::Subagent {
                    origin: Origin {
                        parent_tool_call: ToolCallId(CALL.into()),
                        child: HostSessionId(CHILD.into()),
                        depth: 1,
                    },
                    name: AGENT.into(),
                    prompt: None,
                    model: None,
                    parent_call: None,
                    options: None,
                    started_at: 0,
                    context_tokens: None,
                    ended: None,
                    plugin: None,
                },
            });
            // Told once folded, so the connection knows the child.
            while agent.peer.recv().await.pointer(UPDATE_KIND) != Some(&json!(SUBAGENT_UPDATE)) {}
            agent
        }

        async fn send(&mut self, method: &str, params: Value) -> u64 {
            self.next_id += 1;
            let id = self.next_id;
            self.peer.send(&request(json!(id), method, params)).await;
            id
        }

        /// The answer to `id`, past whatever else the agent sends.
        async fn answer(&mut self, id: u64) -> Value {
            loop {
                let message = self.peer.recv().await;
                if message.get(METHOD).is_none() && message[ID] == id {
                    return message;
                }
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            let id = self.send(method, params).await;
            self.answer(id).await
        }

        /// `params` for the root session, or the child it names.
        async fn extension(&mut self, method: &str, mut params: Value) -> Value {
            if params.get("sessionId").is_none() {
                params["sessionId"] = self.session.clone();
            }
            self.call(method, params).await
        }

        fn last_command(&self) -> Option<Command> {
            self.host.commands().pop().map(|(_, command)| command)
        }

        async fn finish(mut self) {
            self.peer.close_output().await;
            while !self.peer.ended().await {}
            self.served.await.unwrap().expect(SERVE_FAILED);
        }
    }

    fn all_features() -> Vec<&'static str> {
        EXTENSIONS.iter().map(|extension| extension.key).collect()
    }

    #[test_case(QUEUE_MOVE, json!({"messageId": ITEM, "beforeMessageId": OTHER_ITEM}), Command::QueueMove { item: QueueItemId(ITEM.into()), before: Some(QueueItemId(OTHER_ITEM.into())) } ; "queue_move")]
    #[test_case(QUEUE_MOVE, json!({"messageId": ITEM}), Command::QueueMove { item: QueueItemId(ITEM.into()), before: None } ; "queue_move_to_the_end")]
    #[test_case(SUBAGENT_SEND, json!({"sessionId": CHILD, "prompt": [{"type": "text", "text": TEXT}]}), Command::SubagentSend { child: HostSessionId(CHILD.into()), input: PromptInput { text: TEXT.into(), images: Vec::new() } } ; "subagent_send")]
    #[test_case(TOOL_BACKGROUND, json!({"toolCallId": CALL}), Command::Background { call: ToolCallId(CALL.into()) } ; "tool_background")]
    #[test_case(BTW, json!({"btwId": ITEM, "question": TEXT}), Command::Btw { id: BtwId(ITEM.into()), question: TEXT.into() } ; "btw")]
    #[test_case(SHELL, json!({"command": COMMAND}), Command::Shell { command: COMMAND.into(), hide_from_model: false } ; "shell")]
    #[test_case(SHELL, json!({"command": COMMAND, "hideFromModel": true}), Command::Shell { command: COMMAND.into(), hide_from_model: true } ; "shell_the_model_never_reads")]
    #[test_case(RELOAD, json!({}), Command::Reload { force: false } ; "reload")]
    #[test_case(RELOAD, json!({"force": true}), Command::Reload { force: true } ; "forced_reload")]
    #[test_case(ATTEND, json!({"attendance": "auto_allow"}), Command::Attend { attendance: Attendance::AutoAllow, asks: AskKinds { permission: true, auth: true, ..AskKinds::default() } } ; "attend")]
    #[test_case(AUTH_CODE, json!({"elicitationId": ASK, "code": CODE}), Command::Answer { ask: AskId(ASK.into()), answer: AskAnswer::Auth { code: Some(CODE.into()) } } ; "auth_code_for_a_session_ask")]
    #[tokio::test]
    async fn an_extension_reaches_the_host_for_a_maki_peer_that_advertised_it(
        method: &str,
        params: Value,
        expected: Command,
    ) {
        let mut agent = Agent::start(Client::Maki, &all_features()).await;

        let answer = agent.extension(method, params).await;

        assert!(answer.get("result").is_some(), "{answer}");
        assert_eq!(agent.last_command(), Some(expected));
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_steer_reaches_the_host_as_a_prompt_does() {
        let mut agent = Agent::start(Client::Maki, &all_features()).await;
        let session = agent.session.clone();
        let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": TEXT}]});

        agent.send(STEER, prompt).await;
        // Taken in order, so its answer follows the steer's send.
        agent.extension(RELOAD, json!({})).await;

        let steered = Command::Steer {
            input: PromptInput {
                text: TEXT.into(),
                images: Vec::new(),
            },
        };
        let commands: Vec<Command> = agent
            .host
            .commands()
            .into_iter()
            .map(|(_, command)| command)
            .collect();
        assert_eq!(commands, [steered, Command::Reload { force: false }]);
        agent.finish().await;
    }

    #[tokio::test]
    async fn a_move_without_an_ack_holds_up_no_request() {
        let mut agent = Agent::start_on(Client::Maki, &all_features(), |fake| {
            Arc::new(StuckMoves(fake))
        })
        .await;
        let params = json!({"sessionId": agent.session.clone(), "toolCallId": CALL});
        agent.send(TOOL_BACKGROUND, params).await;

        let answer = agent.extension(RELOAD, json!({})).await;

        assert!(answer.get("result").is_some(), "{answer}");
        assert_eq!(agent.last_command(), Some(Command::Reload { force: false }));
    }

    #[test_case(Client::Plain, &all_features() ; "plain_peer")]
    #[test_case(Client::Silent, &all_features() ; "maki_peer_that_did_not_advertise")]
    #[test_case(Client::Maki, &[] ; "host_without_the_command")]
    #[tokio::test]
    async fn anyone_else_gets_method_not_found(client: Client, features: &[&str]) {
        let mut agent = Agent::start(client, features).await;

        for extension in EXTENSIONS
            .iter()
            .filter(|extension| !matches!(client, Client::Maki) || extension.feature)
        {
            let answer = agent.extension(extension.method, json!({})).await;
            assert_eq!(
                answer.pointer(ERROR_CODE),
                Some(&json!(METHOD_NOT_FOUND)),
                "{}",
                extension.method
            );
        }
        assert_eq!(agent.last_command(), None);
        agent.finish().await;
    }

    #[tokio::test]
    async fn an_accepted_sign_in_page_leaves_the_ask_to_the_paste() {
        let mut agent = Agent::start(Client::Maki, &all_features()).await;
        let ask = AskId(ASK.into());
        agent.host.push(Sequenced {
            seq: Seq(2),
            origin: None,
            by: None,
            event: SessionEvent::Ask {
                id: ask.clone(),
                ask: Ask::Auth {
                    provider: PROVIDER.into(),
                    url: URL.into(),
                    code: None,
                },
            },
        });

        let page = loop {
            let message = agent.peer.recv().await;
            if message[METHOD] == ELICITATION_CREATE {
                break message;
            }
        };
        agent.peer.answer(&page, json!({"action": "accept"})).await;
        let paste = json!({"elicitationId": ASK, "code": CODE});
        let pasted = agent.extension(AUTH_CODE, paste).await;

        assert_eq!(page.pointer(ELICITATION_ID), Some(&json!(ASK)));
        assert!(pasted.get("result").is_some(), "{pasted}");
        let answered = Command::Answer {
            ask,
            answer: AskAnswer::Auth {
                code: Some(CODE.into()),
            },
        };
        let commands: Vec<Command> = agent
            .host
            .commands()
            .into_iter()
            .map(|(_, command)| command)
            .collect();
        assert_eq!(commands, [answered]);
        agent.finish().await;
    }
}
