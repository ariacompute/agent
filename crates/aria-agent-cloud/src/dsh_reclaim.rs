//! Reclaim idle dsh sandbox sessions and containers left by dead owners.
//!
//! Scheduling lives in agenthub; the owning agent process executes the reclaim
//! because only it knows whether a turn is still in flight. Container and volume
//! labels plus a shared Postgres heartbeat make orphan cleanup safe when several
//! agent processes share one Docker daemon.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_sandbox::{Sandbox, SandboxHandle};
use aria_agent_dsh::sandbox::{
    CREATED_LABEL, MANAGED_LABEL, MANAGED_VALUE, OWNER_LABEL, SESSION_LABEL, TENANT_LABEL,
    VOLUME_LABEL, VOLUME_NAME_LABEL,
};
use aria_agent_dsh::DshPool;
use serde::Serialize;
use sqlx::PgPool;

/// One registry shared by the harness factory, cancels, janitor and heartbeat.
pub type DshPoolRegistry = Arc<std::sync::Mutex<HashMap<String, Arc<DshPool>>>>;

/// Postgres advisory lock serialising orphan scans across agent instances.
const ORPHAN_SCAN_LOCK: i64 = 0x4453_4852_4543_4c41;

/// Thresholds for idle reclaim and orphan detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshReclaimConfig {
    pub heartbeat_interval: Duration,
    pub owner_stale_after: Duration,
    pub creation_grace: Duration,
}

impl Default for DshReclaimConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(15),
            owner_stale_after: Duration::from_secs(90),
            creation_grace: Duration::from_secs(60),
        }
    }
}

impl DshReclaimConfig {
    pub fn from_env() -> Result<Self, String> {
        let cfg = Self {
            heartbeat_interval: Duration::from_secs(env_positive("DSH_RECLAIM_HEARTBEAT_SEC", 15)?),
            owner_stale_after: Duration::from_secs(env_positive("DSH_RECLAIM_STALE_SEC", 90)?),
            creation_grace: Duration::from_secs(env_positive("DSH_RECLAIM_GRACE_SEC", 60)?),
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
        Ok(())
    }
}

fn env_positive(key: &str, default: u64) -> Result<u64, String> {
    match std::env::var(key) {
        Ok(raw) => {
            let value = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("{key} must be a positive integer, got `{raw}`"))?;
            if value == 0 {
                return Err(format!("{key} must be > 0"));
            }
            Ok(value)
        }
        Err(_) => Ok(default),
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

/// Agent-side reclaim service with one stable owner id per process.
pub struct DshReclaimer {
    backend: Arc<dyn Sandbox>,
    pools: DshPoolRegistry,
    pg: PgPool,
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
        Self {
            backend,
            pools,
            pg,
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
    pub async fn heartbeat_once(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO dsh_sandbox_instances (instance_id, heartbeat_at) \
             VALUES ($1, now()) \
             ON CONFLICT (instance_id) DO UPDATE SET heartbeat_at = excluded.heartbeat_at",
        )
        .bind(&self.instance_id)
        .execute(&self.pg)
        .await?;
        Ok(())
    }

    /// Renew the heartbeat forever and fence new sessions when it goes stale.
    pub async fn heartbeat_loop(self: Arc<Self>) {
        let wait = self.config.heartbeat_interval.max(Duration::from_secs(1));
        let mut ticker = tokio::time::interval(wait);
        let mut last_ok = Instant::now();
        loop {
            ticker.tick().await;
            let renewed = tokio::time::timeout(wait, self.heartbeat_once())
                .await
                .map_err(|_| "heartbeat timed out".to_string())
                .and_then(|res| res.map_err(|e| e.to_string()));
            match renewed {
                Ok(()) => {
                    last_ok = Instant::now();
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
                        tracing::warn!(
                            error = %err,
                            "dsh reclaim: owner heartbeat stale; refusing new dsh sessions"
                        );
                    }
                }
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
            .pg
            .begin()
            .await
            .map_err(|e| format!("begin orphan scan: {e}"))?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(ORPHAN_SCAN_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("lock orphan scan: {e}"))?;
        let live_rows = sqlx::query_scalar::<_, String>(
            "SELECT instance_id FROM dsh_sandbox_instances \
             WHERE heartbeat_at >= now() - make_interval(secs => $1)",
        )
        .bind(self.config.owner_stale_after.as_secs_f64())
        .fetch_all(&mut *tx)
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
        let mut kept_volumes: HashSet<String> = HashSet::new();

        for container in containers {
            let owner = container.labels.get(OWNER_LABEL).map(String::as_str);
            let created = created_at(&container.labels);
            let old_enough = created
                .map(|at| now.saturating_sub(at) >= grace as i64)
                .unwrap_or(false);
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
                old_enough,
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
                    tracing::warn!(
                        container = %container.id,
                        error = %err,
                        "dsh reclaim: cannot remove container"
                    );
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
            if now.saturating_sub(created) < grace as i64 {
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
                    tracing::warn!(
                        volume = %volume.name,
                        error = %err,
                        "dsh reclaim: cannot remove volume; will retry"
                    );
                }
            }
        }

        if report.failures == 0 {
            sqlx::query(
                "DELETE FROM dsh_sandbox_instances \
                 WHERE heartbeat_at < now() - make_interval(secs => $1) \
                   AND instance_id <> $2",
            )
            .bind(self.config.owner_stale_after.as_secs_f64())
            .bind(&self.instance_id)
            .execute(&mut *tx)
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
    old_enough: bool,
    owner_heartbeat_live: bool,
    self_id: &str,
    locally_live: bool,
) -> bool {
    if !old_enough {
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

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_sandbox::{ExecOutput, ExecSpec, ManagedContainer, ManagedVolume, SandboxError};
    use async_trait::async_trait;

    #[test]
    fn container_removal_policy_preserves_grace_and_live_owners() {
        let live = HashSet::from(["live-owner".to_string()]);
        assert!(!should_remove_container(
            "self", false, false, "self", false
        ));
        assert!(!should_remove_container("self", true, false, "self", true));
        assert!(should_remove_container("self", true, false, "self", false));
        assert!(should_remove_container("dead", true, false, "self", false));
        assert!(!should_remove_container(
            "live-owner",
            true,
            true,
            "self",
            false
        ));
        assert!(!should_remove_container(
            "live-owner",
            false,
            true,
            "self",
            false
        ));
        assert!(!live.is_empty());
    }

    #[test]
    fn reclaim_config_rejects_too_short_stale_window() {
        let bad = DshReclaimConfig {
            heartbeat_interval: Duration::from_secs(30),
            owner_stale_after: Duration::from_secs(60),
            creation_grace: Duration::from_secs(60),
        };
        assert!(bad.validate().is_err());
        assert!(DshReclaimConfig::default().validate().is_ok());
    }

    #[derive(Default)]
    struct FakeBackend {
        containers: std::sync::Mutex<Vec<ManagedContainer>>,
        volumes: std::sync::Mutex<Vec<ManagedVolume>>,
        removed_containers: std::sync::Mutex<Vec<String>>,
        removed_volumes: std::sync::Mutex<Vec<String>>,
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
            self.volumes.lock().unwrap().retain(|v| v.name != name);
            self.removed_volumes.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    fn stale_labels(owner: &str, created: i64, volume: &str) -> HashMap<String, String> {
        HashMap::from([
            (MANAGED_LABEL.into(), MANAGED_VALUE.into()),
            (OWNER_LABEL.into(), owner.into()),
            (TENANT_LABEL.into(), "tenant-a".into()),
            (SESSION_LABEL.into(), "session-a".into()),
            (CREATED_LABEL.into(), created.to_string()),
            (VOLUME_NAME_LABEL.into(), volume.into()),
        ])
    }

    fn volume_labels(created: i64) -> HashMap<String, String> {
        HashMap::from([
            (VOLUME_LABEL.into(), MANAGED_VALUE.into()),
            (TENANT_LABEL.into(), "tenant-a".into()),
            (SESSION_LABEL.into(), "session-a".into()),
            (CREATED_LABEL.into(), created.to_string()),
        ])
    }

    #[tokio::test]
    async fn reclaim_removes_dead_owner_and_orphan_volumes_with_database() {
        let pg = crate::pg_testkit::maybe_pool().await;
        let Some(pg) = pg else {
            return;
        };
        let backend = Arc::new(FakeBackend::default());
        let pools: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let reclaimer = DshReclaimer::new(
            backend.clone(),
            pools,
            pg.clone(),
            DshReclaimConfig {
                heartbeat_interval: Duration::from_secs(1),
                owner_stale_after: Duration::from_secs(30),
                creation_grace: Duration::from_secs(60),
            },
        );
        let stale_owner = format!("stale-{}", uuid::Uuid::new_v4());
        let live_owner = format!("live-{}", uuid::Uuid::new_v4());
        let self_id = reclaimer.instance_id().to_string();
        for (id, sql) in [
            (&stale_owner, "now() - interval '10 minutes'"),
            (&live_owner, "now()"),
        ] {
            sqlx::query(&format!(
                "INSERT INTO dsh_sandbox_instances (instance_id, heartbeat_at) \
                 VALUES ($1, {sql}) \
                 ON CONFLICT (instance_id) DO UPDATE SET heartbeat_at = excluded.heartbeat_at"
            ))
            .bind(id)
            .execute(&pg)
            .await
            .expect("insert heartbeat");
        }
        let now = unix_now();
        let old = now - 3600;
        backend.add_container("c-stale", stale_labels(&stale_owner, old, "old-vol"));
        backend.add_container("c-live", stale_labels(&live_owner, old, "live-vol"));
        backend.add_container("c-own-old", stale_labels(&self_id, old, "self-old-vol"));
        backend.add_container("c-own-fresh", stale_labels(&self_id, now, "recent-vol"));
        let mut legacy = stale_labels("legacy-owner", old, "legacy-vol");
        legacy.remove(OWNER_LABEL);
        backend.add_container("c-legacy", legacy);

        backend.add_volume("old-vol", volume_labels(old));
        backend.add_volume("live-vol", volume_labels(old));
        backend.add_volume("self-old-vol", volume_labels(old));
        backend.add_volume("recent-vol", volume_labels(now));
        backend.add_volume("legacy-vol", volume_labels(old));
        backend.add_volume("orphan-vol", volume_labels(old));

        let report = reclaimer.reclaim().await;
        assert_eq!(report.containers_removed, 2, "{report:?}");
        assert_eq!(report.volumes_removed, 3, "{report:?}");
        assert_eq!(report.failures, 0, "{report:?}");
        let removed_c = backend.removed_containers.lock().unwrap().clone();
        assert!(removed_c.contains(&"c-stale".to_string()));
        assert!(removed_c.contains(&"c-own-old".to_string()));
        assert!(!removed_c.contains(&"c-live".to_string()));
        assert!(!removed_c.contains(&"c-own-fresh".to_string()));
        assert!(!removed_c.contains(&"c-legacy".to_string()));
        let removed_v = backend.removed_volumes.lock().unwrap().clone();
        assert!(removed_v.contains(&"old-vol".to_string()));
        assert!(removed_v.contains(&"self-old-vol".to_string()));
        assert!(removed_v.contains(&"orphan-vol".to_string()));
        assert!(!removed_v.contains(&"live-vol".to_string()));
        assert!(!removed_v.contains(&"recent-vol".to_string()));
        assert!(!removed_v.contains(&"legacy-vol".to_string()));

        sqlx::query("DELETE FROM dsh_sandbox_instances WHERE instance_id = ANY($1)")
            .bind(vec![stale_owner, live_owner, self_id])
            .execute(&pg)
            .await
            .expect("cleanup heartbeats");
    }
}
