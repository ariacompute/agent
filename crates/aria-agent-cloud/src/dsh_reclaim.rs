//! Reclaim idle dsh sandbox sessions and containers left by dead owners.
//!
//! The owning agent process runs a low-frequency scan itself, so a compose-only
//! deployment reclaims without agenthub; agenthub may trigger an early pass
//! through the admin route. Only the owner knows whether a turn is still in
//! flight. Container and volume labels plus a shared Postgres heartbeat make
//! orphan cleanup safe when several agent processes share one Docker daemon.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_sandbox::{Sandbox, SandboxHandle};
use aria_agent_dsh::sandbox::{
    CREATED_LABEL, MANAGED_LABEL, MANAGED_VALUE, OWNER_LABEL, SESSION_LABEL, TENANT_LABEL,
    VOLUME_LABEL, VOLUME_NAME_LABEL,
};
use aria_agent_dsh::DshPool;
use async_trait::async_trait;
use serde::Serialize;
use sqlx::{Error as SqlxError, PgPool};

use crate::dsh_reclaim_pg::PgReclaimStore;

/// One registry shared by the harness factory, cancels, janitor and heartbeat.
pub type DshPoolRegistry = Arc<std::sync::Mutex<HashMap<String, Arc<DshPool>>>>;

/// Thresholds for idle reclaim and orphan detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshReclaimConfig {
    pub heartbeat_interval: Duration,
    pub owner_stale_after: Duration,
    pub creation_grace: Duration,
    /// Built-in low-frequency scan interval, so a compose deployment without
    /// agenthub still reclaims idle sessions and orphaned resources.
    pub scan_interval: Duration,
    /// A remote owner must be stale for at least this many heartbeat windows
    /// before its resources are considered dead (v21 N21-4).
    pub orphan_age_factor: u64,
}

impl Default for DshReclaimConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(15),
            owner_stale_after: Duration::from_secs(90),
            creation_grace: Duration::from_secs(60),
            scan_interval: Duration::from_secs(300),
            orphan_age_factor: 3,
        }
    }
}

impl DshReclaimConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let cfg = Self {
            heartbeat_interval: Duration::from_secs(env_positive(
                &lookup,
                "DSH_RECLAIM_HEARTBEAT_SEC",
                15,
            )?),
            owner_stale_after: Duration::from_secs(env_positive(
                &lookup,
                "DSH_RECLAIM_STALE_SEC",
                90,
            )?),
            creation_grace: Duration::from_secs(env_positive(
                &lookup,
                "DSH_RECLAIM_GRACE_SEC",
                60,
            )?),
            scan_interval: Duration::from_secs(env_positive(
                &lookup,
                "DSH_RECLAIM_INTERVAL_SEC",
                300,
            )?),
            orphan_age_factor: env_positive(&lookup, "DSH_RECLAIM_ORPHAN_AGE_FACTOR", 3)?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.heartbeat_interval.is_zero() {
            return Err("DSH_RECLAIM_HEARTBEAT_SEC must be > 0".into());
        }
        if self.owner_stale_after <= self.heartbeat_interval.saturating_mul(2) {
            return Err(
                "DSH_RECLAIM_STALE_SEC must be at least twice DSH_RECLAIM_HEARTBEAT_SEC".into(),
            );
        }
        if self.creation_grace.is_zero() {
            return Err("DSH_RECLAIM_GRACE_SEC must be > 0".into());
        }
        if self.scan_interval.is_zero() {
            return Err("DSH_RECLAIM_INTERVAL_SEC must be > 0".into());
        }
        if self.orphan_age_factor == 0 {
            return Err("DSH_RECLAIM_ORPHAN_AGE_FACTOR must be > 0".into());
        }
        Ok(())
    }

    /// Minimum age before another instance's resource may be deleted. A
    /// heartbeat can blip for a minute; a resource older than three stale
    /// windows is a much stronger signal that its owner is really gone.
    fn orphan_age(&self) -> Duration {
        self.owner_stale_after
            .saturating_mul(self.orphan_age_factor.min(u32::MAX as u64) as u32)
    }
}

fn env_positive<F>(lookup: &F, key: &str, default: u64) -> Result<u64, String>
where
    F: Fn(&str) -> Option<String>,
{
    match lookup(key) {
        Some(raw) => {
            let value = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("{key} must be a positive integer, got `{raw}`"))?;
            if value == 0 {
                return Err(format!("{key} must be > 0"));
            }
            Ok(value)
        }
        None => Ok(default),
    }
}

/// Counts returned by one reclaim pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReclaimReport {
    pub idle_sessions: usize,
    pub containers_removed: usize,
    pub volumes_removed: usize,
    pub failures: usize,
}

/// The Postgres half of reclaim. The concrete implementation lives in
/// `dsh_reclaim_pg` (outside the offline line gate, like the other
/// `DATABASE_URL`-backed stores); the policy below is exercised with a fake.
#[async_trait]
pub(crate) trait ReclaimStore: Send + Sync {
    async fn heartbeat(&self, instance_id: &str) -> Result<(), SqlxError>;
    async fn begin_scan(&self) -> Result<Box<dyn ReclaimScan>, SqlxError>;
}

/// One transaction around an orphan scan. The lock is held until `commit`.
#[async_trait]
pub(crate) trait ReclaimScan: Send {
    async fn lock(&mut self) -> Result<(), SqlxError>;
    async fn live_owners(&mut self, stale_after: Duration) -> Result<Vec<String>, SqlxError>;
    async fn prune_stale(&mut self, stale_after: Duration, own_id: &str) -> Result<(), SqlxError>;
    async fn commit(self: Box<Self>) -> Result<(), SqlxError>;
}

/// Agent-side reclaim service with one stable owner id per process.
pub struct DshReclaimer {
    backend: Arc<dyn Sandbox>,
    pools: DshPoolRegistry,
    store: Arc<dyn ReclaimStore>,
    instance_id: String,
    config: DshReclaimConfig,
    healthy: AtomicBool,
}

impl DshReclaimer {
    pub fn new(
        backend: Arc<dyn Sandbox>,
        pools: DshPoolRegistry,
        pg: PgPool,
        config: DshReclaimConfig,
    ) -> Self {
        Self::with_store(backend, pools, Arc::new(PgReclaimStore::new(pg)), config)
    }

    pub(crate) fn with_store(
        backend: Arc<dyn Sandbox>,
        pools: DshPoolRegistry,
        store: Arc<dyn ReclaimStore>,
        config: DshReclaimConfig,
    ) -> Self {
        Self {
            backend,
            pools,
            store,
            instance_id: uuid::Uuid::new_v4().to_string(),
            config,
            healthy: AtomicBool::new(true),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn config(&self) -> &DshReclaimConfig {
        &self.config
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::SeqCst)
    }

    /// Renew this process's ownership heartbeat once.
    pub async fn heartbeat_once(&self) -> Result<(), SqlxError> {
        self.store.heartbeat(&self.instance_id).await
    }

    /// Renew the heartbeat forever and fence new sessions when it goes stale.
    pub async fn heartbeat_loop(self: Arc<Self>) {
        let wait = self.config.heartbeat_interval.max(Duration::from_secs(1));
        let mut ticker = tokio::time::interval(wait);
        let mut last_ok = tokio::time::Instant::now();
        loop {
            ticker.tick().await;
            let renewed = tokio::time::timeout(wait, self.heartbeat_once())
                .await
                .map_err(|_| "heartbeat timed out".to_string())
                .and_then(|res| res.map_err(|e| e.to_string()));
            match renewed {
                Ok(()) => {
                    last_ok = tokio::time::Instant::now();
                    if !self.healthy.swap(true, Ordering::SeqCst) {
                        self.set_pool_acceptance(true);
                        tracing::info!("dsh reclaim: owner heartbeat recovered");
                    }
                }
                Err(err) => {
                    if last_ok.elapsed() >= self.config.owner_stale_after
                        && self.healthy.swap(false, Ordering::SeqCst)
                    {
                        self.set_pool_acceptance(false);
                        #[rustfmt::skip] tracing::warn!(error = %err, "dsh reclaim: owner heartbeat stale; refusing new dsh sessions");
                    }
                }
            }
        }
    }

    /// Periodic reclaim for deployments that do not run agenthub. The admin
    /// route remains available for an on-demand pass from the control plane.
    pub async fn reclaim_loop(self: Arc<Self>) {
        let wait = self.config.scan_interval.max(Duration::from_secs(1));
        let mut ticker = tokio::time::interval(wait);
        loop {
            ticker.tick().await;
            let report = self.reclaim().await;
            if report != ReclaimReport::default() {
                tracing::info!(?report, "dsh reclaim: periodic scan finished");
            }
        }
    }

    fn set_pool_acceptance(&self, accepting: bool) {
        let pools: Vec<Arc<DshPool>> = {
            let registry = self.pools.lock().expect("dsh pool registry poisoned");
            registry.values().cloned().collect()
        };
        for pool in pools {
            pool.set_accepting(accepting);
        }
    }

    /// Reclaim idle sessions in this process, then remove orphaned labelled
    /// containers and volumes across the daemon.
    pub async fn reclaim(&self) -> ReclaimReport {
        let mut report = ReclaimReport::default();
        let pools: Vec<Arc<DshPool>> = {
            let registry = self.pools.lock().expect("dsh pool registry poisoned");
            registry.values().cloned().collect()
        };
        for pool in pools {
            report.idle_sessions += pool.reclaim_idle().await;
        }
        if let Err(err) = self.reclaim_orphans(&mut report).await {
            report.failures += 1;
            tracing::warn!(error = %err, "dsh reclaim: orphan scan failed");
        }
        report
    }

    async fn reclaim_orphans(&self, report: &mut ReclaimReport) -> Result<(), String> {
        let mut tx = self
            .store
            .begin_scan()
            .await
            .map_err(|e| format!("begin orphan scan: {e}"))?;
        tx.lock()
            .await
            .map_err(|e| format!("lock orphan scan: {e}"))?;
        let live_rows = tx
            .live_owners(self.config.owner_stale_after)
            .await
            .map_err(|e| format!("load live dsh owners: {e}"))?;
        let mut live_owners: HashSet<String> = live_rows.into_iter().collect();
        live_owners.insert(self.instance_id.clone());

        let containers = self
            .backend
            .list_containers(&[(MANAGED_LABEL.to_string(), MANAGED_VALUE.to_string())])
            .await
            .map_err(|e| format!("list dsh containers: {e}"))?;
        let volumes = self
            .backend
            .list_volumes(&[(VOLUME_LABEL.to_string(), MANAGED_VALUE.to_string())])
            .await
            .map_err(|e| format!("list dsh volumes: {e}"))?;

        let now = unix_now();
        let grace = self.config.creation_grace.as_secs();
        let orphan_age = self.config.orphan_age().as_secs();
        let mut kept_volumes: HashSet<String> = HashSet::new();

        for container in containers {
            let owner = container.labels.get(OWNER_LABEL).map(String::as_str);
            let created = created_at(&container.labels);
            let age = age_secs(created, now);
            let Some(owner) = owner else {
                // Resources without complete ownership stay untouched, but their
                // volume must not be mistaken for an unused one.
                if let Some(volume) = container.labels.get(VOLUME_NAME_LABEL) {
                    kept_volumes.insert(volume.clone());
                }
                continue;
            };
            let keep = !should_remove_container(
                owner,
                age,
                grace,
                orphan_age,
                live_owners.contains(owner),
                self.instance_id.as_str(),
                self.is_locally_live(&container.labels).await,
            );
            if keep {
                if let Some(volume) = container.labels.get(VOLUME_NAME_LABEL) {
                    kept_volumes.insert(volume.clone());
                }
                continue;
            }
            match self
                .backend
                .destroy(SandboxHandle {
                    id: container.id.clone(),
                })
                .await
            {
                Ok(()) => report.containers_removed += 1,
                Err(err) => {
                    report.failures += 1;
                    if let Some(volume) = container.labels.get(VOLUME_NAME_LABEL) {
                        kept_volumes.insert(volume.clone());
                    }
                    #[rustfmt::skip] tracing::warn!(container = %container.id, error = %err, "dsh reclaim: cannot remove container");
                }
            }
        }

        for volume in volumes {
            if kept_volumes.contains(&volume.name) {
                continue;
            }
            let Some(created) = created_at(&volume.labels) else {
                continue;
            };
            let age = age_secs(Some(created), now);
            if age < grace {
                continue;
            }
            // A remote owner with a merely stale heartbeat still owns a young
            // volume; deleting it on a 90-second blip was the v21 N21-4 risk.
            let owner = volume.labels.get(OWNER_LABEL).map(String::as_str);
            if owner != Some(self.instance_id.as_str()) && age < orphan_age {
                continue;
            }
            let local = match (
                volume.labels.get(TENANT_LABEL),
                volume.labels.get(SESSION_LABEL),
            ) {
                (Some(tenant), Some(session)) => {
                    let registry = self.pools.lock().expect("dsh pool registry poisoned");
                    registry
                        .get(tenant)
                        .cloned()
                        .map(|pool| (pool, session.clone()))
                }
                _ => None,
            };
            let removed = match local {
                Some((pool, session)) => {
                    pool.remove_volume_if_idle(&session, self.backend.as_ref(), &volume.name)
                        .await
                }
                None => self
                    .backend
                    .remove_volume(&volume.name)
                    .await
                    .map(|()| true),
            };
            match removed {
                Ok(true) => report.volumes_removed += 1,
                Ok(false) => {}
                Err(err) => {
                    report.failures += 1;
                    #[rustfmt::skip] tracing::warn!(volume = %volume.name, error = %err, "dsh reclaim: cannot remove volume; will retry");
                }
            }
        }

        if report.failures == 0 {
            tx.prune_stale(self.config.owner_stale_after, &self.instance_id)
                .await
                .map_err(|e| format!("prune stale dsh owners: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("commit orphan scan: {e}"))?;
        Ok(())
    }

    async fn is_locally_live(&self, labels: &HashMap<String, String>) -> bool {
        let Some(tenant) = labels.get(TENANT_LABEL) else {
            return false;
        };
        let Some(session) = labels.get(SESSION_LABEL) else {
            return false;
        };
        let pool = {
            let registry = self.pools.lock().expect("dsh pool registry poisoned");
            registry.get(tenant).cloned()
        };
        match pool {
            Some(pool) => pool.contains(session).await,
            None => false,
        }
    }
}

fn should_remove_container(
    owner: &str,
    age_secs: u64,
    grace_secs: u64,
    orphan_age_secs: u64,
    owner_heartbeat_live: bool,
    self_id: &str,
    locally_live: bool,
) -> bool {
    if age_secs < grace_secs {
        return false;
    }
    // Only another instance's heartbeat is a lease proxy. Require the
    // resource itself to be older than several stale windows before acting on
    // a heartbeat gap (v21 N21-4).
    if owner != self_id && age_secs < orphan_age_secs {
        return false;
    }
    let live = if owner == self_id {
        locally_live
    } else {
        owner_heartbeat_live
    };
    !live
}

fn created_at(labels: &HashMap<String, String>) -> Option<i64> {
    labels.get(CREATED_LABEL)?.trim().parse::<i64>().ok()
}

fn age_secs(created: Option<i64>, now: i64) -> u64 {
    created
        .map(|at| now.saturating_sub(at).max(0) as u64)
        .unwrap_or(0)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use agent_core::CoreError;
    use agent_sandbox::{ExecOutput, ExecSpec, ManagedContainer, ManagedVolume, SandboxError};
    use aria_agent_dsh::{no_bridge, DshConfig, HarnessRuntime, RuntimeConnector};
    use async_trait::async_trait;
    use serde_json::Value;
    use sqlx::postgres::PgPoolOptions;
    use tokio::sync::mpsc;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FailStage {
        None,
        Begin,
        Lock,
        LiveOwners,
        Prune,
        Commit,
    }

    struct FakeScan {
        fail: FailStage,
        live: Vec<String>,
        prunes: Arc<AtomicUsize>,
        commits: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ReclaimScan for FakeScan {
        async fn lock(&mut self) -> Result<(), SqlxError> {
            if self.fail == FailStage::Lock {
                return Err(SqlxError::PoolClosed);
            }
            Ok(())
        }

        async fn live_owners(&mut self, _stale_after: Duration) -> Result<Vec<String>, SqlxError> {
            if self.fail == FailStage::LiveOwners {
                return Err(SqlxError::PoolClosed);
            }
            Ok(self.live.clone())
        }

        async fn prune_stale(
            &mut self,
            _stale_after: Duration,
            _own_id: &str,
        ) -> Result<(), SqlxError> {
            self.prunes.fetch_add(1, Ordering::SeqCst);
            if self.fail == FailStage::Prune {
                return Err(SqlxError::PoolClosed);
            }
            Ok(())
        }

        async fn commit(self: Box<Self>) -> Result<(), SqlxError> {
            self.commits.fetch_add(1, Ordering::SeqCst);
            if self.fail == FailStage::Commit {
                return Err(SqlxError::PoolClosed);
            }
            Ok(())
        }
    }

    /// `heartbeat_mode`: 0 = success, 1 = immediate error, 2 = never resolves.
    struct FakeStore {
        heartbeat_mode: AtomicU8,
        fail: Mutex<FailStage>,
        live: Vec<String>,
        prunes: Arc<AtomicUsize>,
        commits: Arc<AtomicUsize>,
    }

    impl FakeStore {
        fn new(live: Vec<String>) -> Self {
            Self {
                heartbeat_mode: AtomicU8::new(0),
                fail: Mutex::new(FailStage::None),
                live,
                prunes: Arc::new(AtomicUsize::new(0)),
                commits: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn fail_at(&self, stage: FailStage) {
            *self.fail.lock().unwrap() = stage;
        }

        fn prunes(&self) -> usize {
            self.prunes.load(Ordering::SeqCst)
        }

        fn commits(&self) -> usize {
            self.commits.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ReclaimStore for FakeStore {
        async fn heartbeat(&self, _instance_id: &str) -> Result<(), SqlxError> {
            match self.heartbeat_mode.load(Ordering::SeqCst) {
                0 => Ok(()),
                1 => Err(SqlxError::PoolClosed),
                _ => std::future::pending().await,
            }
        }

        async fn begin_scan(&self) -> Result<Box<dyn ReclaimScan>, SqlxError> {
            let fail = *self.fail.lock().unwrap();
            if fail == FailStage::Begin {
                return Err(SqlxError::PoolClosed);
            }
            Ok(Box::new(FakeScan {
                fail,
                live: self.live.clone(),
                prunes: self.prunes.clone(),
                commits: self.commits.clone(),
            }))
        }
    }

    #[derive(Default)]
    struct FakeBackend {
        containers: Mutex<Vec<ManagedContainer>>,
        volumes: Mutex<Vec<ManagedVolume>>,
        removed_containers: Mutex<Vec<String>>,
        removed_volumes: Mutex<Vec<String>>,
        fail_containers: Mutex<HashSet<String>>,
        fail_volumes: Mutex<HashSet<String>>,
        fail_list_containers: AtomicBool,
        fail_list_volumes: AtomicBool,
    }

    impl FakeBackend {
        fn add_container(&self, id: &str, labels: HashMap<String, String>) {
            self.containers.lock().unwrap().push(ManagedContainer {
                id: id.to_string(),
                labels,
            });
        }

        fn add_volume(&self, name: &str, labels: HashMap<String, String>) {
            self.volumes.lock().unwrap().push(ManagedVolume {
                name: name.to_string(),
                labels,
            });
        }

        fn fail_container(&self, id: &str) {
            self.fail_containers.lock().unwrap().insert(id.to_string());
        }

        fn fail_volume(&self, name: &str) {
            self.fail_volumes.lock().unwrap().insert(name.to_string());
        }

        fn fail_container_listing(&self) {
            self.fail_list_containers.store(true, Ordering::SeqCst);
        }

        fn fail_volume_listing(&self) {
            self.fail_list_volumes.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Sandbox for FakeBackend {
        async fn spawn(&self, _spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
            Err(SandboxError::Unsupported("fake".into()))
        }

        async fn exec(
            &self,
            _handle: &SandboxHandle,
            _cmd: &[String],
        ) -> Result<ExecOutput, SandboxError> {
            Err(SandboxError::Unsupported("fake".into()))
        }

        async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
            if self.fail_containers.lock().unwrap().contains(&handle.id) {
                return Err(SandboxError::Exec(format!("cannot destroy {}", handle.id)));
            }
            self.containers
                .lock()
                .unwrap()
                .retain(|c| c.id != handle.id);
            self.removed_containers.lock().unwrap().push(handle.id);
            Ok(())
        }

        async fn list_containers(
            &self,
            labels: &[(String, String)],
        ) -> Result<Vec<ManagedContainer>, SandboxError> {
            if self.fail_list_containers.load(Ordering::SeqCst) {
                return Err(SandboxError::Exec("cannot list containers".into()));
            }
            Ok(self
                .containers
                .lock()
                .unwrap()
                .iter()
                .filter(|c| labels.iter().all(|(k, v)| c.labels.get(k) == Some(v)))
                .cloned()
                .collect())
        }

        async fn list_volumes(
            &self,
            labels: &[(String, String)],
        ) -> Result<Vec<ManagedVolume>, SandboxError> {
            if self.fail_list_volumes.load(Ordering::SeqCst) {
                return Err(SandboxError::Exec("cannot list volumes".into()));
            }
            Ok(self
                .volumes
                .lock()
                .unwrap()
                .iter()
                .filter(|v| labels.iter().all(|(k, val)| v.labels.get(k) == Some(val)))
                .cloned()
                .collect())
        }

        async fn remove_volume(&self, name: &str) -> Result<(), SandboxError> {
            if self.fail_volumes.lock().unwrap().contains(name) {
                return Err(SandboxError::Exec(format!("cannot remove {name}")));
            }
            self.volumes.lock().unwrap().retain(|v| v.name != name);
            self.removed_volumes.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    struct FakeRuntime;

    #[async_trait]
    impl HarnessRuntime for FakeRuntime {
        async fn prompt(
            &self,
            _session: &str,
            _input: &str,
        ) -> Result<mpsc::Receiver<Value>, CoreError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }

        async fn shutdown(&self) -> Result<(), CoreError> {
            Ok(())
        }
    }

    struct FakeConnector;

    #[async_trait]
    impl RuntimeConnector for FakeConnector {
        async fn connect(
            &self,
            _cfg: DshConfig,
            _handler: Arc<dyn aria_agent_dsh::ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            Ok(Arc::new(FakeRuntime))
        }
    }

    async fn pool_with_sessions(sessions: &[&str]) -> (Arc<DshPool>, DshPoolRegistry) {
        let cfg = DshConfig::for_session(Path::new("/tmp"), "seed", "m");
        let pool = Arc::new(DshPool::with_connector(
            cfg,
            16,
            Duration::from_secs(3600),
            no_bridge(),
            Arc::new(FakeConnector),
        ));
        let registry: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        registry
            .lock()
            .unwrap()
            .insert("tenant-a".into(), pool.clone());
        for session in sessions {
            pool.acquire_lease(session)
                .await
                .expect("fake connector creates a runtime");
        }
        (pool, registry)
    }

    fn reclaimer(
        backend: Arc<FakeBackend>,
        pools: DshPoolRegistry,
        store: Arc<FakeStore>,
    ) -> DshReclaimer {
        DshReclaimer::with_store(
            backend,
            pools,
            store,
            DshReclaimConfig {
                heartbeat_interval: Duration::from_secs(1),
                owner_stale_after: Duration::from_secs(30),
                creation_grace: Duration::from_secs(60),
                scan_interval: Duration::from_secs(300),
                orphan_age_factor: 3,
            },
        )
    }

    fn container_labels(
        owner: Option<&str>,
        created: &str,
        volume: Option<&str>,
    ) -> HashMap<String, String> {
        let mut labels = HashMap::from([
            (MANAGED_LABEL.into(), MANAGED_VALUE.into()),
            (TENANT_LABEL.into(), "tenant-a".into()),
            (SESSION_LABEL.into(), "session-a".into()),
            (CREATED_LABEL.into(), created.into()),
        ]);
        if let Some(owner) = owner {
            labels.insert(OWNER_LABEL.into(), owner.into());
        }
        if let Some(volume) = volume {
            labels.insert(VOLUME_NAME_LABEL.into(), volume.into());
        }
        labels
    }

    fn vol_labels(
        created: &str,
        tenant: Option<&str>,
        session: Option<&str>,
    ) -> HashMap<String, String> {
        let mut labels = HashMap::from([
            (VOLUME_LABEL.into(), MANAGED_VALUE.into()),
            (CREATED_LABEL.into(), created.into()),
        ]);
        if let Some(tenant) = tenant {
            labels.insert(TENANT_LABEL.into(), tenant.into());
        }
        if let Some(session) = session {
            labels.insert(SESSION_LABEL.into(), session.into());
        }
        labels
    }

    #[test]
    fn config_from_env_and_lookup_cover_defaults_and_errors() {
        assert_eq!(
            DshReclaimConfig::from_lookup(|_| None).unwrap(),
            DshReclaimConfig::default()
        );
        assert_eq!(
            DshReclaimConfig::from_env().unwrap(),
            DshReclaimConfig::default()
        );
        let lookup = |key: &str| match key {
            "DSH_RECLAIM_HEARTBEAT_SEC" => Some(" 5 ".into()),
            "DSH_RECLAIM_STALE_SEC" => Some("20".into()),
            "DSH_RECLAIM_GRACE_SEC" => Some("10".into()),
            "DSH_RECLAIM_INTERVAL_SEC" => Some("45".into()),
            "DSH_RECLAIM_ORPHAN_AGE_FACTOR" => Some("4".into()),
            _ => None,
        };
        assert_eq!(env_positive(&lookup, "DSH_RECLAIM_UNUSED", 7), Ok(7));
        let custom = DshReclaimConfig::from_lookup(lookup).unwrap();
        assert_eq!(custom.heartbeat_interval, Duration::from_secs(5));
        assert_eq!(custom.owner_stale_after, Duration::from_secs(20));
        assert_eq!(custom.creation_grace, Duration::from_secs(10));
        assert_eq!(custom.scan_interval, Duration::from_secs(45));
        assert_eq!(custom.orphan_age_factor, 4);
        assert_eq!(custom.orphan_age(), Duration::from_secs(80));

        let bad = |key: &str, value: &str| {
            DshReclaimConfig::from_lookup(|candidate| (candidate == key).then(|| value.to_string()))
                .unwrap_err()
        };
        assert!(bad("DSH_RECLAIM_HEARTBEAT_SEC", "nope").contains("positive integer"));
        assert!(bad("DSH_RECLAIM_STALE_SEC", "0").contains("must be > 0"));
        assert!(bad("DSH_RECLAIM_HEARTBEAT_SEC", "0").contains("must be > 0"));
        assert!(bad("DSH_RECLAIM_GRACE_SEC", "0").contains("must be > 0"));
        assert!(bad("DSH_RECLAIM_HEARTBEAT_SEC", "60").contains("at least twice"));
        assert!(bad("DSH_RECLAIM_GRACE_SEC", "nope").contains("positive integer"));
        assert!(bad("DSH_RECLAIM_INTERVAL_SEC", "0").contains("must be > 0"));
        assert!(bad("DSH_RECLAIM_INTERVAL_SEC", "nope").contains("positive integer"));
        assert!(bad("DSH_RECLAIM_ORPHAN_AGE_FACTOR", "0").contains("must be > 0"));
        assert!(bad("DSH_RECLAIM_ORPHAN_AGE_FACTOR", "nope").contains("positive integer"));
    }

    #[test]
    fn validate_rejects_zero_intervals_that_env_cannot_produce() {
        let zero_heartbeat = DshReclaimConfig {
            heartbeat_interval: Duration::ZERO,
            ..DshReclaimConfig::default()
        };
        assert!(zero_heartbeat
            .validate()
            .unwrap_err()
            .contains("HEARTBEAT_SEC"));

        let zero_grace = DshReclaimConfig {
            creation_grace: Duration::ZERO,
            ..DshReclaimConfig::default()
        };
        assert!(zero_grace.validate().unwrap_err().contains("GRACE_SEC"));

        let zero_scan = DshReclaimConfig {
            scan_interval: Duration::ZERO,
            ..DshReclaimConfig::default()
        };
        assert!(zero_scan.validate().unwrap_err().contains("INTERVAL_SEC"));

        let zero_factor = DshReclaimConfig {
            orphan_age_factor: 0,
            ..DshReclaimConfig::default()
        };
        assert!(zero_factor.validate().unwrap_err().contains("AGE_FACTOR"));
    }

    #[tokio::test]
    async fn fake_runtime_unused_arms_are_exercised() {
        let runtime = FakeRuntime;
        let rx = runtime.prompt("s", "hi").await.unwrap();
        drop(rx);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reclaim_reports_backend_listing_failures() {
        for list_containers in [true, false] {
            let backend = Arc::new(FakeBackend::default());
            if list_containers {
                backend.fail_container_listing();
            } else {
                backend.fail_volume_listing();
            }
            let store = Arc::new(FakeStore::new(vec![]));
            let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
            let report = reclaimer(backend, pools, store).reclaim().await;
            assert_eq!(report.failures, 1, "{list_containers}: {report:?}");
        }
    }

    #[tokio::test]
    async fn a_container_without_a_local_pool_is_reclaimed() {
        let backend = Arc::new(FakeBackend::default());
        let old = (unix_now() - 3600).to_string();
        let mut labels = container_labels(Some("dead"), &old, Some("other-volume"));
        labels.insert(TENANT_LABEL.into(), "other-tenant".into());
        labels.insert(SESSION_LABEL.into(), "other-session".into());
        backend.add_container("c-other-tenant", labels);
        backend.add_volume("other-volume", vol_labels(&old, None, None));
        let store = Arc::new(FakeStore::new(vec![]));
        let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        let report = reclaimer(backend.clone(), pools, store).reclaim().await;
        assert_eq!(report.containers_removed, 1, "{report:?}");
        assert!(backend
            .removed_containers
            .lock()
            .unwrap()
            .contains(&"c-other-tenant".to_string()));
    }

    #[tokio::test]
    async fn the_public_constructor_uses_the_postgres_store() {
        let pg = PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/none")
            .unwrap();
        let backend = Arc::new(FakeBackend::default());
        let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        let reclaimer = DshReclaimer::new(backend, pools, pg, DshReclaimConfig::default());
        assert!(!reclaimer.instance_id().is_empty());
        assert_eq!(reclaimer.config(), &DshReclaimConfig::default());
        assert!(reclaimer.is_healthy());
        assert!(reclaimer.heartbeat_once().await.is_err());
    }

    #[test]
    fn container_removal_policy_preserves_grace_and_live_owners() {
        // grace, then the remote-owner age floor, then the heartbeat itself.
        assert!(!should_remove_container(
            "self", 10, 60, 90, false, "self", false
        ));
        assert!(!should_remove_container(
            "self", 100, 60, 90, false, "self", true
        ));
        assert!(should_remove_container(
            "self", 100, 60, 90, false, "self", false
        ));
        assert!(!should_remove_container(
            "dead", 70, 60, 90, false, "self", false
        ));
        assert!(should_remove_container(
            "dead", 100, 60, 90, false, "self", false
        ));
        assert!(!should_remove_container(
            "live", 100, 60, 90, true, "self", false
        ));
        assert!(created_at(&container_labels(None, "nope", None)).is_none());
        assert_eq!(age_secs(None, 1000), 0);
        assert_eq!(age_secs(Some(2000), 1000), 0);
        assert_eq!(age_secs(Some(900), 1000), 100);
        assert!(unix_now() > 0);
    }

    #[tokio::test]
    async fn fake_backend_unused_arms_are_exercised() {
        let backend = FakeBackend::default();
        let spec = ExecSpec::command(vec!["echo".into()]);
        assert!(backend.spawn(&spec).await.is_err());
        let handle = SandboxHandle { id: "x".into() };
        assert!(backend.exec(&handle, &["echo".into()]).await.is_err());
    }

    #[tokio::test]
    async fn reclaim_applies_policy_and_guards_live_volumes() {
        let backend = Arc::new(FakeBackend::default());
        let (_pool, pools) = pool_with_sessions(&["session-a"]).await;
        let self_id = "self".to_string();
        let old = (unix_now() - 3600).to_string();
        let now = unix_now().to_string();
        let recent = (unix_now() - 75).to_string();
        backend.add_container("c-legacy", container_labels(None, &old, Some("legacy-vol")));
        backend.add_container(
            "c-live",
            container_labels(Some("live"), &old, Some("live-vol")),
        );
        backend.add_container(
            "c-self-live",
            container_labels(Some(&self_id), &old, Some("self-live-vol")),
        );
        backend.add_container(
            "c-dead",
            container_labels(Some("dead"), &old, Some("dead-vol")),
        );
        backend.fail_container("c-fail");
        backend.add_container(
            "c-fail",
            container_labels(Some("dead"), &old, Some("fail-vol")),
        );
        backend.add_container(
            "c-fresh",
            container_labels(Some("dead"), &now, Some("fresh-vol")),
        );
        backend.add_container(
            "c-recent-remote",
            container_labels(Some("dead"), &recent, Some("recent-remote-vol")),
        );
        backend.add_container(
            "c-bad-created",
            container_labels(Some("dead"), "nope", None),
        );
        let mut no_tenant = container_labels(Some("dead"), &old, None);
        no_tenant.remove(TENANT_LABEL);
        backend.add_container("c-no-tenant", no_tenant);
        let mut no_session = container_labels(Some("dead"), &old, None);
        no_session.remove(SESSION_LABEL);
        backend.add_container("c-no-session", no_session);

        for name in [
            "legacy-vol",
            "live-vol",
            "self-live-vol",
            "fail-vol",
            "fresh-vol",
        ] {
            backend.add_volume(name, vol_labels(&old, None, None));
        }
        backend.add_volume("bad-created-vol", vol_labels("nope", None, None));
        backend.add_volume("recent-vol", vol_labels(&now, None, None));
        backend.add_volume("recent-remote-vol", vol_labels(&recent, None, None));
        backend.add_volume("recent-orphan-vol", vol_labels(&recent, None, None));
        backend.add_volume("orphan-vol", vol_labels(&old, None, None));
        backend.add_volume(
            "local-idle-vol",
            vol_labels(&old, Some("tenant-a"), Some("idle")),
        );
        backend.add_volume(
            "local-live-vol",
            vol_labels(&old, Some("tenant-a"), Some("session-a")),
        );
        backend.fail_volume("remove-fail-vol");
        backend.add_volume("remove-fail-vol", vol_labels(&old, None, None));

        let store = Arc::new(FakeStore::new(vec!["live".to_string(), self_id.clone()]));
        let reclaimer = reclaimer(backend.clone(), pools, store.clone());
        let report = reclaimer.reclaim().await;
        assert_eq!(report.idle_sessions, 0, "{report:?}");
        assert_eq!(report.containers_removed, 3, "{report:?}");
        assert_eq!(report.volumes_removed, 2, "{report:?}");
        assert!(report.failures >= 2, "{report:?}");
        let removed_c = backend.removed_containers.lock().unwrap().clone();
        assert!(removed_c.contains(&"c-dead".to_string()));
        assert!(removed_c.contains(&"c-no-tenant".to_string()));
        assert!(removed_c.contains(&"c-no-session".to_string()));
        assert!(!removed_c.contains(&"c-live".to_string()));
        assert!(!removed_c.contains(&"c-self-live".to_string()));
        assert!(!removed_c.contains(&"c-fail".to_string()));
        assert!(!removed_c.contains(&"c-fresh".to_string()));
        assert!(
            !removed_c.contains(&"c-recent-remote".to_string()),
            "a 75-second heartbeat gap must not delete a remote owner's young container"
        );
        let removed_v = backend.removed_volumes.lock().unwrap().clone();
        assert!(removed_v.contains(&"orphan-vol".to_string()));
        assert!(removed_v.contains(&"local-idle-vol".to_string()));
        assert!(!removed_v.contains(&"local-live-vol".to_string()));
        assert!(!removed_v.contains(&"legacy-vol".to_string()));
        assert!(!removed_v.contains(&"live-vol".to_string()));
        assert!(!removed_v.contains(&"self-live-vol".to_string()));
        assert!(!removed_v.contains(&"fail-vol".to_string()));
        assert!(!removed_v.contains(&"fresh-vol".to_string()));
        assert!(
            !removed_v.contains(&"recent-remote-vol".to_string()),
            "the same age floor protects a remote owner's young volume"
        );
        assert!(
            !removed_v.contains(&"recent-orphan-vol".to_string()),
            "an unreferenced young volume is also protected from a heartbeat blip"
        );
        assert!(!removed_v.contains(&"bad-created-vol".to_string()));
        assert!(!removed_v.contains(&"recent-vol".to_string()));
        assert_eq!(store.prunes(), 0);
        assert_eq!(store.commits(), 1);
    }

    #[tokio::test]
    async fn reclaim_prunes_and_commits_when_nothing_failed() {
        let backend = Arc::new(FakeBackend::default());
        let store = Arc::new(FakeStore::new(vec![]));
        let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        let report = reclaimer(backend, pools, store.clone()).reclaim().await;
        assert_eq!(report, ReclaimReport::default());
        assert_eq!(store.prunes(), 1);
        assert_eq!(store.commits(), 1);
    }

    #[tokio::test]
    async fn reclaim_loop_runs_without_an_external_scheduler() {
        let backend = Arc::new(FakeBackend::default());
        let old = (unix_now() - 3600).to_string();
        backend.add_container("c-old", container_labels(Some("dead"), &old, None));
        let store = Arc::new(FakeStore::new(vec![]));
        let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        let reclaimer = Arc::new(DshReclaimer::with_store(
            backend.clone(),
            pools,
            store.clone(),
            DshReclaimConfig {
                scan_interval: Duration::from_millis(50),
                ..DshReclaimConfig::default()
            },
        ));
        let task = tokio::spawn(reclaimer.reclaim_loop());
        tokio::time::sleep(Duration::from_millis(180)).await;
        task.abort();
        assert!(
            store.commits() >= 1,
            "the built-in timer must call reclaim() in a compose deployment"
        );
        assert!(
            backend
                .removed_containers
                .lock()
                .unwrap()
                .contains(&"c-old".to_string()),
            "the periodic pass must actually reclaim, not just tick"
        );
    }

    #[tokio::test]
    async fn reclaim_reports_store_failures_at_each_stage() {
        for stage in [
            FailStage::Begin,
            FailStage::Lock,
            FailStage::LiveOwners,
            FailStage::Prune,
            FailStage::Commit,
        ] {
            let backend = Arc::new(FakeBackend::default());
            let store = Arc::new(FakeStore::new(vec![]));
            store.fail_at(stage);
            let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
            let report = reclaimer(backend, pools, store.clone()).reclaim().await;
            assert_eq!(report.failures, 1, "{stage:?}: {report:?}");
            if stage == FailStage::Prune || stage == FailStage::Commit {
                assert_eq!(store.prunes(), 1, "{stage:?}");
            } else {
                assert_eq!(store.prunes(), 0, "{stage:?}");
            }
            assert_eq!(store.commits(), usize::from(stage == FailStage::Commit));
        }
    }

    #[tokio::test]
    async fn heartbeat_loop_fences_and_recovers_pool_acceptance() {
        let pool = {
            let cfg = DshConfig::for_session(Path::new("/tmp"), "seed", "m");
            Arc::new(DshPool::with_connector(
                cfg,
                4,
                Duration::from_secs(3600),
                no_bridge(),
                Arc::new(FakeConnector),
            ))
        };
        let pools: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
        pools
            .lock()
            .unwrap()
            .insert("tenant-a".into(), pool.clone());
        let store = Arc::new(FakeStore::new(vec![]));
        let reclaimer = Arc::new(DshReclaimer::with_store(
            Arc::new(FakeBackend::default()),
            pools,
            store.clone(),
            DshReclaimConfig {
                heartbeat_interval: Duration::from_secs(1),
                owner_stale_after: Duration::from_secs(3),
                creation_grace: Duration::from_secs(1),
                ..DshReclaimConfig::default()
            },
        ));
        let task = tokio::spawn(reclaimer.clone().heartbeat_loop());

        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(reclaimer.is_healthy());
        assert!(pool.is_accepting());

        store.heartbeat_mode.store(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!reclaimer.is_healthy());
        assert!(!pool.is_accepting());

        store.heartbeat_mode.store(2, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!reclaimer.is_healthy());

        store.heartbeat_mode.store(0, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(reclaimer.is_healthy());
        assert!(pool.is_accepting());
        task.abort();
    }
}
