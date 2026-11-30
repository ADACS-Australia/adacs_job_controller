#![allow(clippy::pedantic)]
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use tokio::sync::{Notify, RwLock};

use crate::cluster::file_download::FileDownloadState;
use crate::cluster::file_upload::FileUploadState;
use crate::cluster::traits::{ClusterTrait, WsConnectionSender, WsOutbound};
use crate::config::clusters::ClusterConfig;
use crate::config::settings::{
    CLIENT_TIMEOUT_SECONDS, CLUSTER_RECENT_STATE_JOB_IGNORE_SECONDS,
    CLUSTER_RESEND_MESSAGE_INTERVAL_MILLISECONDS, MAX_FILE_BUFFER_SIZE, MIN_FILE_BUFFER_SIZE,
    QUEUE_SOURCE_PRUNE_MILLISECONDS,
};
use crate::protocol::constants::{
    CANCEL_JOB, DELETE_JOB, FILE_CHUNK, FILE_DETAILS, FILE_ERROR, FILE_LIST, FILE_LIST_ERROR,
    FILE_UPLOAD_COMPLETE, FILE_UPLOAD_ERROR, JOB_COMPLETION_SOURCE, PAUSE_FILE_CHUNK_STREAM,
    SERVER_READY, SUBMIT_JOB, SYSTEM_SOURCE, UPDATE_JOB,
};
use crate::protocol::message::Message;
use crate::protocol::types::{ClusterRole, FileInfo, FileListState, JobStatus, Priority};
use crate::utils::job_source_key;
use crate::utils::uuid::generate_uuid;

const ERR_DOWNLOAD_ABORTED_CLIENT_DISCONNECTED: &str = "Download aborted: HTTP client disconnected";
const ERR_DOWNLOAD_INVALID: &str = "Download failed: invalid FILE_DETAILS message";
const ERR_DOWNLOAD_INVALID_CHUNK: &str = "Download failed: truncated FILE_CHUNK message";

fn warn_role_mismatch(name: &str, role: &ClusterRole, message_name: &str, expected: &str) {
    tracing::warn!(
        "Cluster[{}]: {} received but role is {}, expected {}",
        name,
        message_name,
        role,
        expected
    );
}

/// Shared application context needed by Cluster for DB and file-list coordination.
pub struct AppContext {
    /// `SeaORM` connection for cluster-side database operations (token lookups, job persistence).
    pub db: sea_orm::DatabaseConnection,
    /// In-flight file list requests keyed by request UUID, shared with HTTP handlers.
    pub file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>>,
}

/// Shared log message for a failed DB query, used by the resend background tasks.
fn cluster_query_failed_msg(cluster: &str, err: &dyn std::fmt::Display) -> String {
    format!("Cluster[{}]: query failed: {}", cluster, err)
}

/// The core Cluster type that implements message queuing, scheduling, and dispatch.
///
/// Each Cluster holds a priority-based message queue and a WS connection sender.
/// Background tasks handle scheduling (dequeue + send), source pruning, and
/// message resend for stale jobs.
pub struct Cluster {
    /// Static cluster configuration from `clusters.json`.
    details: ClusterConfig,
    /// WebSocket role (master, file download, or file upload).
    role: ClusterRole,
    /// Human-readable role label used in logs and metrics.
    role_string: String,

    /// WebSocket send channel; `None` when the cluster is offline.
    connection_tx: tokio::sync::watch::Sender<Option<WsConnectionSender>>,
    /// Receiver side of the connection watch channel for scheduler tasks.
    connection_rx: tokio::sync::watch::Receiver<Option<WsConnectionSender>>,

    /// Priority-ordered outbound message queues keyed by source string.
    /// Lower priority enum values are dequeued first.
    queue: PriorityQueue,

    /// Total bytes currently buffered across all queued messages.
    queued_message_size: AtomicUsize,

    /// Wakes the scheduler when new data is enqueued.
    data_notify: Notify,
    /// Wakes waiters when queued byte volume crosses backpressure thresholds.
    queue_size_notify: Notify,

    /// Whether background scheduler/prune/resend tasks should keep running.
    running: AtomicBool,
    /// Retained `JoinHandle`s for dedicated file-download background tasks.
    ///
    /// Only populated for [`ClusterRole::FileDownload`] clusters so the manager
    /// can perform conclusive task termination without touching the lifecycle
    /// of master/shared or upload clusters. Cleared by
    /// [`Cluster::terminate_download_tasks`].
    download_task_handles: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Shared DB and file-list state; absent for auxiliary cluster roles in tests.
    app_context: Option<Arc<AppContext>>,

    /// Active download session state for file-download role clusters.
    file_download_state: Option<Arc<FileDownloadState>>,
    /// Active upload session state for file-upload role clusters.
    file_upload_state: Option<Arc<FileUploadState>>,
    /// Session UUID for the current file transfer, if any.
    uuid: Option<String>,

    /// Mutex coordinating HTTP download backpressure with chunk streaming.
    file_download_pause_resume_lock: Arc<tokio::sync::Mutex<()>>,
}

type PriorityQueue = BTreeMap<u8, RwLock<HashMap<String, VecDeque<Vec<u8>>>>>;

fn empty_priority_queues() -> PriorityQueue {
    let mut queue = BTreeMap::new();
    for priority in [Priority::Highest, Priority::Medium, Priority::Lowest] {
        queue.insert(priority.as_u8(), RwLock::new(HashMap::new()));
    }
    queue
}

impl Cluster {
    /// Create a new master cluster.
    #[must_use]
    pub fn new(details: ClusterConfig, app_context: Option<Arc<AppContext>>) -> Arc<Self> {
        let role_string = format!("master {}", details.name);
        Self::new_with_role(
            details,
            ClusterRole::Master,
            role_string,
            None,
            None,
            None,
            Arc::new(tokio::sync::Mutex::new(())),
            app_context,
        )
    }

    /// Create a file-download cluster.
    pub fn new_file_download(
        details: ClusterConfig,
        uuid: String,
        download_state: Arc<FileDownloadState>,
        app_context: Option<Arc<AppContext>>,
        pause_resume_lock: Arc<tokio::sync::Mutex<()>>,
    ) -> Arc<Self> {
        Self::new_with_role(
            details,
            ClusterRole::FileDownload,
            format!("file download {uuid}"),
            Some(download_state),
            None,
            Some(uuid),
            pause_resume_lock,
            app_context,
        )
    }

    /// Create a file-upload cluster.
    pub fn new_file_upload(
        details: ClusterConfig,
        uuid: String,
        upload_state: Arc<FileUploadState>,
        app_context: Option<Arc<AppContext>>,
    ) -> Arc<Self> {
        Self::new_with_role(
            details,
            ClusterRole::FileUpload,
            format!("file upload {uuid}"),
            None,
            Some(upload_state),
            Some(uuid),
            Arc::new(tokio::sync::Mutex::new(())),
            app_context,
        )
    }

    /// Shared constructor for all cluster roles.
    #[allow(clippy::too_many_arguments)]
    fn new_with_role(
        details: ClusterConfig,
        role: ClusterRole,
        role_string: String,
        file_download_state: Option<Arc<FileDownloadState>>,
        file_upload_state: Option<Arc<FileUploadState>>,
        uuid: Option<String>,
        file_download_pause_resume_lock: Arc<tokio::sync::Mutex<()>>,
        app_context: Option<Arc<AppContext>>,
    ) -> Arc<Self> {
        let queue = empty_priority_queues();
        let (connection_tx, connection_rx) = tokio::sync::watch::channel(None);

        Arc::new(Self {
            role_string,
            details,
            role,
            connection_tx,
            connection_rx,
            queue,
            queued_message_size: AtomicUsize::new(0),
            data_notify: Notify::new(),
            queue_size_notify: Notify::new(),
            running: AtomicBool::new(true),
            download_task_handles: std::sync::Mutex::new(Vec::new()),
            app_context,
            file_download_state,
            file_upload_state,
            uuid,
            file_download_pause_resume_lock,
        })
    }

    pub fn uuid(&self) -> Option<&str> {
        self.uuid.as_deref()
    }

    /// Start background tasks (scheduler, prune, resend).
    /// Must be called after construction; pass the Arc to self.
    pub fn start_tasks(self: &Arc<Self>) {
        let cluster_name = self.name();
        tracing::debug!(
            "Cluster[{}]: Starting background tasks (role: {:?})",
            cluster_name,
            self.role
        );

        // Each spawned task gets its own watch receiver.
        let scheduler_handle = {
            let scheduler_rx = self.connection_rx.clone();
            let this = Arc::clone(self);
            tracing::trace!("Cluster[{}]: Spawning scheduler task", cluster_name);
            tokio::spawn(async move { this.run_scheduler(scheduler_rx).await })
        };

        let prune_handle = {
            let this = Arc::clone(self);
            tracing::trace!("Cluster[{}]: Spawning prune task", cluster_name);
            tokio::spawn(async move { this.run_prune().await })
        };

        let resend_handle = if self.role == ClusterRole::Master {
            let this = Arc::clone(self);
            tracing::trace!(
                "Cluster[{}]: Spawning resend task (master role)",
                cluster_name
            );
            Some(tokio::spawn(async move { this.run_resend().await }))
        } else {
            tracing::debug!(
                "Cluster[{}]: Skipping resend task (not master role)",
                cluster_name
            );
            None
        };

        if self.role == ClusterRole::FileDownload {
            let mut guard = self
                .download_task_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(scheduler_handle);
            guard.push(prune_handle);
            if let Some(handle) = resend_handle {
                guard.push(handle);
            }
        }

        tracing::info!("Cluster[{}]: All background tasks started", cluster_name);
    }

    /// Idempotent conclusive termination for dedicated file-download tasks.
    ///
    /// Drains every retained scheduler/prune/resend `JoinHandle`, signals the
    /// existing stop mechanism, aborts each retained task, and awaits their
    /// completion within the same five-second bound reused by
    /// [`Cluster::close`]. The method holds no `DashMap`, pause/resume,
    /// connection, or task-registry guard across any await. Repeated calls are
    /// safe; once the handle vector is drained, subsequent calls become
    /// no-ops.
    pub async fn terminate_download_tasks(&self) {
        let handles = {
            let mut guard = self
                .download_task_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        if handles.is_empty() {
            return;
        }

        // Signal the existing running mechanism first so graceful exits can
        // observe `running == false` on their next loop iteration.
        self.stop();

        // Abort every retained handle before awaiting any one of them so a
        // slow handle cannot delay the abort of the others.
        for handle in &handles {
            handle.abort();
        }

        // Join all handles concurrently, each bounded by the same five-second
        // close-handshake bound. Concurrent joins keep the per-cluster total
        // bounded instead of scaling with the retained handle count.
        let joins = handles.into_iter().map(|handle| async move {
            // Defensive abort: `stop()` should be enough for scheduler/prune/
            // resend but guarantees bounded completion regardless of state.
            match tokio::time::timeout(Duration::from_secs(5), handle).await {
                Ok(Ok(())) => {}
                Ok(Err(join_err)) if join_err.is_cancelled() => {}
                Ok(Err(join_err)) => {
                    tracing::warn!(
                        "Cluster[{}]: Dedicated task join error after termination: {}",
                        self.name(),
                        join_err
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "Cluster[{}]: Dedicated task did not finish within bound",
                        self.name()
                    );
                }
            }
        });
        futures_util::future::join_all(joins).await;
    }

    // ---- Scheduler ----

    async fn run_scheduler(
        self: Arc<Self>,
        connection_rx: tokio::sync::watch::Receiver<Option<WsConnectionSender>>,
    ) {
        tracing::debug!("Cluster[{}]: Scheduler task started", self.name());
        let mut cycle = 0u64;
        let mut total_sent = 0u64;

        while self.running.load(Ordering::Relaxed) {
            cycle += 1;
            // Wait for data
            tracing::trace!(
                "Cluster[{}]: Scheduler cycle {} - waiting for data notification",
                self.name(),
                cycle
            );
            self.data_notify.notified().await;
            if !self.running.load(Ordering::Relaxed) {
                tracing::debug!(
                    "Cluster[{}]: Scheduler shutting down (running=false)",
                    self.name()
                );
                break;
            }

            // Process queues with priority preemption
            tracing::trace!(
                "Cluster[{}]: Processing queues (cycle {})",
                self.name(),
                cycle
            );
            'reset: loop {
                for (&priority_val, rw_map) in &self.queue {
                    let mut had_data_this_round;
                    loop {
                        had_data_this_round = false;
                        let mut map = rw_map.write().await;
                        let sources: Vec<String> = map.keys().cloned().collect();
                        for source in &sources {
                            if let Some(queue) = map.get_mut(source)
                                && let Some(data) = queue.pop_front()
                            {
                                let data_len = data.len();
                                self.queued_message_size
                                    .fetch_sub(data_len, Ordering::Relaxed);
                                self.queue_size_notify.notify_one();
                                drop(map);

                                // Send via WS connection (non-blocking read of current state)
                                if let Some(sender) = connection_rx.borrow().as_ref() {
                                    tracing::trace!(
                                        "Cluster[{}]: Sending message ({} bytes, priority {}, source {})",
                                        self.name(),
                                        data_len,
                                        priority_val,
                                        source
                                    );
                                    if let Err(e) = sender.send(WsOutbound::Binary(data)) {
                                        tracing::warn!(
                                            "Cluster[{}]: Failed to send message (source {}, priority {}) - WS forwarder unavailable: {}",
                                            self.name(),
                                            source,
                                            priority_val,
                                            e
                                        );
                                    }
                                    total_sent += 1;
                                } else {
                                    tracing::warn!(
                                        "Cluster[{}]: Discarding packet (source {}, priority {}) - connection closed",
                                        self.name(),
                                        source,
                                        priority_val
                                    );
                                }

                                had_data_this_round = true;

                                // Check for higher priority data
                                if self.has_higher_priority_data(priority_val).await {
                                    tracing::trace!(
                                        "Cluster[{}]: Higher priority data detected - resetting loop",
                                        self.name()
                                    );
                                    continue 'reset;
                                }

                                // Re-acquire map for next source
                                map = rw_map.write().await;
                            }
                        }
                        if !had_data_this_round {
                            break;
                        }
                    }
                }
                break; // All priorities processed without preemption
            }
            tracing::trace!(
                "Cluster[{}]: Scheduler cycle {} complete (sent total: {})",
                self.name(),
                cycle,
                total_sent
            );
        }
        tracing::debug!(
            "Cluster[{}]: Scheduler task exited (total messages sent: {})",
            self.name(),
            total_sent
        );
    }

    async fn has_higher_priority_data(&self, max_priority: u8) -> bool {
        for (&priority_val, rw_map) in &self.queue {
            if priority_val >= max_priority {
                return false;
            }
            let map = rw_map.read().await;
            for queue in map.values() {
                if !queue.is_empty() {
                    return true;
                }
            }
        }
        false
    }

    // ---- Prune ----

    async fn run_prune(self: Arc<Self>) {
        while self.running.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(
                *QUEUE_SOURCE_PRUNE_MILLISECONDS,
            ))
            .await;
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            self.prune_once().await;
        }
    }

    /// Execute one prune cycle: remove all empty source queues.
    /// Public for testing.
    pub async fn prune_once(&self) {
        for rw_map in self.queue.values() {
            let mut map = rw_map.write().await;
            map.retain(|_, queue| !queue.is_empty());
        }
    }

    // ---- Resend ----

    async fn run_resend(self: Arc<Self>) {
        while self.running.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(
                *CLUSTER_RESEND_MESSAGE_INTERVAL_MILLISECONDS,
            ))
            .await;
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            self.check_unsubmitted_jobs().await;
            self.check_cancelling_jobs().await;
            self.check_deleting_jobs().await;
        }
    }

    // ---- Message handling ----

    /// Processes an `UPDATE_JOB` message by recording job history and caching the file list on completion.
    async fn handle_update_job(&self, message: &mut Message) {
        use crate::db::entities::{job, job_history};
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};

        let job_id = message.pop_uint();
        // A `what` whose length prefix claims more bytes than remain is a
        // truncated string; drop the message rather than recording a
        // corrupted job-history row with an empty `what`.
        let Some(what) = message.try_pop_string() else {
            tracing::warn!(
                "Cluster[{}]: Dropping truncated UPDATE_JOB for job {} (truncated `what` string)",
                self.name(),
                job_id
            );
            return;
        };
        // `job_history.what` is an unannotated `String`, which SeaORM maps to
        // `varchar(255)`. Reject an over-long `what` before the DB write rather
        // than losing the row under strict MySQL or silently truncating it.
        const MAX_WHAT_LEN: usize = 255;
        if what.len() > MAX_WHAT_LEN {
            tracing::warn!(
                "Cluster[{}]: Rejecting UPDATE_JOB for job {} - what too long ({} > {})",
                self.name(),
                job_id,
                what.len(),
                MAX_WHAT_LEN
            );
            return;
        }
        // A valid UPDATE_JOB needs at least 4 bytes for `status` after the
        // variable-length `what`. If fewer remain, the message is truncated;
        // drop it rather than recording a corrupted job-history row with a
        // defaulted `state`/`details`.
        if message.remaining() < 4 {
            tracing::warn!(
                "Cluster[{}]: Dropping truncated UPDATE_JOB for job {} (fewer than 4 bytes remain for status)",
                self.name(),
                job_id
            );
            return;
        }
        let status = message.pop_uint();
        // A valid UPDATE_JOB needs the trailing `details` string. If its length
        // prefix claims more bytes than remain, the message is truncated; drop
        // it rather than recording a corrupted job-history row with empty details.
        let Some(details) = message.try_pop_string() else {
            tracing::warn!(
                "Cluster[{}]: Dropping truncated UPDATE_JOB for job {} (truncated details field)",
                self.name(),
                job_id
            );
            return;
        };

        tracing::trace!(
            "Cluster[{}]: Received UPDATE_JOB - job_id={}, what={}, status={}, details={}",
            self.name(),
            job_id,
            what,
            status,
            details
        );

        let Some(ctx) = &self.app_context else {
            tracing::warn!(
                "Cluster[{}]: No app context available - cannot process UPDATE_JOB",
                self.name()
            );
            return;
        };

        if JobStatus::try_from(status).is_err() {
            tracing::warn!(
                "Cluster[{}]: Ignoring UPDATE_JOB for job {} with unknown status {}",
                self.name(),
                job_id,
                status
            );
            return;
        }

        // Only the owning cluster may write history for an existing job. A
        // master connection authenticated as another cluster must not inject
        // state transitions into a job's user-visible history. A missing job
        // keeps the historical orphan-history behaviour.
        match job::Entity::find_by_id(i64::from(job_id))
            .one(&ctx.db)
            .await
        {
            Ok(Some(job)) if job.cluster != self.name() => {
                tracing::warn!(
                    "Cluster[{}]: Ignoring UPDATE_JOB for job {} owned by cluster {}",
                    self.name(),
                    job_id,
                    job.cluster
                );
                return;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "Cluster[{}]: Failed to load job {} for UPDATE_JOB ownership check: {}",
                    self.name(),
                    job_id,
                    e
                );
                return;
            }
        }

        tracing::trace!(
            "Cluster[{}]: Inserting job history for job {}",
            self.name(),
            job_id
        );
        let record = job_history::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            job_id: Set(i64::from(job_id)),
            timestamp: Set(chrono::Utc::now().naive_utc()),
            what: Set(what.clone()),
            state: Set(status.cast_signed()),
            details: Set(details.clone()),
        };
        if let Err(e) = record.insert(&ctx.db).await {
            tracing::warn!(
                "Cluster[{}]: Failed to insert job history for job {} status {}: {}",
                self.name(),
                job_id,
                status,
                e
            );
        } else {
            tracing::debug!(
                "Cluster[{}]: Job history inserted for job {} (status {})",
                self.name(),
                job_id,
                status
            );
        }

        // On job completion, proactively cache the file list in the background.
        if what == JOB_COMPLETION_SOURCE {
            self.cache_file_list_on_completion(ctx, job_id).await;
        }
    }

    /// Cache the file list for a completed job in the background.
    async fn cache_file_list_on_completion(&self, ctx: &AppContext, job_id: u32) {
        use crate::db::entities::job;
        use sea_orm::EntityTrait;

        let model = job::Entity::find_by_id(i64::from(job_id))
            .one(&ctx.db)
            .await
            .inspect_err(|e| {
                tracing::error!(
                    "Cluster[{}]: failed to load job {} for file-list caching: {}",
                    self.name(),
                    job_id,
                    e
                );
            })
            .ok()
            .flatten();

        if let Some(m) = model {
            if m.cluster != self.name() {
                tracing::warn!(
                    "Cluster[{}]: Ignoring completion cache for job {} owned by cluster {}",
                    self.name(),
                    job_id,
                    m.cluster
                );
                return;
            }
            let bundle = m.bundle;
            let uuid = generate_uuid();
            let fl_state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
            ctx.file_list_map
                .insert(uuid.clone(), Arc::clone(&fl_state));

            // Send FILE_LIST request through this cluster's WS connection
            let mut msg = Message::new(FILE_LIST, Priority::Highest, &uuid);
            msg.push_uint(job_id);
            msg.push_string(&uuid);
            msg.push_string(&bundle);
            msg.push_string("");
            msg.push_bool(true);
            self.send_message_internal(msg).await;

            // Background: wait for FILE_LIST_RESPONSE and persist to cache
            let db = ctx.db.clone();
            let file_list_map = ctx.file_list_map.clone();
            let uuid_bg = uuid.clone();
            let cluster_name = self.name();
            tokio::spawn(async move {
                let timeout = std::time::Duration::from_secs(*CLIENT_TIMEOUT_SECONDS);
                let _ = FileListState::wait_until_data_ready(&fl_state, timeout)
                    .await
                    .inspect_err(|_| {
                        tracing::warn!(
                            "Cluster[{}]: Timed out waiting for FILE_LIST_RESPONSE for job {} (uuid {}); file-list cache not populated",
                            cluster_name,
                            job_id,
                            uuid_bg
                        );
                    });

                let files = {
                    let locked = fl_state.lock().await;
                    if !locked.error && locked.data_ready && !locked.truncated {
                        Some(locked.files.clone())
                    } else {
                        None
                    }
                };

                if let Some(files) = files {
                    crate::db::file_list_cache::replace_file_list(&db, i64::from(job_id), &files)
                        .await;
                }
                file_list_map.remove(&uuid_bg);
            });
        }
    }

    /// Looks up the in-flight [`FileListState`] for a request UUID, warning when the app context is
    /// missing or the UUID is unknown.
    fn file_list_state_for_uuid(
        &self,
        message_name: &str,
        uuid: &str,
    ) -> Option<Arc<tokio::sync::Mutex<FileListState>>> {
        let Some(ctx) = &self.app_context else {
            tracing::warn!(
                "Cluster[{}]: {message_name} received but no app_context (uuid={uuid})",
                self.name()
            );
            return None;
        };
        let Some(fl_state) = ctx
            .file_list_map
            .get(uuid)
            .map(|entry| entry.value().clone())
        else {
            tracing::warn!(
                "Cluster[{}]: {message_name} received for unknown uuid={uuid}",
                self.name()
            );
            return None;
        };
        Some(fl_state)
    }

    /// Parses a `FILE_LIST` response payload into file entries and updates the matching [`FileListState`].
    async fn handle_file_list_response(&self, message: &mut Message) {
        const MIN_FILE_LIST_ENTRY_BYTES: usize = 17;

        // A uuid whose length prefix claims more bytes than remain is a truncated
        // message; drop it rather than consulting the state map with an empty
        // uuid (which would be misreported as an unknown uuid).
        let Some(uuid) = message.try_pop_string() else {
            tracing::warn!(
                "Cluster[{}]: Dropping truncated FILE_LIST (uuid length prefix exceeds remaining bytes)",
                self.name()
            );
            return;
        };

        let Some(fl_state) = self.file_list_state_for_uuid("FILE_LIST", &uuid) else {
            return;
        };
        let mut state = fl_state.lock().await;

        // A valid FILE_LIST needs at least 4 bytes for `num_files`. If fewer
        // remain, the message is truncated; record an error rather than
        // returning a silent empty file list.
        if message.remaining() < 4 {
            tracing::warn!(
                "Cluster[{}]: Truncated FILE_LIST (fewer than 4 bytes remain for num_files)",
                self.name()
            );
            state.error = true;
            state.error_details = "Truncated FILE_LIST response (missing num_files)".to_string();
            state.data_ready = true;
            state.notify.notify_one();
            return;
        }

        let num_files = message.pop_uint();

        let mut files = Vec::new();
        for _ in 0..num_files {
            if message.remaining() < MIN_FILE_LIST_ENTRY_BYTES {
                break;
            }
            // A filename whose length prefix claims more bytes than remain is a
            // truncated entry; drop it rather than recording a corrupted entry
            // with an empty filename.
            let Some(file_name) = message.try_pop_string() else {
                tracing::warn!(
                    "Cluster[{}]: Truncated FILE_LIST entry (file_name length prefix exceeds remaining bytes)",
                    self.name()
                );
                break;
            };
            // A valid entry needs 1 byte for `is_directory` plus 8 bytes for
            // `file_size` after the variable-length `file_name`. If fewer
            // remain, the final entry is truncated; drop it rather than
            // recording a corrupted entry with defaulted `is_directory`/`file_size`.
            if message.remaining() < 9 {
                tracing::warn!(
                    "Cluster[{}]: Truncated FILE_LIST entry (fewer than 9 bytes remain for is_directory and file_size)",
                    self.name()
                );
                break;
            }
            let is_directory = message.pop_bool();
            let file_size = message.pop_ulong();
            files.push(FileInfo {
                file_name,
                is_directory,
                file_size,
                permissions: 0,
            });
        }

        state.truncated = files.len() < num_files as usize;
        state.files = files;
        state.data_ready = true;
        state.notify.notify_one();
    }

    /// Handles a `FILE_LIST_ERROR` response by recording the error details and waking waiters.
    async fn handle_file_list_error(&self, message: &mut Message) {
        // A FILE_LIST_ERROR whose `uuid` length prefix claims more bytes than
        // remain is truncated; without the uuid we cannot match the waiting
        // request, so drop it cleanly rather than recording an error against
        // an empty uuid.
        let Some(uuid) = message.try_pop_string() else {
            tracing::warn!(
                "Cluster[{}]: Truncated FILE_LIST_ERROR (uuid length prefix exceeds remaining bytes)",
                self.name()
            );
            return;
        };

        let Some(fl_state) = self.file_list_state_for_uuid("FILE_LIST_ERROR", &uuid) else {
            return;
        };

        let mut state = fl_state.lock().await;
        // A truncated `detail` should still surface as an error rather than
        // silently returning an empty message.
        let detail = message.try_pop_string().unwrap_or_else(|| {
            tracing::warn!(
                "Cluster[{}]: Truncated FILE_LIST_ERROR (detail length prefix exceeds remaining bytes)",
                self.name()
            );
            "truncated FILE_LIST_ERROR detail".to_string()
        });
        state.error = true;
        state.error_details = detail;
        state.data_ready = true;
        state.notify.notify_one();
    }

    // ---- FileDownload message handling ----

    /// Warns that a message arrived but no session state is set.
    fn warn_missing_state(&self, message_name: &str, state_name: &str) {
        tracing::warn!(
            "Cluster[{}]: {} received but no {}",
            self.name(),
            message_name,
            state_name
        );
    }

    /// Returns the active file-download session state, warning if none is set.
    fn download_state(&self, message_name: &str) -> Option<&Arc<FileDownloadState>> {
        let Some(state) = &self.file_download_state else {
            self.warn_missing_state(message_name, "file_download_state");
            return None;
        };
        Some(state)
    }

    /// Forwards a file chunk to the HTTP download handler and sends `PAUSE_FILE_CHUNK_STREAM` when buffered bytes exceed the limit.
    async fn handle_file_chunk(&self, message: &mut Message) {
        let Some(state) = self.download_state("FILE_CHUNK") else {
            return;
        };

        // A valid FILE_CHUNK needs at least the declared chunk bytes to remain.
        // If the length prefix claims more bytes than remain, the message is
        // truncated; record a transfer error rather than forwarding an empty
        // chunk that would stall the download until a generic chunk-timeout.
        let Some(chunk) = message.try_pop_bytes() else {
            tracing::warn!(
                "Cluster[{}]: Truncated FILE_CHUNK (length prefix exceeds remaining bytes)",
                self.name()
            );
            Self::record_transfer_error(
                &state.error_details,
                &state.error,
                &state.data_ready,
                &state.data_notify,
                ERR_DOWNLOAD_INVALID_CHUNK.to_string(),
            )
            .await;
            return;
        };
        let chunk_len = chunk.len() as u64;
        tracing::trace!(
            "Cluster[{}]: FILE_CHUNK received - {} bytes",
            self.name(),
            chunk_len
        );

        state.received_bytes.fetch_add(chunk_len, Ordering::Relaxed);
        // If HTTP side has disconnected, the receiver is dropped and send fails
        if state.chunk_sender.send(chunk).is_err() {
            tracing::debug!(
                "Cluster[{}]: FILE_CHUNK send failed - HTTP client disconnected",
                self.name()
            );
            Self::record_transfer_error(
                &state.error_details,
                &state.error,
                &state.data_ready,
                &state.data_notify,
                ERR_DOWNLOAD_ABORTED_CLIENT_DISCONNECTED.to_string(),
            )
            .await;
            return;
        }

        // Backpressure: send PAUSE if buffer too big
        let _lock = self.file_download_pause_resume_lock.lock().await;
        if !state.client_paused.load(Ordering::Relaxed) {
            let received = state.received_bytes.load(Ordering::Relaxed);
            let sent = state.sent_bytes.load(Ordering::Relaxed);
            if received.saturating_sub(sent) > *MAX_FILE_BUFFER_SIZE {
                state.client_paused.store(true, Ordering::Relaxed);
                let uuid = self.uuid.as_deref().unwrap_or("");
                let msg = Message::new(PAUSE_FILE_CHUNK_STREAM, Priority::Highest, uuid);
                self.send_message(msg).await;
                tracing::debug!(
                    "Cluster[{}]: Sent PAUSE_FILE_CHUNK_STREAM (buffer full)",
                    self.name()
                );
            }
        }

        state.data_ready.store(true, Ordering::Release);
        state.data_notify.notify_one();
        tracing::trace!(
            "Cluster[{}]: FILE_CHUNK forwarded to HTTP handler",
            self.name()
        );
    }

    /// Handles FILE_DETAILS messages by extracting the file size and notifying waiting readers.
    async fn handle_file_details(&self, message: &mut Message) {
        let Some(state) = self.download_state("FILE_DETAILS") else {
            return;
        };

        // A valid FILE_DETAILS needs at least 8 bytes for `file_size`. If
        // fewer remain, the message is truncated; record a transfer error
        // rather than storing file_size=0 and returning a silent zero-length
        // download.
        if message.remaining() < 8 {
            tracing::warn!(
                "Cluster[{}]: Truncated FILE_DETAILS (fewer than 8 bytes remain for file_size)",
                self.name()
            );
            Self::record_transfer_error(
                &state.error_details,
                &state.error,
                &state.data_ready,
                &state.data_notify,
                ERR_DOWNLOAD_INVALID.to_string(),
            )
            .await;
            return;
        }

        let file_size = message.pop_ulong();
        tracing::debug!(
            "Cluster[{}]: FILE_DETAILS received - file_size={} bytes",
            self.name(),
            file_size
        );
        state.file_size.store(file_size, Ordering::Relaxed);
        state.received_data.store(true, Ordering::Release);
        state.data_ready.store(true, Ordering::Release);
        state.data_notify.notify_one();
        tracing::debug!(
            "Cluster[{}]: FILE_DETAILS processed - data_ready set",
            self.name()
        );
    }

    /// Records a transfer error and notifies any waiting readers.
    async fn record_transfer_error(
        error_details: &tokio::sync::Mutex<String>,
        error: &AtomicBool,
        data_ready: &AtomicBool,
        data_notify: &Notify,
        details: String,
    ) {
        *error_details.lock().await = details;
        error.store(true, Ordering::Release);
        data_ready.store(true, Ordering::Release);
        data_notify.notify_one();
    }

    /// Records a file download error from the cluster and notifies waiting HTTP clients.
    async fn handle_file_error(&self, message: &mut Message) {
        let Some(state) = self.download_state("FILE_ERROR") else {
            return;
        };
        self.handle_transfer_error(
            message,
            "FILE_ERROR",
            &state.error_details,
            &state.error,
            &state.data_ready,
            &state.data_notify,
        )
        .await;
    }

    /// Pops the transfer error string, logs it, and records it on the given state fields.
    async fn handle_transfer_error(
        &self,
        message: &mut Message,
        message_name: &str,
        error_details: &tokio::sync::Mutex<String>,
        error: &AtomicBool,
        data_ready: &AtomicBool,
        data_notify: &Notify,
    ) {
        // A truncated `details` should still surface as an error rather than
        // silently returning an empty message.
        let details = message.try_pop_string().unwrap_or_else(|| {
            tracing::warn!(
                "Cluster[{}]: Truncated {} (detail length prefix exceeds remaining bytes)",
                self.name(),
                message_name
            );
            format!("truncated {message_name} detail")
        });
        tracing::warn!(
            "Cluster[{}]: {} received - {}",
            self.name(),
            message_name,
            details
        );
        Self::record_transfer_error(error_details, error, data_ready, data_notify, details).await;
    }

    // ---- FileUpload message handling ----

    /// Returns the active file-upload session state, warning if none is set.
    fn upload_state(&self, message_name: &str) -> Option<&Arc<FileUploadState>> {
        let Some(state) = &self.file_upload_state else {
            self.warn_missing_state(message_name, "file_upload_state");
            return None;
        };
        Some(state)
    }

    /// Signals that the file-upload server is ready and unblocks waiting upload readers.
    fn handle_server_ready(&self) {
        let Some(state) = self.upload_state("SERVER_READY") else {
            return;
        };
        state.data_ready.store(true, Ordering::Release);
        state.data_notify.notify_one();
    }

    /// Stores the file upload error details and notifies any waiting readers.
    async fn handle_file_upload_error(&self, message: &mut Message) {
        let Some(state) = self.upload_state("FILE_UPLOAD_ERROR") else {
            return;
        };
        self.handle_transfer_error(
            message,
            "FILE_UPLOAD_ERROR",
            &state.error_details,
            &state.error,
            &state.data_ready,
            &state.data_notify,
        )
        .await;
    }

    /// Marks the file upload as complete and notifies any waiting readers.
    fn handle_file_upload_complete(&self) {
        let Some(state) = self.upload_state("FILE_UPLOAD_COMPLETE") else {
            return;
        };
        state.complete.store(true, Ordering::Release);
        state.data_ready.store(true, Ordering::Release);
        state.data_notify.notify_one();
    }

    // ---- Resend helpers ----

    pub async fn check_unsubmitted_jobs(&self) {
        self.check_resend_jobs(
            &[JobStatus::Pending as i32, JobStatus::Submitting as i32],
            SUBMIT_JOB,
            "Resubmitting",
            true,
            true,
        )
        .await;
    }

    pub async fn check_cancelling_jobs(&self) {
        self.check_resend_jobs(
            &[JobStatus::Cancelling as i32],
            CANCEL_JOB,
            "Recancelling",
            false,
            false,
        )
        .await;
    }

    pub async fn check_deleting_jobs(&self) {
        self.check_resend_jobs(
            &[JobStatus::Deleting as i32],
            DELETE_JOB,
            "Redeleting",
            false,
            false,
        )
        .await;
    }

    async fn check_resend_jobs(
        &self,
        states: &[i32],
        message_id: u32,
        log_label: &'static str,
        push_bundle_and_params: bool,
        mark_submitting: bool,
    ) {
        use crate::db::entities::{job, job_history};
        use sea_orm::{
            ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
        };
        use std::collections::HashMap;

        if !self.is_online() {
            return;
        }
        let Some(ctx) = &self.app_context else {
            tracing::warn!(
                "Cluster[{}]: {} skipped - no app context available",
                self.name(),
                log_label
            );
            return;
        };
        let db = &ctx.db;
        let cluster_name = &self.details.name;
        let ignore_secs = (*CLUSTER_RECENT_STATE_JOB_IGNORE_SECONDS).cast_signed();
        let cutoff = chrono::Utc::now().naive_utc()
            - chrono::Duration::try_seconds(ignore_secs).unwrap_or_default();

        let jobs = job::Entity::find()
            .filter(job::Column::Cluster.eq(cluster_name.as_str()))
            .all(db)
            .await
            .inspect_err(|e| {
                tracing::error!("{}", cluster_query_failed_msg(&self.name(), e));
            })
            .unwrap_or_default();

        if jobs.is_empty() {
            return;
        }

        // Batch-fetch all history entries per job (2 queries instead of N+1).
        // `id DESC` breaks ties when multiple rows are written in the same millisecond
        // (Pending + Submitting can be inserted back-to-back at job creation time).
        // No timestamp cutoff here: the true latest row per job must be used so a
        // recent terminal state (e.g. Completed) is not hidden by an older stale row.
        let job_ids: Vec<i64> = jobs.iter().map(|j| j.id).collect();
        let all_histories = job_history::Entity::find()
            .filter(job_history::Column::JobId.is_in(job_ids))
            .order_by_desc(job_history::Column::Timestamp)
            .order_by_desc(job_history::Column::Id)
            .all(db)
            .await
            .inspect_err(|e| {
                tracing::error!("{}", cluster_query_failed_msg(&self.name(), e));
            })
            .unwrap_or_default();

        let mut latest_per_job: HashMap<i64, &job_history::Model> = HashMap::new();
        for h in &all_histories {
            latest_per_job.entry(h.job_id).or_insert(h);
        }

        for j in &jobs {
            if let Some(h) = latest_per_job.get(&j.id)
                && h.timestamp <= cutoff
                && states.contains(&h.state)
            {
                tracing::debug!("{}: {}", log_label, j.id);
                let mut msg = Message::new(
                    message_id,
                    Priority::Medium,
                    &job_source_key(j.id, cluster_name),
                );
                let Ok(job_id_u32) = u32::try_from(j.id) else {
                    tracing::warn!(
                        "Cluster[{}]: {} skipped - job id {} exceeds u32 range",
                        self.name(),
                        log_label,
                        j.id
                    );
                    continue;
                };
                msg.push_uint(job_id_u32);
                if push_bundle_and_params {
                    msg.push_string(&j.bundle);
                    msg.push_string(&j.parameters);
                }
                if mark_submitting && h.state == JobStatus::Pending as i32 {
                    let record = job_history::ActiveModel {
                        job_id: Set(j.id),
                        timestamp: Set(chrono::Utc::now().naive_utc()),
                        what: Set(SYSTEM_SOURCE.to_string()),
                        state: Set(JobStatus::Submitting as i32),
                        details: Set("Job submitting".to_string()),
                        ..Default::default()
                    };
                    if let Err(e) = record.insert(db).await {
                        tracing::warn!(
                            "Cluster[{}]: Failed to insert 'Submitting' history for job {}: {}",
                            self.name(),
                            j.id,
                            e
                        );
                    }
                }
                self.send_message_internal(msg).await;
            }
        }
    }

    // Internal helpers

    async fn send_message_internal(&self, message: Message) {
        let priority = message.priority();
        let data = message.into_data();
        let source = String::new();
        self.queue_message(source, data, priority).await;
    }
}

#[async_trait]
impl ClusterTrait for Cluster {
    fn name(&self) -> String {
        self.details.name.clone()
    }

    fn is_online(&self) -> bool {
        self.connection_rx.borrow().is_some()
    }

    fn role(&self) -> ClusterRole {
        self.role
    }

    fn role_string(&self) -> String {
        self.role_string.clone()
    }

    fn cluster_details(&self) -> ClusterConfig {
        self.details.clone()
    }

    /// Dispatches an incoming WebSocket message to the appropriate handler.
    ///
    /// Master clusters first route `DB_*` messages to `ClusterDB`. Remaining messages
    /// are matched by ID to job, file-list, file-download, or file-upload handlers
    /// based on the cluster role.
    async fn handle_message(&self, mut message: Message) {
        // Try ClusterDB first (for master clusters)
        if self.role == ClusterRole::Master
            && let Some(ctx) = &self.app_context
            && crate::db::cluster_db::maybe_handle_cluster_db_message(&mut message, self, &ctx.db)
                .await
        {
            return;
        }

        match message.id() {
            // Master cluster messages
            UPDATE_JOB if self.role == ClusterRole::Master => {
                self.handle_update_job(&mut message).await;
            }
            UPDATE_JOB => {
                warn_role_mismatch(&self.name(), &self.role, "UPDATE_JOB", "master");
            }
            FILE_LIST if self.role == ClusterRole::Master => {
                self.handle_file_list_response(&mut message).await;
            }
            FILE_LIST => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_LIST", "master");
            }
            FILE_LIST_ERROR if self.role == ClusterRole::Master => {
                self.handle_file_list_error(&mut message).await;
            }
            FILE_LIST_ERROR => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_LIST_ERROR", "master");
            }

            // FileDownload messages
            FILE_CHUNK if self.role == ClusterRole::FileDownload => {
                self.handle_file_chunk(&mut message).await;
            }
            FILE_CHUNK => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_CHUNK", "file download");
            }
            FILE_DETAILS if self.role == ClusterRole::FileDownload => {
                self.handle_file_details(&mut message).await;
            }
            FILE_DETAILS => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_DETAILS", "file download");
            }
            FILE_ERROR if self.role == ClusterRole::FileDownload => {
                self.handle_file_error(&mut message).await;
            }
            FILE_ERROR => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_ERROR", "file download");
            }

            // FileUpload messages
            SERVER_READY if self.role == ClusterRole::FileUpload => {
                self.handle_server_ready();
            }
            SERVER_READY => {
                warn_role_mismatch(&self.name(), &self.role, "SERVER_READY", "file upload");
            }
            FILE_UPLOAD_ERROR if self.role == ClusterRole::FileUpload => {
                self.handle_file_upload_error(&mut message).await;
            }
            FILE_UPLOAD_ERROR => {
                warn_role_mismatch(&self.name(), &self.role, "FILE_UPLOAD_ERROR", "file upload");
            }
            FILE_UPLOAD_COMPLETE if self.role == ClusterRole::FileUpload => {
                self.handle_file_upload_complete();
            }
            FILE_UPLOAD_COMPLETE => {
                warn_role_mismatch(
                    &self.name(),
                    &self.role,
                    "FILE_UPLOAD_COMPLETE",
                    "file upload",
                );
            }

            other => {
                tracing::warn!(
                    "Got invalid message ID {} from {}",
                    other,
                    self.details.name
                );
            }
        }
    }

    async fn send_message(&self, message: Message) {
        let source = message.source().to_string();
        let priority = message.priority();
        let data = message.into_data();
        self.queue_message(source, data, priority).await;
    }

    async fn queue_message(&self, source: String, data: Vec<u8>, priority: Priority) {
        let priority_val = priority.as_u8();
        tracing::trace!(
            "Cluster[{}]: Queueing message (source={}, priority={:?}, size={} bytes)",
            self.name(),
            source,
            priority,
            data.len()
        );

        if let Some(rw_map) = self.queue.get(&priority_val) {
            let data_len = data.len();
            let mut map = rw_map.write().await;
            map.entry(source).or_default().push_back(data);
            self.queued_message_size
                .fetch_add(data_len, Ordering::Relaxed);

            let new_size = self.queued_message_size.load(Ordering::Relaxed);
            tracing::trace!(
                "Cluster[{}]: Message queued - queue size now {} bytes",
                self.name(),
                new_size
            );
            self.data_notify.notify_one();
        } else {
            tracing::warn!(
                "Cluster[{}]: Priority level {} not found in queue map",
                self.name(),
                priority_val
            );
        }
    }

    async fn wait_for_queue_drain(&self, wait_for_empty: bool) -> bool {
        let current = self.queued_message_size.load(Ordering::Relaxed);
        let drain_target = if wait_for_empty {
            0
        } else {
            *MIN_FILE_BUFFER_SIZE as usize
        };
        let early_return_threshold = if wait_for_empty {
            0
        } else {
            *MAX_FILE_BUFFER_SIZE as usize
        };

        if current <= early_return_threshold {
            return true;
        }

        let timeout = std::time::Duration::from_secs(*CLIENT_TIMEOUT_SECONDS);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            tokio::select! {
                () = self.queue_size_notify.notified() => {
                    if self.queued_message_size.load(Ordering::Relaxed) <= drain_target {
                        return true;
                    }
                }
                () = tokio::time::sleep_until(deadline) => {
                    return self.queued_message_size.load(Ordering::Relaxed) <= drain_target;
                }
            }
        }
    }

    async fn set_connection(&self, conn: Option<WsConnectionSender>) {
        let _ = self.connection_tx.send(conn);
    }

    fn send_ping(&self) {
        if let Some(sender) = self.connection_rx.borrow().as_ref()
            && let Err(e) = sender.send(WsOutbound::Ping)
        {
            tracing::warn!(
                "Cluster[{}]: Failed to send keep-alive Ping frame: {}",
                self.name(),
                e
            );
        }
    }

    async fn close(&self, _force: bool) {
        // Signal the WS forwarder to send a Close frame to the peer
        // BEFORE clearing the watch channel. We must borrow the
        // current sender first; if we cleared the watch first the
        // sender would be dropped and the close signal lost. The
        // peer then sees a real WebSocket Close (and EOF on the
        // TCP read) and can reconnect, instead of being stranded
        // on a half-open socket that still pongs.
        if let Some(sender) = self.connection_rx.borrow().as_ref()
            && let Err(e) = sender.send(WsOutbound::Close)
        {
            tracing::warn!(
                "Cluster[{}]: Failed to send Close frame: {}",
                self.name(),
                e
            );
        }
        let _ = self.connection_tx.send(None);
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.data_notify.notify_waiters();
        self.queue_size_notify.notify_waiters();
    }

    async fn terminate_download_tasks(&self) {
        Self::terminate_download_tasks(self).await;
    }
}

impl Cluster {
    /// Test-only access to the `running` flag.
    /// Test observability helper used by integration tests.
    #[allow(dead_code)]
    #[must_use]
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Test-only count of retained dedicated file-download task handles.
    /// Test observability helper used by integration tests.
    #[allow(dead_code)]
    #[must_use]
    pub fn retained_download_task_count(&self) -> usize {
        self.download_task_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Test-only: inject a non-cooperative task handle that ignores the
    /// `running` flag and only stops when aborted.
    ///
    /// Used by the application-shutdown regression test to prove the global
    /// drain deadline is enforced even when a retained task never observes
    /// the graceful stop signal.
    #[cfg(test)]
    pub fn push_non_cooperative_task_handle(&self) {
        let handle = tokio::spawn(async {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
        self.download_task_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CLUSTER: &str = "test_cluster";
    const TEST_DOWNLOAD_FAILED_MSG: &str = "download failed";
    const TEST_UPLOAD_FAILED_MSG: &str = "upload failed";

    fn test_config() -> ClusterConfig {
        ClusterConfig {
            name: TEST_CLUSTER.to_string(),
            host: "localhost".to_string(),
            username: "user".to_string(),
            path: "/tmp".to_string(),
            key: String::new(),
            connection_type: "manual".to_string(),
            keytab: String::new(),
            kerberos_principal: String::new(),
            ltk: None,
        }
    }

    fn make_test_cluster() -> Arc<Cluster> {
        Cluster::new(test_config(), None)
    }

    /// Captures `tracing` output (WARN and above) for the duration of the returned
    /// guard, so tests can assert on emitted warning messages.
    fn capture_warn_lines() -> (
        tracing::subscriber::DefaultGuard,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        struct CapturingWriter {
            lines: Arc<std::sync::Mutex<Vec<String>>>,
        }
        impl std::io::Write for CapturingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.lines
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(buf).to_string());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer_lines = Arc::clone(&lines);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || CapturingWriter {
                lines: Arc::clone(&writer_lines),
            })
            .with_max_level(tracing::Level::WARN)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (guard, lines)
    }

    /// Verifies basic `Cluster::new` construction sets the expected name, offline status, and role.
    #[test]
    fn test_cluster_creation() {
        let cluster = make_test_cluster();
        assert_eq!(cluster.name(), TEST_CLUSTER);
        assert!(!cluster.is_online());
        assert_eq!(cluster.role(), ClusterRole::Master);
    }

    /// Verifies that `new_file_download` creates a cluster with `FileDownload` role and correct UUID.
    #[test]
    fn test_cluster_file_download_creation() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster =
            Cluster::new_file_download(test_config(), "uuid-123".into(), state, None, lock);
        assert_eq!(cluster.role(), ClusterRole::FileDownload);
        assert_eq!(cluster.uuid(), Some("uuid-123"));
        assert!(cluster.role_string().contains("file download"));
    }

    /// Verifies that `handle_file_error` records the error details and sets error,
    /// data_ready, and error_details on the FileDownloadState.
    #[tokio::test]
    async fn test_handle_file_error_sets_download_error() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster =
            Cluster::new_file_download(test_config(), "uuid-err".into(), state.clone(), None, lock);

        let mut msg = Message::new(FILE_ERROR, Priority::Highest, TEST_DOWNLOAD_FAILED_MSG);

        cluster.handle_file_error(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert_eq!(*state.error_details.lock().await, TEST_DOWNLOAD_FAILED_MSG);
    }

    /// Verifies that a truncated `FILE_ERROR` (whose `details` length prefix
    /// claims more bytes than remain) still records a non-empty error and sets
    /// `error` and `data_ready` rather than silently surfacing an empty detail.
    #[tokio::test]
    async fn test_handle_file_error_truncated_detail_sets_error() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-err-trunc".into(),
            state.clone(),
            None,
            lock,
        );

        let mut msg = Message::new(FILE_ERROR, Priority::Highest, TEST_CLUSTER);
        // Claim more detail bytes than remain in the message.
        msg.push_ulong(64);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_error(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert!(!state.error_details.lock().await.is_empty());
    }

    /// Verifies that `handle_server_ready` sets `data_ready` on the FileUploadState.
    #[test]
    fn test_handle_server_ready_sets_data_ready() {
        let state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-ready".into(), state.clone(), None);

        cluster.handle_server_ready();

        assert!(state.data_ready.load(Ordering::Relaxed));
    }

    /// Verifies that `handle_file_upload_error` records the error details and sets
    /// error, error_details, and data_ready on the FileUploadState.
    #[tokio::test]
    async fn test_handle_file_upload_error_records_details() {
        let state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-uerr".into(), state.clone(), None);

        let mut msg = Message::new(FILE_UPLOAD_ERROR, Priority::Highest, TEST_UPLOAD_FAILED_MSG);

        cluster.handle_file_upload_error(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert_eq!(*state.error_details.lock().await, TEST_UPLOAD_FAILED_MSG);
    }

    /// Verifies that `handle_server_ready` returns without panicking or mutating
    /// state when there is no registered `FileUploadState`.
    #[test]
    fn test_handle_server_ready_no_state_returns() {
        let cluster = make_test_cluster();

        cluster.handle_server_ready();

        assert!(cluster.file_upload_state.is_none());
    }

    /// Verifies that `handle_file_upload_error` returns without panicking or
    /// mutating state when there is no registered `FileUploadState`.
    #[tokio::test]
    async fn test_handle_file_upload_error_no_state_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(FILE_UPLOAD_ERROR, Priority::Highest, TEST_UPLOAD_FAILED_MSG);

        cluster.handle_file_upload_error(&mut msg).await;

        assert!(cluster.file_upload_state.is_none());
    }

    /// Verifies that `handle_file_details` stores the advertised file size and sets
    /// received_data and data_ready on the FileDownloadState.
    #[tokio::test]
    async fn test_handle_file_details_sets_download_state() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-details".into(),
            state.clone(),
            None,
            lock,
        );

        let mut msg = Message::new(FILE_DETAILS, Priority::Highest, "test_cluster");
        msg.push_ulong(42);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_details(&mut msg).await;

        assert_eq!(state.file_size.load(Ordering::Relaxed), 42);
        assert!(state.received_data.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
    }

    /// Verifies that a truncated FILE_DETAILS (fewer than 8 bytes for
    /// file_size) records a transfer error instead of a silent zero-length
    /// download.
    #[tokio::test]
    async fn test_handle_file_details_truncated_sets_error() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-details-trunc".into(),
            state.clone(),
            None,
            lock,
        );

        let mut msg = Message::new(FILE_DETAILS, Priority::Highest, "test_cluster");
        msg.push_ulong(42);
        let mut data = msg.into_data();
        data.truncate(4);
        let mut msg = Message::from_bytes(data);

        cluster.handle_file_details(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert!(!state.received_data.load(Ordering::Relaxed));
        assert_eq!(
            *state.error_details.lock().await,
            ERR_DOWNLOAD_INVALID.to_string()
        );
    }

    /// Verifies that `handle_file_error` returns without panicking or mutating
    /// state when there is no registered `FileDownloadState`.
    #[tokio::test]
    async fn test_handle_file_error_no_state_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(FILE_ERROR, Priority::Highest, TEST_DOWNLOAD_FAILED_MSG);
        cluster.handle_file_error(&mut msg).await;

        assert!(cluster.file_download_state.is_none());
    }

    /// Verifies that `handle_file_details` returns without panicking or mutating
    /// state when there is no registered `FileDownloadState`.
    #[tokio::test]
    async fn test_handle_file_details_no_state_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(FILE_DETAILS, Priority::Highest, TEST_CLUSTER);
        msg.push_ulong(42);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_details(&mut msg).await;

        assert!(cluster.file_download_state.is_none());
    }

    /// Verifies that `handle_file_chunk` returns without panicking or mutating
    /// state when there is no registered `FileDownloadState`.
    #[tokio::test]
    async fn test_handle_file_chunk_no_state_returns() {
        let cluster = make_test_cluster();

        let chunk = vec![1u8, 2, 3, 4];
        let mut msg = Message::new(FILE_CHUNK, Priority::Highest, TEST_CLUSTER);
        msg.push_bytes(&chunk);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_chunk(&mut msg).await;

        assert!(cluster.file_download_state.is_none());
    }

    /// Verifies that `new_file_upload` creates a cluster with `FileUpload` role and correct UUID.
    #[test]
    fn test_cluster_file_upload_creation() {
        let state = Arc::new(FileUploadState::new());
        let cluster = Cluster::new_file_upload(test_config(), "uuid-456".into(), state, None);
        assert_eq!(cluster.role(), ClusterRole::FileUpload);
        assert_eq!(cluster.uuid(), Some("uuid-456"));
        assert!(cluster.role_string().contains("file upload"));
    }

    /// Verifies that `handle_message` routes `SERVER_READY` on a non-FileUpload
    /// cluster through the role-mismatch guard without setting upload state.
    #[tokio::test]
    async fn test_handle_message_server_ready_guards_non_file_upload() {
        let cluster = make_test_cluster();
        let msg = Message::new(SERVER_READY, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        assert!(cluster.file_upload_state.is_none());
    }

    /// Verifies that `handle_message` routes `FILE_UPLOAD_COMPLETE` on a
    /// non-FileUpload cluster through the role-mismatch guard without setting
    /// upload state.
    #[tokio::test]
    async fn test_handle_message_file_upload_complete_guards_non_file_upload() {
        let cluster = make_test_cluster();
        let msg = Message::new(FILE_UPLOAD_COMPLETE, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        assert!(cluster.file_upload_state.is_none());
    }

    /// Verifies that `handle_message` routes `FILE_UPLOAD_ERROR` on a
    /// non-FileUpload cluster through the role-mismatch guard without setting
    /// upload state.
    #[tokio::test]
    async fn test_handle_message_file_upload_error_guards_non_file_upload() {
        let cluster = make_test_cluster();
        let msg = Message::new(FILE_UPLOAD_ERROR, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        assert!(cluster.file_upload_state.is_none());
    }

    /// Verifies that `handle_message` routes `UPDATE_JOB` on a non-Master
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_update_job_guards_non_master() {
        let (_guard, lines) = capture_warn_lines();
        let upload_state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-update".into(), upload_state, None);
        let msg = Message::new(UPDATE_JOB, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("UPDATE_JOB") && l.contains("expected master")),
            "expected role-mismatch warning for UPDATE_JOB, got: {lines:?}"
        );
    }

    /// Verifies that `handle_message` routes `FILE_LIST` on a non-Master
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_file_list_guards_non_master() {
        let (_guard, lines) = capture_warn_lines();
        let upload_state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-flist".into(), upload_state, None);
        let msg = Message::new(FILE_LIST, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("FILE_LIST") && l.contains("expected master")),
            "expected role-mismatch warning for FILE_LIST, got: {lines:?}"
        );
    }

    /// Verifies that `handle_message` routes `FILE_LIST_ERROR` on a non-Master
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_file_list_error_guards_non_master() {
        let (_guard, lines) = capture_warn_lines();
        let upload_state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-flerr".into(), upload_state, None);
        let msg = Message::new(FILE_LIST_ERROR, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("FILE_LIST_ERROR") && l.contains("expected master")),
            "expected role-mismatch warning for FILE_LIST_ERROR, got: {lines:?}"
        );
    }

    /// Verifies that `handle_message` routes `FILE_CHUNK` on a non-FileDownload
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_file_chunk_guards_non_file_download() {
        let (_guard, lines) = capture_warn_lines();
        let cluster = make_test_cluster();
        let msg = Message::new(FILE_CHUNK, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("FILE_CHUNK") && l.contains("expected file download")),
            "expected role-mismatch warning for FILE_CHUNK, got: {lines:?}"
        );
    }

    /// Verifies that `handle_message` routes `FILE_DETAILS` on a non-FileDownload
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_file_details_guards_non_file_download() {
        let (_guard, lines) = capture_warn_lines();
        let cluster = make_test_cluster();
        let msg = Message::new(FILE_DETAILS, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("FILE_DETAILS") && l.contains("expected file download")),
            "expected role-mismatch warning for FILE_DETAILS, got: {lines:?}"
        );
    }

    /// Verifies that `handle_message` routes `FILE_ERROR` on a non-FileDownload
    /// cluster through the role-mismatch guard instead of the handler.
    #[tokio::test]
    async fn test_handle_message_file_error_guards_non_file_download() {
        let (_guard, lines) = capture_warn_lines();
        let cluster = make_test_cluster();
        let msg = Message::new(FILE_ERROR, Priority::Highest, TEST_CLUSTER);

        cluster.handle_message(msg).await;

        let lines = lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("FILE_ERROR") && l.contains("expected file download")),
            "expected role-mismatch warning for FILE_ERROR, got: {lines:?}"
        );
    }

    /// Verifies that `queue_message` increments `queued_message_size` by the payload length.
    #[tokio::test]
    async fn test_queue_message_and_size() {
        let cluster = make_test_cluster();
        let data = vec![1u8, 2, 3, 4, 5];
        cluster
            .queue_message("source1".into(), data.clone(), Priority::Medium)
            .await;

        // Give tokio a moment to process
        tokio::task::yield_now().await;

        assert_eq!(cluster.queued_message_size.load(Ordering::Relaxed), 5);
    }

    /// Verifies that `send_message` queues the full serialized message payload.
    #[tokio::test]
    async fn test_send_message_queues_data() {
        let cluster = make_test_cluster();
        let msg = Message::new(SUBMIT_JOB, Priority::Medium, "test_source");
        let expected_size = msg.clone().into_data().len();
        cluster.send_message(msg).await;

        assert_eq!(
            cluster.queued_message_size.load(Ordering::Relaxed),
            expected_size
        );
    }

    /// Verifies that a backpressure PAUSE is queued under the same source key as
    /// the RESUME that follows it, so the scheduler preserves PAUSE-before-RESUME
    /// order instead of interleaving two same-priority sources arbitrarily.
    #[tokio::test]
    async fn test_backpressure_pause_and_resume_share_source_fifo() {
        use crate::protocol::constants::RESUME_FILE_CHUNK_STREAM;

        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster =
            Cluster::new_file_download(test_config(), "uuid-pause".into(), state, None, lock);
        cluster.stop(); // keep queued messages in place for inspection

        let max_buf = *MAX_FILE_BUFFER_SIZE;
        let chunk = vec![0u8; usize::try_from(max_buf + 1024).unwrap()];
        let mut msg = Message::new(FILE_CHUNK, Priority::Highest, "uuid-pause");
        msg.push_bytes(&chunk);
        let mut msg = Message::from_bytes(msg.into_data());
        cluster.handle_file_chunk(&mut msg).await;

        // The HTTP side queues RESUME with the session UUID as its source.
        cluster
            .send_message(Message::new(
                RESUME_FILE_CHUNK_STREAM,
                Priority::Highest,
                "uuid-pause",
            ))
            .await;

        let map = cluster
            .queue
            .get(&(Priority::Highest.as_u8()))
            .unwrap()
            .read()
            .await;

        assert_eq!(
            map.len(),
            1,
            "PAUSE and RESUME must share one source FIFO, got sources {:?}",
            map.keys().collect::<Vec<_>>()
        );
        let queue = map.get("uuid-pause").expect("session UUID source queue");
        assert_eq!(queue.len(), 2, "expected PAUSE then RESUME");
        assert_eq!(
            Message::from_bytes(queue[0].clone()).id(),
            PAUSE_FILE_CHUNK_STREAM
        );
        assert_eq!(
            Message::from_bytes(queue[1].clone()).id(),
            RESUME_FILE_CHUNK_STREAM
        );
    }

    /// Verifies that calling `stop()` sets `running` to false.
    #[tokio::test]
    async fn test_stop_sets_running_false() {
        let cluster = make_test_cluster();
        assert!(cluster.running.load(Ordering::Relaxed));
        cluster.stop();
        assert!(!cluster.running.load(Ordering::Relaxed));
    }

    // -----------------------------------------------------------------------
    // test_queueMessage (comprehensive)
    // -----------------------------------------------------------------------

    /// Verifies comprehensive queue insertion: multiple sources and priorities, correct dequeuing order.
    #[tokio::test]
    async fn test_queue_message_comprehensive() {
        let cluster = make_test_cluster();
        cluster.stop(); // stop scheduler so messages stay in queue

        // Check that source doesn't exist yet in Highest
        {
            let map = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(
                !map.contains_key("s1"),
                "s1 should not exist yet in Highest"
            );
        }

        let s1_d1 = vec![1u8, 2, 3];
        cluster
            .queue_message("s1".into(), s1_d1.clone(), Priority::Highest)
            .await;

        let s2_d1 = vec![4u8, 5, 6];
        cluster
            .queue_message("s2".into(), s2_d1.clone(), Priority::Lowest)
            .await;

        let s3_d1 = vec![7u8, 8, 9];
        cluster
            .queue_message("s3".into(), s3_d1.clone(), Priority::Lowest)
            .await;

        // s1 should only exist in Highest
        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            let m = cluster
                .queue
                .get(&(Priority::Medium.as_u8()))
                .unwrap()
                .read()
                .await;
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(h.contains_key("s1"));
            assert!(!m.contains_key("s1"));
            assert!(!l.contains_key("s1"));
        }

        // s2 should only exist in Lowest
        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            let m = cluster
                .queue
                .get(&(Priority::Medium.as_u8()))
                .unwrap()
                .read()
                .await;
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(!h.contains_key("s2"));
            assert!(!m.contains_key("s2"));
            assert!(l.contains_key("s2"));
        }

        // s3 should only exist in Lowest
        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(!h.contains_key("s3"));
            assert!(l.contains_key("s3"));
        }

        // Check s1 has 1 item
        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert_eq!(h.get("s1").unwrap().len(), 1);
            assert_eq!(h.get("s1").unwrap().front().unwrap(), &s1_d1);
        }

        // Check s2 has 1 item
        {
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert_eq!(l.get("s2").unwrap().len(), 1);
            assert_eq!(l.get("s2").unwrap().front().unwrap(), &s2_d1);
        }

        // Queue more to s1
        let s1_d2 = vec![10u8, 11, 12];
        cluster
            .queue_message("s1".into(), s1_d2.clone(), Priority::Highest)
            .await;
        let s1_d3 = vec![13u8, 14, 15];
        cluster
            .queue_message("s1".into(), s1_d3.clone(), Priority::Highest)
            .await;

        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert_eq!(h.get("s1").unwrap().len(), 3);
        }

        // Dequeue from s1 and verify FIFO order
        {
            let mut h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .write()
                .await;
            let q = h.get_mut("s1").unwrap();
            assert_eq!(q.pop_front().unwrap(), s1_d1);
            assert_eq!(q.pop_front().unwrap(), s1_d2);
            assert_eq!(q.pop_front().unwrap(), s1_d3);
            assert!(q.is_empty());
        }

        // Queue more to s2 and s3, dequeue and verify
        let s2_d2 = vec![16u8, 17];
        cluster
            .queue_message("s2".into(), s2_d2.clone(), Priority::Lowest)
            .await;
        let s2_d3 = vec![18u8, 19];
        cluster
            .queue_message("s2".into(), s2_d3.clone(), Priority::Lowest)
            .await;
        let s3_d2 = vec![20u8, 21];
        cluster
            .queue_message("s3".into(), s3_d2.clone(), Priority::Lowest)
            .await;
        let s3_d3 = vec![22u8, 23];
        cluster
            .queue_message("s3".into(), s3_d3.clone(), Priority::Lowest)
            .await;

        {
            let mut l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .write()
                .await;
            let q2 = l.get_mut("s2").unwrap();
            assert_eq!(q2.len(), 3);
            assert_eq!(q2.pop_front().unwrap(), s2_d1);
            assert_eq!(q2.pop_front().unwrap(), s2_d2);
            assert_eq!(q2.pop_front().unwrap(), s2_d3);
            assert!(q2.is_empty());

            let q3 = l.get_mut("s3").unwrap();
            assert_eq!(q3.len(), 3);
            assert_eq!(q3.pop_front().unwrap(), s3_d1);
            assert_eq!(q3.pop_front().unwrap(), s3_d2);
            assert_eq!(q3.pop_front().unwrap(), s3_d3);
            assert!(q3.is_empty());
        }
    }

    // -----------------------------------------------------------------------
    // test_pruneSources
    // Uses prune_once() directly instead of waiting for background task timer.
    // -----------------------------------------------------------------------

    /// Verifies that `prune_once` removes sources with empty queues while retaining sources with data.
    #[tokio::test]
    async fn test_prune_sources() {
        let cluster = make_test_cluster();
        cluster.stop(); // don't start background tasks

        // Queue messages from 3 sources
        cluster
            .queue_message("s1".into(), vec![1, 2, 3], Priority::Highest)
            .await;
        cluster
            .queue_message("s2".into(), vec![4, 5, 6], Priority::Lowest)
            .await;
        cluster
            .queue_message("s3".into(), vec![7, 8, 9], Priority::Lowest)
            .await;

        // Prune: all sources have data -> nothing should be removed
        cluster.prune_once().await;

        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(h.contains_key("s1"), "s1 should still exist (has data)");
        }
        {
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(l.contains_key("s2"), "s2 should still exist (has data)");
            assert!(l.contains_key("s3"), "s3 should still exist (has data)");
        }

        // Drain s2 (remove its data)
        {
            let mut l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .write()
                .await;
            l.get_mut("s2").unwrap().pop_front();
        }

        // Prune: s2 is empty -> should be removed
        cluster.prune_once().await;

        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(h.contains_key("s1"));
        }
        {
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(!l.contains_key("s2"), "s2 should be pruned (empty)");
            assert!(l.contains_key("s3"));
        }

        // Drain s1 and s3
        {
            let mut h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .write()
                .await;
            h.get_mut("s1").unwrap().pop_front();
        }
        {
            let mut l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .write()
                .await;
            l.get_mut("s3").unwrap().pop_front();
        }

        // Prune: both are empty -> should be removed
        cluster.prune_once().await;

        {
            let h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(!h.contains_key("s1"), "s1 should be pruned");
            assert!(h.is_empty());
        }
        {
            let l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .read()
                .await;
            assert!(!l.contains_key("s2"));
            assert!(!l.contains_key("s3"), "s3 should be pruned");
            assert!(l.is_empty());
        }
    }

    // -----------------------------------------------------------------------
    // test_doesHigherPriorityDataExist
    // -----------------------------------------------------------------------

    /// Verifies that `has_higher_priority_data` correctly detects non-empty queues at priorities
    /// higher than the given level.
    #[tokio::test]
    async fn test_has_higher_priority_data() {
        let cluster = make_test_cluster();
        cluster.stop();

        // No data -> no higher priority data at any level
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Queue data at Lowest only
        cluster
            .queue_message("s4".into(), vec![1], Priority::Lowest)
            .await;
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Queue data at Medium -- now when checking Lowest, there IS higher priority data
        cluster
            .queue_message("s3".into(), vec![2], Priority::Medium)
            .await;
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Queue data at Highest -- now Medium also sees higher priority data
        cluster
            .queue_message("s2".into(), vec![3], Priority::Highest)
            .await;
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Add more at Highest
        cluster
            .queue_message("s1".into(), vec![4], Priority::Highest)
            .await;
        cluster
            .queue_message("s0".into(), vec![5], Priority::Highest)
            .await;
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Clear all Highest data
        {
            let mut h = cluster
                .queue
                .get(&(Priority::Highest.as_u8()))
                .unwrap()
                .write()
                .await;
            h.get_mut("s2").unwrap().pop_front();
            h.get_mut("s1").unwrap().pop_front();
            h.get_mut("s0").unwrap().pop_front();
        }
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Clear Medium and Lowest data
        {
            let mut m = cluster
                .queue
                .get(&(Priority::Medium.as_u8()))
                .unwrap()
                .write()
                .await;
            m.get_mut("s3").unwrap().pop_front();
        }
        {
            let mut l = cluster
                .queue
                .get(&(Priority::Lowest.as_u8()))
                .unwrap()
                .write()
                .await;
            l.get_mut("s4").unwrap().pop_front();
        }
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Highest.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Medium.as_u8())
                .await
        );
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Lowest.as_u8())
                .await
        );

        // Testing a priority value beyond Lowest should return false
        assert!(
            !cluster
                .has_higher_priority_data(Priority::Lowest.as_u8() + 1)
                .await
        );
    }

    // -----------------------------------------------------------------------
    // run tests (scheduler sends messages in correct priority/source order)
    // -----------------------------------------------------------------------

    /// Verifies that the scheduler sends all Highest messages before Medium, Medium before Lowest,
    /// and round-robins within each priority tier.
    #[tokio::test]
    async fn test_scheduler_priority_and_round_robin_ordering() {
        let cluster = make_test_cluster();

        // Queue messages at various priorities from multiple sources
        // Highest: s1 (2 msgs), s2 (1 msg)
        let s1_d1 = vec![11u8];
        let s1_d2 = vec![12u8];
        let s2_d1 = vec![21u8];
        cluster
            .queue_message("s1".into(), s1_d1.clone(), Priority::Highest)
            .await;
        cluster
            .queue_message("s1".into(), s1_d2.clone(), Priority::Highest)
            .await;
        cluster
            .queue_message("s2".into(), s2_d1.clone(), Priority::Highest)
            .await;

        // Medium: s6 (3 msgs)
        let s6_d1 = vec![61u8];
        let s6_d2 = vec![62u8];
        let s6_d3 = vec![63u8];
        cluster
            .queue_message("s6".into(), s6_d1.clone(), Priority::Medium)
            .await;
        cluster
            .queue_message("s6".into(), s6_d2.clone(), Priority::Medium)
            .await;
        cluster
            .queue_message("s6".into(), s6_d3.clone(), Priority::Medium)
            .await;

        // Lowest: s3 (4 msgs), s4 (2 msgs), s5 (2 msgs)
        let s3_d1 = vec![31u8];
        let s3_d2 = vec![32u8];
        let s3_d3 = vec![33u8];
        let s3_d4 = vec![34u8];
        let s4_d1 = vec![41u8];
        let s4_d2 = vec![42u8];
        let s5_d1 = vec![51u8];
        let s5_d2 = vec![52u8];
        cluster
            .queue_message("s3".into(), s3_d1.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s3".into(), s3_d2.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s3".into(), s3_d3.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s3".into(), s3_d4.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s4".into(), s4_d1.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s4".into(), s4_d2.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s5".into(), s5_d1.clone(), Priority::Lowest)
            .await;
        cluster
            .queue_message("s5".into(), s5_d2.clone(), Priority::Lowest)
            .await;

        // Connect and start scheduler
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cluster.set_connection(Some(tx)).await;
        cluster.start_tasks();

        // Collect all 14 messages
        let mut received = Vec::new();
        for _ in 0..14 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(WsOutbound::Binary(data))) => received.push(data),
                _ => break,
            }
        }

        cluster.stop();

        assert_eq!(received.len(), 14, "should receive all 14 messages");

        // Verify priority ordering: all Highest before Medium, all Medium before Lowest
        // Within same priority, sources are round-robined
        // Highest messages (3 total: s1 has 2, s2 has 1)
        let highest: Vec<&Vec<u8>> = received[0..3].iter().collect();
        // All highest messages should be from s1 or s2
        for h in &highest {
            assert!(
                h == &&s1_d1 || h == &&s1_d2 || h == &&s2_d1,
                "first 3 should be highest priority"
            );
        }

        // Medium messages (3 total: s6 has 3)
        assert_eq!(received[3], s6_d1);
        assert_eq!(received[4], s6_d2);
        assert_eq!(received[5], s6_d3);

        // Lowest messages (8 total: s3/4/5 round-robined)
        let lowest = &received[6..14];
        // All lowest values should be from s3, s4, or s5
        let mut found_s3 = Vec::new();
        let mut found_s4 = Vec::new();
        let mut found_s5 = Vec::new();
        for l in lowest {
            if l == &s3_d1 || l == &s3_d2 || l == &s3_d3 || l == &s3_d4 {
                found_s3.push(l.clone());
            } else if l == &s4_d1 || l == &s4_d2 {
                found_s4.push(l.clone());
            } else if l == &s5_d1 || l == &s5_d2 {
                found_s5.push(l.clone());
            } else {
                eprintln!("WARNING: unexpected data in lowest priority: {l:?}");
            }
        }
        // Verify all messages from each source arrived in FIFO order
        assert_eq!(found_s3, vec![s3_d1, s3_d2, s3_d3, s3_d4]);
        assert_eq!(found_s4, vec![s4_d1, s4_d2]);
        assert_eq!(found_s5, vec![s5_d1, s5_d2]);
    }

    // -----------------------------------------------------------------------
    // waitForQueueDrain tests
    // Uses default settings: MAX_FILE_BUFFER_SIZE=50MB, MIN_FILE_BUFFER_SIZE=10MB,
    // CLIENT_TIMEOUT_SECONDS=30.
    // Tests that need timeouts use tokio::time::pause() for instant virtual time.
    // -----------------------------------------------------------------------

    /// Queues enough `msg_size`-byte messages to reach `MAX_FILE_BUFFER_SIZE`, plus `extra` more.
    async fn queue_above_threshold(cluster: &Cluster, msg_size: usize, extra: usize) {
        let max_buf = *MAX_FILE_BUFFER_SIZE as usize;
        let num_msgs = (max_buf / msg_size) + extra;
        for _ in 0..num_msgs {
            cluster
                .queue_message("test".into(), vec![0u8; msg_size], Priority::Medium)
                .await;
        }
    }

    /// Verifies that `wait_for_queue_drain` returns true immediately when the queue is empty.
    #[tokio::test]
    async fn test_wait_for_queue_drain_empty_queue() {
        let cluster = make_test_cluster();
        // Empty queue, waitForEmpty=false -> true
        assert!(cluster.wait_for_queue_drain(false).await);
        // Empty queue, waitForEmpty=true -> true
        assert!(cluster.wait_for_queue_drain(true).await);
    }

    /// Verifies that a queue below the MAX threshold returns true without waiting.
    #[tokio::test]
    async fn test_wait_for_queue_drain_below_threshold() {
        let cluster = make_test_cluster();
        cluster.stop();

        // Queue 1KB (well below 50MB threshold)
        cluster
            .queue_message("test".into(), vec![0u8; 1024], Priority::Medium)
            .await;

        // waitForEmpty=false should return true (below MAX)
        assert!(cluster.wait_for_queue_drain(false).await);
    }

    /// Verifies that `waitForEmpty=true` times out when the queue has data and the scheduler is stopped.
    #[tokio::test]
    async fn test_wait_for_queue_drain_below_threshold_wait_for_empty_timeout() {
        tokio::time::pause(); // use virtual time for instant timeout

        let cluster = make_test_cluster();
        cluster.stop();

        // Queue 1KB
        cluster
            .queue_message("test".into(), vec![0u8; 1024], Priority::Medium)
            .await;

        // waitForEmpty=true should timeout (cluster stopped, can't drain)
        assert!(!cluster.wait_for_queue_drain(true).await);
    }

    /// Verifies that a queue at exactly `MAX_FILE_BUFFER_SIZE` still returns true (boundary is inclusive).
    #[tokio::test]
    async fn test_wait_for_queue_drain_at_threshold() {
        let cluster = make_test_cluster();
        cluster.stop();

        // Queue exactly MAX_FILE_BUFFER_SIZE bytes (50MB default)
        queue_above_threshold(&cluster, 1024 * 100, 0).await;

        // At exactly threshold, should still return true (using <=)
        assert!(cluster.wait_for_queue_drain(false).await);
    }

    /// Verifies that a queue above `MAX_FILE_BUFFER_SIZE` times out when the scheduler is stopped.
    #[tokio::test]
    async fn test_wait_for_queue_drain_above_threshold_timeout() {
        tokio::time::pause(); // use virtual time

        let cluster = make_test_cluster();
        cluster.stop();

        // Queue more than MAX_FILE_BUFFER_SIZE
        queue_above_threshold(&cluster, 1024 * 100, 10).await;

        // Queue is above threshold, cluster stopped -> should timeout
        assert!(!cluster.wait_for_queue_drain(false).await);
    }

    /// Verifies that `wait_for_queue_drain` returns true once the active scheduler drains the queue
    /// below the MAX threshold.
    #[tokio::test]
    async fn test_wait_for_queue_drain_success_when_draining() {
        let cluster = make_test_cluster();

        // Queue more than MAX_FILE_BUFFER_SIZE with small messages for fast drain
        queue_above_threshold(&cluster, 1024 * 10, 5).await;

        // Connect and start scheduler to drain
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cluster.set_connection(Some(tx)).await;
        cluster.start_tasks();

        // Drain should succeed once scheduler sends enough messages
        let result = cluster.wait_for_queue_drain(false).await;
        assert!(result);

        cluster.stop();
        while rx.try_recv().is_ok() {}
    }

    /// Verifies that `wait_for_queue_drain` returns false when the cluster is stopped and the
    /// queue cannot drain.
    #[tokio::test]
    async fn test_wait_for_queue_drain_timeout_when_stopped() {
        tokio::time::pause(); // virtual time for instant timeout

        let cluster = make_test_cluster();
        cluster.stop();

        // Queue enough to exceed threshold
        queue_above_threshold(&cluster, 1024 * 100, 20).await;

        // No draining -> timeout
        assert!(!cluster.wait_for_queue_drain(false).await);
    }

    /// Verifies that `waitForEmpty=true` times out when there are messages and no scheduler is running.
    #[tokio::test]
    async fn test_wait_for_queue_drain_wait_for_empty_timeout() {
        tokio::time::pause(); // virtual time

        let cluster = make_test_cluster();
        cluster.stop();

        // Queue messages but don't start scheduler
        for _ in 0..10 {
            cluster
                .queue_message("test".into(), vec![0u8; 1024], Priority::Medium)
                .await;
        }

        // waitForEmpty=true should timeout
        assert!(!cluster.wait_for_queue_drain(true).await);
    }

    /// Verifies that `wait_for_queue_drain` succeeds when multiple sources collectively exceed the
    /// threshold and the scheduler is draining them.
    #[tokio::test]
    async fn test_wait_for_queue_drain_multiple_sources() {
        let cluster = make_test_cluster();

        // Queue from multiple sources to exceed MAX_FILE_BUFFER_SIZE
        let max_buf = *MAX_FILE_BUFFER_SIZE as usize;
        let msg_size = 1024 * 10;
        let per_source = (max_buf / 3 / msg_size) + 5;
        for i in 0..per_source {
            cluster
                .queue_message("source1".into(), vec![i as u8; msg_size], Priority::Medium)
                .await;
            cluster
                .queue_message(
                    "source2".into(),
                    vec![(i + 1) as u8; msg_size],
                    Priority::Medium,
                )
                .await;
            cluster
                .queue_message(
                    "source3".into(),
                    vec![(i + 2) as u8; msg_size],
                    Priority::Medium,
                )
                .await;
        }

        // Connect and start
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cluster.set_connection(Some(tx)).await;
        cluster.start_tasks();

        assert!(cluster.wait_for_queue_drain(false).await);

        cluster.stop();
        while rx.try_recv().is_ok() {}
    }

    /// Verifies that `wait_for_queue_drain` succeeds when messages are spread across all priority
    /// levels and the scheduler is actively sending.
    #[tokio::test]
    async fn test_wait_for_queue_drain_mixed_priorities() {
        let cluster = make_test_cluster();

        // Queue across different priorities to exceed MAX_FILE_BUFFER_SIZE
        let max_buf = *MAX_FILE_BUFFER_SIZE as usize;
        let msg_size = 1024 * 10;
        let num_msgs = (max_buf / 3 / msg_size) + 5;
        for i in 0..num_msgs {
            cluster
                .queue_message("test".into(), vec![i as u8; msg_size], Priority::Highest)
                .await;
            cluster
                .queue_message(
                    "test".into(),
                    vec![(i + 1) as u8; msg_size],
                    Priority::Medium,
                )
                .await;
            cluster
                .queue_message(
                    "test".into(),
                    vec![(i + 2) as u8; msg_size],
                    Priority::Lowest,
                )
                .await;
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cluster.set_connection(Some(tx)).await;
        cluster.start_tasks();

        assert!(cluster.wait_for_queue_drain(false).await);

        cluster.stop();
        while rx.try_recv().is_ok() {}
    }

    // -----------------------------------------------------------------------
    // FileDownload constructor checks
    // -----------------------------------------------------------------------

    /// Verifies that `new_file_download` initialises all `FileDownloadState` fields to their zero
    /// values and sets up the correct number of priority queues.
    #[test]
    fn test_file_download_constructor_fields() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let uuid = "test-dl-uuid-constructor";
        let cluster =
            Cluster::new_file_download(test_config(), uuid.to_string(), state.clone(), None, lock);

        // Verify 3 priority levels
        assert_eq!(cluster.queue.len(), 3);
        assert_eq!(cluster.uuid(), Some(uuid));

        // Verify initial download state
        assert_eq!(state.file_size.load(Ordering::Relaxed), 0);
        assert!(!state.error.load(Ordering::Relaxed));
        assert!(!state.data_ready.load(Ordering::Relaxed));
        assert!(!state.received_data.load(Ordering::Relaxed));
        assert_eq!(state.received_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(state.sent_bytes.load(Ordering::Relaxed), 0);
        assert!(!state.client_paused.load(Ordering::Relaxed));
    }

    // -----------------------------------------------------------------------
    // FileUpload constructor checks
    // -----------------------------------------------------------------------

    /// Verifies that `new_file_upload` initialises all `FileUploadState` fields to their zero
    /// values and sets up the correct number of priority queues.
    #[test]
    fn test_file_upload_constructor_fields() {
        let state = Arc::new(FileUploadState::new());
        let uuid = "test-ul-uuid-constructor";
        let cluster =
            Cluster::new_file_upload(test_config(), uuid.to_string(), state.clone(), None);

        // Verify 3 priority levels
        assert_eq!(cluster.queue.len(), 3);
        assert_eq!(cluster.uuid(), Some(uuid));

        // Verify initial upload state
        assert!(!state.error.load(Ordering::Relaxed));
        assert!(!state.data_ready.load(Ordering::Relaxed));
        assert!(!state.complete.load(Ordering::Relaxed));
    }

    // -----------------------------------------------------------------------
    // FILE_LIST response handling
    // -----------------------------------------------------------------------

    /// Verifies that a `FILE_LIST` response claiming a huge file count with a
    /// short payload yields only the entries actually present in the buffer.
    #[tokio::test]
    async fn test_file_list_response_huge_count_short_payload() {
        let db = sea_orm::Database::connect(crate::test_support::SQLITE_MEMORY)
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-uuid-1";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST, Priority::Lowest, TEST_CLUSTER);
        msg.push_string(uuid);
        msg.push_uint(u32::MAX);
        msg.push_string("file_a.txt");
        msg.push_bool(false);
        msg.push_ulong(1024);
        msg.push_string("dir_b");
        msg.push_bool(true);
        msg.push_ulong(0);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_response(&mut msg).await;

        let locked = state.lock().await;
        assert_eq!(locked.files.len(), 2);
        assert_eq!(locked.files[0].file_name, "file_a.txt");
        assert_eq!(locked.files[1].file_name, "dir_b");
        assert!(locked.data_ready);
    }

    /// Verifies that a `FILE_LIST` whose `uuid` length prefix claims more bytes
    /// than remain is dropped without recording files or setting `data_ready`.
    #[tokio::test]
    async fn test_file_list_response_truncated_uuid_is_dropped() {
        let db = sea_orm::Database::connect(crate::test_support::SQLITE_MEMORY)
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-uuid-1";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST, Priority::Lowest, TEST_CLUSTER);
        msg.push_ulong(1000);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_response(&mut msg).await;

        let locked = state.lock().await;
        assert!(locked.files.is_empty());
        assert!(!locked.data_ready);
    }

    /// Verifies that a truncated `FILE_LIST` (fewer than 4 bytes for
    /// `num_files`) records an error on the matching `FileListState` rather
    /// than returning a silent empty file list.
    #[tokio::test]
    async fn test_file_list_response_truncated_num_files_sets_error() {
        let db = sea_orm::Database::connect(crate::test_support::SQLITE_MEMORY)
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-truncated-uuid";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST, Priority::Lowest, TEST_CLUSTER);
        msg.push_string(uuid);
        msg.push_bool(false);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_response(&mut msg).await;

        let locked = state.lock().await;
        assert!(locked.error);
        assert!(!locked.error_details.is_empty());
        assert!(locked.data_ready);
        assert!(locked.files.is_empty());
    }

    /// Verifies that a `FILE_LIST_ERROR` message records the error flag, the error
    /// detail string, and sets `data_ready` on the matching `FileListState`.
    #[tokio::test]
    async fn test_file_list_error_records_detail_and_sets_data_ready() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-error-uuid-1";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST_ERROR, Priority::Lowest, TEST_CLUSTER);
        msg.push_string(uuid);
        msg.push_string("permission denied");
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_error(&mut msg).await;

        let locked = state.lock().await;
        assert!(locked.error);
        assert_eq!(locked.error_details, "permission denied");
        assert!(locked.data_ready);
    }

    /// Verifies that a truncated `FILE_LIST_ERROR` (whose `detail` length prefix
    /// claims more bytes than remain) still records an error and sets
    /// `data_ready` rather than silently surfacing an empty detail message.
    #[tokio::test]
    async fn test_file_list_error_truncated_detail_still_sets_error() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-error-uuid-truncated";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST_ERROR, Priority::Lowest, TEST_CLUSTER);
        msg.push_string(uuid);
        // Claim more detail bytes than remain in the message.
        msg.push_ulong(64);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_error(&mut msg).await;

        let locked = state.lock().await;
        assert!(locked.error);
        assert!(locked.data_ready);
        assert!(!locked.error_details.is_empty());
    }

    /// Verifies that a `FILE_LIST_ERROR` whose `uuid` length prefix claims more
    /// bytes than remain is dropped without recording an error or setting
    /// `data_ready` on any `FileListState`.
    #[tokio::test]
    async fn test_file_list_error_truncated_uuid_is_dropped() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);
        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db,
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        let uuid = "file-list-error-uuid-truncated";
        let state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
        file_list_map.insert(uuid.to_string(), Arc::clone(&state));

        let mut msg = Message::new(FILE_LIST_ERROR, Priority::Lowest, TEST_CLUSTER);
        // Claim more uuid bytes than remain in the message.
        msg.push_ulong(1000);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_error(&mut msg).await;

        let locked = state.lock().await;
        assert!(!locked.error);
        assert!(!locked.data_ready);
    }

    /// Verifies that `handle_file_list_response` returns without panicking or
    /// mutating state when there is no matching `FileListState` (unknown UUID or
    /// missing app context).
    #[tokio::test]
    async fn test_handle_file_list_response_no_state_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(FILE_LIST, Priority::Lowest, TEST_CLUSTER);
        msg.push_string("unknown-file-list-uuid");
        msg.push_uint(0);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_response(&mut msg).await;

        assert!(cluster.app_context.is_none());
    }

    /// Verifies that `handle_file_list_error` returns without panicking or
    /// mutating state when there is no matching `FileListState` (unknown UUID or
    /// missing app context).
    #[tokio::test]
    async fn test_handle_file_list_error_no_state_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(FILE_LIST_ERROR, Priority::Lowest, TEST_CLUSTER);
        msg.push_string("unknown-file-list-uuid");
        msg.push_string("permission denied");
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_list_error(&mut msg).await;

        assert!(cluster.app_context.is_none());
    }

    // -----------------------------------------------------------------------
    // FILE_CHUNK handling
    // -----------------------------------------------------------------------

    /// Verifies that `handle_file_chunk` forwards chunk bytes to the HTTP chunk
    /// receiver, increments `received_bytes`, and sets `data_ready`.
    #[tokio::test]
    async fn test_handle_file_chunk_forwards_and_marks_ready() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-chunk".into(),
            state.clone(),
            None,
            lock,
        );

        let chunk = vec![1u8, 2, 3, 4];
        let mut msg = Message::new(FILE_CHUNK, Priority::Highest, TEST_CLUSTER);
        msg.push_bytes(&chunk);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_chunk(&mut msg).await;

        let received = state.chunk_receiver.lock().await.recv().await;
        assert_eq!(received, Some(chunk));
        assert_eq!(state.received_bytes.load(Ordering::Relaxed), 4);
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert!(!state.error.load(Ordering::Relaxed));
    }

    /// Verifies that `handle_file_chunk` records a transfer error and sets
    /// `data_ready` when the chunk length prefix exceeds the remaining bytes
    /// (a truncated chunk), rather than forwarding an empty chunk.
    #[tokio::test]
    async fn test_handle_file_chunk_truncated_sets_error() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-chunk-trunc".into(),
            state.clone(),
            None,
            lock,
        );

        let mut msg = Message::new(FILE_CHUNK, Priority::Highest, TEST_CLUSTER);
        msg.push_ulong(16);
        msg.push_bytes(&[1u8, 2, 3, 4]);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_chunk(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert_eq!(
            *state.error_details.lock().await,
            ERR_DOWNLOAD_INVALID_CHUNK.to_string()
        );
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert_eq!(state.received_bytes.load(Ordering::Relaxed), 0);
    }

    /// Verifies that `handle_file_chunk` records an error and sets `data_ready`
    /// when the HTTP receiver has been dropped (client disconnected).
    #[tokio::test]
    async fn test_handle_file_chunk_sets_error_when_receiver_dropped() {
        let state = Arc::new(FileDownloadState::new());
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let cluster = Cluster::new_file_download(
            test_config(),
            "uuid-chunk".into(),
            state.clone(),
            None,
            lock,
        );

        {
            let mut guard = state.chunk_receiver.lock().await;
            let rx = std::mem::replace(&mut *guard, tokio::sync::mpsc::unbounded_channel().1);
            drop(guard);
            drop(rx);
        }

        let chunk = vec![9u8, 8, 7];
        let mut msg = Message::new(FILE_CHUNK, Priority::Highest, TEST_CLUSTER);
        msg.push_bytes(&chunk);
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_file_chunk(&mut msg).await;

        assert!(state.error.load(Ordering::Relaxed));
        assert_eq!(
            *state.error_details.lock().await,
            ERR_DOWNLOAD_ABORTED_CLIENT_DISCONNECTED
        );
        assert!(state.data_ready.load(Ordering::Relaxed));
        assert_eq!(state.received_bytes.load(Ordering::Relaxed), 3);
    }

    // -----------------------------------------------------------------------
    // FILE_UPLOAD_COMPLETE handling
    // -----------------------------------------------------------------------

    /// Verifies that `handle_file_upload_complete` sets the `complete` and
    /// `data_ready` flags on the matching `FileUploadState`.
    #[test]
    fn test_handle_file_upload_complete_sets_complete_and_data_ready() {
        let state = Arc::new(FileUploadState::new());
        let cluster =
            Cluster::new_file_upload(test_config(), "uuid-upload".into(), state.clone(), None);

        cluster.handle_file_upload_complete();

        assert!(state.complete.load(Ordering::Relaxed));
        assert!(state.data_ready.load(Ordering::Relaxed));
    }

    /// Verifies that `handle_file_upload_complete` returns without panicking when
    /// there is no registered `FileUploadState`.
    #[test]
    fn test_handle_file_upload_complete_no_state_returns() {
        let cluster = make_test_cluster();

        cluster.handle_file_upload_complete();
    }

    // -----------------------------------------------------------------------
    // UPDATE_JOB handling
    // -----------------------------------------------------------------------

    /// Verifies that `handle_update_job` inserts a `job_history` row and, on
    /// `JOB_COMPLETION_SOURCE`, sends a `FILE_LIST` request and registers a
    /// `FileListState` in the `file_list_map`.
    #[tokio::test]
    async fn test_handle_update_job_inserts_history_and_triggers_file_list() {
        use crate::db::entities::{job, job_history};
        use sea_orm::{
            ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DbBackend,
            EntityTrait, QueryFilter, Schema,
        };

        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect(crate::test_support::SQLITE_IN_MEMORY_CONNECTION_FAILED);

        // Create the tables needed by handle_update_job.
        let builder = DbBackend::Sqlite;
        let schema = Schema::new(builder);
        for stmt in [
            builder.build(&schema.create_table_from_entity(job::Entity)),
            builder.build(&schema.create_table_from_entity(job_history::Entity)),
        ] {
            db.execute(stmt).await.expect("create table failed");
        }

        // Insert a job so the completion path can look it up by id.
        job::ActiveModel {
            id: Set(42),
            user: Set(1),
            parameters: Set("params".to_string()),
            cluster: Set(TEST_CLUSTER.to_string()),
            bundle: Set("bundle".to_string()),
            application: Set("testapp".to_string()),
        }
        .insert(&db)
        .await
        .expect("insert job failed");

        let file_list_map: Arc<DashMap<String, Arc<tokio::sync::Mutex<FileListState>>>> =
            Arc::new(DashMap::new());
        let app_context = Arc::new(AppContext {
            db: db.clone(),
            file_list_map: Arc::clone(&file_list_map),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        // Give the cluster a live WS sender so the FILE_LIST request can be observed.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        cluster.set_connection(Some(tx)).await;
        cluster.start_tasks();

        // Build an UPDATE_JOB message with JOB_COMPLETION_SOURCE.
        let mut msg = Message::new(UPDATE_JOB, Priority::Highest, TEST_CLUSTER);
        msg.push_uint(42);
        msg.push_string(JOB_COMPLETION_SOURCE);
        msg.push_uint(JobStatus::Completed as u32);
        msg.push_string("completed");
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_update_job(&mut msg).await;

        // Verify a job_history row was inserted.
        let row = job_history::Entity::find()
            .filter(job_history::Column::JobId.eq(42i64))
            .one(&db)
            .await
            .expect("query failed")
            .expect("expected a job_history row");
        assert_eq!(row.job_id, 42);
        assert_eq!(row.what, JOB_COMPLETION_SOURCE);
        assert_eq!(row.state, JobStatus::Completed as i32);
        assert_eq!(row.details, "completed");

        // Verify a FILE_LIST request was sent and a FileListState registered.
        let mut file_list_sent = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !file_list_sent && std::time::Instant::now() < deadline {
            if let Ok(Some(WsOutbound::Binary(data))) =
                tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await
            {
                let mut decoded = Message::from_bytes(data);
                if decoded.id() == FILE_LIST {
                    file_list_sent = true;
                    let _job_id = decoded.pop_uint();
                    let uuid = decoded.pop_string();
                    assert!(
                        file_list_map.contains_key(&uuid),
                        "expected a FileListState registered for {uuid}"
                    );
                }
            }
        }
        assert!(file_list_sent, "expected a FILE_LIST request to be sent");

        cluster.stop();
    }

    /// Verifies that `handle_update_job` returns without panicking when there is
    /// no `AppContext` available.
    #[tokio::test]
    async fn test_handle_update_job_no_app_context_returns() {
        let cluster = make_test_cluster();

        let mut msg = Message::new(UPDATE_JOB, Priority::Highest, TEST_CLUSTER);
        msg.push_uint(42);
        msg.push_string("test");
        msg.push_uint(JobStatus::Running as u32);
        msg.push_string("details");
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_update_job(&mut msg).await;

        assert!(cluster.app_context.is_none());
    }

    /// Verifies that `handle_update_job` skips inserting a `job_history` row and
    /// logs a warning when the UPDATE_JOB status is not a known `JobStatus`.
    #[tokio::test]
    async fn test_handle_update_job_skips_insert_on_unknown_status() {
        use crate::db::entities::job_history;
        use sea_orm::{
            ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, PaginatorTrait, QueryFilter,
            Schema,
        };
        use std::sync::Mutex;

        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("sqlite in-memory connection failed");

        let builder = DbBackend::Sqlite;
        let schema = Schema::new(builder);
        db.execute(builder.build(&schema.create_table_from_entity(job_history::Entity)))
            .await
            .expect("create table failed");

        let app_context = Arc::new(AppContext {
            db: db.clone(),
            file_list_map: Arc::new(DashMap::new()),
        });
        let cluster = Cluster::new(test_config(), Some(app_context));

        // Capture warnings emitted during handle_update_job.
        let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let writer = Arc::clone(&captured);
        let _ = tracing_subscriber::fmt()
            .with_writer(move || {
                struct Buf(Arc<Mutex<String>>);
                impl std::io::Write for Buf {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        self.0
                            .lock()
                            .unwrap()
                            .push_str(&String::from_utf8_lossy(buf));
                        Ok(buf.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                Buf(writer.clone())
            })
            .try_init();

        // Build an UPDATE_JOB message with an out-of-range status.
        let mut msg = Message::new(UPDATE_JOB, Priority::Highest, TEST_CLUSTER);
        msg.push_uint(42);
        msg.push_string("what");
        msg.push_uint(999);
        msg.push_string("details");
        let mut msg = Message::from_bytes(msg.into_data());

        cluster.handle_update_job(&mut msg).await;

        // No job_history row should be inserted for the unknown status.
        let count = job_history::Entity::find()
            .filter(job_history::Column::JobId.eq(42i64))
            .count(&db)
            .await
            .expect("query failed");
        assert_eq!(count, 0);

        // A warning about the unknown status should have been logged.
        assert!(
            captured.lock().unwrap().contains("unknown status 999"),
            "expected a warning about the unknown status"
        );
    }
}
