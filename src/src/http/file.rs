#![allow(clippy::pedantic)]
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::http::utils::LenientJson;
use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use futures_util::StreamExt;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, TransactionTrait,
};

use crate::app::AppState;
use crate::cluster::file_download::{DownloadCleanupTrigger, DownloadShutdownReason};
use crate::cluster::file_upload::FileUploadState;
use crate::cluster::traits::ClusterManagerTrait;
use crate::config::settings;
use crate::db::entities::{file_download, file_list_cache, job, job_history};
use crate::http::auth::{AuthResult, auth_user_id, get_applications};
use crate::http::utils::{
    ERR_CLUSTER_TIMEOUT, INVALID_CLUSTER_MSG, app_no_cluster_access_msg, db_error,
    failed_to_read_body_msg, filter_files, job_id_to_u32,
};
use crate::protocol::constants::{
    DOWNLOAD_FILE, FILE_LIST, FILE_UPLOAD_CHUNK, FILE_UPLOAD_COMPLETE, JOB_COMPLETION_SOURCE,
    RESUME_FILE_CHUNK_STREAM, UPLOAD_FILE,
};
use crate::protocol::message::Message;
use crate::protocol::types::{FileInfo, FileListState, Priority};
use crate::utils::uuid::generate_uuid;

const REMOTE_CLUSTER_OFFLINE_MSG: &str = "Remote Cluster Offline";
const BAD_REQUEST_MSG: &str = "Bad Request";

pub const UPLOAD_ID_KEY: &str = "uploadId";
const FILE_IDS_KEY: &str = "fileIds";

/// JSON response key for the created file-download record's UUID.
pub const FILE_ID_KEY: &str = "fileId";
const FILES_KEY: &str = "files";

/// Wait until `data_ready` becomes true or `timeout` elapses.
///
/// # Errors
///
/// Returns `Err(())` if `timeout` elapses before `data_ready` is set.
async fn wait_until_data_ready(
    data_ready: &std::sync::atomic::AtomicBool,
    data_notify: &tokio::sync::Notify,
    timeout: std::time::Duration,
) -> Result<(), ()> {
    tokio::time::timeout(timeout, async {
        loop {
            let notified = data_notify.notified();
            if data_ready.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    })
    .await
    .map_err(|_| ())
}

// ---- Request/Response types ----

/// JSON body for `POST /job/apiv1/file/` — create file download records.
#[derive(Debug, serde::Deserialize)]
pub struct CreateFileDownloadRequest {
    /// Job ID used to resolve cluster and bundle (alternative to explicit `cluster`/`bundle`).
    #[serde(rename = "jobId")]
    pub job_id: Option<u64>,
    /// Single file path to download (alternative to `paths`).
    pub path: Option<String>,
    /// Multiple file paths to download in one request.
    pub paths: Option<Vec<String>>,
    /// Target cluster name when not resolving via `jobId`.
    pub cluster: Option<String>,
    /// Bundle identifier when not resolving via `jobId`.
    pub bundle: Option<String>,
}

/// Query parameters for `GET /job/apiv1/file/` — stream a file download.
#[derive(Debug, serde::Deserialize)]
pub struct FileDownloadQuery {
    /// UUID of the file download record to stream.
    #[serde(rename = "fileId")]
    pub file_id: Option<String>,
    /// When `true` (case-insensitive) or `1`, forces `Content-Disposition: attachment`
    /// instead of inline display; any other value (including `false` or absent) yields inline.
    #[serde(rename = "forceDownload")]
    pub force_download: Option<String>,
}

/// Query parameters for `PUT /job/apiv1/file/upload/` — upload a file to a cluster.
#[derive(Debug, serde::Deserialize)]
pub struct FileUploadQuery {
    /// Job ID used to resolve cluster and bundle (alternative to explicit `cluster`/`bundle`).
    #[serde(rename = "jobId")]
    pub job_id: Option<u64>,
    /// Target cluster name when not resolving via `jobId`.
    pub cluster: Option<String>,
    /// Bundle identifier when not resolving via `jobId`.
    pub bundle: Option<String>,
    /// Destination path on the remote cluster for the uploaded file.
    #[serde(rename = "targetPath")]
    pub target_path: Option<String>,
}

/// JSON body for `PATCH /job/apiv1/file/` — list files on a remote cluster.
#[derive(Debug, serde::Deserialize)]
pub struct FileListRequest {
    /// Job ID used to resolve cluster and bundle (alternative to explicit `cluster`/`bundle`).
    #[serde(rename = "jobId")]
    pub job_id: Option<u64>,
    /// When true, include files in subdirectories recursively.
    pub recursive: bool,
    /// Directory path on the remote cluster to list.
    pub path: String,
    /// Target cluster name when not resolving via `jobId`.
    pub cluster: Option<String>,
    /// Bundle identifier when not resolving via `jobId`.
    pub bundle: Option<String>,
}

// ---- POST /job/apiv1/file/ (Create file download records) ----

/// Create file download records in the database.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - Authorization fails
/// - No path is provided in the request
/// - Cluster or bundle resolution fails
/// - Database operation fails
pub async fn create_file_download(
    auth: AuthResult,
    State(state): State<AppState>,
    // TODO: Content-Type tolerance - remove when client sends proper headers
    LenientJson(body): LenientJson<CreateFileDownloadRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    const MAX_BUNDLE_LEN: usize = 255;

    tracing::debug!("HTTP: Create file download request received");
    tracing::trace!(
        "HTTP: Job ID: {:?}, paths: {:?}, cluster: {:?}",
        body.job_id,
        body.paths,
        body.cluster
    );

    // Application shutdown: reject new download-record creation via the same
    // typed error / status code already returned for offline clusters. No DB
    // insert is attempted.
    if state.cluster_manager.is_application_shutting_down() {
        tracing::info!("HTTP: Rejecting file download - application shutdown in progress");
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }

    let job_id_u32 = job_id_to_u32(body.job_id.unwrap_or(0))?;

    let applications = get_applications(&auth.secret);

    let has_paths = body.paths.is_some();
    let file_paths = if let Some(paths) = body.paths {
        paths
    } else if let Some(path) = body.path {
        vec![path]
    } else {
        tracing::warn!("HTTP: File download rejected - no path provided");
        return Err((StatusCode::BAD_REQUEST, "No path provided".to_string()));
    };

    let file_paths: Vec<String> = file_paths
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .collect();

    if file_paths.is_empty() {
        tracing::debug!("HTTP: Empty file paths list - returning empty response");
        if has_paths {
            return Ok(Json(serde_json::json!({ (FILE_IDS_KEY): [] })));
        }
        return Ok(Json(serde_json::json!({ FILE_ID_KEY: "" })));
    }

    tracing::trace!("HTTP: Resolving cluster and bundle");
    let (s_cluster, s_bundle) = resolve_cluster_bundle(
        &state,
        &auth,
        &applications,
        body.job_id.unwrap_or(0),
        body.cluster.as_deref(),
        body.bundle.as_deref(),
    )
    .await?;
    log_cluster_bundle_resolved(&s_cluster, &s_bundle);

    if s_bundle.len() > MAX_BUNDLE_LEN {
        tracing::warn!(
            "HTTP: File download rejected - bundle too long ({} > {})",
            s_bundle.len(),
            MAX_BUNDLE_LEN
        );
        return Err((StatusCode::BAD_REQUEST, "bundle too long".to_string()));
    }

    let user_id = auth_user_id(&auth);
    tracing::trace!("HTTP: User ID: {}", user_id);

    // Bound the file_download table regardless of download traffic.
    purge_expired_file_downloads(&state.db).await;

    let job_id = i64::from(job_id_u32);

    tracing::debug!("HTTP: Starting database transaction for file download creation");
    let uuids: Vec<String> = state
        .db
        .transaction::<_, _, sea_orm::DbErr>(|txn| {
            let s_cluster = s_cluster.clone();
            let s_bundle = s_bundle.clone();
            let file_paths = file_paths.clone();
            Box::pin(async move {
                let mut uuids = Vec::new();
                for (i, path) in file_paths.iter().enumerate() {
                    let uuid = generate_uuid();
                    tracing::trace!(
                        "HTTP: Creating file download record #{} - path='{}', uuid={}",
                        i + 1,
                        path,
                        uuid
                    );
                    file_download::ActiveModel {
                        user: Set(user_id),
                        job: Set(job_id),
                        cluster: Set(s_cluster.clone()),
                        bundle: Set(s_bundle.clone()),
                        uuid: Set(uuid.clone()),
                        path: Set(path.clone()),
                        timestamp: Set(chrono::Utc::now().naive_utc()),
                        ..Default::default()
                    }
                    .insert(txn)
                    .await?;

                    uuids.push(uuid);
                }
                Ok(uuids)
            })
        })
        .await
        .map_err(|e| {
            tracing::error!("HTTP: Database transaction failed: {}", e);
            db_error(e)
        })?;

    tracing::info!("HTTP: Created {} file download record(s)", uuids.len());
    if has_paths {
        Ok(Json(serde_json::json!({ (FILE_IDS_KEY): uuids })))
    } else {
        Ok(Json(serde_json::json!({ FILE_ID_KEY: uuids[0] })))
    }
}

// ---- GET /job/apiv1/file/ (Stream file download) ----

// ---------------------------------------------------------------------------
// HTTP cleanup guards for the file-download response generator.
//
// Both guards hold a clone of the same [`DownloadCleanupTrigger`] and share
// the session's transition lock, so the first notification wins and all later
// calls (whether from another guard, the stream, or the manager worker) are
// idempotent no-ops.
//
// Neither guard may `await` or `spawn`. They are safe to use inside the HTTP
// response generator and inside response-body `Drop` because they only invoke
// a synchronous atomic transition followed by one non-blocking send into the
// pre-registered cleanup channel.
// ---------------------------------------------------------------------------

/// RAII guard covering the interval from dedicated session creation until the
/// response body has been constructed successfully. On `Drop`, fires the
/// configured typed reason unless the guard was disarmed by `trigger()`.
pub struct PreResponseGuard {
    trigger: Option<DownloadCleanupTrigger>,
    reason: DownloadShutdownReason,
}

impl PreResponseGuard {
    /// Arm a new pre-response guard with the given typed fallback reason.
    pub fn new(trigger: DownloadCleanupTrigger, reason: DownloadShutdownReason) -> Self {
        Self {
            trigger: Some(trigger),
            reason,
        }
    }

    /// Fire the typed reason immediately and disarm the guard. Subsequent
    /// `Drop` becomes a no-op. Returns `true` when this call won the trigger.
    pub fn trigger(mut self, reason: DownloadShutdownReason) -> bool {
        if let Some(trigger) = self.trigger.take() {
            trigger.trigger(reason)
        } else {
            false
        }
    }

    /// Clone the held trigger without consuming or disarming the guard.
    ///
    /// This lets the stream share the same session trigger without a second
    /// manager lookup, which could race with concurrent cleanup.
    pub fn trigger_clone(&self) -> Option<DownloadCleanupTrigger> {
        self.trigger.clone()
    }

    /// Consume the guard and return its trigger without firing the fallback
    /// response error. Call this only after the HTTP response body has been
    /// constructed successfully and another owner has taken responsibility
    /// for terminal cleanup.
    pub fn into_trigger(mut self) -> Option<DownloadCleanupTrigger> {
        self.trigger.take()
    }
}

impl Drop for PreResponseGuard {
    fn drop(&mut self) {
        if let Some(trigger) = self.trigger.take() {
            let _ = trigger.trigger(self.reason);
        }
    }
}

/// RAII guard covering the HTTP response body lifetime.
///
/// Holds a clone of the session trigger and is moved into the download stream.
/// On `Drop` it fires the configured typed reason unless the stream already
/// fired a terminal reason (the trigger transition is idempotent, so a normal
/// completion, error, or timeout makes this a no-op). This covers a body that
/// is dropped before the first poll as well as a client disconnect mid-stream,
/// both of which would otherwise leave the dedicated session and WebSocket
/// alive and buffering chunks.
pub struct DownloadBodyGuard {
    trigger: Option<DownloadCleanupTrigger>,
    reason: DownloadShutdownReason,
}

impl DownloadBodyGuard {
    /// Arm a new body guard with the given typed fallback reason.
    pub fn new(trigger: DownloadCleanupTrigger, reason: DownloadShutdownReason) -> Self {
        Self {
            trigger: Some(trigger),
            reason,
        }
    }
}

impl Drop for DownloadBodyGuard {
    fn drop(&mut self) {
        if let Some(trigger) = self.trigger.take() {
            let _ = trigger.trigger(self.reason);
        }
    }
}

/// Delete expired `file_download` rows using the configured expiry window.
///
/// Bounds the `file_download` table on both the create and download paths so
/// records do not accumulate when downloads are infrequent. Failures are logged
/// and ignored so cleanup never breaks the request path.
async fn purge_expired_file_downloads(db: &sea_orm::DatabaseConnection) {
    let expiry_secs = (*settings::FILE_DOWNLOAD_EXPIRY_TIME).cast_signed();
    let expiry_dt = chrono::Utc::now().naive_utc()
        - chrono::Duration::try_seconds(expiry_secs).unwrap_or_default();
    tracing::trace!("HTTP: Expiring old download records (before {})", expiry_dt);
    if let Err(e) = file_download::Entity::delete_many()
        .filter(file_download::Column::Timestamp.lte(expiry_dt))
        .exec(db)
        .await
    {
        tracing::warn!("HTTP: Failed to purge expired file download records: {}", e);
    }
}

/// Stream a file download from a remote cluster.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - File ID parameter is missing
/// - File download record is not found
/// - Cluster is offline or unavailable
/// - File transmission fails
/// - Response header construction fails
pub async fn download_file(
    State(state): State<AppState>,
    Query(params): Query<FileDownloadQuery>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let original_uuid = params.file_id.filter(|s| !s.is_empty()).ok_or_else(|| {
        tracing::debug!("HTTP: File download rejected - missing fileId parameter");
        (StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string())
    })?;

    // Application shutdown: reject new dedicated admission via the same
    // typed error / status code already returned for offline clusters. No
    // session is created and no transport owner is published. Checked
    // before any DB work so no expiry write or download-record read is
    // performed during shutdown.
    if state.cluster_manager.is_application_shutting_down() {
        tracing::info!(
            "HTTP: Rejecting download (cluster='{}') - application shutdown in progress",
            original_uuid
        );
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }

    tracing::debug!("HTTP: File download request for UUID: {}", original_uuid);
    let force_download = params
        .force_download
        .as_deref()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);
    tracing::trace!("HTTP: Force download flag: {}", force_download);

    // Expire old download records
    purge_expired_file_downloads(&state.db).await;

    // Fetch the download record
    tracing::trace!("HTTP: Fetching download record for UUID: {}", original_uuid);
    let dl = file_download::Entity::find()
        .filter(file_download::Column::Uuid.eq(&original_uuid))
        .one(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("HTTP: Database fetch failed: {}", e);
            db_error(e)
        })?
        .ok_or_else(|| {
            tracing::debug!(
                "HTTP: Download record not found for UUID: {}",
                original_uuid
            );
            (StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string())
        })?;

    let s_cluster = dl.cluster;
    let s_bundle = dl.bundle;
    let s_file_path = dl.path.clone();
    let job_id = dl.job.cast_unsigned();
    tracing::debug!(
        "HTTP: Download record found - cluster='{}', bundle='{}', path='{}', job_id={}",
        s_cluster,
        s_bundle,
        s_file_path,
        job_id
    );

    let cluster = get_online_cluster(&state, &s_cluster)?;

    let uuid = generate_uuid();
    tracing::trace!("HTTP: Generated download session UUID: {}", uuid);

    let fd_cluster = state
        .cluster_manager
        .create_file_download(&cluster, &uuid)
        .await;
    tracing::debug!("HTTP: File download session created");

    // After this point, every terminal path must trigger the session's
    // cleanup primitive. The pre-response guard covers the interval from
    // session creation until the response body has been constructed; the
    // response-body guard covers the body lifetime. The optional `None` case
    // keeps the legacy mock-only test path working without a session.
    let mut pre_response_guard: Option<PreResponseGuard> = state
        .cluster_manager
        .get_file_download_cleanup_trigger(&uuid)
        .map(|trigger| PreResponseGuard::new(trigger, DownloadShutdownReason::ResponseError));

    // Validate the job ID before sending the DOWNLOAD_FILE message.
    let job_id_u32 = match job_id_to_u32(job_id) {
        Ok(value) => value,
        Err((_, msg)) => {
            fire_guard(
                &mut pre_response_guard,
                DownloadShutdownReason::ResponseError,
            );
            return Err((StatusCode::BAD_REQUEST, msg));
        }
    };

    tracing::trace!("HTTP: Sending DOWNLOAD_FILE message to cluster");
    let mut msg = Message::new(DOWNLOAD_FILE, Priority::Highest, &uuid);
    msg.push_uint(job_id_u32);
    msg.push_string(&uuid);
    msg.push_string(&s_bundle);
    msg.push_string(&s_file_path);
    cluster.send_message(msg).await;
    tracing::trace!("HTTP: DOWNLOAD_FILE message sent");

    let fd_state = match state.cluster_manager.get_file_download(&uuid) {
        Some(state) => state,
        None => {
            fire_guard(
                &mut pre_response_guard,
                DownloadShutdownReason::ResponseError,
            );
            return Err((
                StatusCode::BAD_REQUEST,
                "File download session not found".to_string(),
            ));
        }
    };

    let timeout = std::time::Duration::from_secs(client_timeout_secs(&state));
    let ready = wait_until_data_ready(&fd_state.data_ready, &fd_state.data_notify, timeout).await;

    if ready.is_err() {
        tracing::warn!(
            "HTTP: Download timed out waiting for cluster '{}' to respond (uuid={})",
            s_cluster,
            uuid
        );
        fd_state.error.store(true, Ordering::Release);
        *fd_state.error_details.lock().await = ERR_CLUSTER_TIMEOUT.to_string();
    }

    if fd_state.error.load(Ordering::Acquire) {
        let details = fd_state.error_details.lock().await.clone();
        fire_guard(&mut pre_response_guard, DownloadShutdownReason::FileError);
        return Err((StatusCode::BAD_REQUEST, details));
    }

    if !fd_state.received_data.load(Ordering::Acquire) {
        fire_guard(
            &mut pre_response_guard,
            DownloadShutdownReason::ClusterOffline,
        );
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }

    let file_size = fd_state.file_size.load(Ordering::Acquire);

    let filename = std::path::Path::new(&s_file_path).file_name().map_or_else(
        || "download".to_string(),
        |n| {
            n.to_string_lossy()
                .chars()
                .map(|c| {
                    if c == '"' || c == '\\' || c.is_control() || (c as u32) > 0x7F {
                        '_'
                    } else {
                        c
                    }
                })
                .collect()
        },
    );

    let content_disposition = if force_download {
        format!("attachment; filename=\"{filename}\"")
    } else {
        format!("inline; filename=\"{filename}\"")
    };

    let fd_state_stream = Arc::clone(&fd_state);
    let min_buffer = *settings::MIN_FILE_BUFFER_SIZE;
    let uuid_for_resume = uuid.clone();
    let chunk_timeout_secs = client_timeout_secs(&state);

    // For zero-length files there is nothing to stream, but the lifecycle must
    // still observe `Complete` exactly once. Fire the trigger before the body
    // is constructed so that any later body-drop guard call is a no-op.
    if file_size == 0
        && let Some(guard) = pre_response_guard.take()
    {
        let _ = guard.trigger(DownloadShutdownReason::Complete);
    }

    // The stream owns a clone of the trigger so it can fire typed terminal
    // reasons. The body guard below owns another clone and is moved into the
    // stream, so dropping the response body before a terminal reason fires
    // `HttpCancelled`. All clones share the same session transition, so the
    // first notification wins and later calls are idempotent no-ops. The
    // clone is taken from the guard itself, avoiding a manager re-lookup that
    // could race with concurrent cleanup.
    let stream_trigger = pre_response_guard
        .as_ref()
        .and_then(PreResponseGuard::trigger_clone);
    let body_guard = stream_trigger
        .clone()
        .map(|trigger| DownloadBodyGuard::new(trigger, DownloadShutdownReason::HttpCancelled));

    let stream = async_stream::stream! {
        // Own the guard for the body lifetime. Dropping the stream (client
        // disconnect) drops the guard, which fires `HttpCancelled` unless a
        // terminal reason already won.
        let _body_guard = body_guard;
        let mut receiver = fd_state_stream.chunk_receiver.lock().await;
        let mut sent: u64 = 0;

        while sent < file_size && !fd_state_stream.error.load(Ordering::Acquire) {
            let notified = fd_state_stream.data_notify.notified();
            // Register interest before re-checking so an error recorded between
            // the loop condition and the await cannot be missed.
            if fd_state_stream.error.load(Ordering::Acquire) {
                break;
            }

            tokio::select! {
                biased;
                // `record_transfer_error` fires this notification; waking on it
                // lets a mid-stream cluster error end the body without waiting
                // for the chunk timeout.
                () = notified => {}
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(chunk_timeout_secs),
                    receiver.recv()
                ) => {
                    match result {
                        Ok(Some(mut chunk)) => {
                            // Slice the final chunk so the response never exceeds the
                            // declared file size. If the chunk overshoots, truncate
                            // before yielding.
                            if sent + (chunk.len() as u64) > file_size {
                                let remaining = (file_size - sent) as usize;
                                chunk.truncate(remaining);
                                sent += chunk.len() as u64;
                                fd_state_stream.sent_bytes.store(sent, Ordering::Release);
                                fire_stream_trigger(
                                    &stream_trigger,
                                    DownloadShutdownReason::Complete,
                                );
                                yield Ok::<_, std::io::Error>(bytes::Bytes::from(chunk));
                                break;
                            }

                            sent += chunk.len() as u64;
                            fd_state_stream.sent_bytes.store(sent, Ordering::Release);

                            // Backpressure: when buffer drains below MIN_FILE_BUFFER_SIZE, send RESUME
                            // to the cluster so it resumes sending chunks. Synchronized via
                            // compare_exchange to prevent races with the WS-side PAUSE logic.
                            let received_bytes =
                                fd_state_stream.received_bytes.load(Ordering::Acquire);
                            if fd_state_stream.client_paused.load(Ordering::Acquire)
                                && received_bytes.saturating_sub(sent) < min_buffer
                                && fd_state_stream
                                    .client_paused
                                    .compare_exchange(
                                        true,
                                        false,
                                        Ordering::AcqRel,
                                        Ordering::Relaxed,
                                    )
                                    .is_ok()
                            {
                                let resume_msg = Message::new(
                                    RESUME_FILE_CHUNK_STREAM,
                                    Priority::Highest,
                                    &uuid_for_resume,
                                );
                                fd_cluster.send_message(resume_msg).await;
                            }

                            if sent == file_size {
                                fire_stream_trigger(
                                    &stream_trigger,
                                    DownloadShutdownReason::Complete,
                                );
                            }

                            yield Ok::<_, std::io::Error>(bytes::Bytes::from(chunk));
                        }
                        Ok(None) => {
                            if sent == file_size {
                                fire_stream_trigger(
                                    &stream_trigger,
                                    DownloadShutdownReason::Complete,
                                );
                            } else {
                                fire_stream_trigger(
                                    &stream_trigger,
                                    DownloadShutdownReason::ChunkTimeout,
                                );
                            }
                            break;
                        }
                        Err(_) => {
                            fire_stream_trigger(
                                &stream_trigger,
                                DownloadShutdownReason::ChunkTimeout,
                            );
                            yield Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                ERR_CLUSTER_TIMEOUT,
                            ));
                            break;
                        }
                    }
                }
            }
        }

        // If the loop exited early because the cluster flagged an error
        // (sent < file_size) without firing a terminal reason, close the
        // dedicated session so the file_download_map entry and FileDownload
        // WebSocket are cleaned up. Idempotent: a no-op if a reason was
        // already fired above.
        if sent < file_size {
            fire_stream_trigger(&stream_trigger, DownloadShutdownReason::FileError);
        }
    };

    let body = Body::from_stream(stream);

    // The pre-response guard only covers failures before the HTTP response is
    // successfully constructed. Once streaming owns the trigger, consume the
    // guard without firing its ResponseError fallback; otherwise the guard is
    // dropped at the end of this block and closes the dedicated WebSocket
    // before the client can send the file chunks.
    let body_for_response = match pre_response_guard.take() {
        Some(guard) => {
            let _streaming_owner = guard.into_trigger();
            body
        }
        None => body,
    };

    let response = axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", file_size.to_string())
        .header("Content-Disposition", content_disposition)
        .body(body_for_response)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response error: {e}"),
            )
        })?;

    Ok(response)
}

/// Fire the pre-response cleanup guard for a terminal download path, if one is
/// still armed. Taking the guard disarms its `Drop` impl, so the typed reason
/// is delivered exactly once.
fn fire_guard(guard: &mut Option<PreResponseGuard>, reason: DownloadShutdownReason) {
    if let Some(guard) = guard.take() {
        let _ = guard.trigger(reason);
    }
}

/// Fire the stream's cleanup trigger for a terminal reason, if one is still
/// armed. All clones share the same session transition, so the first
/// notification wins and later calls are idempotent no-ops.
fn fire_stream_trigger(
    stream_trigger: &Option<DownloadCleanupTrigger>,
    reason: DownloadShutdownReason,
) {
    if let Some(trigger) = stream_trigger.as_ref() {
        let _ = trigger.trigger(reason);
    }
}

// ---- PUT /job/apiv1/file/upload/ (Stream file upload) ----

/// Return an error if the upload session has been flagged as failed by the remote cluster.
///
/// # Errors
///
/// Returns a `BAD_REQUEST` error with the remote error details when the session is in an error state.
async fn check_upload_error(fu_state: &FileUploadState) -> Result<(), (StatusCode, String)> {
    if fu_state.error.load(Ordering::Acquire) {
        let details = fu_state.error_details.lock().await.clone();
        return Err((StatusCode::BAD_REQUEST, details));
    }
    Ok(())
}

/// RAII guard that removes a dedicated upload session from `file_upload_map`
/// when dropped.
///
/// The upload handler registers a session and only removes it on explicit
/// success/error paths. If the handler future is dropped mid-await (for
/// example, a client disconnect), those paths never run and the map entry plus
/// the dedicated cluster's background tasks leak. `remove_file_upload` is
/// synchronous and idempotent, so keeping the guard armed on every path is
/// safe: the explicit removals become no-ops when the guard later runs.
struct FileUploadSessionGuard {
    cluster_manager: Arc<dyn ClusterManagerTrait>,
    uuid: String,
}

impl FileUploadSessionGuard {
    fn new(cluster_manager: Arc<dyn ClusterManagerTrait>, uuid: String) -> Self {
        Self {
            cluster_manager,
            uuid,
        }
    }
}

impl Drop for FileUploadSessionGuard {
    fn drop(&mut self) {
        self.cluster_manager.remove_file_upload(&self.uuid);
    }
}

/// Handle a file upload to a remote cluster.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - Target path parameter is missing
/// - Content-Length header is missing or invalid
/// - Authorization fails
/// - Cluster or bundle resolution fails
/// - Cluster is offline
/// - File upload session cannot be created
/// - Upload timeout occurs
/// - Chunk reception fails
pub async fn upload_file(
    auth: AuthResult,
    State(state): State<AppState>,
    Query(params): Query<FileUploadQuery>,
    request: axum::extract::Request,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    tracing::debug!("HTTP: File upload request received");

    // Application shutdown: reject new upload sessions via the same typed
    // error / status code already returned for offline clusters. No job
    // lookup is performed and no session is created, so no orphaned
    // file_upload_map entry is left behind.
    if state.cluster_manager.is_application_shutting_down() {
        tracing::info!("HTTP: Rejecting upload - application shutdown in progress");
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }

    let target_path = params.target_path.ok_or_else(|| {
        tracing::warn!("HTTP: File upload rejected - missing targetPath parameter");
        (
            StatusCode::BAD_REQUEST,
            "targetPath parameter is required".to_string(),
        )
    })?;
    tracing::trace!("HTTP: Target path: {}", target_path);

    let content_length: u64 = request
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| {
            tracing::warn!("HTTP: File upload rejected - missing Content-Length header");
            (
                StatusCode::BAD_REQUEST,
                "Content-Length header is required".to_string(),
            )
        })?;
    tracing::trace!("HTTP: Content-Length: {} bytes", content_length);

    let job_id_u32 = job_id_to_u32(params.job_id.unwrap_or(0))?;

    let applications = get_applications(&auth.secret);

    tracing::trace!("HTTP: Resolving cluster and bundle for upload");
    let (s_cluster, s_bundle) = resolve_cluster_bundle(
        &state,
        &auth,
        &applications,
        params.job_id.unwrap_or(0),
        params.cluster.as_deref(),
        params.bundle.as_deref(),
    )
    .await?;
    log_cluster_bundle_resolved(&s_cluster, &s_bundle);

    let cluster = get_online_cluster(&state, &s_cluster)?;

    let uuid = generate_uuid();
    tracing::trace!("HTTP: Generated upload session UUID: {}", uuid);

    tracing::debug!("HTTP: Creating file upload session");
    let upload_cluster = state
        .cluster_manager
        .create_file_upload(&cluster, &uuid)
        .await;

    // Cancellation-safe cleanup: if this future is dropped before an explicit
    // removal runs, the guard still removes the `file_upload_map` entry and
    // stops the dedicated cluster's tasks.
    let _upload_session_guard =
        FileUploadSessionGuard::new(Arc::clone(&state.cluster_manager), uuid.clone());

    tracing::trace!("HTTP: Sending UPLOAD_FILE message to cluster");
    let mut msg = Message::new(UPLOAD_FILE, Priority::Highest, &uuid);
    msg.push_uint(job_id_u32);
    msg.push_string(&s_bundle);
    msg.push_string(&target_path);
    msg.push_ulong(content_length);
    cluster.send_message(msg).await;

    let fu_state = state.cluster_manager.get_file_upload(&uuid).ok_or((
        StatusCode::BAD_REQUEST,
        "File upload session not found".to_string(),
    ))?;

    let timeout = std::time::Duration::from_secs(client_timeout_secs(&state));
    let ready = wait_until_data_ready(&fu_state.data_ready, &fu_state.data_notify, timeout).await;

    if ready.is_err() {
        tracing::warn!(
            "HTTP: Upload timed out waiting for cluster '{}' to respond (uuid={})",
            s_cluster,
            uuid
        );
        fu_state.error.store(true, Ordering::Release);
        *fu_state.error_details.lock().await = ERR_CLUSTER_TIMEOUT.to_string();
        // Teardown (map removal + session close) is performed by the
        // `check_upload_error` guard immediately below, which is guaranteed to
        // observe the error recorded here. Closing the session here as well
        // would call `close()` twice on the same dedicated upload session.
    }

    if let Err(e) = check_upload_error(&fu_state).await {
        state.cluster_manager.remove_file_upload(&uuid);
        // Tear down the dedicated upload session so the file_upload_map
        // entry is removed and the remote cluster is not left waiting,
        // mirroring the body-length mismatch cleanup.
        upload_cluster.close(false).await;
        return Err(e);
    }

    let chunk_size = (*settings::FILE_CHUNK_SIZE).max(1) as usize;
    let mut total_read: u64 = 0;
    let mut buffer: Vec<u8> = Vec::with_capacity(chunk_size);
    let mut stream = request.into_body().into_data_stream();

    while let Some(frame) = stream.next().await {
        let frame = match frame {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(
                    "HTTP: File upload rejected - failed to read request body (uuid={})",
                    uuid
                );
                state.cluster_manager.remove_file_upload(&uuid);
                // Tear down the dedicated upload session so the remote cluster
                // is not left waiting for FILE_UPLOAD_CHUNK messages,
                // mirroring the body-length mismatch cleanup.
                upload_cluster.close(false).await;
                return Err(failed_to_read_body_msg(e));
            }
        };

        // Reject a body longer than the declared Content-Length as soon as the
        // excess is observed, without buffering the whole body.
        if (frame.len() as u64) > content_length.saturating_sub(total_read) {
            tracing::warn!(
                "HTTP: File upload rejected - body length exceeds Content-Length {}",
                content_length
            );
            state.cluster_manager.remove_file_upload(&uuid);
            upload_cluster.close(false).await;
            return Err((
                StatusCode::BAD_REQUEST,
                "Request body length does not match Content-Length header".to_string(),
            ));
        }

        buffer.extend_from_slice(&frame);
        total_read += frame.len() as u64;

        // Send each full chunk as soon as it is available so memory stays
        // bounded by FILE_CHUNK_SIZE rather than the full body length.
        while buffer.len() >= chunk_size {
            if !upload_cluster.wait_for_queue_drain(false).await {
                upload_cluster.close(false).await;
                state.cluster_manager.remove_file_upload(&uuid);
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Timeout waiting for queue to drain during upload".to_string(),
                ));
            }

            if let Err(e) = check_upload_error(&fu_state).await {
                state.cluster_manager.remove_file_upload(&uuid);
                // Tear down the dedicated upload session so the file_upload_map
                // entry is removed and the remote cluster is not left waiting,
                // mirroring the body-length mismatch cleanup.
                upload_cluster.close(false).await;
                return Err(e);
            }

            let mut chunk_msg = Message::new(FILE_UPLOAD_CHUNK, Priority::Lowest, &uuid);
            chunk_msg.push_bytes(&buffer[..chunk_size]);
            upload_cluster.send_message(chunk_msg).await;
            buffer.drain(..chunk_size);
        }
    }

    if total_read != content_length {
        tracing::warn!(
            "HTTP: File upload rejected - body length {} does not match Content-Length {}",
            total_read,
            content_length
        );
        state.cluster_manager.remove_file_upload(&uuid);
        // Tear down the dedicated upload session so the remote cluster is not
        // left waiting for FILE_UPLOAD_CHUNK messages, mirroring the download
        // path's cleanup.
        upload_cluster.close(false).await;
        return Err((
            StatusCode::BAD_REQUEST,
            "Request body length does not match Content-Length header".to_string(),
        ));
    }

    if !buffer.is_empty() {
        if !upload_cluster.wait_for_queue_drain(false).await {
            upload_cluster.close(false).await;
            state.cluster_manager.remove_file_upload(&uuid);
            return Err((
                StatusCode::BAD_REQUEST,
                "Timeout waiting for queue to drain during upload".to_string(),
            ));
        }

        if let Err(e) = check_upload_error(&fu_state).await {
            state.cluster_manager.remove_file_upload(&uuid);
            upload_cluster.close(false).await;
            return Err(e);
        }

        let mut chunk_msg = Message::new(FILE_UPLOAD_CHUNK, Priority::Lowest, &uuid);
        chunk_msg.push_bytes(&buffer);
        upload_cluster.send_message(chunk_msg).await;
    }

    if !upload_cluster.wait_for_queue_drain(true).await {
        upload_cluster.close(false).await;
        state.cluster_manager.remove_file_upload(&uuid);
        return Err((
            StatusCode::BAD_REQUEST,
            "Timeout waiting for queue to empty before sending completion".to_string(),
        ));
    }

    if let Err(e) = check_upload_error(&fu_state).await {
        state.cluster_manager.remove_file_upload(&uuid);
        // Tear down the dedicated upload session so the file_upload_map
        // entry is removed and the remote cluster is not left waiting,
        // mirroring the body-length mismatch cleanup.
        upload_cluster.close(false).await;
        return Err(e);
    }

    let complete_msg = Message::new(FILE_UPLOAD_COMPLETE, Priority::Highest, &uuid);
    upload_cluster.send_message(complete_msg).await;

    let confirm = tokio::time::timeout(timeout, async {
        loop {
            let notified = fu_state.data_notify.notified();
            if fu_state.complete.load(Ordering::Acquire) || fu_state.error.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    })
    .await;

    if confirm.is_err() {
        upload_cluster.close(false).await;
        state.cluster_manager.remove_file_upload(&uuid);
        return Err((
            StatusCode::BAD_REQUEST,
            "Upload completion confirmation timeout".to_string(),
        ));
    }

    if let Err(e) = check_upload_error(&fu_state).await {
        state.cluster_manager.remove_file_upload(&uuid);
        // Tear down the dedicated upload session so the file_upload_map
        // entry is removed and the remote cluster is not left waiting,
        // mirroring the body-length mismatch cleanup.
        upload_cluster.close(false).await;
        return Err(e);
    }

    // The transfer is complete: drop the session map entry so repeated
    // uploads over a long-lived FileUpload connection do not grow the map
    // unboundedly. The dedicated cluster remains owned by the WebSocket
    // connection and is cleaned up when that connection closes.
    state.cluster_manager.remove_file_upload(&uuid);

    Ok(Json(serde_json::json!({
        UPLOAD_ID_KEY: uuid,
        "status": "completed",
    })))
}

// ---- PATCH /job/apiv1/file/ (List files) ----

/// List files on a remote cluster.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - Authorization fails
/// - Cluster or bundle resolution fails
/// - Cluster is offline
/// - File list request times out
/// - Database operations fail
pub async fn list_files(
    auth: AuthResult,
    State(state): State<AppState>,
    // TODO: Content-Type tolerance - remove when client sends proper headers
    LenientJson(body): LenientJson<FileListRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Application shutdown: reject new file-list sessions via the same typed
    // error / status code already returned for offline clusters. No session is
    // created and no FILE_LIST message is sent to the cluster.
    if state.cluster_manager.is_application_shutting_down() {
        tracing::info!(
            "HTTP: Rejecting file list (cluster='{:?}') - application shutdown in progress",
            body.cluster
        );
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }

    let applications = get_applications(&auth.secret);
    let job_id = body.job_id.unwrap_or(0);
    job_id_to_u32(job_id)?;

    let (s_cluster, s_bundle) = resolve_cluster_bundle(
        &state,
        &auth,
        &applications,
        job_id,
        body.cluster.as_deref(),
        body.bundle.as_deref(),
    )
    .await?;

    // Check if job is complete (enables caching)
    let job_complete = if job_id != 0 {
        job_history::Entity::find()
            .filter(job_history::Column::JobId.eq(job_id.cast_signed()))
            .filter(job_history::Column::What.eq(JOB_COMPLETION_SOURCE))
            .one(&state.db)
            .await
            .map_err(db_error)?
            .is_some()
    } else {
        false
    };

    // Cache hit?
    if job_complete {
        let cached = file_list_cache::Entity::find()
            .filter(file_list_cache::Column::JobId.eq(job_id.cast_signed()))
            .all(&state.db)
            .await
            .map_err(db_error)?;

        if !cached.is_empty() {
            let files: Vec<FileInfo> = cached
                .iter()
                .map(|c| FileInfo {
                    file_name: c.path.clone(),
                    file_size: c.file_size.cast_unsigned(),
                    permissions: c.permissions.cast_unsigned(),
                    is_directory: c.is_dir,
                })
                .collect();

            let filtered = filter_files(&files, &body.path, body.recursive);
            return Ok(Json(serde_json::json!({ FILES_KEY: filtered })));
        }
    }

    let cluster = get_online_cluster(&state, &s_cluster)?;

    // Request file list from cluster via WebSocket
    let (files, truncated) = request_file_list(
        &state,
        cluster.as_ref(),
        &s_bundle,
        job_id,
        &body.path,
        body.recursive,
    )
    .await?;

    let filtered = filter_files(&files, &body.path, body.recursive);

    // Cache if job is complete and this was a root recursive listing. A
    // truncated response is only a partial listing, so it must not replace the
    // existing cache rows.
    if job_complete && body.path.is_empty() && body.recursive && !truncated {
        cache_file_list(&state, job_id, &files).await;
    } else if job_complete {
        // Background: cache the full root recursive listing for this job
        let state_clone = state.clone();
        let cluster_clone = Arc::clone(&cluster);
        let bundle_clone = s_bundle.clone();
        tokio::spawn(async move {
            let _ = spawn_background_cache(state_clone, cluster_clone, bundle_clone, job_id).await;
        });
    }

    Ok(Json(serde_json::json!({ FILES_KEY: filtered })))
}

/// Replace the cached file list for a job with the given entries.
///
/// Deletes any existing rows for `job_id`, then inserts one row per file.
async fn cache_file_list(state: &AppState, job_id: u64, files: &[FileInfo]) {
    crate::db::file_list_cache::replace_file_list(&state.db, job_id.cast_signed(), files).await;
}

/// Fetch a cluster by name and verify it is online.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - The cluster is not found
/// - The cluster is offline
fn get_online_cluster(
    state: &AppState,
    cluster_name: &str,
) -> Result<Arc<dyn crate::cluster::traits::ClusterTrait>, (StatusCode, String)> {
    tracing::trace!("HTTP: Fetching cluster '{}'", cluster_name);
    let cluster = state
        .cluster_manager
        .get_cluster_by_name(cluster_name)
        .ok_or_else(|| {
            tracing::warn!("HTTP: Cluster '{}' not found", cluster_name);
            (StatusCode::BAD_REQUEST, INVALID_CLUSTER_MSG.to_string())
        })?;

    if !cluster.is_online() {
        tracing::warn!("HTTP: Cluster '{}' is offline", cluster_name);
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            REMOTE_CLUSTER_OFFLINE_MSG.to_string(),
        ));
    }
    tracing::debug!("HTTP: Cluster '{}' is online", cluster_name);
    Ok(cluster)
}

/// Request a file list from a cluster over WebSocket and wait for the result.
///
/// Registers a fresh [`FileListState`] session, sends the `FILE_LIST` message,
/// waits until the cluster responds (or the client timeout elapses), and
/// removes the session from the map on every terminal path.
///
/// # Errors
///
/// Returns an HTTP error if the job ID exceeds the supported range or the
/// cluster fails to respond before the client timeout.
async fn request_file_list(
    state: &AppState,
    cluster: &dyn crate::cluster::traits::ClusterTrait,
    bundle: &str,
    job_id: u64,
    path: &str,
    recursive: bool,
) -> Result<(Vec<FileInfo>, bool), (StatusCode, String)> {
    let uuid = generate_uuid();
    let job_id_u32 = job_id_to_u32(job_id)?;
    let fl_state = Arc::new(tokio::sync::Mutex::new(FileListState::new()));
    state
        .file_list_map
        .insert(uuid.clone(), Arc::clone(&fl_state));

    let mut msg = Message::new(FILE_LIST, Priority::Highest, &uuid);
    msg.push_uint(job_id_u32);
    msg.push_string(&uuid);
    msg.push_string(bundle);
    msg.push_string(path);
    msg.push_bool(recursive);
    cluster.send_message(msg).await;

    let timeout = std::time::Duration::from_secs(client_timeout_secs(state));
    let wait_result = FileListState::wait_until_data_ready(&fl_state, timeout).await;

    if wait_result.is_err() {
        tracing::warn!(
            "HTTP: File list request timed out waiting for cluster to respond (bundle='{}', uuid={})",
            bundle,
            uuid
        );
        let mut locked = fl_state.lock().await;
        locked.error = true;
        locked.error_details = ERR_CLUSTER_TIMEOUT.to_string();
    }

    let locked = fl_state.lock().await;
    if locked.error {
        let details = locked.error_details.clone();
        drop(locked);
        state.file_list_map.remove(&uuid);
        return Err((StatusCode::BAD_REQUEST, details));
    }

    let files = locked.files.clone();
    let truncated = locked.truncated;
    drop(locked);

    state.file_list_map.remove(&uuid);
    Ok((files, truncated))
}

/// Spawn a background file-list request to populate the cache for a completed job.
///
/// # Errors
///
/// Returns an error string if the cluster is offline.
pub async fn spawn_background_cache(
    state: AppState,
    cluster: Arc<dyn crate::cluster::traits::ClusterTrait>,
    bundle: String,
    job_id: u64,
) -> Result<(), String> {
    if !cluster.is_online() {
        return Err("Cluster offline".to_string());
    }

    // Cache-on-success: any request failure is silently ignored so existing
    // cached entries are preserved. A truncated response is only a partial
    // listing and must not replace the existing cache rows.
    let Ok((files, truncated)) =
        request_file_list(&state, cluster.as_ref(), &bundle, job_id, "", true).await
    else {
        return Ok(());
    };

    if !truncated {
        cache_file_list(&state, job_id, &files).await;
    }
    Ok(())
}

/// Resolve cluster and bundle from a job ID, or from explicit cluster+bundle params.
async fn resolve_cluster_bundle(
    state: &AppState,
    auth: &AuthResult,
    applications: &[String],
    job_id: u64,
    cluster_param: Option<&str>,
    bundle_param: Option<&str>,
) -> Result<(String, String), (StatusCode, String)> {
    if job_id != 0 {
        resolve_cluster_bundle_for_file_list(state, auth, applications, job_id).await
    } else {
        let cluster = cluster_param
            .filter(|s| !s.is_empty())
            .ok_or((StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string()))?;
        let bundle = bundle_param
            .filter(|s| !s.is_empty())
            .ok_or((StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string()))?;

        if !auth.secret.clusters.iter().any(|c| c == cluster) {
            return Err((StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string()));
        }

        // Verify the cluster actually exists
        state
            .cluster_manager
            .get_cluster_by_name(cluster)
            .ok_or((StatusCode::BAD_REQUEST, BAD_REQUEST_MSG.to_string()))?;

        Ok((cluster.to_string(), bundle.to_string()))
    }
}

/// Look up cluster and bundle from a job record, verifying application access.
///
/// # Errors
///
/// Returns an HTTP error if:
/// - Database query fails
/// - Job is not found or inaccessible to the application
pub async fn resolve_cluster_bundle_for_file_list(
    state: &AppState,
    auth: &AuthResult,
    applications: &[String],
    job_id: u64,
) -> Result<(String, String), (StatusCode, String)> {
    job_id_to_u32(job_id)?;
    let j = job::Entity::find_by_id(job_id.cast_signed())
        .filter(job::Column::Application.is_in(applications.to_vec()))
        .one(&state.db)
        .await
        .map_err(db_error)?
        .ok_or((
            StatusCode::BAD_REQUEST,
            format!(
                "Unable to find job with ID {job_id} for application {}",
                auth.secret.name
            ),
        ))?;

    if !auth.secret.clusters.contains(&j.cluster) {
        return Err((
            StatusCode::BAD_REQUEST,
            app_no_cluster_access_msg(&auth.secret.name, &j.cluster),
        ));
    }

    Ok((j.cluster, j.bundle))
}

/// Resolve the client timeout in seconds, falling back to the configured default.
fn client_timeout_secs(state: &AppState) -> u64 {
    state
        .client_timeout_seconds
        .unwrap_or(*settings::CLIENT_TIMEOUT_SECONDS)
}

/// Logs that a cluster and bundle were resolved for an HTTP file request.
fn log_cluster_bundle_resolved(cluster: &str, bundle: &str) {
    tracing::debug!("HTTP: Resolved cluster='{}', bundle='{}'", cluster, bundle);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::file_download::{
        DownloadCleanupRequest, DownloadSession, DownloadSessionState, FileDownloadState,
    };

    fn make_session() -> (
        Arc<DownloadSession>,
        DownloadCleanupTrigger,
        tokio::sync::mpsc::UnboundedReceiver<DownloadCleanupRequest>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let session = DownloadSession::new(
            "test-download".to_string(),
            Arc::new(FileDownloadState::new()),
            tx,
        );
        let trigger = session.cleanup_trigger();
        (session, trigger, rx)
    }

    fn closing_state(reason: DownloadShutdownReason) -> DownloadSessionState {
        DownloadSessionState::Closing {
            connection_id: None,
            reason,
        }
    }

    #[test]
    fn trigger_fires_reason_and_disarms() {
        let (session, trigger, _rx) = make_session();
        let guard = PreResponseGuard::new(trigger, DownloadShutdownReason::ResponseError);
        assert!(guard.trigger(DownloadShutdownReason::Complete));
        assert_eq!(
            session.state(),
            closing_state(DownloadShutdownReason::Complete)
        );
    }

    #[test]
    fn into_trigger_consumes_without_firing() {
        let (session, trigger, _rx) = make_session();
        let guard = PreResponseGuard::new(trigger, DownloadShutdownReason::ResponseError);
        let released = guard.into_trigger();
        assert!(released.is_some());
        assert_eq!(session.state(), DownloadSessionState::Pending);
    }

    #[test]
    fn drop_fires_fallback_when_not_disarmed() {
        let (session, trigger, _rx) = make_session();
        let guard = PreResponseGuard::new(trigger, DownloadShutdownReason::ResponseError);
        drop(guard);
        assert_eq!(
            session.state(),
            closing_state(DownloadShutdownReason::ResponseError)
        );
    }

    #[test]
    fn trigger_clone_shares_trigger() {
        let (session, trigger, _rx) = make_session();
        let guard = PreResponseGuard::new(trigger, DownloadShutdownReason::ResponseError);
        let clone = guard.trigger_clone();
        assert!(clone.is_some());
        assert!(clone.unwrap().trigger(DownloadShutdownReason::Complete));
        assert_eq!(
            session.state(),
            closing_state(DownloadShutdownReason::Complete)
        );
    }

    #[tokio::test]
    async fn wait_until_data_ready_returns_immediately_when_already_set() {
        let data_ready = std::sync::atomic::AtomicBool::new(true);
        let data_notify = tokio::sync::Notify::new();
        let result =
            wait_until_data_ready(&data_ready, &data_notify, std::time::Duration::from_secs(1))
                .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn wait_until_data_ready_captures_notify_after_wait_begins() {
        let data_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let data_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let producer_ready = std::sync::Arc::clone(&data_ready);
        let producer = std::sync::Arc::clone(&data_notify);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            producer_ready.store(true, Ordering::Release);
            producer.notify_one();
        });
        let result =
            wait_until_data_ready(&data_ready, &data_notify, std::time::Duration::from_secs(2))
                .await;
        assert!(result.is_ok());
        handle.await.unwrap();
    }
}
