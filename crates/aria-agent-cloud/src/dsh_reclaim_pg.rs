//! Postgres implementation of the dsh reclaim store.
//!
//! Like the other `DATABASE_URL`-backed stores, this file is outside the
//! offline line gate: `sqlx` chains produce zero-count gap regions for lines
//! that demonstrably ran, so the gate measures the policy in `dsh_reclaim`
//! against a fake store and the real SQL here is exercised by `just pg-test`.
//! The transaction still spans the advisory lock, owner scan and prune so the
//! orphan sweep stays serialised across agent instances.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::{Error as SqlxError, PgPool, Postgres, Transaction};

use crate::dsh_reclaim::{ReclaimScan, ReclaimStore};

const ORPHAN_SCAN_LOCK: i64 = 0x4453_4852_4543_4c41;

pub(crate) struct PgReclaimStore {
    pool: PgPool,
}

impl PgReclaimStore {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ReclaimStore for PgReclaimStore {
    async fn heartbeat(&self, instance_id: &str) -> Result<(), SqlxError> {
        sqlx::query(
            "INSERT INTO dsh_sandbox_instances (instance_id, heartbeat_at) \
             VALUES ($1, now()) \
             ON CONFLICT (instance_id) DO UPDATE SET heartbeat_at = excluded.heartbeat_at",
        )
        .bind(instance_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn begin_scan(&self) -> Result<Box<dyn ReclaimScan>, SqlxError> {
        let tx = self.pool.begin().await?;
        Ok(Box::new(PgScan { tx }))
    }
}

struct PgScan {
    tx: Transaction<'static, Postgres>,
}

#[async_trait]
impl ReclaimScan for PgScan {
    async fn lock(&mut self) -> Result<(), SqlxError> {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(ORPHAN_SCAN_LOCK)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    async fn live_owners(&mut self, stale_after: Duration) -> Result<Vec<String>, SqlxError> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT instance_id FROM dsh_sandbox_instances \
             WHERE heartbeat_at >= now() - make_interval(secs => $1)",
        )
        .bind(stale_after.as_secs_f64())
        .fetch_all(&mut *self.tx)
        .await?;
        Ok(rows)
    }

    async fn prune_stale(&mut self, stale_after: Duration, own_id: &str) -> Result<(), SqlxError> {
        sqlx::query(
            "DELETE FROM dsh_sandbox_instances \
             WHERE heartbeat_at < now() - make_interval(secs => $1) \
               AND instance_id <> $2",
        )
        .bind(stale_after.as_secs_f64())
        .bind(own_id)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    async fn commit(self: Box<Self>) -> Result<(), SqlxError> {
        let PgScan { tx } = *self;
        tx.commit().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use agent_sandbox::{
        ExecOutput, ExecSpec, ManagedContainer, ManagedVolume, Sandbox, SandboxError, SandboxHandle,
    };
    use aria_agent_dsh::sandbox::{
        CREATED_LABEL, MANAGED_LABEL, MANAGED_VALUE, OWNER_LABEL, SESSION_LABEL, TENANT_LABEL,
        VOLUME_LABEL, VOLUME_NAME_LABEL,
    };

    use super::*;
    use crate::dsh_reclaim::{DshPoolRegistry, DshReclaimConfig, DshReclaimer};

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

    fn labels(owner: &str, created: i64, volume: &str) -> HashMap<String, String> {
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

    fn unix_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    #[tokio::test]
    async fn pg_reclaim_removes_dead_owner_and_orphan_volumes() {
        let Some(pg) = crate::pg_testkit::maybe_pool().await else {
            return;
        };
        let backend = Arc::new(FakeBackend::default());
        let pools: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let reclaimer = Arc::new(DshReclaimer::with_store(
            backend.clone(),
            pools,
            Arc::new(PgReclaimStore::new(pg.clone())),
            DshReclaimConfig {
                heartbeat_interval: Duration::from_secs(1),
                owner_stale_after: Duration::from_secs(30),
                creation_grace: Duration::from_secs(60),
                ..DshReclaimConfig::default()
            },
        ));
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
        backend.add_container("c-stale", labels(&stale_owner, old, "old-vol"));
        backend.add_container("c-live", labels(&live_owner, old, "live-vol"));
        backend.add_container("c-own-old", labels(&self_id, old, "self-old-vol"));
        backend.add_container("c-own-fresh", labels(&self_id, now, "recent-vol"));
        let mut legacy = labels("legacy-owner", old, "legacy-vol");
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
