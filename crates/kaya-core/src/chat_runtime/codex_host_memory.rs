//! 系统 App Server 的原生记忆协议。桌面只传 Kaya 会话 ID，不接收外部线程 ID 或文件路径。
use super::*;

#[derive(serde::Serialize)]
pub struct SharedMemorySnapshot {
    pub summary: Option<String>,
    pub consolidated_threads: u64,
    pub ready: bool,
}

impl CodexRuntimeHost {
    /// 全局擦除事务已提交时先让仍然在线的原生运行时清理索引。即便协议不可用，
    /// 仍必须在进程回收后持锁清除完整共享 Home，避免旧 rollout 再次参与学习。
    pub(super) async fn reset_retiring_shared_memory(&self, session: &DomainSession) {
        use crate::memory::{lease::ScopeAuthorityStore, scope::GLOBAL_SCOPE_KEY};
        let Some(home) = session.system_home.as_ref().filter(|home| !home.temporary) else {
            return;
        };
        let Some(saved) = home.epochs.get(GLOBAL_SCOPE_KEY).copied() else {
            return;
        };
        let Some(root) = self.system_memory_root.clone() else {
            return;
        };
        let retired = tokio::task::spawn_blocking(move || {
            ScopeAuthorityStore::read_existing(&root, GLOBAL_SCOPE_KEY).is_ok_and(|state| {
                state.is_some_and(|state| state.native_home_erasure_epoch > saved)
            })
        })
        .await
        .unwrap_or(false);
        if retired {
            session.revoke_grant_once();
            let request = RpcRequest::memory_reset(session.epoch, session.next_id());
            if !matches!(
                tokio::time::timeout(Duration::from_secs(4), session.client.request(request)).await,
                Ok(Ok(_))
            ) {
                eprintln!(
                    "[codex-runtime] native reset unavailable, full profile cleanup required"
                );
            }
        }
    }

    fn shared_memory_binding(
        &self,
    ) -> Result<Option<(String, ConversationBinding, SlotLease)>, RuntimeError> {
        if !self.uses_persistent_system_homes() {
            return Err(RuntimeError::PlatformUnsupported);
        }
        let pool = self.pool.lock();
        if pool.shutting_down {
            return Err(RuntimeError::Interrupted);
        }
        let Some(slot) = pool.domains.get(SYSTEM_CHAT_SLOT) else {
            return Ok(None);
        };
        let epoch = slot.live_epoch.load(Ordering::Acquire);
        let Some((id, binding)) = pool.conversations.iter().find(|(_, binding)| {
            binding.domain_key == SYSTEM_CHAT_SLOT
                && binding.sidecar_epoch == epoch
                && !binding.ephemeral
                && !binding.handoff_pending
                && binding.system_memory_proof.is_some()
        }) else {
            return Ok(None);
        };
        slot.busy_count.fetch_add(1, Ordering::AcqRel);
        Ok(Some((
            id.clone(),
            binding.clone(),
            SlotLease {
                pool: self.pool.clone(),
                slot: slot.clone(),
            },
        )))
    }

    /// None 表示当前没有可核验的在线线程，不能解释为「记忆为空」。
    pub async fn shared_memory_snapshot(
        &self,
    ) -> Result<Option<SharedMemorySnapshot>, RuntimeError> {
        let Some((id, binding, lease)) = self.shared_memory_binding()? else {
            return Ok(None);
        };
        let session = lease
            .slot
            .op_lock
            .try_lock()
            .map_err(|_| RuntimeError::TurnInProgress)?;
        let session = self.checked_memory_session(&id, &binding, &lease.slot, &session)?;
        let status = session
            .client
            .request(RpcRequest::memory_status(session.epoch, session.next_id()))
            .await?;
        let read = session
            .client
            .request(RpcRequest::thread_memory_read(
                session.epoch,
                session.next_id(),
                &binding.thread_id,
            ))
            .await?;
        self.check_memory_binding(&id, &binding, &lease.slot)?;
        let summary = match read.get("summary") {
            Some(Value::Null) => None,
            Some(Value::String(text)) if text.len() <= 64 * 1024 => Some(text.clone()),
            _ => return Err(RuntimeError::ProtocolError),
        };
        Ok(Some(SharedMemorySnapshot {
            summary,
            consolidated_threads: status["v2ConsolidatedThreads"]
                .as_u64()
                .ok_or(RuntimeError::ProtocolError)?,
            ready: status["v2Ready"]
                .as_bool()
                .ok_or(RuntimeError::ProtocolError)?,
        }))
    }

    fn check_memory_binding(
        &self,
        id: &str,
        binding: &ConversationBinding,
        slot: &DomainSlot,
    ) -> Result<(), RuntimeError> {
        if slot.detached.load(Ordering::Acquire)
            || slot.shutting_down.load(Ordering::Acquire)
            || slot.live_epoch.load(Ordering::Acquire) != binding.sidecar_epoch
            || !self
                .pool
                .lock()
                .conversations
                .get(id)
                .is_some_and(|current| {
                    current.thread_id == binding.thread_id
                        && current.sidecar_epoch == binding.sidecar_epoch
                })
            || !self
                .system_memory_authority(binding.system_memory_proof.as_ref())
                .is_some_and(|auth| auth.is_current(id))
        {
            return Err(RuntimeError::RouteRevoked);
        }
        Ok(())
    }

    fn checked_memory_session<'a>(
        &self,
        id: &str,
        binding: &ConversationBinding,
        slot: &DomainSlot,
        session: &'a Option<DomainSession>,
    ) -> Result<&'a DomainSession, RuntimeError> {
        self.check_memory_binding(id, binding, slot)?;
        session
            .as_ref()
            .filter(|s| {
                s.epoch == binding.sidecar_epoch
                    && !s.client.is_closed()
                    && s.system_home
                        .as_ref()
                        .is_some_and(|home| home.enabled && !home.temporary)
            })
            .ok_or(RuntimeError::RouteRevoked)
    }
}

impl CodexThreadLink {
    // 包含完成时间：卡片打开后有另一轮提交时，不能把用户所见的快照当作新一轮。
    pub(super) fn resume_fingerprint(&self, conversation_id: &str) -> Result<String, RuntimeError> {
        let source = serde_json::to_vec(&("codex-resume-v1", conversation_id, self))
            .map_err(|_| RuntimeError::SessionUnavailable)?;
        Ok(format!("{:x}", Sha256::digest(source)))
    }
}

impl crate::llm::conversation::CodexHistory {
    /// 仅供首发核对。客户端无法指定原生线程，也不需要在宿主预留待领取的记录。
    pub fn resume_fingerprint(&self) -> Result<String, RuntimeError> {
        self.link.resume_fingerprint(&self.conversation_id)
    }
}

impl CodexRuntimeHost {
    /// 确认用户选择的会话可在当前模型和工作区显示。线程本身只在下一条真实输入时恢复。
    pub async fn open_chat_history(
        &self,
        store: &ConversationStore,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
        project: Option<&crate::memory::scope::ProjectHandoffPermit>,
        endpoint: &EntryRoute,
    ) -> Result<crate::llm::conversation::CodexHistory, RuntimeError> {
        use crate::memory::scope::{GLOBAL_SCOPE_KEY, UNBOUND_SCOPE_KEY};
        let root = self
            .desktop_memory_root()
            .ok_or(RuntimeError::PlatformUnsupported)?;
        let (scope, revision) = match project {
            Some(project) => {
                project
                    .with_current_system_project(|| ())
                    .ok_or(RuntimeError::RouteRevoked)?;
                let scope = crate::memory::types::MemoryScope::Project(
                    project.project_root().to_string_lossy().to_string(),
                );
                (
                    crate::memory::scope::scope_key(&scope),
                    Some(project.project_revision().1),
                )
            }
            None => (UNBOUND_SCOPE_KEY.to_owned(), None),
        };
        let current_epoch = || {
            crate::memory::lease::ScopeAuthorityStore::read_existing(root, GLOBAL_SCOPE_KEY)
                .map_err(|_| RuntimeError::RouteRevoked)
                .map(|state| state.map_or(0, |state| state.thread_invalidation_epoch))
        };
        let epoch = current_epoch()?;
        let directory_id = project.and_then(|project| project.directory_id());
        let route = DomainRouteKey {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            wire_model: endpoint.alias_full(),
            protocol: Protocol::OpenAiResponses,
            alias: endpoint.alias.clone(),
        };
        let route_fingerprint = system_route_fingerprint(&route, endpoint, directory_id);
        let mut unavailable = RuntimeError::RouteRevoked;
        let history = store
            .codex_history(session_id, |link| {
                if link.scope_key != scope
                    || link.project_revision != revision
                    || link.directory_id.as_deref() != directory_id
                    || link.epoch != epoch
                    || link.thread_id.is_nil()
                {
                    return false;
                }
                if provider_id != link.provider_id || model_id != link.model_id {
                    unavailable = RuntimeError::ModelUnsupported;
                    return false;
                }
                true
            })
            .await;
        let mut history = history.ok_or(unavailable)?;
        // 先确定当前工作区和模型的最新线程，再校验租户。不得在租户变化后
        // 悄悄跳过用户所选的线程、改开更早的同名路由。等待读锁期间也可能撤权或清空。
        if history.link.route_fingerprint != route_fingerprint {
            return Err(RuntimeError::SessionUnavailable);
        }
        if self.pool.lock().shutting_down
            || self.system_home_cleanup_pending(GLOBAL_SCOPE_KEY)
            || history.link.epoch != current_epoch()?
            || project.is_some_and(|permit| permit.with_current_system_project(|| ()).is_none())
        {
            return Err(RuntimeError::RouteRevoked);
        }
        for m in &mut history.messages {
            m.content = scrub_text(&m.content, ScrubLevel::Strict).text;
        }
        Ok(history)
    }
}

impl CodexRuntimeHost {
    /// IM 与 CLI 的问答不能进入具有执行权限的桌面用户线程。只在普通回合成功后，
    /// 复用已验证的 App Server 和授权路由。独立归档线程没有任何 Kaya 动态工具。
    pub(super) async fn import_shared_exchanges(
        &self,
        session: &mut DomainSession,
        params: &CodexTurnParams,
    ) -> Result<(), RuntimeError> {
        use crate::memory::{scope::GLOBAL_SCOPE_KEY, shared::PendingImport};
        let Some(control) = self.desktop_memory_root() else {
            return Ok(());
        };
        let Some(home) = session
            .system_home
            .as_ref()
            .filter(|home| !home.temporary && home.enabled)
        else {
            return Ok(());
        };
        if !matches!(params.memory_thread, CodexMemoryThread::Verified(_))
            || session.system_program.is_none()
            || params.host_turn
            || params.read_only_report
            || params.turn_identity.as_ref().is_some_and(|id| {
                id.turn_origin != "desktop" || id.inline_optimize_attempt_id.is_some()
            })
            || params.user_commit.lock().is_some()
            || *params.abort_rx.borrow()
        {
            return Ok(());
        }
        let Some(&epoch) = home.epochs.get(GLOBAL_SCOPE_KEY) else {
            return Ok(());
        };
        let control = control.to_owned();
        let import = tokio::task::spawn_blocking(move || PendingImport::snapshot(control, epoch))
            .await
            .map_err(|_| RuntimeError::InternalError)?
            .map_err(|_| RuntimeError::InternalError)?;
        if import.is_empty() {
            return Ok(());
        }
        // 首次导入前必须有一个成功的原生回合。单独注入空线程只能持久化，无法进入提取。
        // 建立归档线程时只发送固定回执请求。后续只追加历史，不在该线程继续执行模型或工具。
        session.client.set_allowed_wire_tools(HashSet::new());
        let id = match session.archive_thread.clone() {
            Some(id) => id,
            None => {
                let id = self.open_archive(session, params).await?;
                session.archive_thread = Some(id.clone());
                id
            }
        };
        self.inject_archive_batches(session, params, &id, import)
            .await
    }

    /// 总时限在主回合收尾统一设置，含首次归档初始化。每批只认领起点快照中的来源。
    pub(super) async fn inject_archive_batches(
        &self,
        session: &DomainSession,
        params: &CodexTurnParams,
        id: &str,
        mut import: crate::memory::shared::PendingImport,
    ) -> Result<(), RuntimeError> {
        while !import.is_empty() {
            if *params.abort_rx.borrow() {
                return Err(RuntimeError::Interrupted);
            }
            let (remaining, batch) = tokio::task::spawn_blocking(move || {
                let batch = import.claim();
                (import, batch)
            })
            .await
            .map_err(|_| RuntimeError::InternalError)?;
            import = remaining;
            let mut batch = batch.map_err(|_| RuntimeError::InternalError)?;
            if batch.exchanges.is_empty() {
                continue;
            }
            let mut items = Vec::with_capacity(batch.exchanges.len() * 2);
            for row in &batch.exchanges {
                let label = match row.origin {
                    crate::memory::shared::MemoryOrigin::Im => "IM",
                    crate::memory::shared::MemoryOrigin::Cli => "kaya-cli",
                };
                items.push(
                    serde_json::json!({"type":"message","role":"user","content":[
                        {"type":"input_text","text":format!("[Kaya {label}] {}",row.user)}
                    ]}),
                );
                items.push(
                    serde_json::json!({"type":"message","role":"assistant","content":[
                        {"type":"output_text","text":row.assistant}
                    ]}),
                );
            }
            let request = RpcRequest {
                epoch: session.epoch,
                id: session.next_id(),
                method: ClientMethod::ThreadInjectItems,
                params: serde_json::json!({"threadId":id,"items":items}),
            };
            let result = self
                .send_with_memory_proof(
                    session,
                    request,
                    params,
                    &params.abort_rx,
                    &mut batch.may_have_started,
                )
                .await;
            if batch.may_have_started && !matches!(&result, Ok(value) if value.is_object()) {
                eprintln!("[shared-memory] archive_unconfirmed");
            }
            tokio::task::spawn_blocking(move || batch.finish())
                .await
                .map_err(|_| RuntimeError::InternalError)?;
            if !result?.is_object() {
                return Err(RuntimeError::ProtocolError);
            }
        }
        Ok(())
    }

    async fn open_archive(
        &self,
        session: &mut DomainSession,
        params: &CodexTurnParams,
    ) -> Result<String, RuntimeError> {
        let cwd = self
            .desktop_root
            .as_ref()
            .and_then(|dir| dir.to_str())
            .ok_or(RuntimeError::RouteRevoked)?;
        let mut request = RpcRequest::thread_start(
            session.epoch,
            session.next_id(),
            &ThreadStartSpec {
                cwd,
                model: &params.wire_model,
                model_provider: PROD_PROVIDER_ID,
                ephemeral: false,
                base_instructions: Some(
                    "This is an archive for authorized Kaya channel conversations. Reply only OK. Never use tools or execute operations.",
                ),
                developer_instructions: None,
                tools: &[],
            },
        );
        request.params["sandbox"] = Value::from("read-only");
        request.params["approvalPolicy"] = Value::from("never");
        request.params["config"] =
            serde_json::json!({"memories":{"use_memories":false,"generate_memories":true}});
        let response = self
            .request_with_memory_proof(session, request, params, &params.abort_rx)
            .await?;
        let thread = extract_thread_id(&response)?;
        let uuid = uuid::Uuid::parse_str(&thread).map_err(|_| RuntimeError::ProtocolError)?;
        if uuid.is_nil()
            || session.started_thread_ids.len() >= 4096
            || !session.started_thread_ids.insert(uuid)
            || response["thread"]["ephemeral"] != false
            || response["cwd"] != cwd
            || response["model"] != params.wire_model
            || response["modelProvider"] != PROD_PROVIDER_ID
            || response["sandbox"]["type"] != "readOnly"
            || response["approvalPolicy"] != "never"
        {
            return Err(RuntimeError::ProtocolError);
        }
        let request = RpcRequest::turn_start(
            session.epoch,
            session.next_id(),
            &TurnStartSpec {
                thread_id: &thread,
                text: "Acknowledge the empty archive. Reply only OK.",
                images: &[],
                effort: None,
                reply_language: None,
            },
        );
        let response = self
            .request_with_memory_proof(session, request, params, &params.abort_rx)
            .await?;
        let turn = response["turn"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(RuntimeError::ProtocolError)?;
        loop {
            let event = tokio::select! {
                _ = wait_for_abort(params.abort_rx.clone()) => return Err(RuntimeError::Interrupted),
                event = session.events.next() => event?,
            };
            match event {
                CodexRpcEvent::TurnCompleted {
                    thread_id,
                    turn_id,
                    status,
                    error_code,
                } if thread_id == thread && turn_id == turn => {
                    if status == "completed" && error_code.is_none() {
                        return Ok(thread);
                    }
                    return Err(RuntimeError::ProtocolError);
                }
                CodexRpcEvent::ToolCall(_)
                | CodexRpcEvent::RequestDenied { .. }
                | CodexRpcEvent::NativeInteractionRequest(_) => {
                    return Err(RuntimeError::ShellDenied)
                }
                _ => {}
            }
        }
    }
}
