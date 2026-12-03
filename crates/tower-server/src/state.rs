//! Shared server state: pool, event log, config, driver (D§3).

use std::sync::Arc;

use sqlx::SqlitePool;
use tower_driver::Harness;

use crate::config::Config;
use crate::storage::EventLog;

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

pub struct Inner {
    pub pool: SqlitePool,
    pub events: EventLog,
    pub config: Config,
    pub token: String,
    pub driver: Arc<dyn Harness>,
    pub started_at: i64,
    /// Serializes every write to workflow run and step rows (D§9.7):
    /// routes, the event consumer, and reconciliation all take it.
    pub workflow_lock: tokio::sync::Mutex<()>,
    /// Live exec steps (decision: workflows §2): the runner's abort handle
    /// per step. Run cancel aborts it (the child is killed on drop);
    /// reconcile fails a running exec step that is not here.
    pub execs:
        std::sync::Mutex<std::collections::HashMap<tower_core::StepId, tokio::task::AbortHandle>>,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    pub fn new(
        pool: SqlitePool,
        events: EventLog,
        config: Config,
        token: String,
        driver: Arc<dyn Harness>,
    ) -> Self {
        Self(Arc::new(Inner {
            pool,
            events,
            config,
            token,
            driver,
            started_at: tower_core::now_ms(),
            workflow_lock: tokio::sync::Mutex::new(()),
            execs: std::sync::Mutex::default(),
        }))
    }
}
