use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::cli::Cli;
use crate::db::{DbSnapshot, DbState, Record};
use crate::error::ApiError;
use crate::id::ResourceId;
use crate::routes::RouteTable;
use crate::watch::DbWatcher;

const READ_ONLY_MESSAGE: &str = "Database is read-only";

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    delay_ms: u64,
    static_dir: Option<PathBuf>,
    no_cors: bool,
    read_only: bool,
}

impl RuntimeConfig {
    pub fn from_cli(cli: &Cli) -> Self {
        Self {
            delay_ms: cli.delay_ms,
            static_dir: cli.static_dir.clone(),
            no_cors: cli.no_cors,
            read_only: cli.read_only,
        }
    }

    pub fn delay(&self) -> Duration {
        Duration::from_millis(self.delay_ms)
    }

    pub fn static_dir(&self) -> Option<&Path> {
        self.static_dir.as_deref()
    }

    pub fn cors_enabled(&self) -> bool {
        !self.no_cors
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }
}

#[derive(Debug)]
struct StateInner {
    db: Arc<DbState>,
    routes: RouteTable,
    config: RuntimeConfig,
    watcher: Option<DbWatcher>,
}

#[derive(Debug, Clone)]
pub struct AppState {
    inner: Arc<StateInner>,
}

impl AppState {
    pub fn from_cli(
        cli: &Cli,
        db: impl Into<Arc<DbState>>,
        routes: RouteTable,
    ) -> Self {
        let watch_path = cli.watch.then(|| cli.db.clone());
        Self::new(
            db,
            routes,
            RuntimeConfig::from_cli(cli),
            watch_path,
        )
    }

    pub fn new(
        db: impl Into<Arc<DbState>>,
        routes: RouteTable,
        config: RuntimeConfig,
        watch_path: Option<PathBuf>,
    ) -> Self {
        let db = db.into();
        let watcher = watch_path.map(|path| DbWatcher::new(path, Arc::clone(&db)));

        Self {
            inner: Arc::new(StateInner {
                db,
                routes,
                config,
                watcher,
            }),
        }
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.inner.config
    }

    pub fn routes(&self) -> &RouteTable {
        &self.inner.routes
    }

    pub fn refresh_watch(&self) {
        if let Some(watcher) = &self.inner.watcher {
            watcher.check();
        }
    }

    pub fn snapshot(&self) -> Arc<DbSnapshot> {
        self.refresh_watch();
        self.inner.db.snapshot()
    }

    pub fn create_record(
        &self,
        collection_name: &str,
        record: Record,
    ) -> Result<Record, ApiError> {
        self.prepare_write()?;
        self.inner.db.create_record(collection_name, record)
    }

    pub fn replace_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
        replacement: Record,
    ) -> Result<Record, ApiError> {
        self.prepare_write()?;
        self.inner
            .db
            .replace_record(collection_name, path_id, replacement)
    }

    pub fn patch_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
        patch: Record,
    ) -> Result<Record, ApiError> {
        self.prepare_write()?;
        self.inner.db.patch_record(collection_name, path_id, patch)
    }

    pub fn delete_record(
        &self,
        collection_name: &str,
        path_id: &ResourceId,
    ) -> Result<Record, ApiError> {
        self.prepare_write()?;
        self.inner.db.delete_record(collection_name, path_id)
    }

    fn prepare_write(&self) -> Result<(), ApiError> {
        self.refresh_watch();
        if self.inner.config.read_only() {
            return Err(ApiError::method_not_allowed(READ_ONLY_MESSAGE));
        }
        Ok(())
    }
}
