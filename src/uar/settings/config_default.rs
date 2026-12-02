//! Reconcile the watched default for YAML-owned, already configured providers.

use crate::config::AppConfig;
use crate::config_manager::ConfigError;
use crate::llm::ProviderRegistry;
use crate::uar::persistence::providers::postgres::PostgresProvider;
use crate::uar::settings::SettingsManager;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
pub(crate) struct LiveConfigDefault {
    pub(crate) pool: sqlx::PgPool,
    pub(crate) registry: Arc<ProviderRegistry>,
    pub(crate) settings: Arc<SettingsManager>,
    pub(crate) run_manager: Arc<crate::uar::runtime::manager::RunManager>,
}

impl LiveConfigDefault {
    pub(crate) async fn reconcile(
        &self,
        before: &AppConfig,
        after: &AppConfig,
    ) -> Result<(), ConfigError> {
        self.apply(before, after).await.map_err(|_| ConfigError::LiveDefault)
    }

    async fn apply(&self, before: &AppConfig, after: &AppConfig) -> anyhow::Result<()> {
        let (Some((previous, _)), Some((next, model))) =
            (before.llm.model.split_once('/'), after.llm.model.split_once('/'))
        else {
            return Ok(());
        };
        if previous == next
            || !before.providers.iter().any(|p| p.id == previous)
            || !before.providers.iter().any(|p| p.id == next)
            || !after.providers.iter().any(|p| p.id == next)
        {
            return Ok(());
        }

        let _administration = self.registry.administration_guard().await;
        if self.registry.default_id().await.as_deref() != Some(previous) {
            return Ok(());
        }
        let Some((transaction, row)) =
            PostgresProvider::stage_config_default(&self.pool, previous, next).await?
        else {
            // The current row may belong to an operator or another writer.
            return Ok(());
        };
        tracing::info!(name: "config.default.staged", "Watched provider default staged");

        if self.activate(next, model).await.is_err() {
            tracing::warn!(name: "config.default.activation_failed", "Watched provider activation failed");
            transaction.rollback().await?;
            anyhow::bail!("provider activation rejected");
        }

        self.registry
            .commit_config_default(previous, next, self.settings.commit_config_default(transaction, row))
            .await
    }

    async fn activate(&self, id: &str, model: &str) -> anyhow::Result<()> {
        let provider = self.registry.get(id).await
            .ok_or_else(|| anyhow::anyhow!("default provider is unavailable"))?;
        anyhow::ensure!(
            provider.default_model.as_deref() == Some(model),
            "the requested model is not the configured default of the selected provider"
        );
        self.run_manager.target_sources().verified_model(&format!("{id}/{model}")).await
            .map_err(|_| anyhow::anyhow!("default model verification is unavailable"))?;
        let resolved = self.registry.resolve_to_llm_config(id, model).await
            .ok_or_else(|| anyhow::anyhow!("default route could not be resolved"))?;
        probe_local_model_catalog(resolved.base_url.as_deref()).await
    }
}

/// Probe only literal loopback OpenAI-compatible endpoints. Remote providers
/// are checked by route resolution and receive no extra network request.
async fn probe_local_model_catalog(base: Option<&str>) -> anyhow::Result<()> {
    let Some(mut url) = base.and_then(|base| reqwest::Url::parse(base).ok()) else {
        return Ok(());
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .is_some_and(|address| address.is_loopback())
    {
        return Ok(());
    }
    anyhow::ensure!(url.username().is_empty() && url.password().is_none(), "invalid probe URL");
    let path = format!("{}/models", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(750))
        .build()?
        .get(url)
        .send()
        .await?;
    anyhow::ensure!(response.status().is_success(), "provider activation probe failed");
    Ok(())
}
