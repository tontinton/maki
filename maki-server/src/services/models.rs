use std::sync::Arc;

use maki_config::ModelPolicy;
use maki_providers::provider::{available_model_specs, fetch_all_models};

/// The model specs a session can switch to.
#[derive(Debug, Default)]
pub struct ModelCatalog {
    specs: Vec<String>,
}

impl ModelCatalog {
    /// What the static manifests know, before any discovery lands.
    pub fn offline(policy: &ModelPolicy) -> Self {
        Self {
            specs: available_model_specs(policy),
        }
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

/// Static manifests miss providers that only list their models over the wire
/// (OpenRouter and friends), so the same discovery the TUI runs happens here,
/// in the background. Each batch goes to `on_batch` the moment it lands: the
/// slowest source is a cold catalog download, and a provider the user could
/// already pick from should not wait behind it.
pub fn discover(policy: Arc<ModelPolicy>, mut on_batch: impl FnMut(Vec<String>) + Send + 'static) {
    tokio::spawn(async move {
        fetch_all_models(&policy, |batch| on_batch(batch.models), None).await;
    });
}
