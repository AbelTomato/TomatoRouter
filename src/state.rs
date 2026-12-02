use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use arc_swap::ArcSwap;

use crate::config::Config;
use crate::metrics::Metrics;
use crate::provider::ProviderRegistry;
use crate::router::ModelRouter;

/// Immutable snapshot of everything a configuration reload can replace.
///
/// `config`, `providers`, `router` and `api_keys` are swapped together on
/// purpose: a request that loaded a new `router` but an old `providers`
/// registry would resolve provider ids that do not exist and fail with a 500.
/// One `ArcSwap<Runtime>` gives every request a consistent view.
pub struct Runtime {
    pub config: Arc<Config>,
    pub providers: Arc<ProviderRegistry>,
    pub router: Arc<ModelRouter>,
    pub api_keys: Arc<Vec<String>>,
}

impl Runtime {
    pub fn build(config: Config) -> Result<Self> {
        let api_keys = Arc::new(config.resolved_server_api_keys()?);
        let providers = Arc::new(ProviderRegistry::build(&config)?);
        let router = Arc::new(ModelRouter::new(&config, &providers)?);
        Ok(Self {
            config: Arc::new(config),
            providers,
            router,
            api_keys,
        })
    }
}

/// A process-wide shutdown trigger shared by `main`, `/admin/shutdown` and the
/// parent-process watcher. `watch` is used instead of `oneshot` because every
/// holder needs to observe the same signal.
#[derive(Clone)]
pub struct Shutdown {
    tx: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    pub fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// Idempotent: repeated calls keep the channel in the triggered state.
    ///
    /// `send_replace` is used instead of `send` because `send` refuses to update
    /// the value when no receiver exists yet, which is exactly the startup case.
    pub fn trigger(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_triggered(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves as soon as the shutdown has been triggered.
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        // A send error means every receiver is gone, which cannot happen while
        // `self` is alive; either way there is nothing left to wait for.
        let _ = rx.changed().await;
    }
}

#[derive(Clone)]
pub struct AppState {
    runtime: Arc<ArcSwap<Runtime>>,
    pub metrics: Arc<Metrics>,
    pub started_at: SystemTime,
    /// Identifies this process instance across restarts. Desk uses it to tell
    /// "same Router" from "a new Router on the same port".
    pub instance_id: String,
    /// The file `/admin/reload` re-reads. Empty when the state was built by a
    /// test harness, in which case reload is rejected.
    pub config_path: PathBuf,
    pub shutdown: Shutdown,
}

impl AppState {
    pub fn new(config: Config, config_path: impl Into<PathBuf>) -> Result<Self> {
        let runtime = Runtime::build(config)?;
        Ok(Self {
            runtime: Arc::new(ArcSwap::from_pointee(runtime)),
            metrics: Arc::new(Metrics::default()),
            started_at: SystemTime::now(),
            instance_id: uuid::Uuid::new_v4().to_string(),
            config_path: config_path.into(),
            shutdown: Shutdown::new(),
        })
    }

    /// Load one consistent snapshot. Call this once per request and use the
    /// returned `Runtime` for the whole request lifetime.
    pub fn runtime(&self) -> Arc<Runtime> {
        self.runtime.load_full()
    }

    /// Replace the snapshot atomically. In-flight requests keep the snapshot
    /// they already loaded and finish against it.
    pub fn replace_runtime(&self, runtime: Runtime) {
        self.runtime.store(Arc::new(runtime));
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.started_at
            .elapsed()
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    pub fn started_at_unix(&self) -> u64 {
        self.started_at
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    /// Short form used in logs and `/healthz`.
    pub fn instance_id_short(&self) -> &str {
        self.instance_id.get(..8).unwrap_or(&self.instance_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_is_observed_after_trigger() {
        let shutdown = Shutdown::new();
        assert!(!shutdown.is_triggered());
        shutdown.trigger();
        assert!(shutdown.is_triggered());
    }

    #[test]
    fn instance_id_is_stable_and_short_form_is_eight_chars() {
        let config: Config = toml::from_str(
            r#"
            [[providers]]
            id = "relay"
            base_url = "https://relay.example/v1"
            api_key = "sk-test"
            "#,
        )
        .unwrap();
        let state = AppState::new(config, "config/tomato.toml").unwrap();
        assert_eq!(state.instance_id_short().len(), 8);
        assert_eq!(state.instance_id_short(), &state.instance_id[..8]);
    }
}
