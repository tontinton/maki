//! The model of a tab, and what a login or a setting of this machine changes about it.

use std::collections::BTreeMap;
use std::sync::Arc;

use color_eyre::Result;
use maki_config::ModelPolicy;
use maki_protocol::ConfigChange;
use maki_providers::provider::login_model;
use maki_providers::{Model, ModelTier, model_registry};
use tokio_util::task::AbortOnDropHandle;

use super::EventLoop;

const MODEL_POLICY_ERR: &str = "Model is not allowed by policy";
const INVALID_MODEL_ERR: &str = "Invalid model";

/// What a tab shows and the host is asked to run. Only the host connects
/// it, so a provider it cannot reach shows on the session's next run.
pub(super) fn resolve_model(policy: &ModelPolicy, spec: &str) -> Result<Model, String> {
    if !policy.allows(spec) {
        return Err(format!("{MODEL_POLICY_ERR}: {spec}"));
    }
    Model::from_spec(spec).map_err(|e| format!("{INVALID_MODEL_ERR}: {e}"))
}

impl EventLoop<'_> {
    /// The host connects the model at the session's next run. One it
    /// cannot reach fails that run, and the tab takes back the model the
    /// session kept.
    ///
    /// It is the one explicit pick here, which is why it alone writes the last-used file.
    /// Opening an old session must not change what the next `maki` starts on.
    pub(super) fn change_model(&mut self, idx: usize, spec: String) {
        self.sessions[idx].login = None;
        match self.ctx.pick_model(spec) {
            Ok(model) => self.sessions[idx].app.change(ConfigChange::Model { model }),
            Err(error) => self.focused_app().flash(error),
        }
    }

    fn reread_model(&mut self, idx: usize) {
        let spec = self.sessions[idx].app.state.model.spec();
        if let Some(own) = &self.ctx.client.own_host
            && let Ok(model) = resolve_model(&own.model_policy, &spec)
        {
            self.sessions[idx].app.state.update_model(&model);
        }
    }

    /// New provider settings or a login: every tab on the model reads it
    /// again, and its session connects again at its next run.
    pub(super) fn reconnect_models(&mut self, on_provider: Option<&str>) {
        for idx in 0..self.sessions.len() {
            let rt = &self.sessions[idx];
            let model = &rt.app.state.model;
            if on_provider.is_some_and(|slug| *model.provider != *slug) {
                continue;
            }
            let model = model.spec();
            rt.end.queue.configure(ConfigChange::Model { model });
            self.reread_model(idx);
        }
    }

    /// Re-login reconnects every tab on the provider, not just the focused
    /// one. A tab the user has not looked at would otherwise keep using the
    /// credentials that just failed.
    pub(super) fn refresh_provider(&mut self, slug: String) {
        let idx = self.focused;
        let focused_stays = *self.sessions[idx].app.state.model.provider == *slug;
        self.reconnect_models(Some(&slug));
        if focused_stays {
            return;
        }
        let Some(builtin) = maki_config::providers::builtin_provider(&slug) else {
            return;
        };
        match builtin.default_model {
            Some(spec) => self.change_model(idx, spec.to_owned()),
            None => {
                let Some(own) = &self.ctx.client.own_host else {
                    return;
                };
                let policy = Arc::clone(&own.model_policy);
                let lookup = tokio::spawn(async move { login_model(&slug, &policy).await });
                self.sessions[idx].login = Some(AbortOnDropHandle::new(lookup));
            }
        }
    }

    pub(super) fn persist_tiers(&self, overrides: BTreeMap<ModelTier, String>) {
        self.ctx
            .client
            .state_writer
            .persist(move |dir| model_registry::persist_overrides(dir, &overrides));
    }
}
