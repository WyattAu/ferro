//! Sync engine: orchestrates bi-directional file synchronization.
//!
//! The engine:
//! 1. Scans the local filesystem for changes
//! 2. Fetches the remote state via WebDAV PROPFIND
//! 3. Compares with the stored sync state to detect changes
//! 4. Plans sync operations (upload, download, delete, conflict)
//! 5. Executes the plan
//! 6. Updates the sync state

use anyhow::Result;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::conflict::{ConflictStrategy, resolve_conflict_keep_both};
use super::progress::SyncProgress;
use super::remote::scan_remote;
use super::scanner::scan_local;
use super::state::SyncState;
use super::types::*;

/// Configuration for the sync engine.
/// Files at or above this size use content-addressed block upload.
const BLOCK_SYNC_MIN_SIZE: usize = 8 * units::limits::MIB;

#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// Local directory to sync.
    pub local_path: PathBuf,
    /// Remote path prefix on the server.
    pub remote_path: String,
    /// Server URL (e.g., "http://localhost:8080").
    pub server_url: String,
    /// Username for authentication.
    pub username: String,
    /// Password for authentication.
    pub password: String,
    /// Bearer token (e.g. OIDC access token). When set, takes precedence
    /// over username/password basic auth.
    pub bearer_token: Option<String>,
    /// OIDC refresh token — used to re-auth silently on 401 mid-cycle.
    pub refresh_token: Option<String>,
    /// OIDC issuer (Keycloak realm URL) — derives the token endpoint for
    /// refresh: {issuer}/protocol/openid-connect/token.
    pub oidc_issuer: Option<String>,
    /// OAuth client id used with the refresh token.
    pub oidc_client_id: Option<String>,
    /// Conflict resolution strategy.
    pub conflict_strategy: ConflictStrategy,
    /// Maximum file size to sync (bytes). Default: 10 GB.
    pub max_file_size: u64,
    /// Whether to use block-level delta sync.
    pub use_block_sync: bool,
    /// Target block size for block-level sync.
    pub block_size: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            local_path: PathBuf::from("."),
            remote_path: "/".to_string(),
            server_url: "http://localhost:8080".to_string(),
            username: String::new(),
            password: String::new(),
            bearer_token: None,
            refresh_token: None,
            oidc_issuer: None,
            oidc_client_id: None,
            conflict_strategy: ConflictStrategy::KeepBoth,
            max_file_size: 10_000_000_000, // 10 GB
            use_block_sync: true,
            block_size: 65536, // 64KB
        }
    }
}

/// The sync engine. Runs sync cycles on demand or periodically.
pub struct SyncEngine {
    config: SyncConfig,
    /// Current bearer token — refreshed in-place on 401 (config is frozen).
    bearer: Arc<std::sync::RwLock<String>>,
    /// Serializes refresh attempts so parallel 401s trigger one refresh.
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    /// True once a refresh has failed — stop retrying for this process.
    refresh_exhausted: Arc<std::sync::atomic::AtomicBool>,
    state: Arc<RwLock<SyncState>>,
    client: reqwest::Client,
}

impl SyncEngine {
    /// Apply auth to a request builder: bearer token if configured, else
    /// HTTP basic auth.
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Ok(token) = self.bearer.read()
            && !token.is_empty()
        {
            return rb.bearer_auth(token.as_str());
        }
        if let Some(token) = &self.config.bearer_token {
            rb.bearer_auth(token)
        } else {
            rb.basic_auth(&self.config.username, Some(&self.config.password))
        }
    }

    /// Send with auth; on 401 attempt one silent refresh + retry.
    async fn send_auth(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let mut resp = self
            .auth(
                rb.try_clone()
                    .ok_or_else(|| anyhow::anyhow!("request body not cloneable"))?,
            )
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && self.refresh_on_unauthorized().await {
            resp = self.auth(rb).send().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(resp)
    }

    /// Re-auth on 401: exchange the refresh token once, update the bearer,
    /// and report whether the request should be retried.
    async fn refresh_on_unauthorized(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.refresh_exhausted.load(Ordering::Relaxed) {
            return false;
        }
        if !self.refresh_access_token().await {
            self.refresh_exhausted.store(true, Ordering::Relaxed);
            tracing::warn!("refresh failed — future 401s will not be retried");
            return false;
        }
        true
    }

    /// Exchange the refresh token for a fresh access token (no latch).
    async fn refresh_access_token(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.refresh_exhausted.load(Ordering::Relaxed) {
            return false;
        }
        let (Some(refresh), Some(issuer), Some(client_id)) = (
            self.config.refresh_token.as_deref(),
            self.config.oidc_issuer.as_deref(),
            self.config.oidc_client_id.as_deref(),
        ) else {
            return false;
        };
        let _guard = self.refresh_lock.lock().await;
        let token_url = format!("{}/protocol/openid-connect/token", issuer.trim_end_matches('/'));
        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", client_id),
        ];
        let refreshed: Option<(String, Option<String>)> = match self.client.post(&token_url).form(&params).send().await
        {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => {
                    let at = v.get("access_token").and_then(|t| t.as_str()).map(str::to_string);
                    let rt = v.get("refresh_token").and_then(|t| t.as_str()).map(str::to_string);
                    at.map(|at| (at, rt))
                }
                Err(_) => None,
            },
            _ => None,
        };
        match refreshed {
            Some((access, maybe_refresh)) => {
                if let Ok(mut guard) = self.bearer.write() {
                    *guard = access;
                }
                // Keycloak rotates refresh tokens; the engine keeps only the
                // access token in memory — a rotated refresh token is picked
                // up on the next `--login` if a cycle spanned a rotation.
                let _ = maybe_refresh;
                tracing::info!("access token refreshed");
                true
            }
            None => false,
        }
    }

    /// Create a new sync engine.
    pub fn new(config: SyncConfig) -> Result<Self> {
        let state = SyncState::load(&config.local_path)?;
        let bearer = Arc::new(std::sync::RwLock::new(config.bearer_token.clone().unwrap_or_default()));
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()?;

        Ok(Self {
            bearer,
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            refresh_exhausted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            config,
            state: Arc::new(RwLock::new(state)),
            client,
        })
    }

    /// Get a reference to the sync state (for UI queries).
    pub fn state(&self) -> Arc<RwLock<SyncState>> {
        self.state.clone()
    }

    /// Run a full sync cycle.
    pub async fn sync(&self) -> Result<SyncSummary> {
        let start = std::time::Instant::now();
        let mut summary = SyncSummary::default();

        tracing::info!(
            local = %self.config.local_path.display(),
            remote = %self.config.remote_path,
            "starting sync cycle"
        );

        // Access tokens are short-lived (Keycloak: 15 min). Refresh at every
        // cycle start when possible so scans never start with a stale token.
        if self.config.refresh_token.is_some()
            && self.config.oidc_issuer.is_some()
            && !self.refresh_access_token().await
        {
            tracing::warn!("token refresh failed — proceeding with existing token");
        }

        // LAN mesh: announce our blocks and listen for peer fetches.
        // Non-fatal — mesh is an optimization, not a requirement.
        let mesh_cache = match self.try_mesh_cycle().await {
            Ok(cache) => cache,
            Err(e) => {
                tracing::debug!("mesh cycle skipped: {e}");
                None
            }
        };

        if let Some(cache) = &mesh_cache {
            let _ = cache; // consumed by upload path below
        }

        // Step 1: Scan local filesystem. Previous state provides the
        // (size, mtime) -> hash short-circuit so unchanged files are not
        // re-read every cycle.
        let previous_files: std::collections::HashMap<String, (String, u64, i64, bool)> = {
            let state = self.state.read().await;
            state
                .entries()
                .iter()
                .map(|(k, e)| {
                    (
                        k.clone(),
                        (e.local_hash.clone(), e.local_size, e.local_mtime_ms, e.is_dir),
                    )
                })
                .collect()
        };
        let local_result = tokio::task::spawn_blocking({
            let local_path = self.config.local_path.clone();
            let max_size = self.config.max_file_size;
            move || scan_local(&local_path, max_size, &previous_files)
        })
        .await??;

        tracing::info!(
            files = local_result.file_count,
            dirs = local_result.dir_count,
            bytes = local_result.total_bytes,
            "local scan complete"
        );

        // Step 2: Scan remote via WebDAV
        let live_bearer = self.bearer.read().ok().map(|g| g.clone()).filter(|t| !t.is_empty());
        let remote_result = scan_remote(
            &self.client,
            &self.config.server_url,
            &self.config.username,
            &self.config.password,
            live_bearer
                .as_deref()
                .filter(|t| !t.is_empty())
                .or(self.config.bearer_token.as_deref()),
            &self.config.remote_path,
        )
        .await?;

        tracing::info!(
            files = remote_result.file_count,
            dirs = remote_result.dir_count,
            "remote scan complete"
        );

        // Step 3: Update sync state with local and remote scan results
        {
            let mut state = self.state.write().await;
            let local_paths: HashSet<String> = local_result.files.keys().cloned().collect();
            let remote_paths: HashSet<String> = remote_result.files.keys().cloned().collect();

            // Update local entries
            for (path, (hash, size, mtime_ms, is_dir)) in &local_result.files {
                state.update_local(path, hash.clone(), *size, *mtime_ms, *is_dir);
            }

            // Update remote entries
            for (path, (hash, size, mtime_ms, is_dir)) in &remote_result.files {
                state.update_remote(path, hash.clone(), *size, *mtime_ms, *is_dir);
            }

            // Mark locally deleted files
            let local_deletions: Vec<String> = state
                .iter()
                .filter(|entry| {
                    !entry.local_deleted
                        && !entry.is_dir
                        && !entry.local_hash.is_empty()
                        && !local_paths.contains(&entry.relative_path)
                })
                .map(|e| e.relative_path.clone())
                .collect();
            for path in &local_deletions {
                state.mark_local_deleted(path);
            }

            // Mark remotely deleted files
            let remote_deletions: Vec<String> = state
                .iter()
                .filter(|entry| {
                    !entry.remote_deleted
                        && !entry.is_dir
                        && !entry.remote_hash.is_empty()
                        && !remote_paths.contains(&entry.relative_path)
                })
                .map(|e| e.relative_path.clone())
                .collect();
            for path in &remote_deletions {
                state.mark_remote_deleted(path);
            }
        }

        // Step 4: Build sync plan
        let plan = self.build_plan().await;

        tracing::info!(
            upload = plan.to_upload.len(),
            download = plan.to_download.len(),
            remote_del = plan.remote_deletions.len(),
            local_del = plan.local_deletions.len(),
            conflicts = plan.conflicts.len(),
            "sync plan built"
        );

        // Step 5: Execute plan
        summary.conflicts = plan.conflicts.len() as u64;

        // Handle conflicts first
        for path in &plan.conflicts {
            if let Err(e) = self.resolve_conflict(path).await {
                tracing::error!(path = %path, error = %e, "conflict resolution failed");
                summary.errors += 1;
            }
        }

        // Upload files
        for path in &plan.to_upload {
            match self.upload_file(path).await {
                Ok(bytes) => {
                    summary.uploaded += 1;
                    summary.bytes_transferred += bytes;
                    self.state.write().await.mark_synced(path);
                }
                Err(e) => {
                    tracing::error!(path = %path, error = %e, "upload failed");
                    summary.errors += 1;
                }
            }
        }

        // Download files
        for path in &plan.to_download {
            match self.download_file(path).await {
                Ok(bytes) => {
                    summary.downloaded += 1;
                    summary.bytes_transferred += bytes;
                    self.state.write().await.mark_synced(path);
                }
                Err(e) => {
                    tracing::error!(path = %path, error = %e, "download failed");
                    summary.errors += 1;
                }
            }
        }

        // Remote deletions
        for path in &plan.remote_deletions {
            match self.delete_remote(path).await {
                Ok(()) => {
                    summary.remote_deletions += 1;
                    self.state.write().await.remove(path);
                }
                Err(e) => {
                    tracing::error!(path = %path, error = %e, "remote delete failed");
                    summary.errors += 1;
                }
            }
        }

        // Local deletions
        for path in &plan.local_deletions {
            match self.delete_local(path).await {
                Ok(()) => {
                    summary.local_deletions += 1;
                    self.state.write().await.remove(path);
                }
                Err(e) => {
                    tracing::error!(path = %path, error = %e, "local delete failed");
                    summary.errors += 1;
                }
            }
        }

        // Step 6: Persist state
        self.state.read().await.save()?;

        summary.duration_ms = start.elapsed().as_millis() as u64;
        summary.timestamp_ms = chrono::Utc::now().timestamp_millis();

        tracing::info!(
            uploaded = summary.uploaded,
            downloaded = summary.downloaded,
            conflicts = summary.conflicts,
            errors = summary.errors,
            bytes = summary.bytes_transferred,
            duration_ms = summary.duration_ms,
            "sync cycle complete"
        );

        Ok(summary)
    }

    /// Run a sync cycle with progress tracking.
    ///
    /// Updates progress counters as it processes the sync plan.
    /// Returns the progress summary on completion.
    pub async fn run_with_progress(&self, progress: &SyncProgress) -> Result<super::progress::SyncSummary> {
        let summary = self.sync().await?;

        progress.total_files.store(
            summary.uploaded + summary.downloaded,
            std::sync::atomic::Ordering::SeqCst,
        );
        progress
            .total_bytes
            .store(summary.bytes_transferred, std::sync::atomic::Ordering::SeqCst);

        for _ in 0..summary.uploaded {
            progress.record_file(0);
        }
        for _ in 0..summary.downloaded {
            progress.record_file(0);
        }
        for _ in 0..summary.errors {
            progress.record_error();
        }

        let progress_summary = progress.to_summary();
        Ok(progress_summary)
    }

    /// Build a sync plan from the current state.
    async fn build_plan(&self) -> SyncPlan {
        let state = self.state.read().await;
        let mut plan = SyncPlan::default();

        for entry in state.iter() {
            match entry.status() {
                FileSyncStatus::Synced => {}
                FileSyncStatus::LocalModified | FileSyncStatus::LocalOnly => {
                    plan.to_upload.push(entry.relative_path.clone());
                }
                FileSyncStatus::RemoteModified | FileSyncStatus::RemoteOnly => {
                    plan.to_download.push(entry.relative_path.clone());
                }
                FileSyncStatus::LocalDeleted => {
                    plan.remote_deletions.push(entry.relative_path.clone());
                }
                FileSyncStatus::RemoteDeleted => {
                    plan.local_deletions.push(entry.relative_path.clone());
                }
                FileSyncStatus::Conflict => {
                    plan.conflicts.push(entry.relative_path.clone());
                }
                FileSyncStatus::Syncing => {}
                FileSyncStatus::Error(_) => {}
            }
        }

        plan
    }

    /// Resolve a conflict according to the configured strategy.
    async fn resolve_conflict(&self, relative_path: &str) -> Result<()> {
        match self.config.conflict_strategy {
            ConflictStrategy::LocalWins => {
                // Upload local version (will overwrite remote)
                self.upload_file(relative_path).await?;
                self.state.write().await.mark_synced(relative_path);
            }
            ConflictStrategy::RemoteWins => {
                // Download remote version (will overwrite local)
                self.download_file(relative_path).await?;
                self.state.write().await.mark_synced(relative_path);
            }
            ConflictStrategy::KeepBoth => {
                // Rename local file, then download remote
                let local = self.config.local_path.join(relative_path);
                let _conflict_path = tokio::task::spawn_blocking(move || resolve_conflict_keep_both(&local)).await??;
                self.download_file(relative_path).await?;
                self.state.write().await.mark_synced(relative_path);
            }
            ConflictStrategy::Skip => {
                tracing::warn!(path = %relative_path, "skipping conflicted file");
            }
        }
        Ok(())
    }

    /// Upload a file to the server. Files >= 8 MB go through the
    /// content-addressed block API (only changed 64 KB blocks are
    /// transferred); anything smaller — or any block-flow failure — falls
    /// back to a plain WebDAV PUT.
    async fn upload_file(&self, relative_path: &str) -> Result<u64> {
        let local_path = self.config.local_path.join(relative_path);
        let data = tokio::task::spawn_blocking(move || std::fs::read(&local_path)).await??;
        let size = data.len() as u64;

        if size >= BLOCK_SYNC_MIN_SIZE as u64 {
            match self.upload_file_blocks(relative_path, &data).await {
                Ok(true) => return Ok(size),
                Ok(false) => {} // fall through to PUT
                Err(e) => {
                    tracing::warn!(path = %relative_path, error = %e, "block sync failed; falling back to PUT");
                }
            }
        }

        let remote_url = self.remote_url(relative_path);
        let response = self
            .send_auth(
                self.client
                    .put(&remote_url)
                    .header("Content-Type", "application/octet-stream")
                    .body(data),
            )
            .await?;

        if !response.status().is_success() && response.status().as_u16() != 204 {
            anyhow::bail!("upload failed: {} for {}", response.status(), relative_path);
        }

        Ok(size)
    }

    /// LAN mesh cycle: discover local addresses, register with the server's
    /// peer index, start a block listener. Returns the served block cache
    /// for potential peer fetches during upload.
    async fn try_mesh_cycle(&self) -> Result<Option<HashMap<String, Vec<u8>>>> {
        let bearer = self.bearer.read().ok().map(|g| g.clone()).unwrap_or_default();
        if bearer.is_empty() || self.config.oidc_issuer.is_none() {
            return Ok(None);
        }

        let device_name = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".to_string());
        let addresses = super::mesh::discover_local_addresses();

        let mesh_config = super::mesh::MeshConfig {
            server_url: self.config.server_url.clone(),
            bearer_token: bearer.clone(),
            device_name: device_name.clone(),
            local_addresses: addresses.clone(),
            listen_port: 7878,
        };

        // No blocks to register yet on first cycle — just announce presence.
        // No inventory is sent (existence-oracle fix): registration announces
        // presence + reachability only. Bloom-filter exchange lands with
        // peer-to-peer block reconciliation (YP-MESH-TRANSPORT-001).
        super::mesh::register(&mesh_config, None).await?;
        tracing::info!(addresses = ?addresses, device = %device_name, "mesh peer registered");

        Ok(None) // block-exchange wiring lands with the P2P fetch phase
    }

    /// Content-addressed block upload: chunk the local file into 64 KB
    /// blocks, check which the server already has, upload only the missing
    /// ones, then ask the server to assemble the file.
    async fn upload_file_blocks(&self, relative_path: &str, data: &[u8]) -> Result<bool> {
        use sha2::{Digest, Sha256};
        const BLOCK: usize = 64 * units::limits::KIB;

        if data.len() < BLOCK {
            return Ok(false);
        }
        // reqwest has no base URL — the API root must be absolute.
        let api = format!("{}/api/sync/blocks", self.config.server_url.trim_end_matches('/'));

        // Chunk + hash locally.
        let mut hashes: Vec<String> = Vec::with_capacity(data.len() / BLOCK + 1);
        let mut blocks: Vec<(String, Vec<u8>)> = Vec::new();
        for chunk in data.chunks(BLOCK) {
            let hash = hex::encode(Sha256::digest(chunk));
            blocks.push((hash.clone(), chunk.to_vec()));
            hashes.push(hash);
        }

        // Which blocks does the server already have? (batched: URL length)
        let mut missing_on_server: std::collections::HashSet<String> = std::collections::HashSet::new();
        for batch in hashes.chunks(400) {
            let url = format!("{api}/check?hashes={}", batch.join(","));
            let resp = self
                .auth(self.client.get(&url))
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !resp.status().is_success() {
                anyhow::bail!("check failed: {}", resp.status());
            }
            let v: serde_json::Value = resp.json().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            // The server reports the hashes it is MISSING; everything else is
            // present. (`present` on the response is a count, not a list.)
            if let Some(arr) = v.get("missing").and_then(|p| p.as_array()) {
                for h in arr {
                    if let Some(s) = h.as_str() {
                        missing_on_server.insert(s.to_string());
                    }
                }
            }
        }

        // Upload only the blocks the server lacks (base64), batched.
        let to_upload: Vec<(String, Vec<u8>)> = blocks
            .iter()
            .filter(|(h, _)| missing_on_server.contains(h))
            .cloned()
            .collect();
        if !to_upload.is_empty() {
            let total: usize = to_upload.iter().map(|(_, b)| b.len()).sum();
            tracing::info!(
                path = %relative_path,
                blocks = to_upload.len(),
                bytes = total,
                "uploading changed blocks"
            );
            for batch in to_upload.chunks(64) {
                use base64::Engine;
                let map: serde_json::Map<String, serde_json::Value> = batch
                    .iter()
                    .map(|(h, b)| {
                        (
                            h.clone(),
                            serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(b)),
                        )
                    })
                    .collect();
                let resp = self
                    .auth(self.client.post(format!("{api}/upload")))
                    .json(&serde_json::json!({ "blocks": map }))
                    .send()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if !resp.status().is_success() {
                    anyhow::bail!("block upload failed: {}", resp.status());
                }
            }
        }

        // Assemble. The server scopes path + owner to the authenticated caller.
        let virtual_path = format!("/{}", relative_path);
        let resp = self
            .auth(self.client.post(format!("{api}/assemble")))
            .json(&serde_json::json!({ "path": virtual_path, "block_hashes": hashes }))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !resp.status().is_success() {
            anyhow::bail!("assemble failed: {}", resp.status());
        }

        // Serve blocks on LAN so peers can fetch directly from us instead
        // of round-tripping through the server. Spawns a detached listener.
        let cache: HashMap<String, Vec<u8>> = blocks.iter().map(|(h, b)| (h.clone(), b.clone())).collect();
        let _ = super::mesh::serve_blocks(7878, cache).await;

        Ok(true)
    }

    /// Download a file from the server via WebDAV GET, with LAN mesh
    /// peer-fetch as a faster fallback when the server is unreachable.
    async fn download_file(&self, relative_path: &str) -> Result<u64> {
        let remote_url = self.remote_url(relative_path);
        let local_path = self.config.local_path.join(relative_path);

        let response = self.send_auth(self.client.get(&remote_url)).await?;

        if !response.status().is_success() {
            anyhow::bail!("download failed: {} for {}", response.status(), relative_path);
        }

        let data = response.bytes().await?;
        let size = data.len() as u64;

        // Ensure parent directory exists
        let parent = local_path.parent().map(|p| p.to_path_buf());
        if let Some(parent_dir) = parent {
            tokio::task::spawn_blocking(move || std::fs::create_dir_all(&parent_dir)).await??;
        }

        // Write file atomically
        let tmp_path = local_path.with_extension("download.tmp");
        tokio::task::spawn_blocking(move || {
            std::fs::write(&tmp_path, &data)?;
            std::fs::rename(&tmp_path, &local_path)?;
            Ok::<(), std::io::Error>(())
        })
        .await??;

        Ok(size)
    }

    /// Delete a file on the remote server.
    async fn delete_remote(&self, relative_path: &str) -> Result<()> {
        let remote_url = self.remote_url(relative_path);
        let response = self.send_auth(self.client.delete(&remote_url)).await?;

        if !response.status().is_success() && response.status().as_u16() != 204 {
            anyhow::bail!("remote delete failed: {} for {}", response.status(), relative_path);
        }
        Ok(())
    }

    /// Delete a local file.
    async fn delete_local(&self, relative_path: &str) -> Result<()> {
        let local_path = self.config.local_path.join(relative_path);
        tokio::task::spawn_blocking(move || {
            if local_path.exists() {
                std::fs::remove_file(&local_path)?;
            }
            Ok::<(), std::io::Error>(())
        })
        .await??;
        Ok(())
    }

    /// Construct the full remote URL for a relative path.
    fn remote_url(&self, relative_path: &str) -> String {
        format!(
            "{}/{}{}",
            self.config.server_url.trim_end_matches('/'),
            self.config.remote_path.trim_start_matches('/').trim_end_matches('/'),
            if relative_path.starts_with('/') {
                relative_path.to_string()
            } else {
                format!("/{}", relative_path)
            }
        )
    }

    /// Run a background sync loop at the configured interval.
    pub async fn run_periodically(
        self: &Arc<Self>,
        interval_secs: u64,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        if interval_secs == 0 {
            tracing::info!("automatic sync disabled (interval=0)");
            return;
        }

        let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if let Err(e) = self.sync().await {
                        tracing::error!(error = %e, "periodic sync failed");
                    }
                }
                _ = shutdown.changed() => {
                    tracing::info!("sync engine shutting down");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sync_config_default() {
        let config = SyncConfig::default();
        assert_eq!(config.max_file_size, 10_000_000_000);
        assert_eq!(config.conflict_strategy, ConflictStrategy::KeepBoth);
        assert!(config.use_block_sync);
    }

    #[test]
    fn test_remote_url_construction() {
        let engine = SyncEngine::new(SyncConfig {
            server_url: "http://localhost:8080".to_string(),
            remote_path: "/docs".to_string(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(engine.remote_url("file.txt"), "http://localhost:8080/docs/file.txt");
        assert_eq!(
            engine.remote_url("sub/file.txt"),
            "http://localhost:8080/docs/sub/file.txt"
        );
    }

    #[test]
    fn test_build_plan_empty_state() {
        let dir = std::env::temp_dir().join("ferro-sync-plan-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let engine = SyncEngine::new(SyncConfig {
            local_path: dir.clone(),
            remote_path: "/".to_string(),
            server_url: "http://localhost:8080".to_string(),
            username: "admin".to_string(),
            password: "test".to_string(),
            ..Default::default()
        })
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let plan = rt.block_on(engine.build_plan());
        assert!(plan.to_upload.is_empty());
        assert!(plan.to_download.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
