//! For a host that starts although nobody has signed in to a provider on its machine. Its
//! sessions open and say so, and go on as soon as somebody did.

use std::sync::Arc;

use maki_agent::AgentError;
use maki_agent::headless::Connector;
use maki_providers::provider::{BoxFuture, Provider, from_model_async};
use maki_providers::{Model, Timeouts};
use tokio::sync::OnceCell;

/// The notice of a session, and the answer to each of its prompts.
pub const NO_MODEL: &str = "There is no model yet, as this host has no login for a provider. Type /login in the TUI, or run maki auth login on its machine";

/// Looks for the model to start on, as the process did in vain.
pub type FindModel = Box<dyn Fn() -> BoxFuture<'static, Option<Model>> + Send + Sync>;

pub struct FirstLogin {
    /// The model the sessions name until one is found. Nobody asked for it.
    placeholder: String,
    find: FindModel,
    found: OnceCell<Model>,
}

impl FirstLogin {
    pub fn new(placeholder: &Model, find: FindModel) -> Self {
        Self {
            placeholder: placeholder.spec(),
            find,
            found: OnceCell::new(),
        }
    }

    /// Looks each time until there is one.
    pub(crate) async fn model(&self) -> Option<Model> {
        let look = || async { (self.find)().await.ok_or(()) };
        self.found.get_or_try_init(look).await.ok().cloned()
    }

    /// What a session on `model` goes on with after a login.
    pub(crate) async fn instead_of(&self, model: String) -> String {
        if model != self.placeholder {
            return model;
        }
        self.model().await.map_or(model, |found| found.spec())
    }
}

impl Connector for FirstLogin {
    fn connect<'a>(
        &'a self,
        model: &'a mut Model,
        timeouts: Timeouts,
    ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
        Box::pin(async move {
            if model.spec() == self.placeholder && self.model().await.is_none() {
                return Err(AgentError::NotConfigured {
                    message: NO_MODEL.into(),
                });
            }
            from_model_async(model, timeouts).await.map(Arc::from)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    const PLACEHOLDER: &str = "anthropic/claude-sonnet-4-20250514";
    const FOUND: &str = "anthropic/claude-sonnet-4-5";
    const PICKED: &str = "ollama/qwen3";
    const CONNECTED: &str = "a session without a model connected to one";

    #[tokio::test]
    async fn sessions_go_on_with_the_model_of_the_first_login() {
        let is_signed_in = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&is_signed_in);
        let find: FindModel = Box::new(move || {
            let found = seen.load(Ordering::Relaxed);
            let found = found.then(|| Model::from_spec(FOUND).unwrap());
            Box::pin(async move { found })
        });
        let mut model = Model::from_spec(PLACEHOLDER).unwrap();
        let login = FirstLogin::new(&model, find);

        let refused = login.connect(&mut model, Timeouts::default()).await;
        let refused = refused.err().expect(CONNECTED);
        assert_eq!(refused.user_message(), NO_MODEL);
        assert_eq!(login.instead_of(PLACEHOLDER.into()).await, PLACEHOLDER);

        is_signed_in.store(true, Ordering::Relaxed);
        assert_eq!(login.instead_of(PLACEHOLDER.into()).await, FOUND);
        assert_eq!(login.instead_of(PICKED.into()).await, PICKED);
    }
}
