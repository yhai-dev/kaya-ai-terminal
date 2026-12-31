// 主动工作的隔离身份必须在每次实际写入前重新核验；违规失效与下游fence同事务。
use super::store_proactivity::ProactiveAcceptReceipt;
use super::store_work::{read_assignment_tx, read_mandate_tx, read_work_item_tx};
use super::{bump_work_revision, CoordinationError, CoordinationResult, WorkStore};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::proactivity::SpeculationMode;
use crate::coordination::speculation::ExecutionRoot;
use crate::coordination::work::{ActionScope, ArtifactRef, MandateStrength, WorkItem};
use rusqlite::{params, OptionalExtension};

fn denied() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("actual_scope_violation")
}

impl WorkStore {
    pub(super) fn check_speculation_scope(&self, item: &WorkItem) -> CoordinationResult<()> {
        let mandate = item
            .mandate_id
            .as_deref()
            .map(|id| read_mandate_tx(&self.conn, id))
            .transpose()?
            .flatten();
        let Some(mandate) = mandate.filter(|m| m.strength == MandateStrength::Inferred) else {
            return Ok(());
        };
        let result = (|| {
            let raw: Option<String> = self.conn.query_row(
                "SELECT receipt_json FROM proactive_receipts WHERE json_extract(receipt_json,'$.work_item_id')=?1",
                params![item.work_item_id], |row| row.get(0),
            ).optional()?;
            let receipt: ProactiveAcceptReceipt =
                serde_json::from_str(&raw.ok_or_else(denied)?).map_err(|_| denied())?;
            let scope = receipt.execution_scope.ok_or_else(denied)?;
            let projects = self.list_projects()?;
            let project = projects
                .iter()
                .find(|p| Some(p.project_id.as_str()) == item.project_id.as_deref())
                .ok_or_else(denied)?;
            // 远端隔离证明必须由执行设备产生；本机绝不按自己的FS解释远端路径。
            if project.device_id != item.owner_device_id || scope.device_id != item.owner_device_id
            {
                return Err(denied());
            }
            if scope.mode == SpeculationMode::ReadOnly
                && (mandate
                    .action_scope
                    .iter()
                    .any(|a| !matches!(a, ActionScope::Read | ActionScope::Dispatch))
                    || !item.declared_write_scope.is_empty())
            {
                return Err(denied());
            }
            let protected = projects
                .iter()
                .filter(|p| p.project_id != project.project_id)
                .map(|p| ExecutionRoot {
                    device_id: p.device_id.clone(),
                    canonical_root: p.canonical_root.clone().into(),
                })
                .collect::<Vec<_>>();
            scope.verify_current(project, &protected)
        })();
        if result.is_err() {
            self.fence_actual_scope_violation(&item.work_item_id)?;
            return Err(denied());
        }
        Ok(())
    }

    /// cwd由执行端的同代watcher采集；未知事实只拒绝，不伪造范围违规证据。
    pub fn check_actual_execution_root(
        &self,
        effect_id: &str,
        instance: &AgentInstanceKey,
        cwd: Option<&str>,
    ) -> CoordinationResult<()> {
        let effect = self
            .execution_effect(effect_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let item = read_work_item_tx(&self.conn, &effect.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let mandate = item
            .mandate_id
            .as_deref()
            .map(|id| read_mandate_tx(&self.conn, id))
            .transpose()?
            .flatten();
        if !mandate.is_some_and(|m| m.strength == MandateStrength::Inferred) {
            return Ok(());
        }
        let assignment = read_assignment_tx(
            &self.conn,
            effect.assignment_id.as_deref().ok_or_else(denied)?,
        )?
        .ok_or_else(denied)?;
        if assignment.agent_instance != *instance {
            return Err(CoordinationError::UnknownInstance);
        }
        let cwd = cwd
            .and_then(|p| std::fs::canonicalize(p).ok())
            .ok_or(CoordinationError::UnknownInstance)?;
        let projects = self.list_projects()?;
        let actual = crate::coordination::project::enrolled_project_at_cwd(
            &projects,
            &instance.device_id,
            &cwd,
        );
        if actual.as_ref().map(|p| p.project_id.as_str()) != item.project_id.as_deref() {
            self.fence_actual_scope_violation(&item.work_item_id)?;
            return Err(denied());
        }
        self.check_speculation_scope(&item)
    }

    pub(crate) fn reconcile_speculative_roots(
        &self,
        facts: Vec<(AgentInstanceKey, Option<String>)>,
    ) -> CoordinationResult<usize> {
        let mut fenced = 0;
        for (instance, cwd) in facts {
            for claim in self.held_claims(&instance.device_id)? {
                if claim.agent_instance != instance {
                    continue;
                }
                let effect:Option<String>=self.conn.query_row("SELECT effect_id FROM execution_outbox_effects WHERE assignment_id=?1 ORDER BY created_at DESC,effect_id DESC LIMIT 1",params![claim.current_assignment_id],|r|r.get(0)).optional()?;
                let Some(effect) = effect else {
                    continue;
                };
                match self.check_actual_execution_root(&effect, &instance, cwd.as_deref()) {
                    Ok(()) | Err(CoordinationError::UnknownInstance) => {}
                    Err(CoordinationError::InvalidWorkEntity("actual_scope_violation")) => {
                        fenced += 1;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(fenced)
    }

    fn fence_actual_scope_violation(&self, id: &str) -> CoordinationResult<()> {
        if !self.conn.is_autocommit() {
            return self.fence_actual_scope_violation_in_tx(id);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        self.fence_actual_scope_violation_in_tx(id)?;
        tx.commit()?;
        Ok(())
    }

    fn fence_actual_scope_violation_in_tx(&self, id: &str) -> CoordinationResult<()> {
        // SAVEPOINT复用外层IMMEDIATE快照，只在完整fence后释放。
        // 外层许可检查或独立调用的IMMEDIATE事务负责提交拒绝事实。
        self.conn.execute_batch("SAVEPOINT actual_scope_fence")?;
        let result = (|| {
            let tx = &self.conn;
            let now = chrono::Utc::now().to_rfc3339();
            let artifact_ids = {
                let mut q=tx.prepare("SELECT artifacts_json FROM acceptance_records WHERE work_item_id=?1 AND status='valid'")?;
                let rows = q
                    .query_map(params![id], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut ids = Vec::new();
                for raw in rows {
                    let references: Vec<ArtifactRef> = serde_json::from_str(&raw)
                        .map_err(|_| CoordinationError::StorageCorrupt("acceptance_artifacts"))?;
                    ids.extend(references.into_iter().map(|a| a.artifact_id));
                }
                ids
            };
            let mut changed = super::store_release::fence_work_execution(tx, id)?;
            changed|=tx.execute("UPDATE mandates SET status='revoked',revision=revision+1 WHERE mandate_id=(SELECT mandate_id FROM work_items WHERE work_item_id=?1) AND strength='inferred' AND status='active'",params![id])?!=0;
            changed|=tx.execute("UPDATE acceptance_records SET status='withdrawn',withdrawn_at=?1,withdrawal_reason='actual_scope_violation',revision=revision+1 WHERE work_item_id=?2 AND status='valid'",params![now,id])?!=0;
            changed|=tx.execute("UPDATE artifacts SET validity='invalidated',validity_reason='actual_scope_violation',validity_revision=validity_revision+1 WHERE source_assignment IN(SELECT assignment_id FROM assignments WHERE work_item_id=?1) AND validity='valid'",params![id])?!=0;
            for artifact in artifact_ids {
                changed|=tx.execute("UPDATE artifacts SET validity='invalidated',validity_reason='actual_scope_violation',validity_revision=validity_revision+1 WHERE artifact_id=?1 AND validity='valid'",params![artifact])?!=0;
            }
            changed|=tx.execute("UPDATE work_items SET current_acceptance_id=NULL,lifecycle=CASE WHEN outcome='completed' THEN 'open' ELSE lifecycle END,outcome=CASE WHEN outcome='completed' THEN NULL ELSE outcome END,waiting_on='person',attention='review',revision=revision+1,updated_at=?1 WHERE work_item_id=?2 AND NOT(waiting_on='person' AND attention='review' AND current_acceptance_id IS NULL)",params![now,id])?!=0;
            super::store_plan::invalidate_dependants(tx)?;
            if changed {
                bump_work_revision(tx)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.conn.execute_batch("RELEASE actual_scope_fence")?;
                Ok(())
            }
            Err(error) => {
                self.conn
                    .execute_batch("ROLLBACK TO actual_scope_fence; RELEASE actual_scope_fence")?;
                Err(error)
            }
        }
    }
}
