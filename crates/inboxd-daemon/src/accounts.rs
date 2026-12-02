//! Account-wide directory and direct owner-TUI operations. Credentials never cross RPC.
use crate::accounts_backend::{AccountBackend, ProviderIo, pagination::MessagePages};
use inboxd_storage::{StorageActor, StorageOperation};
use serde_json::{Value, json};
use std::{collections::BTreeMap, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::Mutex,
};
use zeroize::Zeroizing;

#[path = "accounts_live.rs"]
mod live;
#[path = "accounts_schedule.rs"]
mod schedule;
#[path = "accounts_search.rs"]
mod search;
use schedule::Schedule;

#[derive(Clone)]
pub struct AccountConfig {
    pub platform: String,
    pub account: String,
    pub config: Zeroizing<String>,
}
struct Slot {
    config: AccountConfig,
    chats: Vec<Value>,
    loaded: bool,
    failed: bool,
    error: Option<String>,
    backend: Option<AccountBackend>,
    backend_seed: AccountBackend,
    generation: u64,
    last_read_order: u64,
    sending: std::sync::Weak<()>,
    message_pages: MessagePages,
}
impl Slot {
    fn take_backend(&mut self) -> AccountBackend {
        let backend = self
            .backend
            .take()
            .unwrap_or_else(|| self.backend_seed.fork());
        self.backend_seed = backend.fork();
        backend
    }
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.backend = None;
        self.message_pages.clear();
    }
}
type WorkerCall = for<'a> fn(
    &'a AccountConfig,
    &'a Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>,
>;
#[derive(Default, Clone)]
struct Snapshot {
    chats: Vec<Value>,
    errors: Vec<Value>,
    refreshing: bool,
    loaded: bool,
    updated: Option<std::time::Instant>,
}
struct Entry {
    refresh_task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    config: AccountConfig,
    slot: Arc<Mutex<Slot>>,
    schedule: Arc<Schedule>,
    snapshot: Arc<std::sync::Mutex<Snapshot>>,
}
pub(crate) struct AccountService {
    run_worker: Option<WorkerCall>,
    storage: Option<Arc<StorageActor>>,
    events: Option<Arc<crate::server::EventHub>>,
    replies: Option<Arc<crate::reply::ReplyService>>,
    pub(crate) work: crate::work_status::WorkStatus,
    searches: std::sync::Mutex<search::SearchJobs>,
    observation_sequence: std::sync::atomic::AtomicU64,
    slots: Vec<Entry>,
    pages: std::sync::Mutex<BTreeMap<u64, (std::time::Instant, Value)>>,
    sequence: std::sync::atomic::AtomicU64,
    pub(crate) read_sync: Mutex<()>,
    history_lock: Mutex<()>,
}
impl AccountService {
    pub(crate) fn new(configs: Vec<AccountConfig>) -> Self {
        Self {
            run_worker: None,
            storage: None,
            events: None,
            replies: None,
            work: Default::default(),
            searches: Default::default(),
            observation_sequence: std::sync::atomic::AtomicU64::new(0),
            pages: Default::default(),
            sequence: std::sync::atomic::AtomicU64::new(0),
            read_sync: Mutex::new(()),
            history_lock: Mutex::new(()),
            slots: configs
                .into_iter()
                .map(|config| Entry {
                    refresh_task: Default::default(),
                    config: config.clone(),
                    snapshot: Default::default(),
                    schedule: Default::default(),
                    slot: Arc::new(Mutex::new(Slot {
                        backend: Some(AccountBackend::new(&config.platform)),
                        backend_seed: AccountBackend::new(&config.platform),
                        generation: 0,
                        last_read_order: 0,
                        sending: Default::default(),
                        message_pages: MessagePages::default(),
                        config,
                        chats: vec![],
                        loaded: false,
                        failed: false,
                        error: None,
                    })),
                })
                .collect(),
        }
    }
    pub(crate) fn with_storage(mut self, storage: Arc<StorageActor>) -> Self {
        self.storage = Some(storage);
        self
    }
    pub(crate) fn with_events(mut self, events: Arc<crate::server::EventHub>) -> Self {
        self.events = Some(events);
        self
    }
    pub(crate) fn with_replies(mut self, replies: Arc<crate::reply::ReplyService>) -> Self {
        self.replies = Some(replies);
        self
    }
    pub(crate) async fn list(&self, params: &Value) -> Result<Value, String> {
        self.list_filtered(params, None).await
    }
    pub(crate) async fn accessible_chats(&self) -> Vec<Value> {
        let mut chats = Vec::new();
        for entry in &self.slots {
            let slot = entry.slot.lock().await;
            for row in &slot.chats {
                chats.push(crate::reply::storage_chat(json!({"platform":row["platform"],"account":row["account"],"chat_id":row["chat_id"]})));
            }
        }
        chats
    }
    async fn list_filtered(
        &self,
        params: &Value,
        target: Option<(&str, &str)>,
    ) -> Result<Value, String> {
        if let Some(cursor) = params["cursor"].as_str() {
            let (id, offset) = cursor.split_once(':').ok_or("목록을 다시 불러오세요")?;
            let id = id.parse::<u64>().map_err(|_| "잘못된 목록 커서")?;
            let offset = offset.parse::<usize>().map_err(|_| "잘못된 목록 커서")?;
            let mut result = {
                let pages = self.pages.lock().unwrap();
                let (created, snapshot) = pages.get(&id).ok_or("목록을 다시 불러오세요")?;
                if created.elapsed() > Duration::from_secs(120) {
                    return Err("목록을 다시 불러오세요".into());
                }
                directory_page(snapshot, id, offset)?
            };
            self.enrich_directory(&mut result).await?;
            return Ok(result);
        }
        let background = params["background"] == true;
        for entry in &self.slots {
            if target.is_some_and(|(platform, account)| {
                entry.config.platform != platform || entry.config.account != account
            }) {
                continue;
            }
            let mut snapshot = entry.snapshot.lock().unwrap();
            let expired = background
                && snapshot
                    .updated
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(30));
            if snapshot.refreshing || !(params["refresh"] == true || !snapshot.loaded || expired) {
                continue;
            }
            snapshot.refreshing = true;
            let shared = Arc::clone(&entry.slot);
            let published = Arc::clone(&entry.snapshot);
            let schedule = Arc::clone(&entry.schedule);
            let runner = self.run_worker;
            let refresh = params["refresh"] == true;
            let task = tokio::spawn(async move {
                let Ok(_admission) = schedule.admit(false) else {
                    // Congestion is not an account/provider failure. Keep the last
                    // healthy directory and reserved send capacity usable.
                    published.lock().unwrap().refreshing = false;
                    return;
                };
                let mut slot = shared.lock().await;
                let config = slot.config.clone();
                let overlapped_send = slot.sending.upgrade().is_some();
                slot.invalidate();
                let generation = slot.generation;
                let mut backend = slot.take_backend();
                drop(slot);
                let result = call_account(
                    &config,
                    &mut backend,
                    &schedule,
                    &json!({"op":"chats", "refresh":refresh}),
                    runner,
                )
                .await
                .and_then(|value| validate_chats(&config, &value));
                let mut slot = shared.lock().await;
                if overlapped_send
                    || slot.sending.upgrade().is_some()
                    || generation != slot.generation
                {
                    // A concurrent send/refresh superseded this directory snapshot.
                    published.lock().unwrap().refreshing = false;
                    return;
                }
                slot.backend = Some(backend);
                match result {
                    Ok(chats) => {
                        slot.chats = chats;
                        slot.loaded = true;
                        slot.failed = false;
                        slot.error = None;
                    }
                    Err(error) => {
                        slot.failed = true;
                        slot.error = Some(error);
                    }
                }
                let errors = if slot.failed {
                    vec![
                        json!({"platform":slot.config.platform,"account":slot.config.account,"message":slot.error.as_deref().unwrap_or("채팅 목록을 가져오지 못했습니다")}),
                    ]
                } else {
                    vec![]
                };
                *published.lock().unwrap() = Snapshot {
                    chats: slot.chats.clone(),
                    errors,
                    loaded: true,
                    refreshing: false,
                    updated: Some(std::time::Instant::now()),
                };
            });
            *entry.refresh_task.lock().unwrap() = Some(task.abort_handle());
        }
        if !background {
            while self.slots.iter().any(|e| {
                target.is_none_or(|(platform, account)| {
                    e.config.platform == platform && e.config.account == account
                }) && e.snapshot.lock().unwrap().refreshing
            }) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let mut chats = vec![];
        let mut errors = vec![];
        let mut refreshing = false;
        for entry in &self.slots {
            let snapshot = entry.snapshot.lock().unwrap();
            chats.extend(snapshot.chats.clone());
            errors.extend(snapshot.errors.clone());
            refreshing |= snapshot.refreshing;
        }
        chats.sort_by(|a, b| {
            b["latest_ts"]
                .as_f64()
                .unwrap_or(0.)
                .total_cmp(&a["latest_ts"].as_f64().unwrap_or(0.))
                .then_with(|| a["platform"].as_str().cmp(&b["platform"].as_str()))
                .then_with(|| a["account"].as_str().cmp(&b["account"].as_str()))
                .then_with(|| a["chat_id"].as_str().cmp(&b["chat_id"].as_str()))
        });
        let value = json!({"available":!self.slots.is_empty(),"chats":chats,"errors":errors,"refreshing":refreshing});
        let id = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut result = directory_page(&value, id, 0)?;
        if !result["next_cursor"].is_null() {
            let mut pages = self.pages.lock().unwrap();
            pages.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(120));
            while pages.len() >= 32 {
                pages.pop_first();
            }
            pages.insert(id, (std::time::Instant::now(), value));
        }
        self.enrich_directory(&mut result).await?;
        Ok(result)
    }
    async fn enrich_directory(&self, result: &mut Value) -> Result<(), String> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        let rows = result["chats"].as_array().cloned().unwrap_or_default();
        self.record_unread_evidence(&rows).await?;
        if let Some(chats) = result["chats"].as_array_mut() {
            for row in chats {
                let mut scope = crate::reply::storage_chat(
                    json!({"platform":row["platform"],"account":row["account"],"chat_id":row["chat_id"]}),
                );
                row["unread"] = storage
                    .call_async(StorageOperation::ResponseUnread, scope.clone())
                    .await
                    .map_err(|e| e.message)?;
                scope["runtime_version"] = json!(crate::reply::runtime_version());
                let prepared = storage
                    .call_async(StorageOperation::ResponsePrepare, scope)
                    .await
                    .map_err(|e| e.message)?;
                row["suggestion_status"] = prepared["status"].clone();
                if prepared["status"] == "queued" {
                    if let Some(replies) = &self.replies {
                        replies.observe(crate::reply::storage_chat(json!({"platform":row["platform"],"account":row["account"],"chat_id":row["chat_id"]}))).await;
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) async fn record_unread_evidence(&self, rows: &[Value]) -> Result<(), String> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        let stored=rows.iter().map(|row|{let mut value=crate::reply::storage_chat(json!({"platform":row["platform"],"account":row["account"],"chat_id":row["chat_id"]}));value["unread_count"]=row["unread_count"].clone();value["read_through"]=row["read_through"].clone();value}).collect::<Vec<_>>();
        storage
            .call_async(StorageOperation::ResponseEvidence, json!({"chats":stored}))
            .await
            .map_err(|e| e.message)?;
        Ok(())
    }
    /// Import a verified owner archive; no provider reads, unread updates or
    /// recommendation queueing. Rooms may have left the current directory.
    pub(crate) async fn import_local_archive(
        &self,
        chat: &Value,
        params: &Value,
    ) -> Result<Value, String> {
        if chat["platform"] != "kakao" {
            return Err("local archive platform unavailable".into());
        }
        let entry = self
            .slots
            .iter()
            .find(|e| e.config.platform == "kakao" && e.config.account == chat["account"])
            .ok_or("local archive account unavailable")?;
        let config: Value = serde_json::from_str(entry.config.config.as_str())
            .map_err(|_| "local archive account configuration invalid")?;
        if config["kind"] != "kakao_personal" {
            return Err("local archive requires personal account".into());
        }
        let credentials: Value = serde_json::from_str(
            config["credentials"]
                .as_str()
                .ok_or("local archive account identity unavailable")?,
        )
        .map_err(|_| "local archive account identity unavailable")?;
        let own = credentials["userId"]
            .as_str()
            .ok_or("local archive account identity unavailable")?;
        if params["self_user_id"] != own {
            return Err("local archive self identity mismatch".into());
        }
        let source = &params["source"];
        if source["schema"] != "kakao-mac-sqlcipher-v1"
            || source["snapshot_sha256"]
                .as_str()
                .is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("local archive source invalid".into());
        }
        if params["status_only"] == true {
            let storage = self
                .storage
                .as_ref()
                .ok_or("local archive storage unavailable")?;
            let mut status=storage.call_async(StorageOperation::ReadLocalArchiveSummary,json!({"platform":"kakao","account":chat["account"],"source_id":source["snapshot_sha256"],"self_user_id":own})).await.map_err(|e|e.message)?;
            status["reader"] = json!("local_archive");
            status["coverage_state"] = json!("unknown");
            status["read_performed"] = json!(false);
            return Ok(status);
        }
        let page_id = params["page_id"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-:.".contains(&b))
            })
            .ok_or("local archive page identity invalid")?;
        let rows = params["messages"]
            .as_array()
            .filter(|r| !r.is_empty() && r.len() <= 100)
            .ok_or("local archive page invalid")?;
        if rows.iter().any(|m| {
            m["chat_id"] != chat["chat_id"]
                || m["id"]
                    .as_str()
                    .is_none_or(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
                || !m["author_id"].is_string()
                || !m["body"].is_string()
                || m["ts"].as_f64().is_none_or(|t| !t.is_finite() || t < 0.)
                || m["type"].as_i64().is_none()
        }) {
            return Err("local archive message invalid".into());
        }
        use sha2::{Digest, Sha256};
        let digest = format!(
            "{:x}",
            Sha256::digest(
                json!({"chat":chat,"self_user_id":own,"source":source,"messages":rows})
                    .to_string()
                    .as_bytes()
            )
        );
        let mut batch = chat.clone();
        batch["messages"] = json!(rows);
        batch["observed_at"] = json!(self.next_observation());
        batch["local_archive"] =
            json!({"page_id":page_id,"digest":digest,"source":source,"self_user_id":own});
        let storage = self
            .storage
            .as_ref()
            .ok_or("local archive storage unavailable")?;
        let result = storage
            .call_async(StorageOperation::ObserveMessages, batch)
            .await
            .map_err(|e| e.message)?;
        Ok(
            json!({"reader":"local_archive","page_id":page_id,"event_count":rows.len(),"stored":result["stored"],"inserted":result["inserted"].as_array().map_or(0,Vec::len),"replayed":result["replayed"]==true,"source":"verified_owner_local_archive","coverage_state":"unknown","read_performed":false}),
        )
    }
    /// Owner-only entry point; provider continuations never leave encrypted storage.
    pub(crate) async fn history(
        &self,
        chat: &Value,
        interval: &Value,
        status_only: bool,
    ) -> Result<Value, String> {
        let _serial = self.history_lock.lock().await;
        let storage = self.storage.as_ref().ok_or("history storage unavailable")?;
        let platform = chat["platform"]
            .as_str()
            .ok_or("invalid history platform")?;
        let raw_chat = chat["chat_id"].as_str().ok_or("invalid history chat")?;
        let raw_chat = if platform == "telegram" {
            raw_chat.strip_prefix("telegram:chat:").unwrap_or(raw_chat)
        } else {
            raw_chat
        };
        let scope = json!({"platform":platform,"account":chat["account"],"chat_id":crate::accounts_backend::storage_keys::chat(platform,raw_chat)});
        let entry = self
            .slots
            .iter()
            .find(|e| e.config.platform == platform && e.config.account == chat["account"])
            .ok_or("history account unavailable")?;
        let previous = storage
            .call_async(StorageOperation::ReadHistoryState, scope.clone())
            .await
            .map_err(|e| e.message)?;
        if !previous.is_null() && previous["interval"] != *interval {
            return Err("history interval differs from durable job".into());
        }
        let mut state = if previous.is_null() {
            json!({"v":1,"interval":interval,"cursor":null,"committed_pages":0,"terminal":false,"seen_cursors":[]})
        } else {
            previous.clone()
        };
        let progress = |s: &Value| json!({"status":if s["terminal"]==true {"complete"} else if s["committed_pages"]==0 {"unstarted"} else {"pending"},"committed_pages":s["committed_pages"],"terminal":s["terminal"],"coverage_state":"unknown","source":"server_accessible_history","earliest_observed_ts":s["earliest_observed_ts"],"latest_observed_ts":s["latest_observed_ts"]});
        if status_only || state["terminal"] == true {
            return Ok(json!({"progress":progress(&state),"read_performed":false,"event_count":0}));
        }
        let _admission = entry.schedule.admit(false)?;
        let mut slot = entry.slot.lock().await;
        if !slot.loaded || slot.failed {
            return Err("history account directory unavailable".into());
        }
        if !slot.chats.iter().any(|c| c["chat_id"] == raw_chat) {
            return Err("history room permission unavailable".into());
        }
        let observed = self.next_observation();
        let generation = slot.generation;
        let overlapped_send = slot.sending.upgrade().is_some();
        let mut backend = slot.take_backend();
        drop(slot);
        let result = call_account(
            &entry.config,
            &mut backend,
            &entry.schedule,
            &json!({"op":"history","chat_id":raw_chat,"cursor":state["cursor"]}),
            self.run_worker,
        )
        .await?;
        let mut slot = entry.slot.lock().await;
        if !overlapped_send
            && slot.sending.upgrade().is_none()
            && slot.generation == generation
            && observed >= slot.last_read_order
        {
            slot.backend = Some(backend);
            slot.last_read_order = observed;
        }
        drop(slot);
        let rows = result["messages"]
            .as_array()
            .filter(|r| r.len() <= 1000)
            .ok_or("invalid history page")?;
        if rows
            .iter()
            .any(|m| m["chat_id"] != raw_chat || m["id"].as_str().is_none_or(str::is_empty))
        {
            return Err("invalid history page scope".into());
        }
        let next = if result["complete"] == true {
            Value::Null
        } else {
            result["next_cursor"].clone()
        };
        if !next.is_null()
            && (next.as_str().is_none_or(str::is_empty)
                || next == state["cursor"]
                || state["seen_cursors"]
                    .as_array()
                    .is_some_and(|a| a.contains(&next)))
        {
            return Err("history cursor not progressing".into());
        }
        if result["complete"] != true && next.is_null() {
            return Err("history cursor unavailable".into());
        }
        let seen = state["seen_cursors"]
            .as_array_mut()
            .ok_or("invalid history state")?;
        if !next.is_null() {
            seen.push(next.clone());
            if seen.len() > 128 {
                seen.remove(0);
            }
        }
        state["cursor"] = next.clone();
        state["terminal"] = json!(next.is_null());
        state["committed_pages"] = json!(state["committed_pages"].as_u64().unwrap_or(0) + 1);
        for row in rows {
            let ts = row["ts"]
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.)
                .ok_or("invalid history timestamp")?;
            state["earliest_observed_ts"] =
                json!(state["earliest_observed_ts"].as_f64().unwrap_or(ts).min(ts));
            state["latest_observed_ts"] =
                json!(state["latest_observed_ts"].as_f64().unwrap_or(ts).max(ts));
        }
        let observations = crate::accounts_backend::storage_keys::observations(platform, rows);
        let mut batch = scope;
        batch["observed_at"] = json!(observed);
        batch["messages"] = json!(observations);
        batch["expected_history_checkpoint"] = previous;
        batch["history_checkpoint"] = state.clone();
        let stored = storage
            .call_async(StorageOperation::ObserveMessages, batch)
            .await
            .map_err(|e| e.message)?;
        if let Some(events) = &self.events {
            let _ = events.publish("message.upserted", json!({"chat":chat}));
        }
        Ok(
            json!({"progress":progress(&state),"read_performed":true,"event_count":rows.len(),"stored":stored["stored"],"inserted":stored["inserted"].as_array().map_or(0,Vec::len),"coverage_state":"unknown"}),
        )
    }
    pub(crate) fn slack_accounts(&self) -> Value {
        let accounts: Vec<_> = self
            .slots
            .iter()
            .filter(|e| e.config.platform == "slack")
            .map(|e| &e.config.account)
            .collect();
        json!({"accounts": accounts})
    }

    pub(crate) async fn slack_api(&self, params: &Value) -> Result<Value, String> {
        let entry = self
            .slots
            .iter()
            .find(|e| e.config.platform == "slack" && e.config.account == params["account"])
            .ok_or("연결된 Slack 계정이 없습니다. inboxd slack accounts로 확인하세요")?;
        let _admission = entry.schedule.admit(true)?;
        let _send = entry.schedule.sends.lock().await;
        let mut slot = entry.slot.lock().await;
        slot.invalidate();
        let mut io = WorkerTransport {
            config: &entry.config,
            schedule: &entry.schedule,
        };
        let result = io.call(json!({"op":"slack_api","method":params["method"],"params":params["params"],"encoding":params["encoding"]})).await?;
        Ok(result["data"].clone())
    }

    /// Owner-confirmed room mutation. Serialize with sends and fence older reads.
    pub(crate) async fn leave(&self, params: &Value) -> Result<Value, String> {
        let fields = params.as_object().ok_or("잘못된 나가기 요청")?;
        if fields.len() != 3
            || !["platform", "account", "chat_id"].iter().all(|k| {
                params[*k]
                    .as_str()
                    .is_some_and(|v| !v.is_empty() && v.len() <= 256)
            })
        {
            return Err("정확한 대화방 식별자가 필요합니다".into());
        }
        let entry = self
            .slots
            .iter()
            .find(|e| {
                e.config.platform == params["platform"] && e.config.account == params["account"]
            })
            .ok_or("연결된 계정 없음")?;
        let _admission = entry.schedule.admit(true)?;
        let _guard = entry.schedule.sends.lock().await;
        let mut slot = entry.slot.lock().await;
        if !slot.loaded
            || slot.failed
            || !slot.chats.iter().any(|c| c["chat_id"] == params["chat_id"])
        {
            return Err("연결된 계정의 대화방이 아닙니다".into());
        }
        let mut backend = slot.take_backend();
        slot.invalidate();
        let outcome = call_account(
            &entry.config,
            &mut backend,
            &entry.schedule,
            &json!({"op":"leave","chat_id":params["chat_id"]}),
            self.run_worker,
        )
        .await;
        slot.invalidate();
        let result = outcome.map_err(|_| {
            "나가기 결과를 확인하지 못했습니다. 원본 메신저에서 확인하세요".to_string()
        })?;
        if result["state"] != "Left" {
            return Err("나가기 완료를 확인하지 못했습니다".into());
        }
        slot.chats.retain(|c| c["chat_id"] != params["chat_id"]);
        entry.snapshot.lock().unwrap().chats = slot.chats.clone();
        drop(slot);
        if let Some(events) = &self.events {
            let _ = events.publish("account.changed", json!({"phase":"left","chat":params}));
        }
        Ok(result)
    }

    pub(crate) async fn query(&self, op: &str, params: &Value) -> Result<Value, String> {
        self.query_inner(op, params, true).await
    }
    // Background observations refresh provider caches without invalidating
    // unrelated user reads or their snapshot continuation handles.
    async fn observe_recent(&self, params: &Value) -> Result<Value, String> {
        self.query_inner("messages", params, false).await
    }
    async fn query_inner(
        &self,
        op: &str,
        params: &Value,
        invalidate_refresh: bool,
    ) -> Result<Value, String> {
        #[cfg(test)]
        if op == "send" {
            let storage = self.storage.as_ref().ok_or("전송 기록 저장소 없음")?;
            let mut request = json!({"request_id":params["request_id"],"chat":{"platform":params["platform"],"account":params["account"],"chat_id":params["chat_id"]},"body":params["body"]});
            if let Some(parent) = params.get("parent_id") {
                request["parent_id"] = parent.clone();
            }
            return crate::direct_send::execute(
                storage,
                &crate::CapabilityRegistry::new(vec![]).unwrap(),
                self,
                &request,
                json!({"role":"sender"}),
            )
            .await;
        }
        let work = self.work.start(&format!("account.{op}"), json!({"platform":params["platform"],"account":params["account"],"chat_id":params["chat_id"]}))?;
        let observed = self.next_observation();
        let mut request = params.clone();
        request["_observation_order"] = json!(observed);
        let result = async {
            let mut result = self
                .dispatch_query_inner(op, &request, invalidate_refresh)
                .await?;
            let observed = result
                .as_object_mut()
                .and_then(|r| r.remove("_observation_order"))
                .and_then(|v| v.as_u64())
                .unwrap_or(observed);
            if op != "send" {
                self.persist_observations(params, &result, observed).await?;
            }
            Ok(result)
        }
        .await;
        work.finish(result.is_ok());
        result
    }
    pub(crate) async fn mark_read(&self, task: &Value) -> Result<Value, String> {
        let platform = task["platform"].as_str().ok_or("메신저 없음")?;
        let account = task["account"].as_str().ok_or("계정 없음")?;
        let entry = self
            .slots
            .iter()
            .find(|entry| entry.config.platform == platform && entry.config.account == account)
            .ok_or("연결된 계정 없음")?;
        if {
            let slot = entry.slot.lock().await;
            !slot.loaded || slot.failed
        } {
            tokio::time::timeout(
                Duration::from_secs(30),
                self.list_filtered(&json!({"refresh":true}), Some((platform, account))),
            )
            .await
            .map_err(|_| "계정 채팅 목록 조회 시간 초과")??;
        }
        self.dispatch_query("mark_read", &json!({"platform":task["platform"],"account":task["account"],"chat_id":task["chat_id"],"message_id":task["cursor"]})).await
    }
    /// Fixed binding workers and account reads use different provider sessions,
    /// but must share the same cache invalidation boundary. Keep the marker alive
    /// across dispatch so overlapping reads cannot republish pre-send data.
    pub(crate) async fn with_external_send<F>(
        &self,
        destination: &Value,
        dispatch: F,
    ) -> Result<Value, String>
    where
        F: std::future::Future<Output = Result<Value, String>>,
    {
        let Some(entry) = self.slots.iter().find(|entry| {
            destination["platform"] == entry.config.platform
                && destination["account"] == entry.config.account
        }) else {
            return dispatch.await;
        };
        let _serial = entry.schedule.sends.lock().await;
        let scope = Arc::new(());
        {
            let mut slot = entry.slot.lock().await;
            slot.invalidate();
            slot.sending = Arc::downgrade(&scope);
        }
        let result = dispatch.await;
        entry.slot.lock().await.invalidate();
        drop(scope);
        result
    }

    pub(crate) async fn prepare_send(&self, params: &Value) -> Result<(), String> {
        let platform = params["platform"].as_str().ok_or("메신저 없음")?;
        let account = params["account"].as_str().ok_or("계정 없음")?;
        let entry = self
            .slots
            .iter()
            .find(|e| e.config.platform == platform && e.config.account == account)
            .ok_or("연결된 계정 없음")?;
        let needs_refresh = {
            let slot = entry.slot.lock().await;
            !slot.loaded || slot.failed
        };
        if needs_refresh {
            tokio::time::timeout(
                Duration::from_secs(30),
                self.list_filtered(&json!({"refresh":true}), Some((platform, account))),
            )
            .await
            .map_err(|_| "계정 채팅 목록 조회 시간 초과")??;
        }
        Ok(())
    }
    pub(crate) async fn validate_send(&self, params: &Value) -> Result<(), String> {
        params["body"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 16000)
            .ok_or("메시지 크기 제한")?;
        let entry = self
            .slots
            .iter()
            .find(|e| {
                e.config.platform == params["platform"] && e.config.account == params["account"]
            })
            .ok_or("연결된 계정 없음")?;
        let slot = entry.slot.lock().await;
        if !slot.loaded || slot.failed {
            return Err(slot
                .error
                .clone()
                .unwrap_or_else(|| "채팅 목록을 먼저 불러오세요".into()));
        }
        if !slot
            .chats
            .iter()
            .any(|chat| chat["chat_id"] == params["chat_id"] && chat["can_send"] == true)
        {
            return Err("연결된 쓰기 가능한 채팅방이 아닙니다".into());
        }
        Ok(())
    }
    pub(crate) async fn dispatch_query(&self, op: &str, params: &Value) -> Result<Value, String> {
        self.dispatch_query_inner(op, params, true).await
    }
    async fn dispatch_query_inner(
        &self,
        op: &str,
        params: &Value,
        invalidate_refresh: bool,
    ) -> Result<Value, String> {
        let platform = params["platform"].as_str().ok_or("메신저 없음")?;
        let account = params["account"].as_str().ok_or("계정 없음")?;
        for entry in &self.slots {
            if entry.config.platform != platform || entry.config.account != account {
                continue;
            }
            if op == "send" {
                params["body"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 16000)
                    .ok_or("메시지 크기 제한")?;
                params["request_id"]
                    .as_str()
                    .filter(|s| s.len() >= 16 && s.len() <= 80)
                    .ok_or("전송 식별자 없음")?;
                params["chat_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("채팅방 없음")?;
            }
            let mutation = matches!(op, "send" | "mark_read");
            let _admission = entry.schedule.admit(mutation)?;
            let _send_guard = if mutation {
                Some(entry.schedule.sends.lock().await)
            } else {
                None
            };
            let mut slot = entry.slot.lock().await;
            if !slot.loaded || slot.failed {
                return Err(slot
                    .error
                    .clone()
                    .unwrap_or_else(|| "채팅 목록을 먼저 불러오세요".into()));
            }
            let chat = params["chat_id"].as_str();
            if let Some(id) = chat {
                if !slot.chats.iter().any(|c| c["chat_id"] == id) {
                    return Err("연결된 계정의 채팅방이 아닙니다".into());
                }
            }
            if op != "search" && chat.is_none() {
                return Err("채팅방 없음".into());
            }
            let mut request = params.clone();
            request["op"] = json!(op);
            if op == "send" {
                if !slot
                    .chats
                    .iter()
                    .any(|c| c["chat_id"] == chat.unwrap() && c["can_send"] == true)
                {
                    return Err("읽기 전용 채팅방".into());
                }
                let body = params["body"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 16000)
                    .ok_or("메시지 크기 제한")?;
                let mut backend = slot.take_backend();
                let send_scope = Arc::new(());
                slot.sending = Arc::downgrade(&send_scope);
                slot.invalidate();
                let generation = slot.generation;
                drop(slot);
                let mut outcome = match call_account(
                    &entry.config,
                    &mut backend,
                    &entry.schedule,
                    &request,
                    self.run_worker,
                )
                .await
                {
                    Ok(value) => value,
                    Err(_) => json!({"state":"Uncertain"}),
                };
                if let Some(messages) = outcome["messages"].as_array_mut() {
                    messages.retain(|m| m["chat_id"] == chat.unwrap());
                    for message in messages {
                        message["platform"] = json!(platform);
                        message["account"] = json!(account);
                    }
                }
                let mut slot = entry.slot.lock().await;
                let cache_valid = slot.generation == generation;
                slot.invalidate();
                drop(send_scope);
                if cache_valid {
                    slot.backend = Some(backend);
                }
                if outcome["state"] == "Sent" {
                    if let Some(room) = slot
                        .chats
                        .iter_mut()
                        .find(|c| c["chat_id"] == chat.unwrap())
                    {
                        room["preview"] = json!(body.chars().take(200).collect::<String>());
                        room["latest_ts"] = json!(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0., |d| d.as_secs_f64())
                        );
                    }
                }
                entry.snapshot.lock().unwrap().chats = slot.chats.clone();
                drop(slot);
                if !matches!(
                    outcome["state"].as_str(),
                    Some("Sent" | "Failed" | "Uncertain")
                ) {
                    outcome = json!({"state":"Uncertain"});
                }
                return Ok(outcome);
            }
            if op == "mark_read" {
                params["message_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                    .ok_or("읽음 커서 없음")?;
                let mut backend = slot.take_backend();
                drop(slot);
                let result = call_account(
                    &entry.config,
                    &mut backend,
                    &entry.schedule,
                    &request,
                    self.run_worker,
                )
                .await;
                let mut slot = entry.slot.lock().await;
                if result.is_ok() {
                    slot.backend = Some(backend);
                }
                return result;
            }
            if op == "search"
                && params["query"]
                    .as_str()
                    .is_none_or(|q| q.trim().is_empty() || q.len() > 1000)
            {
                return Err("검색어를 입력하세요".into());
            }
            if invalidate_refresh && request["refresh"] == true {
                slot.invalidate();
            }
            let (buffered, seen) = slot.message_pages.begin(&mut request)?;
            let generation = slot.generation;
            let overlapped_send = slot.sending.upgrade().is_some();
            let mut backend = if buffered.is_none() {
                Some(slot.take_backend())
            } else {
                None
            };
            drop(slot);
            let mut result = match buffered {
                Some(buffered) => buffered,
                None => {
                    let mut result = call_account(
                        &entry.config,
                        backend.as_mut().unwrap(),
                        &entry.schedule,
                        &request,
                        self.run_worker,
                    )
                    .await?;
                    result["_observation_order"] = request["_observation_order"].clone();
                    result
                }
            };
            let mut slot = entry.slot.lock().await;
            let superseded = overlapped_send
                || slot.sending.upgrade().is_some()
                || slot.generation != generation;
            let read_order = result["_observation_order"].as_u64().unwrap_or(0);
            if !superseded && read_order >= slot.last_read_order {
                if let Some(backend) = backend {
                    slot.backend = Some(backend);
                    slot.last_read_order = read_order;
                }
            }
            if let Some(messages) = result["messages"].as_array_mut() {
                messages.retain(|m| {
                    slot.chats.iter().any(|c| c["chat_id"] == m["chat_id"])
                        && chat.is_none_or(|id| m["chat_id"] == id)
                });
                for m in messages {
                    m["platform"] = json!(platform);
                    m["account"] = json!(account);
                }
            }
            if superseded {
                // A complete, already bounded read may still be returned as its
                // own snapshot. Never repopulate invalidated cursor registries.
                if result["next_cursor"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                    || result["messages"].as_array().is_none_or(|m| {
                        m.len() > request["limit"].as_u64().unwrap_or(30).clamp(1, 30) as usize
                    })
                    || serde_json::to_vec(&result).map_or(true, |bytes| bytes.len() > 58_000)
                {
                    return Err("조회 중 계정 상태가 변경되었습니다. 다시 조회하세요".into());
                }
                return Ok(result);
            }
            return slot.message_pages.finish(result, &request, seen);
        }
        Err("등록된 계정이 아닙니다".into())
    }
}
fn validate_chats(config: &AccountConfig, result: &Value) -> Result<Vec<Value>, String> {
    let items = result["chats"].as_array().ok_or("채팅 목록 응답 오류")?;
    if items.len() > 20000 {
        return Err("채팅 목록 제한 초과".into());
    }
    let mut unique = BTreeMap::new();
    for item in items {
        let id = item["chat_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or("채팅 식별자 오류")?;
        let title = item["title"]
            .as_str()
            .filter(|s| s.len() <= 2000)
            .ok_or("채팅 이름 오류")?;
        let preview = item["preview"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect::<String>();
        unique.insert(id.to_owned(),json!({"platform":config.platform,"account":config.account,"chat_id":id,"display_name":title,"latest_ts":item["latest_ts"],"preview":preview,"can_send":item["can_send"]==true,"unread_count":item["unread"],"read_through":if matches!(config.platform.as_str(),"kakao"|"telegram") {item["read_through"].clone()} else {Value::Null}}));
    }
    Ok(unique.into_values().collect())
}
fn directory_page(snapshot: &Value, id: u64, offset: usize) -> Result<Value, String> {
    let chats = snapshot["chats"].as_array().ok_or("목록 오류")?;
    if offset > chats.len() {
        return Err("잘못된 목록 커서".into());
    }
    let mut end = (offset + 40).min(chats.len());
    while end > offset + 1
        && serde_json::to_vec(&chats[offset..end])
            .map_err(|_| "목록 오류")?
            .len()
            > 55000
    {
        end -= 1;
    }
    let mut result = snapshot.clone();
    result["chats"] = json!(&chats[offset..end]);
    result["next_cursor"] = json!((end < chats.len()).then(|| format!("{id}:{end}")));
    Ok(result)
}
struct WorkerProcess {
    _child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: BufReader<tokio::process::ChildStdout>,
    _events: Option<live::EventReader>,
}
fn account_worker_name(platform: &str) -> &'static str {
    if platform == "slack" {
        "inboxd-slack-native"
    } else {
        "inboxd-account-worker"
    }
}

impl WorkerProcess {
    fn start(config: &AccountConfig, schedule: &Schedule) -> Result<Self, String> {
        let executable = std::env::current_exe()
            .map_err(|_| "실행 경로 오류")?
            .with_file_name(account_worker_name(&config.platform));
        crate::worker::validate_trusted_executable_for_owner(
            &executable,
            rustix::process::geteuid().as_raw(),
        )
        .map_err(|_| "계정 워커 검증 실패")?;
        let mut child = Command::new(executable)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("INBOXD_ACCOUNT_CONFIG", config.config.as_str())
            .env("INBOXD_ACCOUNT_STREAM", "1")
            .env("INBOXD_ACCOUNT_LIVE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "계정 워커 실행 실패")?;
        let input = child.stdin.take().ok_or("워커 입력 오류")?;
        let output = BufReader::new(child.stdout.take().ok_or("워커 출력 오류")?);
        let events = live::read_events(
            child.stderr.take().ok_or("수신 채널 오류")?,
            schedule.live.clone(),
            schedule.deletion_sink.lock().unwrap().clone(),
        );
        Ok(Self {
            _events: Some(events),
            _child: child,
            input,
            output,
        })
    }
    async fn request(&mut self, request: &Value) -> Result<Value, String> {
        let mut bytes = serde_json::to_vec(request).map_err(|_| "요청 오류")?;
        if bytes.len() > 65536 {
            return Err("요청 크기 제한".into());
        }
        bytes.push(b'\n');
        self.input
            .write_all(&bytes)
            .await
            .map_err(|_| "워커 입력 실패")?;
        let mut response = vec![];
        (&mut self.output)
            .take(12_000_002)
            .read_until(b'\n', &mut response)
            .await
            .map_err(|_| "워커 출력 실패")?;
        if response.len() > 12_000_001 || response.last() != Some(&b'\n') {
            return Err("워커 응답 제한".into());
        }
        let value: Value = serde_json::from_slice(&response).map_err(|_| "워커 응답 오류")?;
        if value["ok"] != true {
            if matches!(
                value["error"].as_str(),
                Some(
                    "provider_rate_limit"
                        | "KakaoTalk 인증 자동 복구 대기 중입니다. 잠시 후 다시 시도합니다. 계속되면 inboxd connect kakao로 휴대폰 인증하세요."
                        | "KakaoTalk 인증이 만료되었습니다. inboxd connect kakao로 다시 연결하세요."
                        | "Slack 인증이 만료되었습니다. inboxd connect slack으로 다시 연결하세요."
                        | "Telegram 세션이 해제되었습니다. inboxd connect telegram으로 다시 연결하세요."
                )
            ) {
                return Err(value["error"].as_str().unwrap().into());
            }
            return Err("메신저 요청 실패".into());
        }
        Ok(value["result"].clone())
    }
}
async fn call_account(
    config: &AccountConfig,
    backend: &mut AccountBackend,
    schedule: &Schedule,
    request: &Value,
    runner: Option<WorkerCall>,
) -> Result<Value, String> {
    if let Some(run) = runner {
        return run(config, request).await;
    }
    let mut io = WorkerTransport { config, schedule };
    tokio::time::timeout(Duration::from_secs(90), backend.run(request, &mut io))
        .await
        .unwrap_or_else(|_| Err("메신저 응답 시간 초과".into()))
}

struct WorkerTransport<'a> {
    config: &'a AccountConfig,
    schedule: &'a Schedule,
}
impl ProviderIo for WorkerTransport<'_> {
    async fn call(&mut self, request: Value) -> Result<Value, String> {
        let typed =
            crate::accounts_backend::contract::validate_request(request, &self.config.platform)?;
        let request = serde_json::to_value(&typed).map_err(|_| "요청 오류")?;
        // Only this primitive/batch holds the FIFO worker lock. A long traversal
        // rejoins behind waiting interactive jobs at its next provider call.
        let mut worker = self.schedule.worker.lock().await;
        let mut process = match worker.take() {
            Some(process) => process,
            None => WorkerProcess::start(self.config, self.schedule)?,
        };
        let result = tokio::time::timeout(Duration::from_secs(90), process.request(&request))
            .await
            .unwrap_or_else(|_| Err("메신저 응답 시간 초과".into()));
        let result = result.and_then(|value| {
            crate::accounts_backend::contract::validate_result(&typed, &value)?;
            Ok(value)
        });
        // Cancellation during our I/O drops our taken process; cancellation while
        // queued cannot touch the active job's process. Never replay a request.
        if result.is_ok() {
            *worker = Some(process);
        }
        result
    }
}

#[cfg(test)]
#[path = "accounts_process_tests.rs"]
mod process_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SENDS: AtomicUsize = AtomicUsize::new(0);
    fn fake<'a>(
        _: &'a AccountConfig,
        request: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async move {
            match request["op"].as_str() {
                Some("chats") => Ok(
                    json!({"chats":[{"chat_id":"room","title":"원래 이름","latest_ts":42,"preview":"hi","can_send":true}]}),
                ),
                Some("send") => {
                    SENDS.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"state":"Sent","receipt":"provider-id"}))
                }
                _ => Ok(
                    json!({"messages":[{"id":"ok","chat_id":"room","author_id":"u","author_name":"Name","ts":42,"body":"hi"},{"id":"foreign","chat_id":"other-account-room","author_id":"u","author_name":"Name","ts":42,"body":"foreign"}]}),
                ),
            }
        })
    }
    #[tokio::test]
    async fn leave_validates_scope_and_evicts_only_acknowledged_room() {
        fn worker<'a>(
            config: &'a AccountConfig,
            request: &'a Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
        {
            Box::pin(async move {
                if request["op"] == "leave" {
                    assert_eq!(request["chat_id"], "room");
                    if config.account == "fail" {
                        return Err("provider failed".into());
                    }
                    return Ok(json!({"state":"Left"}));
                }
                fake(config, request).await
            })
        }
        let mut service = AccountService::new(
            ["one", "two", "fail"]
                .into_iter()
                .map(|account| AccountConfig {
                    platform: "kakao".into(),
                    account: account.into(),
                    config: Zeroizing::new("{}".into()),
                })
                .collect(),
        );
        service.run_worker = Some(worker);
        let target = json!({"platform":"kakao","account":"one","chat_id":"room"});
        assert!(service.leave(&target).await.is_err());
        service.list(&json!({})).await.unwrap();
        assert!(
            service
                .leave(&json!({"platform":"kakao","account":"one","chat_id":"foreign"}))
                .await
                .is_err()
        );
        assert!(
            service
                .leave(&json!({"platform":"kakao","account":"one","chat_id":"room","extra":true}))
                .await
                .is_err()
        );
        assert_eq!(service.leave(&target).await.unwrap()["state"], "Left");
        assert!(service.leave(&target).await.is_err());
        assert!(
            service
                .leave(&json!({"platform":"kakao","account":"fail","chat_id":"room"}))
                .await
                .is_err()
        );
        let rooms = service.list(&json!({})).await.unwrap();
        let rows = rooms["chats"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r["account"] != "one"));
    }

    #[tokio::test]
    async fn direct_send_warms_only_target_account_and_revoked_binding_never_falls_back() {
        fn isolated<'a>(
            config: &'a AccountConfig,
            request: &'a Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
        {
            Box::pin(async move {
                assert_eq!(
                    config.account, "target",
                    "unrelated account must never load"
                );
                match request["op"].as_str() {
                    Some("chats") => Ok(
                        json!({"chats":[{"chat_id":"room","title":"room","latest_ts":0,"can_send":true}]}),
                    ),
                    Some("send") => Ok(json!({"state":"Sent","receipt":"only-target"})),
                    _ => panic!("unexpected operation"),
                }
            })
        }
        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().canonicalize().unwrap().join("direct.db");
        let storage = Arc::new(
            StorageActor::start(inboxd_storage::StorageActorConfig::new(&path, [0x76; 32]))
                .unwrap(),
        );
        let mut accounts = AccountService::new(
            ["target", "other"]
                .iter()
                .map(|account| AccountConfig {
                    platform: "slack".into(),
                    account: (*account).into(),
                    config: Zeroizing::new("{}".into()),
                })
                .collect(),
        )
        .with_storage(storage.clone());
        accounts.run_worker = Some(isolated);
        let registry = crate::CapabilityRegistry::new(vec![]).unwrap();
        let params = json!({"request_id":"cold-target-123456789","chat":{"platform":"slack","account":"target","chat_id":"room"},"body":"hello"});
        let outcome = crate::direct_send::execute(
            &storage,
            &registry,
            &accounts,
            &params,
            json!({"role":"sender"}),
        )
        .await
        .unwrap();
        assert_eq!(outcome["state"], "Sent");
        assert!(!accounts.slots[1].slot.lock().await.loaded);
        let denied = crate::TrustedBinding::new_static("fixed", json!({"v":1,"resource":{"v":1,"kind":"chat","platform":"slack","account":"target","chat_id":"room"},"read":{"mode":"none","limits":null},"write":{"mode":"none","content_mode":"none","reply":false},"receipt":{"level":"none"}})).unwrap();
        let registry = crate::CapabilityRegistry::new(vec![denied]).unwrap();
        assert!(registry.revoke("fixed").await);
        let mut new = params;
        new["request_id"] = json!("revoked-target-123456789");
        let error = crate::direct_send::execute(
            &storage,
            &registry,
            &accounts,
            &new,
            json!({"role":"sender"}),
        )
        .await
        .unwrap_err();
        assert!(error.contains("revoked"), "{error}");
    }
    static RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static LOADS: AtomicUsize = AtomicUsize::new(0);
    fn gated<'a>(
        config: &'a AccountConfig,
        request: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async move {
            if request["op"] == "chats" {
                LOADS.fetch_add(1, Ordering::SeqCst);
                if config.account == "slow" {
                    RELEASE.notified().await;
                }
            }
            fake(config, request).await
        })
    }
    #[tokio::test]
    async fn background_directory_publishes_fast_accounts_and_coalesces_refresh() {
        let mut service = AccountService::new(
            ["slow", "fast"]
                .into_iter()
                .map(|account| AccountConfig {
                    platform: "telegram".into(),
                    account: account.into(),
                    config: Zeroizing::new("{}".into()),
                })
                .collect(),
        );
        service.run_worker = Some(gated);
        let first = service.list(&json!({"background":true})).await.unwrap();
        assert_eq!(first["refreshing"], true);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !service.slots[1].snapshot.lock().unwrap().loaded {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let partial = service.list(&json!({"background":true})).await.unwrap();
        assert_eq!(partial["chats"].as_array().unwrap().len(), 1);
        assert_eq!(partial["chats"][0]["account"], "fast");
        assert_eq!(partial["refreshing"], true);
        // A slow unrelated account must not hold up a completed account's messages.
        tokio::time::timeout(
            Duration::from_secs(1),
            service.query(
                "messages",
                &json!({"platform":"telegram","account":"fast","chat_id":"room"}),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        RELEASE.notify_one();
        let complete = service.list(&json!({})).await.unwrap();
        assert_eq!(complete["chats"].as_array().unwrap().len(), 2);
        service.list(&json!({"background":true})).await.unwrap();
        assert_eq!(LOADS.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn directory_pagination_uses_an_immutable_snapshot() {
        let service = AccountService::new(vec![AccountConfig {
            platform: "slack".into(),
            account: "a".into(),
            config: Zeroizing::new("{}".into()),
        }]);
        {
            let mut snapshot = service.slots[0].snapshot.lock().unwrap();
            snapshot.loaded = true;
            snapshot.updated = Some(std::time::Instant::now());
            snapshot.chats = (0..45)
                .map(|i| json!({"chat_id":i.to_string(),"latest_ts":i}))
                .collect();
        }
        let first = service.list(&json!({"background":true})).await.unwrap();
        service.slots[0].snapshot.lock().unwrap().chats.clear();
        let second = service
            .list(&json!({"cursor":first["next_cursor"]}))
            .await
            .unwrap();
        assert_eq!(second["chats"].as_array().unwrap().len(), 5);
        assert_eq!(second["chats"][4]["chat_id"], "0");
    }
    #[tokio::test]
    async fn exact_account_scope_and_pending_send_deduplication() {
        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("owner-send.db");
        let actor = Arc::new(
            StorageActor::start(inboxd_storage::StorageActorConfig::new(
                &path,
                vec![0x73; 32],
            ))
            .unwrap(),
        );
        let mut service = AccountService::new(vec![AccountConfig {
            platform: "telegram".into(),
            account: "personal".into(),
            config: Zeroizing::new("{}".into()),
        }]);
        service.storage = Some(Arc::clone(&actor));
        service.run_worker = Some(fake);
        let directory = service.list(&json!({})).await.unwrap();
        assert_eq!(directory["chats"][0]["display_name"], "원래 이름");
        let params = json!({"platform":"telegram","account":"personal","chat_id":"room","body":"hello","request_id":"unique-request-123456"});
        let (one, two) = tokio::join!(
            service.query("send", &params),
            service.query("send", &params)
        );
        let outcomes = [one.unwrap(), two.unwrap()];
        assert!(outcomes.iter().any(|o| o["state"] == "Sent"));
        assert!(
            outcomes
                .iter()
                .all(|o| o["state"] == "Sent" || o["state"] == "Uncertain")
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        let mut changed = params.clone();
        changed["body"] = json!("different");
        assert!(service.query("send", &changed).await.is_err());
        changed = params.clone();
        changed["account"] = json!("historical");
        assert!(service.query("send", &changed).await.is_err());
        changed = params.clone();
        changed["chat_id"] = json!("foreign");
        assert!(service.query("send", &changed).await.is_err());
        let messages = service.query("messages", &params).await.unwrap();
        assert_eq!(messages["messages"].as_array().unwrap().len(), 1);
        assert_eq!(messages["messages"][0]["account"], "personal");
        drop(service);
        let mut actor = Arc::try_unwrap(actor).unwrap();
        actor.shutdown().unwrap();
        drop(actor);
        let actor = Arc::new(
            StorageActor::start(inboxd_storage::StorageActorConfig::new(
                &path,
                vec![0x73; 32],
            ))
            .unwrap(),
        );
        let mut restarted = AccountService::new(vec![AccountConfig {
            platform: "telegram".into(),
            account: "personal".into(),
            config: Zeroizing::new("{}".into()),
        }])
        .with_storage(actor);
        restarted.run_worker = Some(fake);
        // Known outcomes need neither a provider call nor a fresh directory.
        assert_eq!(
            restarted.query("send", &params).await.unwrap()["state"],
            "Sent"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        let mut fresh = params.clone();
        fresh["request_id"] = json!("new-request-123456789");
        assert_eq!(
            restarted.query("send", &fresh).await.unwrap()["state"],
            "Sent"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 2);
    }
    static OVERLAP_SEND_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_SEND_RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_READ_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_READ_RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_DIR_ENTERED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_DIR_RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static OVERLAP_GATE_DIR: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static OVERLAP_SENDS: AtomicUsize = AtomicUsize::new(0);
    fn overlap<'a>(
        config: &'a AccountConfig,
        request: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async move {
            match request["op"].as_str() {
                Some("send") => {
                    OVERLAP_SENDS.fetch_add(1, Ordering::SeqCst);
                    OVERLAP_SEND_ENTERED.notify_one();
                    OVERLAP_SEND_RELEASE.notified().await;
                    Ok(json!({"state":"Sent","receipt":"accepted"}))
                }
                Some("messages") => {
                    OVERLAP_READ_ENTERED.notify_one();
                    OVERLAP_READ_RELEASE.notified().await;
                    Ok(json!({"messages":[],"next_cursor":"pre-send-cursor","complete":false}))
                }
                Some("chats") if OVERLAP_GATE_DIR.load(Ordering::SeqCst) => {
                    OVERLAP_DIR_ENTERED.notify_one();
                    OVERLAP_DIR_RELEASE.notified().await;
                    fake(config, request).await
                }
                _ => fake(config, request).await,
            }
        })
    }
    #[tokio::test]
    async fn send_overlap_fences_read_and_directory_publication_even_after_cancellation_and_restart()
     {
        for cancel in [true, false] {
            OVERLAP_GATE_DIR.store(false, Ordering::SeqCst);
            let directory = tempfile::tempdir().unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let path = directory.path().canonicalize().unwrap().join("overlap.db");
            let actor = Arc::new(
                StorageActor::start(inboxd_storage::StorageActorConfig::new(&path, [0x75; 32]))
                    .unwrap(),
            );
            let configs = vec![AccountConfig {
                platform: "kakao".into(),
                account: "a".into(),
                config: Zeroizing::new("{}".into()),
            }];
            let mut service = AccountService::new(configs.clone()).with_storage(Arc::clone(&actor));
            service.run_worker = Some(overlap);
            service.list(&json!({})).await.unwrap();
            let service = Arc::new(service);
            let params = json!({"platform":"kakao","account":"a","chat_id":"room","body":"new preview","request_id":"overlap-send-123456"});
            let sender = Arc::clone(&service);
            let sent_params = params.clone();
            let send = tokio::spawn(async move { sender.query("send", &sent_params).await });
            OVERLAP_SEND_ENTERED.notified().await;
            let reader = Arc::clone(&service);
            let read = tokio::spawn(async move {
                reader
                    .query(
                        "messages",
                        &json!({"platform":"kakao","account":"a","chat_id":"room"}),
                    )
                    .await
            });
            OVERLAP_READ_ENTERED.notified().await;
            OVERLAP_GATE_DIR.store(true, Ordering::SeqCst);
            service
                .list(&json!({"background":true,"refresh":true}))
                .await
                .unwrap();
            OVERLAP_DIR_ENTERED.notified().await;
            if cancel {
                send.abort();
                assert!(send.await.unwrap_err().is_cancelled());
            } else {
                OVERLAP_SEND_RELEASE.notify_one();
                assert_eq!(send.await.unwrap().unwrap()["state"], "Sent");
            }
            OVERLAP_READ_RELEASE.notify_one();
            assert!(
                read.await.unwrap().is_err(),
                "overlapping cursor must not survive send cancellation/completion"
            );
            OVERLAP_DIR_RELEASE.notify_one();
            service.list(&json!({})).await.unwrap();
            {
                let slot = service.slots[0].slot.lock().await;
                assert!(
                    slot.backend.is_none(),
                    "overlapping jobs must not restore stale backend cache"
                );
                assert_eq!(
                    slot.chats[0]["preview"],
                    if cancel { "hi" } else { "new preview" }
                );
            }
            drop(service);
            let mut actor = Arc::try_unwrap(actor).unwrap();
            actor.shutdown().unwrap();
            drop(actor);
            let actor =
                StorageActor::start(inboxd_storage::StorageActorConfig::new(&path, [0x75; 32]))
                    .unwrap();
            let mut restarted = AccountService::new(configs).with_storage(Arc::new(actor));
            restarted.run_worker = Some(overlap);
            let count = OVERLAP_SENDS.load(Ordering::SeqCst);
            assert_eq!(
                restarted.query("send", &params).await.unwrap()["state"],
                if cancel { "Uncertain" } else { "Sent" }
            );
            assert_eq!(
                OVERLAP_SENDS.load(Ordering::SeqCst),
                count,
                "restart must not invoke provider again"
            );
        }
    }

    #[tokio::test]
    async fn directory_admission_overload_preserves_healthy_snapshot_and_send_capacity() {
        let mut service = AccountService::new(vec![AccountConfig {
            platform: "kakao".into(),
            account: "a".into(),
            config: Zeroizing::new("{}".into()),
        }]);
        service.run_worker = Some(fake);
        service.list(&json!({})).await.unwrap();
        let reads: Vec<_> = (0..3)
            .map(|_| service.slots[0].schedule.admit(false).unwrap())
            .collect();
        let result = service.list(&json!({"refresh":true})).await.unwrap();
        assert_eq!(result["errors"], json!([]));
        assert!(!service.slots[0].slot.lock().await.failed);
        assert!(service.slots[0].schedule.admit(true).is_ok());
        drop(reads);
    }

    #[test]
    fn directory_rejects_bad_ids_and_keeps_authority_out_of_provider_payload() {
        let config = AccountConfig {
            platform: "slack".into(),
            account: "account".into(),
            config: Zeroizing::new("{}".into()),
        };
        assert!(validate_chats(&config, &json!({"chats":[{"chat_id":"","title":"bad"}]})).is_err());
        let chats=validate_chats(&config,&json!({"chats":[{"chat_id":"room","title":"Original","account":"forged","platform":"forged"}]})).unwrap();
        assert_eq!(chats[0]["platform"], "slack");
        assert_eq!(chats[0]["account"], "account");
    }
    #[test]
    fn directory_carries_own_read_evidence_from_supported_providers() {
        let mut config = AccountConfig {
            platform: "kakao".into(),
            account: "owner".into(),
            config: Zeroizing::new("{}".into()),
        };
        let result = json!({"chats":[{"chat_id":"r","title":"room","unread":0,"read_through":"9007199254740993"}]});
        assert_eq!(
            validate_chats(&config, &result).unwrap()[0]["read_through"],
            "9007199254740993"
        );
        config.platform = "telegram".into();
        assert_eq!(
            validate_chats(&config, &result).unwrap()[0]["read_through"],
            "9007199254740993"
        );
        config.platform = "slack".into();
        assert!(validate_chats(&config, &result).unwrap()[0]["read_through"].is_null());
    }
    fn failing<'a>(
        _: &'a AccountConfig,
        _: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
    {
        Box::pin(async { Err("offline".into()) })
    }
    #[tokio::test]
    async fn cached_pages_preserve_failed_refresh_and_block_send() {
        let mut service = AccountService::new(vec![AccountConfig {
            platform: "telegram".into(),
            account: "personal".into(),
            config: Zeroizing::new("{}".into()),
        }]);
        service.run_worker = Some(fake);
        service.list(&json!({})).await.unwrap();
        service.run_worker = Some(failing);
        service.list(&json!({"refresh":true})).await.unwrap();
        let cached = service.list(&json!({})).await.unwrap();
        assert_eq!(cached["chats"].as_array().unwrap().len(), 1);
        assert_eq!(cached["errors"].as_array().unwrap().len(), 1);
        assert_eq!(cached["errors"][0]["message"], "offline");
        assert_eq!(
            service
                .query(
                    "messages",
                    &json!({"platform":"telegram","account":"personal","chat_id":"room"})
                )
                .await
                .unwrap_err(),
            "offline"
        );
        assert!(service.query("send",&json!({"platform":"telegram","account":"personal","chat_id":"room","body":"hello","request_id":"another-request-1234"})).await.is_err());
        service.run_worker = Some(fake);
        assert!(
            service.list(&json!({"refresh":true})).await.unwrap()["errors"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            service
                .query(
                    "messages",
                    &json!({"platform":"telegram","account":"personal","chat_id":"room"})
                )
                .await
                .is_ok()
        );
    }
    #[tokio::test]
    async fn history_resumes_after_service_restart_and_does_not_expose_provider_cursor_or_body() {
        fn history_fake<'a>(
            _: &'a AccountConfig,
            req: &'a Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
        {
            Box::pin(async move {
                match req["op"].as_str().unwrap() {
                    "chats" => Ok(json!({"chats":[{"chat_id":"r","title":"r","can_send":true}]})),
                    "history" => {
                        let first = req["cursor"].is_null();
                        if !first {
                            assert_eq!(req["cursor"], "private-provider-anchor");
                        }
                        Ok(
                            json!({"messages":[{"id":if first {"1"}else{"2"},"chat_id":"r","author_id":"u","author_name":"synthetic name","ts":if first{1}else{2},"body":"private synthetic body"}],"complete":!first,"next_cursor":if first{json!("private-provider-anchor")}else{Value::Null}}),
                        )
                    }
                    _ => panic!("history must never send or mark read"),
                }
            })
        }
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Arc::new(
            StorageActor::start(inboxd_storage::StorageActorConfig::new(
                dir.path().canonicalize().unwrap().join("history.db"),
                [0x42; 32],
            ))
            .unwrap(),
        );
        let config = AccountConfig {
            platform: "kakao".into(),
            account: "a".into(),
            config: Zeroizing::new("{}".into()),
        };
        let chat = json!({"platform":"kakao","account":"a","chat_id":"r"});
        let interval = json!({"from_ts":0,"to_ts":10});
        for page in 1..=2 {
            let mut service =
                AccountService::new(vec![config.clone()]).with_storage(storage.clone());
            service.run_worker = Some(history_fake);
            service.list(&json!({})).await.unwrap();
            let result = service.history(&chat, &interval, false).await.unwrap();
            assert_eq!(result["progress"]["committed_pages"], page);
            assert!(!result.to_string().contains("private"));
            assert_eq!(result["progress"]["terminal"], page == 2);
            let status = service.history(&chat, &interval, true).await.unwrap();
            assert_eq!(status["progress"], result["progress"]);
            assert!(
                service
                    .history(&chat, &json!({"from_ts":0,"to_ts":11}), true)
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn owner_local_archive_accepts_archived_rooms_only_for_matched_configured_identity() {
        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Arc::new(
            StorageActor::start(inboxd_storage::StorageActorConfig::new(
                dir.path().canonicalize().unwrap().join("archive.db"),
                [0x52; 32],
            ))
            .unwrap(),
        );
        let config = AccountConfig {
            platform: "kakao".into(),
            account: "a".into(),
            config: Zeroizing::new(
                json!({"kind":"kakao_personal","credentials":json!({"userId":"7"}).to_string()})
                    .to_string(),
            ),
        };
        let service = AccountService::new(vec![config]).with_storage(storage.clone());
        let chat = json!({"platform":"kakao","account":"a","chat_id":"archived-room"});
        let params = json!({"self_user_id":"7","source":{"schema":"kakao-mac-sqlcipher-v1","snapshot_sha256":"a".repeat(64)},"page_id":"p1","messages":[{"id":"1","chat_id":"archived-room","author_id":"7","body":"private archive text","ts":1,"type":1}]});
        // No directory load or provider process is required for a left room.
        let result = service.import_local_archive(&chat, &params).await.unwrap();
        assert_eq!(result["inserted"], 1);
        assert!(!result.to_string().contains("private"));
        let replay = service.import_local_archive(&chat, &params).await.unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["inserted"], 0);
        let status = service
            .import_local_archive(
                &chat,
                &json!({"self_user_id":"7","source":params["source"],"status_only":true}),
            )
            .await
            .unwrap();
        assert_eq!(status["raw_records"], 1);
        assert_eq!(status["pages"], 1);
        assert_eq!(status["canonical_inserted"], 1);
        assert!(!status.to_string().contains("private"));
        let mut wrong = params.clone();
        wrong["self_user_id"] = json!("8");
        assert!(service.import_local_archive(&chat, &wrong).await.is_err());
        let mut wrong = params.clone();
        wrong["messages"][0]["chat_id"] = json!("foreign");
        assert!(service.import_local_archive(&chat, &wrong).await.is_err());
        let mut wrong = params;
        wrong["messages"][0]["body"] = json!("changed private source");
        assert!(service.import_local_archive(&chat, &wrong).await.is_err());
        let foreign = json!({"platform":"kakao","account":"other","chat_id":"archived-room"});
        assert!(
            service
                .import_local_archive(&foreign, &wrong)
                .await
                .is_err()
        );
    }
}
