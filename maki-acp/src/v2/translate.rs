//! ACP v2 requests to the host's terms and back, for what the [`super::codec`]
//! does not carry: prompts, MCP servers, the client, listed sessions and
//! resume points.

use agent_client_protocol_schema::v2::{
    ClientCapabilities, ContentBlock, CreateElicitationRequest, ElicitationScope,
    ElicitationUrlMode, EmbeddedResourceResource, EnvVariable, HttpHeader, ImageContent,
    Implementation, McpServer, OtherReplayFrom, SessionInfo as ListedSession, SessionUpdate,
    TextContent, UserMessage,
};
use maki_protocol::{
    AskKinds, Image, LogEpoch, McpServerConfig, MessageId, NameValue, PromptInput, ResumePoint,
    Seq, SessionSummary, Subscriber,
};
use serde_json::Value;

use crate::connection::RpcError;
use crate::front::invalid_params;
use crate::translate::{acp_subscriber, append, image_media_type, iso_from_epoch_ms};

const UNSUPPORTED_CONTENT: &str = "a prompt block of a type this agent does not take";
const BAD_RESUME_POINT: &str = "a resume point needs a string `epoch` and a numeric `seq`";
const EPOCH_FIELD: &str = "epoch";
const SEQ_FIELD: &str = "seq";
const SIGN_IN: &str = "Sign in to";
const DEVICE_CODE: &str = "and enter the code";

/// Permissions always, forms and sign-in pages when the client renders
/// them.
pub(super) fn subscriber(
    capabilities: Option<&ClientCapabilities>,
    info: Option<&Implementation>,
) -> Subscriber {
    let elicitation = capabilities.and_then(|capabilities| capabilities.elicitation.as_ref());
    let asks = AskKinds {
        permission: true,
        question: elicitation.is_some_and(|elicitation| elicitation.form.is_some()),
        auth: elicitation.is_some_and(|elicitation| elicitation.url.is_some()),
        ..AskKinds::default()
    };
    acp_subscriber(
        asks,
        info.map(|info| (info.name.as_str(), info.version.as_str())),
    )
}

/// As v1 reads it: the text as typed, a leading slash command included,
/// with each resource and link on a line of its own. Audio is not
/// advertised, so it is refused, as v2 asks.
pub(super) fn prompt_input(blocks: &[ContentBlock]) -> Result<PromptInput, RpcError> {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(TextContent { text: part, .. }) => append(&mut text, part),
            ContentBlock::Image(ImageContent {
                data, mime_type, ..
            }) => images.push(Image {
                media_type: image_media_type(&mime_type.0),
                data: data.clone(),
            }),
            ContentBlock::Resource(resource) => {
                if let EmbeddedResourceResource::TextResourceContents(contents) = &resource.resource
                {
                    append(
                        &mut text,
                        &format!("--- {} ---\n{}", contents.uri, contents.text),
                    );
                }
            }
            ContentBlock::ResourceLink(link) => {
                append(&mut text, &format!("[Resource: {}]", link.uri));
            }
            _ => return Err(invalid_params(&UNSUPPORTED_CONTENT)),
        }
    }
    Ok(PromptInput { text, images })
}

/// A prompt inserted with no message of its own in the history, like a
/// command the host handled, is still reported as its user message.
pub(super) fn user_message(id: &MessageId, input: &PromptInput) -> SessionUpdate {
    let text = (!input.text.is_empty()).then(|| ContentBlock::from(input.text.clone()));
    let images = input.images.iter().map(|image| {
        let media_type = serde_json::to_value(&image.media_type)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        ContentBlock::Image(ImageContent::new(image.data.clone(), media_type))
    });
    let content: Vec<ContentBlock> = text.into_iter().chain(images).collect();
    SessionUpdate::UserMessage(UserMessage::new(id.0.clone()).content(content))
}

/// The servers the client brings on `session/new`, `session/resume` and
/// `session/fork`. The host refuses the open for a transport it cannot
/// speak, or a name another of them has, as invalid params.
pub(super) fn mcp_servers(servers: &[McpServer]) -> Vec<McpServerConfig> {
    servers
        .iter()
        .map(|server| match server {
            McpServer::Http(http) => McpServerConfig::Http {
                name: http.name.clone(),
                url: http.url.clone(),
                headers: http.headers.iter().map(header).collect(),
            },
            McpServer::Stdio(stdio) => McpServerConfig::Stdio {
                name: stdio.name.clone(),
                command: stdio.command.0.clone(),
                args: stdio.args.clone(),
                env: stdio.env.iter().map(env_variable).collect(),
            },
            other => McpServerConfig::Unknown(serde_json::to_value(other).unwrap_or_default()),
        })
        .collect()
}

fn header(header: &HttpHeader) -> NameValue {
    NameValue {
        name: header.name.clone(),
        value: header.value.clone(),
    }
}

fn env_variable(variable: &EnvVariable) -> NameValue {
    NameValue {
        name: variable.name.clone(),
        value: variable.value.clone(),
    }
}

pub(super) fn listed(summary: SessionSummary) -> ListedSession {
    ListedSession::new(summary.id.0, summary.cwd)
        .title(summary.title)
        .updated_at(summary.updated_at.and_then(iso_from_epoch_ms))
}

/// A maki peer's `replayFrom: { type: "_sh.maki/seq", epoch, seq }`.
pub(super) fn resume_point(replay: &OtherReplayFrom) -> Result<ResumePoint, RpcError> {
    let epoch = replay.fields.get(EPOCH_FIELD).and_then(Value::as_str);
    let seq = replay.fields.get(SEQ_FIELD).and_then(Value::as_u64);
    match (epoch, seq) {
        (Some(epoch), Some(seq)) => Ok(ResumePoint {
            epoch: LogEpoch(epoch.to_owned()),
            seq: Seq(seq),
        }),
        _ => Err(invalid_params(&BAD_RESUME_POINT)),
    }
}

/// The page a provider signs in on, scoped to the session that needs it or
/// the `auth/login` that asked for it. Only the URL and a device code
/// travel: the credentials stay on the host (decision 9).
pub(super) fn sign_in(
    scope: impl Into<ElicitationScope>,
    elicitation: &str,
    provider: &str,
    url: &str,
    code: Option<&str>,
) -> CreateElicitationRequest {
    let message = match code {
        Some(code) => format!("{SIGN_IN} {provider} {DEVICE_CODE} {code}"),
        None => format!("{SIGN_IN} {provider}"),
    };
    CreateElicitationRequest::new(
        ElicitationUrlMode::new(scope, elicitation.to_owned(), url.to_owned()),
        message,
    )
}

#[cfg(test)]
mod tests {
    use agent_client_protocol_schema::v2::ElicitationSessionScope;
    use maki_protocol::ImageMediaType;
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::v2::codec::SEQ_REPLAY;

    const TEXT: &str = "fix the build";
    const URI: &str = "file:///work/src/main.rs";
    const IMAGE_DATA: &str = "iVBORw0KGgo=";
    const PNG: &str = "image/png";
    const EPOCH: &str = "e-1";
    const SEQ: u64 = 7;
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const ASK: &str = "a-1";
    const PROVIDER: &str = "openai";
    const URL: &str = "https://auth.openai.com/device";
    const CODE: &str = "ABCD-1234";
    const URL_MODE: &str = "url";

    fn blocks(value: Value) -> Vec<ContentBlock> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_prompt_reads_as_v1_reads_it() {
        let prompt = blocks(json!([
            {"type": "text", "text": TEXT},
            {"type": "resource_link", "name": "main.rs", "uri": URI},
            {"type": "image", "data": IMAGE_DATA, "mimeType": PNG},
        ]));

        let input = prompt_input(&prompt).unwrap();

        assert_eq!(input.text, format!("{TEXT}\n[Resource: {URI}]"));
        assert_eq!(
            input.images,
            [Image {
                media_type: ImageMediaType::Png,
                data: IMAGE_DATA.into(),
            }]
        );
    }

    #[test]
    fn audio_is_refused() {
        let prompt =
            blocks(json!([{"type": "audio", "data": IMAGE_DATA, "mimeType": "audio/wav"}]));
        assert!(prompt_input(&prompt).is_err());
    }

    #[test_case(json!({"epoch": EPOCH, "seq": SEQ}), true ; "whole")]
    #[test_case(json!({"epoch": EPOCH}), false ; "no_seq")]
    #[test_case(json!({"seq": SEQ}), false ; "no_epoch")]
    #[test_case(json!({"epoch": EPOCH, "seq": EPOCH}), false ; "seq_not_a_number")]
    fn a_resume_point_needs_both_halves(fields: Value, readable: bool) {
        let mut replay = fields;
        replay["type"] = json!(SEQ_REPLAY);
        let replay: OtherReplayFrom = serde_json::from_value(replay).unwrap();

        let point = resume_point(&replay);

        assert_eq!(point.is_ok(), readable);
        if let Ok(point) = point {
            assert_eq!(point.epoch, LogEpoch(EPOCH.into()));
            assert_eq!(point.seq, Seq(SEQ));
        }
    }

    #[test_case(None ; "browser")]
    #[test_case(Some(CODE) ; "device_code")]
    fn a_sign_in_page_carries_its_url_and_code_alone(code: Option<&str>) {
        let page = sign_in(
            ElicitationSessionScope::new(SESSION.to_owned()),
            ASK,
            PROVIDER,
            URL,
            code,
        );
        let page = serde_json::to_value(page).unwrap();

        assert_eq!(page["mode"], URL_MODE);
        assert_eq!(page["url"], URL);
        assert_eq!(page["sessionId"], SESSION);
        assert_eq!(page["elicitationId"], ASK);
        let message = page["message"].as_str().unwrap();
        assert!(message.contains(PROVIDER));
        assert_eq!(message.contains(CODE), code.is_some());
    }
}
