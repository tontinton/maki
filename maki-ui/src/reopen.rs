//! How a tab gets its session again on the next host: after a `/reload` in this process, and
//! after any other host ended.

use maki_acp::router::plain_line;
use maki_protocol::{
    ApiError, Mode, OpenSession, RejectCode, SessionApi, SessionId, SessionInfo, StartConfig,
};

use crate::app::session::policy;
use crate::{OpenedTab, TabLeft};

const LOST_SETTING: &str = "A tab could not keep a setting:";

/// A tab on its session again, and what the user has to hear of a setting that is gone.
pub type Reopened = (OpenedTab, Option<String>);

impl TabLeft {
    fn session(&self) -> SessionId {
        SessionId(self.id.to_string())
    }

    /// Asks for its session as the file has it, with the settings in there. None of this tab
    /// goes along, least of all a yolo, as the rules that were there with it may be gone.
    pub fn resume(&self) -> OpenSession {
        OpenSession::Resume {
            id: self.session(),
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    /// Goes on with what `host` said to [`Self::resume`]. A session that never had a message
    /// has no file, and starts anew under its id.
    pub async fn reopened(
        &self,
        host: &dyn SessionApi,
        resumed: Result<SessionInfo, ApiError>,
    ) -> Result<Reopened, ApiError> {
        match resumed {
            Ok(session) => Ok((session.into(), None)),
            Err(ApiError::NotFound { .. }) if !self.has_messages => {
                self.anew(host, Some(self.session())).await
            }
            Err(error) => Err(error),
        }
    }

    /// A session with nothing in it but what the tab had, less what the host does not take any
    /// more, like the model of a package that is gone.
    pub async fn anew(
        &self,
        host: &dyn SessionApi,
        id: Option<SessionId>,
    ) -> Result<Reopened, ApiError> {
        let mut config = self.config.clone();
        if let Some(Mode::Plan { path }) = &mut config.mode {
            // Most blank tabs have only the name of a file yet, and the next name does as well.
            // So it does for a file of another machine.
            path.take_if(|path| !path.exists());
        }
        let mut notice = None;
        loop {
            let request = OpenSession::New {
                id: id.clone(),
                cwd: self.cwd.clone(),
                policy: policy(),
                config: config.clone(),
                mcp_servers: Vec::new(),
            };
            let error = match host.open(request).await {
                Ok(session) => {
                    let draft = Some(self.draft.clone());
                    let tab = OpenedTab {
                        draft,
                        ..session.into()
                    };
                    return Ok((tab, notice));
                }
                Err(error) => error,
            };
            let mut fewer = config.clone();
            let why = match &error {
                ApiError::Rejected {
                    code: RejectCode::UnknownModel,
                    message,
                } => {
                    fewer.model = None;
                    message
                }
                ApiError::Rejected {
                    code: RejectCode::InvalidValue,
                    message,
                } => {
                    fewer = StartConfig::default();
                    message
                }
                _ => return Err(error),
            };
            if fewer == config {
                return Err(error);
            }
            config = fewer;
            notice = Some(plain_line(&format!("{LOST_SETTING} {why}")));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::test_app;

    use super::*;

    /// Its rules went with the host, and one of them may have been a deny. The file says what
    /// of its settings comes back.
    #[test]
    fn a_stored_session_is_asked_for_without_the_yolo_of_its_tab() {
        let left = TabLeft {
            config: StartConfig {
                yolo: Some(true),
                ..StartConfig::default()
            },
            ..test_app().tab_left()
        };
        let OpenSession::Resume { id, config, .. } = left.resume() else {
            panic!("a tab goes on with its session");
        };
        assert_eq!(id.0, left.id.to_string());
        assert_eq!(config, StartConfig::default());
    }
}
