// 用户登记的产物与证据归属持久化；组件卸载不影响验收输入。
use super::store_work::{read_artifact_tx, read_evidence_tx, read_work_item_tx};
use super::{CoordinationError, CoordinationResult, WorkStore, WorkStoreHandle};
use crate::coordination::work::ArtifactRef;
use rusqlite::params;
use serde::Serialize;

pub(super) const WORK_REFS_SCHEMA_SQL: &str = "CREATE TABLE work_artifact_refs (
    work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id),
    artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id),
    PRIMARY KEY(work_item_id, artifact_id)
);
INSERT INTO work_artifact_refs(work_item_id, artifact_id)
SELECT a.work_item_id, r.artifact_id FROM artifacts r
JOIN assignments a ON a.assignment_id = r.source_assignment;";

#[derive(Debug, Clone, Serialize)]
pub struct WorkReferences {
    pub artifacts: Vec<ArtifactRef>,
    pub evidence_refs: Vec<String>,
}

impl WorkStore {
    pub fn work_references(
        &self,
        owner: &str,
        work_id: &str,
    ) -> CoordinationResult<WorkReferences> {
        let item =
            read_work_item_tx(&self.conn, work_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.owner_device_id != owner {
            return Err(CoordinationError::WorkWriteDenied);
        }
        let ids = self.conn.prepare("SELECT r.artifact_id FROM work_artifact_refs r JOIN artifacts a ON a.artifact_id=r.artifact_id WHERE r.work_item_id=?1 ORDER BY a.created_at,r.artifact_id")?
            .query_map(params![work_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut artifacts = Vec::new();
        for id in ids {
            let artifact =
                read_artifact_tx(&self.conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if Some(artifact.project_id.as_str()) != item.project_id.as_deref() {
                return Err(CoordinationError::StorageCorrupt("artifact_work_scope"));
            }
            artifacts.push(ArtifactRef {
                artifact_id: artifact.artifact_id,
                kind: artifact.kind,
                logical_name: artifact.logical_name,
                revision: artifact.revision,
                content_hash: artifact.content_hash,
            });
        }
        let ids = self.conn.prepare("SELECT evidence_id FROM evidence WHERE source=?1 AND valid=1 AND kind='manual_confirmation' AND acceptance_id IS NULL ORDER BY observed_at,evidence_id")?
            .query_map(params![format!("local_user:{work_id}")], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut evidence_refs = Vec::new();
        let assignments = self.list_assignments(work_id)?;
        for id in ids {
            let evidence =
                read_evidence_tx(&self.conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if evidence
                .agent_instance
                .as_ref()
                .is_some_and(|instance| !assignments.iter().any(|a| &a.agent_instance == instance))
            {
                continue;
            }
            evidence_refs.push(id);
        }
        Ok(WorkReferences {
            artifacts,
            evidence_refs,
        })
    }
}

impl WorkStoreHandle {
    pub async fn work_references(
        &self,
        owner: String,
        work_id: String,
    ) -> CoordinationResult<WorkReferences> {
        self.access(move |store| store.work_references(&owner, &work_id))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::work::{Artifact, ArtifactKind, ArtifactValidity};

    #[test]
    fn persisted_work_refs_survive_reopen_without_assignment_and_are_owner_scoped() {
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let item = super::super::store_dispatch::tests::accept(&mut store);
        let artifact = Artifact {
            artifact_id: "art_saved".into(),
            kind: ArtifactKind::FileSet,
            project_id: item.project_id.clone().unwrap(),
            logical_name: Some("report".into()),
            revision: 1,
            content_hash: Some("a".repeat(64)),
            source_assignment: None,
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: chrono::Utc::now(),
        };
        store
            .register_work_artifact("device-a", &item.work_item_id, &artifact, item.revision)
            .unwrap();
        let evidence = store
            .register_manual_evidence(
                "device-a",
                &item.work_item_id,
                item.revision + 1,
                "verified report",
            )
            .unwrap();
        let path: String = store
            .conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name='main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(store);
        let store = WorkStore::open(path).unwrap();
        let refs = store
            .work_references("device-a", &item.work_item_id)
            .unwrap();
        assert_eq!(refs.artifacts.len(), 1);
        assert_eq!(refs.artifacts[0].artifact_id, artifact.artifact_id);
        assert_eq!(refs.evidence_refs, vec![evidence.evidence_id]);
        assert!(store
            .work_references("device-b", &item.work_item_id)
            .is_err());
    }

    #[test]
    fn schema_six_migration_preserves_existing_work_and_adds_reference_table() {
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let item = super::super::store_dispatch::tests::accept(&mut store);
        store
            .conn
            .execute_batch("DROP TABLE work_artifact_refs; PRAGMA user_version=6;")
            .unwrap();
        let path: String = store
            .conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name='main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(store);
        let store = WorkStore::open(path).unwrap();
        assert!(store
            .work_references("device-a", &item.work_item_id)
            .unwrap()
            .artifacts
            .is_empty());
        assert_eq!(
            store
                .work_item(&item.work_item_id)
                .unwrap()
                .unwrap()
                .revision,
            item.revision
        );
    }
}
