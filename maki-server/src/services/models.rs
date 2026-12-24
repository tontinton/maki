use std::sync::Arc;

use maki_config::ModelPolicy;
use maki_providers::provider::{available_model_specs, fetch_all_models};
use tokio::sync::watch;

/// The model specs a session can switch to.
#[derive(Debug, Default)]
pub struct ModelCatalog {
    specs: Vec<String>,
}

impl ModelCatalog {
    pub fn new(specs: Vec<String>) -> Self {
        Self { specs }
    }

    pub fn specs(&self) -> &[String] {
        &self.specs
    }

    /// Discovery lands in batches after a frontend built its selector from
    /// the offline list, so a batch adds to the list rather than replacing
    /// it. `true` when it added something worth announcing.
    pub fn merge(&mut self, batch: Vec<String>) -> bool {
        let known = self.specs.len();
        for spec in batch {
            if !self.specs.contains(&spec) {
                self.specs.push(spec);
            }
        }
        self.specs.len() != known
    }
}

/// Starts with what the static manifests know. They miss providers that only
/// list their models over the wire (OpenRouter and friends), so the same
/// discovery the TUI runs happens here, in the background. Each batch lands the
/// moment it is there: the slowest source is a cold catalog download, and a
/// provider the user could already pick from should not wait behind it.
pub fn discover(policy: Arc<ModelPolicy>) -> watch::Receiver<ModelCatalog> {
    let offline = ModelCatalog::new(available_model_specs(&policy));
    let (catalog, known) = watch::channel(offline);
    tokio::spawn(async move {
        fetch_all_models(&policy, |batch| {
            catalog.send_if_modified(|catalog| catalog.merge(batch.models));
        })
        .await;
    });
    known
}
