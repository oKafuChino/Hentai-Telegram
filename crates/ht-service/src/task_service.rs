use ht_core::fs_safe::id_component;
use ht_core::reference::{parse_gallery_reference, parse_reference};
use ht_core::security::UserService;
use ht_core::{
    decode_manga, manga_display_id, manga_storage_id, Chapter, JobError, Manga, GALLERY_SOURCES,
};
use ht_db::{Db, MangaWithDetails, TaskRow, TERMINAL_STATUSES};
use ht_providers::SourceProvider;
use ht_storage::{LibrarySyncer, S3Client, StorageTarget, SyncDirection};
use ht_telegraph::{is_valid_telegraph_url, IndexChapterLink, TelegraphClient};
use ht_tg_api::publisher::normalize_chat_target;
use ht_tg_api::{ChannelPublisher, PublishChapterRef, TgClient};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tracing::{info, warn};

fn task_id_hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{16,64}$").unwrap())
}

fn prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(eh|ex|nh)([1-9][0-9]{0,15})$").unwrap())
}

struct BusyGuard<'a> {
    set: &'a Mutex<HashSet<(String, String)>>,
    key: (String, String),
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

struct SubmitGuard<'a> {
    map: &'a Mutex<HashMap<(String, String), usize>>,
    key: (String, String),
}

impl Drop for SubmitGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = guard.get_mut(&self.key) {
            if *cnt <= 1 {
                guard.remove(&self.key);
            } else {
                *cnt -= 1;
            }
        }
    }
}

struct AtomicFlagGuard<'a>(&'a AtomicBool);

impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteResult {
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub found_in_db: bool,
    pub deleted_channel_msgs: usize,
    pub failed_channel_msgs: usize,
    pub channel_delete_reason: Option<String>,
    pub deleted_telegraph_count: usize,
    pub deleted_r2_count: usize,
    pub deleted_chapters: usize,
    pub deleted_tasks: usize,
    pub deleted_local_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepublishResult {
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub new_telegraph_count: usize,
    pub new_preview_url: String,
    pub new_index_url: Option<String>,
    pub new_channel_message_id: i64,
    pub deleted_channel_msgs: usize,
    pub failed_channel_msgs: usize,
    pub channel_delete_reason: Option<String>,
    pub deleted_telegraph_count: usize,
    pub kept_old_telegraph: bool,
}

#[derive(Clone)]
pub struct TaskService {
    pub db: Db,
    pub jm_provider: Arc<SourceProvider>,
    pub exhentai_provider: Option<Arc<SourceProvider>>,
    pub ehentai_provider: Option<Arc<SourceProvider>>,
    pub nhentai_provider: Option<Arc<SourceProvider>>,
    pub domains: Vec<String>,
    pub users: UserService,
    pub telegraph: Option<TelegraphClient>,
    pub s3: Option<S3Client>,
    pub syncer: LibrarySyncer,
    pub storage_root: PathBuf,
    deleting: Arc<Mutex<HashSet<(String, String)>>>,
    republishing: Arc<Mutex<HashSet<(String, String)>>>,
    submitting: Arc<Mutex<HashMap<(String, String), usize>>>,
    deleting_all: Arc<AtomicBool>,
}

impl TaskService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Db,
        jm_provider: Arc<SourceProvider>,
        exhentai_provider: Option<Arc<SourceProvider>>,
        ehentai_provider: Option<Arc<SourceProvider>>,
        nhentai_provider: Option<Arc<SourceProvider>>,
        domains: Vec<String>,
        users: UserService,
        telegraph: Option<TelegraphClient>,
        s3: Option<S3Client>,
        syncer: LibrarySyncer,
        storage_root: PathBuf,
    ) -> Self {
        Self {
            db,
            jm_provider,
            exhentai_provider,
            ehentai_provider,
            nhentai_provider,
            domains,
            users,
            telegraph,
            s3,
            syncer,
            storage_root,
            deleting: Arc::new(Mutex::new(HashSet::new())),
            republishing: Arc::new(Mutex::new(HashSet::new())),
            submitting: Arc::new(Mutex::new(HashMap::new())),
            deleting_all: Arc::new(AtomicBool::new(false)),
        }
    }

    fn provider_for(&self, source: &str) -> Result<Arc<SourceProvider>, JobError> {
        match source {
            "exhentai" => self
                .exhentai_provider
                .clone()
                .ok_or_else(|| JobError::validation("ExHentai 下载模块未配置")),
            "ehentai" => self
                .ehentai_provider
                .clone()
                .ok_or_else(|| JobError::validation("E-Hentai 下载模块未配置")),
            "nhentai" => self
                .nhentai_provider
                .clone()
                .ok_or_else(|| JobError::validation("nHentai 下载模块未配置")),
            _ => Ok(self.jm_provider.clone()),
        }
    }

    fn ensure_not_busy(&self, source: &str, source_id: &str) -> Result<(), JobError> {
        let key = (source.to_string(), source_id.to_string());
        let del_guard = self.deleting.lock().unwrap_or_else(|e| e.into_inner());
        let rep_guard = self.republishing.lock().unwrap_or_else(|e| e.into_inner());
        if self.deleting_all.load(Ordering::SeqCst) {
            return Err(JobError::validation("正在清空漫画库，请稍后重试"));
        }
        if del_guard.contains(&key) {
            return Err(JobError::validation("该漫画正在删除，请稍后重试"));
        }
        if rep_guard.contains(&key) {
            return Err(JobError::validation(
                "该漫画正在重新生成 Telegraph 页面，请稍后重试",
            ));
        }
        Ok(())
    }

    fn acquire_submit_guard(
        &self,
        source: &str,
        source_id: &str,
    ) -> Result<SubmitGuard<'_>, JobError> {
        let key = (source.to_string(), source_id.to_string());
        let del_guard = self.deleting.lock().unwrap_or_else(|e| e.into_inner());
        let rep_guard = self.republishing.lock().unwrap_or_else(|e| e.into_inner());
        let mut sub_guard = self.submitting.lock().unwrap_or_else(|e| e.into_inner());
        if self.deleting_all.load(Ordering::SeqCst) {
            return Err(JobError::validation("正在清空漫画库，请稍后重试"));
        }
        if del_guard.contains(&key) {
            return Err(JobError::validation("该漫画正在删除，请稍后重试"));
        }
        if rep_guard.contains(&key) {
            return Err(JobError::validation(
                "该漫画正在重新生成 Telegraph 页面，请稍后重试",
            ));
        }
        *sub_guard.entry(key.clone()).or_insert(0) += 1;
        Ok(SubmitGuard {
            map: &self.submitting,
            key,
        })
    }

    fn acquire_busy_guard(
        &self,
        source: &str,
        source_id: &str,
        for_republish: bool,
    ) -> Result<BusyGuard<'_>, JobError> {
        let key = (source.to_string(), source_id.to_string());
        let mut del_guard = self.deleting.lock().unwrap_or_else(|e| e.into_inner());
        let mut rep_guard = self.republishing.lock().unwrap_or_else(|e| e.into_inner());
        let sub_guard = self.submitting.lock().unwrap_or_else(|e| e.into_inner());
        if self.deleting_all.load(Ordering::SeqCst) {
            return Err(JobError::validation("正在清空漫画库，请稍后重试"));
        }
        if sub_guard.contains_key(&key) {
            return Err(JobError::validation("该漫画正在提交入队，请稍后重试"));
        }
        if del_guard.contains(&key) {
            return Err(JobError::validation("该漫画正在删除，请稍后重试"));
        }
        if rep_guard.contains(&key) {
            return Err(JobError::validation(
                "该漫画正在重新生成 Telegraph 页面，请稍后重试",
            ));
        }
        if for_republish {
            rep_guard.insert(key.clone());
            Ok(BusyGuard {
                set: &self.republishing,
                key,
            })
        } else {
            del_guard.insert(key.clone());
            Ok(BusyGuard {
                set: &self.deleting,
                key,
            })
        }
    }

    fn parse_target(&self, reference: &str) -> Result<(String, String), JobError> {
        for src in GALLERY_SOURCES {
            if let Ok((sid, _)) = parse_gallery_reference(reference, src, false) {
                return Ok(((*src).to_string(), sid));
            }
        }
        if let Some(caps) = prefix_re().captures(reference.trim()) {
            let src = match caps[1].to_ascii_lowercase().as_str() {
                "eh" => "ehentai",
                "ex" => "exhentai",
                _ => "nhentai",
            };
            return Ok((src.to_string(), caps[2].to_string()));
        }
        let sid = parse_reference(reference, &self.domains).map_err(JobError::validation)?;
        Ok(("jmcomic".to_string(), sid))
    }

    pub async fn check(&self, reference: &str, user_id: i64) -> Result<Manga, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        for src in GALLERY_SOURCES {
            if let Ok((_, url)) = parse_gallery_reference(reference, src, false) {
                let p = self.provider_for(src)?;
                return p.get_manga(&url).await;
            }
        }
        if reference
            .trim()
            .get(..2)
            .is_some_and(|p| p.eq_ignore_ascii_case("nh"))
        {
            if let Ok((_, url)) = parse_gallery_reference(reference, "nhentai", true) {
                let p = self.provider_for("nhentai")?;
                return p.get_manga(&url).await;
            }
        }
        let sid = parse_reference(reference, &self.domains).map_err(JobError::validation)?;
        self.jm_provider.get_manga(&sid).await
    }

    pub async fn download(
        &self,
        reference: &str,
        user_id: i64,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
    ) -> Result<TaskRow, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let sid = parse_reference(reference, &self.domains).map_err(JobError::validation)?;
        self.submit_internal("jmcomic", &sid, &sid, user_id, chat_id, message_id, force)
            .await
    }

    pub async fn download_gallery(
        &self,
        reference: &str,
        source: &str,
        user_id: i64,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
    ) -> Result<TaskRow, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let (sid, url) =
            parse_gallery_reference(reference, source, true).map_err(JobError::validation)?;
        self.submit_internal(source, &sid, &url, user_id, chat_id, message_id, force)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_internal(
        &self,
        source: &str,
        source_id: &str,
        fetch_ref: &str,
        user_id: i64,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
    ) -> Result<TaskRow, JobError> {
        self.ensure_not_busy(source, source_id)?;
        self.db.check_submission(source, source_id, force)?;
        let provider = self.provider_for(source)?;
        let manga = provider.get_manga(fetch_ref).await?;
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let _sub = self.acquire_submit_guard(source, source_id)?;
        self.db.check_submission(source, source_id, force)?;
        self.db
            .submit_task(&manga, user_id, chat_id, message_id, force)
    }

    pub fn cancel(&self, task_id: &str, user_id: i64) -> Result<(), JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        self.db.request_cancel(task_id)
    }

    pub fn cancel_batch(&self, batch_id: &str, user_id: i64) -> Result<usize, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let batch = self
            .db
            .get_batch(batch_id)?
            .ok_or_else(|| JobError::validation("批量任务记录不存在或已清理"))?;
        let items: Value =
            serde_json::from_str(&batch.items).unwrap_or_else(|_| Value::Array(vec![]));
        let ids: Vec<String> = items
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|it| it.get("task_id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        self.db.cancel_tasks(&ids)
    }

    pub fn retry(&self, task_id: &str, user_id: i64) -> Result<TaskRow, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let task = self
            .db
            .resolve_task(task_id)?
            .ok_or_else(|| JobError::validation("任务不存在"))?;
        if task.status != "FAILED" {
            return Err(JobError::validation("只能重试失败的任务"));
        }
        let manga = decode_manga(&task.snapshot)
            .map_err(|e| JobError::job("BAD_SNAPSHOT", format!("解析任务快照失败: {e}"), false))?;
        let _sub = self.acquire_submit_guard(&manga.source, &manga.source_id)?;
        self.db
            .check_submission(&manga.source, &manga.source_id, false)?;
        self.db
            .submit_task(&manga, user_id, task.chat_id, task.message_id, false)
    }

    pub fn list_tasks(
        &self,
        user_id: i64,
        limit: i64,
        active_only: bool,
    ) -> Result<Vec<TaskRow>, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        self.db.list_tasks(limit, active_only)
    }

    pub fn list_library(&self, user_id: i64) -> Result<Vec<MangaWithDetails>, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        self.db.list_manga_with_details()
    }

    pub async fn backup_library(&self, user_id: i64) -> Result<Value, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        if !self.syncer.storage().is_any_enabled() {
            return Err(JobError::validation(
                "未启用任何可用存储库（本地或 S3/R2），无法备份漫画库信息",
            ));
        }
        let result = self
            .syncer
            .sync_library(&self.db)
            .await
            .ok_or_else(|| JobError::job("BACKUP_FAILED", "导出或备份漫画库失败", true))?;
        if !result.ok {
            let errs: Vec<String> = result
                .results
                .iter()
                .filter_map(|r| {
                    r.error
                        .as_ref()
                        .map(|e| format!("{}: {e}", r.target.display_name()))
                })
                .collect();
            return Err(JobError::job(
                "BACKUP_FAILED",
                format!("所有存储库备份均失败: {}", errs.join("；")),
                true,
            ));
        }
        serde_json::to_value(&result)
            .map_err(|e| JobError::job("BACKUP_FAILED", format!("序列化备份结果失败: {e}"), false))
    }

    pub async fn backup_library_to_r2(&self, user_id: i64) -> Result<Value, JobError> {
        self.backup_library(user_id).await
    }

    pub async fn sync_library_full<F>(
        &self,
        user_id: i64,
        include_media: bool,
        direction: SyncDirection,
        on_progress: F,
    ) -> Result<Value, JobError>
    where
        F: Fn(&str),
    {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let res = self
            .syncer
            .sync_library_full(&self.db, include_media, direction, on_progress)
            .await?;
        serde_json::to_value(&res)
            .map_err(|e| JobError::job("SYNC_FAILED", format!("序列化同步结果失败: {e}"), false))
    }

    pub async fn pull_all_from_cloud<F>(
        &self,
        user_id: i64,
        overwrite: bool,
        include_backup: bool,
        restore_db: bool,
        on_progress: F,
    ) -> Result<Value, JobError>
    where
        F: Fn(&str),
    {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let _exclusive = if restore_db || overwrite {
            Some(self.acquire_exclusive_guard()?)
        } else {
            None
        };
        let res = self
            .syncer
            .pull_all_from_cloud(&self.db, overwrite, include_backup, restore_db, on_progress)
            .await?;
        serde_json::to_value(&res)
            .map_err(|e| JobError::job("PULL_FAILED", format!("序列化拉取结果失败: {e}"), false))
    }

    pub fn cleanup_orphaned_staging(&self, user_id: i64) -> Result<Value, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let Some(local) = self.syncer.storage().local() else {
            return Err(JobError::validation("本地存储不可用"));
        };
        let active_ids = self.db.active_staging_ids()?;
        let (removed_entries, freed_bytes) = local.cleanup_staging_except(&active_ids);
        Ok(serde_json::json!({
            "removed_entries": removed_entries,
            "freed_bytes": freed_bytes,
        }))
    }

    fn acquire_exclusive_guard(&self) -> Result<AtomicFlagGuard<'_>, JobError> {
        let del_guard = self.deleting.lock().unwrap_or_else(|e| e.into_inner());
        let rep_guard = self.republishing.lock().unwrap_or_else(|e| e.into_inner());
        let sub_guard = self.submitting.lock().unwrap_or_else(|e| e.into_inner());
        if !sub_guard.is_empty() {
            return Err(JobError::validation("当前有提交入队操作正在进行，请稍后重试"));
        }
        if !del_guard.is_empty() {
            return Err(JobError::validation("当前有删除操作正在进行，请稍后重试"));
        }
        if !rep_guard.is_empty() {
            return Err(JobError::validation(
                "当前有重新生成 Telegraph 页面的操作正在进行，请稍后重试",
            ));
        }
        if self
            .deleting_all
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(JobError::validation(
                "当前有独占维护操作正在进行，请稍后重试",
            ));
        }
        Ok(AtomicFlagGuard(&self.deleting_all))
    }

    pub async fn restore_library(
        &self,
        user_id: i64,
        overwrite: bool,
        preferred: Option<StorageTarget>,
    ) -> Result<Value, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let _exclusive = self.acquire_exclusive_guard()?;
        let result = self
            .syncer
            .restore_library(&self.db, overwrite, preferred)
            .await?;
        serde_json::to_value(&result)
            .map_err(|e| JobError::job("RESTORE_FAILED", format!("序列化恢复结果失败: {e}"), false))
    }

    pub async fn restore_library_from_r2(
        &self,
        user_id: i64,
        overwrite: bool,
    ) -> Result<Value, JobError> {
        self.restore_library(user_id, overwrite, None).await
    }

    pub async fn delete(
        &self,
        reference: &str,
        user_id: i64,
        tg: Option<&TgClient>,
        channel_id: &str,
    ) -> Result<DeleteResult, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        if let Some(clean_url) = is_valid_telegraph_url(reference) {
            let tgc = self.telegraph.as_ref().ok_or_else(|| {
                JobError::validation("未配置 Telegraph 客户端，无法清空 Telegraph 页面")
            })?;
            let ok = tgc.delete_page(&clean_url).await?;
            if !ok {
                return Err(JobError::validation(format!(
                    "清空 Telegraph 页面失败，请确认链接有效且由本账号创建: {clean_url}"
                )));
            }
            return Ok(DeleteResult {
                source: "telegraph".to_string(),
                source_id: "Telegraph".to_string(),
                title: clean_url,
                found_in_db: false,
                deleted_channel_msgs: 0,
                failed_channel_msgs: 0,
                channel_delete_reason: None,
                deleted_telegraph_count: 1,
                deleted_r2_count: 0,
                deleted_chapters: 0,
                deleted_tasks: 0,
                deleted_local_files: 0,
            });
        }

        let (source, source_id) = self.parse_target(reference)?;
        let _busy = self.acquire_busy_guard(&source, &source_id, false)?;
        let res = self
            .delete_manga_inner(&source, &source_id, tg, channel_id)
            .await?;
        drop(_busy);
        if res.found_in_db {
            self.syncer.sync_to_r2(&self.db).await;
        }
        Ok(res)
    }

    async fn delete_manga_inner(
        &self,
        source: &str,
        source_id: &str,
        tg: Option<&TgClient>,
        channel_id: &str,
    ) -> Result<DeleteResult, JobError> {
        let info = self.db.get_manga_with_details(source, source_id)?;
        self.delete_record(source, source_id, info.as_ref(), tg, channel_id)
            .await
    }

    async fn delete_record(
        &self,
        source: &str,
        source_id: &str,
        info: Option<&MangaWithDetails>,
        tg: Option<&TgClient>,
        channel_id: &str,
    ) -> Result<DeleteResult, JobError> {
        let title = info
            .map(|m| m.manga.title.clone())
            .unwrap_or_else(|| manga_display_id(source, source_id));
        if let Some(m) = info {
            if m.tasks
                .iter()
                .any(|t| !TERMINAL_STATUSES.contains(&t.status.as_str()))
            {
                return Err(JobError::validation(
                    "该漫画还有未结束的任务，请先取消或等待任务结束",
                ));
            }
        }

        let mut deleted_tg = 0usize;
        if let (Some(tgc), Some(m)) = (&self.telegraph, info) {
            let mut urls = Vec::new();
            if let Some(ref idx) = m.manga.index_url {
                urls.extend(stored_telegraph_urls(idx));
            }
            for ch in &m.chapters {
                if let Some(ref u) = ch.telegraph_url {
                    urls.extend(stored_telegraph_urls(u));
                }
                if let Some(ref us) = ch.telegraph_urls {
                    urls.extend(stored_telegraph_urls(us));
                }
            }
            let unique = dedup_vec(urls);
            if !unique.is_empty() {
                deleted_tg = tgc.delete_pages(&unique).await;
            }
        }

        let msg_ids: Vec<i64> = info
            .map(|m| {
                let mut seen = BTreeSet::new();
                m.tasks
                    .iter()
                    .filter_map(|t| t.channel_message_id)
                    .filter(|id| seen.insert(*id))
                    .collect()
            })
            .unwrap_or_default();
        let (del_ch_msgs, fail_ch_msgs, reason) =
            delete_channel_messages(tg, channel_id, &msg_ids).await;

        let mut deleted_r2 = 0usize;
        if self.syncer.storage().is_cloud_enabled() {
            if let Some(ref s3) = self.s3 {
                if s3.is_configured() {
                    match s3
                        .delete_manga_objects(&manga_storage_id(source, source_id))
                        .await
                    {
                        Ok(n) => deleted_r2 = n,
                        Err(e) => warn!(source, source_id, error = %e, "delete_cloud_objects_failed"),
                    }
                }
            }
        }

        let task_ids: Vec<String> = info
            .map(|m| m.tasks.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default();
        let storage_root = self.storage_root.clone();
        let src_c = source.to_string();
        let sid_c = source_id.to_string();
        let mut deleted_local = tokio::task::spawn_blocking(move || {
            delete_local_cache(&storage_root, &src_c, &sid_c, &task_ids)
        })
        .await
        .unwrap_or(0);
        if self.syncer.storage().is_local_enabled() {
            if let Some(local) = self.syncer.storage().local() {
                match local
                    .delete_manga_objects(&manga_storage_id(source, source_id))
                    .await
                {
                    Ok(n) => deleted_local += n,
                    Err(e) => warn!(source, source_id, error = %e, "delete_local_objects_failed"),
                }
            }
        }
        let (del_chs, del_tasks) = info
            .map(|m| (m.chapters.len(), m.tasks.len()))
            .unwrap_or((0, 0));

        self.db.delete_manga(source, source_id)?;
        Ok(DeleteResult {
            source: source.to_string(),
            source_id: source_id.to_string(),
            title,
            found_in_db: info.is_some(),
            deleted_channel_msgs: del_ch_msgs,
            failed_channel_msgs: fail_ch_msgs,
            channel_delete_reason: reason,
            deleted_telegraph_count: deleted_tg,
            deleted_r2_count: deleted_r2,
            deleted_chapters: del_chs,
            deleted_tasks: del_tasks,
            deleted_local_files: deleted_local,
        })
    }

    pub async fn delete_all(
        &self,
        user_id: i64,
        tg: Option<&TgClient>,
        channel_id: &str,
    ) -> Result<serde_json::Value, JobError> {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let _exclusive = self.acquire_exclusive_guard()?;
        let active = self.db.count_active_tasks()?;
        if active > 0 {
            return Err(JobError::validation(format!(
                "当前还有 {active} 个未结束的任务，请先取消或等待任务结束"
            )));
        }

        let mut manga_cnt = 0usize;
        let mut del_ch_msgs = 0usize;
        let mut fail_ch_msgs = 0usize;
        let mut reason: Option<String> = None;
        let mut del_tg = 0usize;
        let mut del_r2 = 0usize;
        let mut del_chs = 0usize;
        let mut del_tasks = 0usize;
        let mut del_local = 0usize;

        let mut errors: Vec<String> = Vec::new();
        let mangas = self.db.list_manga_with_details()?;
        for m in mangas {
            match self
                .delete_record(
                    &m.manga.source,
                    &m.manga.source_id,
                    Some(&m),
                    tg,
                    channel_id,
                )
                .await
            {
                Ok(r) => {
                    manga_cnt += 1;
                    del_ch_msgs += r.deleted_channel_msgs;
                    fail_ch_msgs += r.failed_channel_msgs;
                    if reason.is_none() {
                        reason = r.channel_delete_reason;
                    }
                    del_tg += r.deleted_telegraph_count;
                    del_r2 += r.deleted_r2_count;
                    del_chs += r.deleted_chapters;
                    del_tasks += r.deleted_tasks;
                    del_local += r.deleted_local_files;
                }
                Err(e) => {
                    let disp = manga_display_id(&m.manga.source, &m.manga.source_id);
                    warn!(manga = %disp, error = %e, "delete_all_entry_failed");
                    if errors.len() < 20 {
                        errors.push(format!("{disp}: {e}"));
                    }
                }
            }
        }
        let storage_root = self.storage_root.clone();
        del_local += tokio::task::spawn_blocking(move || clear_storage_subdirs(&storage_root))
            .await
            .unwrap_or(0);
        let _ = self.db.clear_batches();
        self.syncer.sync_to_r2(&self.db).await;
        Ok(serde_json::json!({
            "deleted_manga_count": manga_cnt,
            "deleted_channel_msgs": del_ch_msgs,
            "failed_channel_msgs": fail_ch_msgs,
            "channel_delete_reason": reason,
            "deleted_telegraph_count": del_tg,
            "deleted_r2_count": del_r2,
            "deleted_chapters": del_chs,
            "deleted_tasks": del_tasks,
            "deleted_local_files": del_local,
            "failed_manga_count": errors.len(),
            "errors": errors,
        }))
    }

    pub async fn republish_telegraph<F>(
        &self,
        reference: &str,
        user_id: i64,
        publisher: &ChannelPublisher,
        publish_delay: f64,
        chat_id: Option<i64>,
        on_progress: F,
    ) -> Result<RepublishResult, JobError>
    where
        F: Fn(&str),
    {
        self.users
            .require_admin(user_id)
            .map_err(JobError::validation)?;
        let tgc = self
            .telegraph
            .as_ref()
            .ok_or_else(|| JobError::validation("未配置 Telegraph 客户端，无法重新生成页面"))?;
        if publisher.channel_id.is_empty() {
            return Err(JobError::validation(
                "未配置 TELEGRAM_CHANNEL_ID，无法重新发布到频道",
            ));
        }
        let (source, source_id) = self.parse_target(reference)?;
        let _busy = self.acquire_busy_guard(&source, &source_id, true)?;

        self.republish_inner(
            &source,
            &source_id,
            tgc,
            publisher,
            publish_delay,
            chat_id,
            on_progress,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn republish_inner<F>(
        &self,
        source: &str,
        source_id: &str,
        tgc: &TelegraphClient,
        publisher: &ChannelPublisher,
        publish_delay: f64,
        chat_id: Option<i64>,
        on_progress: F,
    ) -> Result<RepublishResult, JobError>
    where
        F: Fn(&str),
    {
        let info = self
            .db
            .get_manga_with_details(source, source_id)?
            .ok_or_else(|| JobError::validation("数据库中未找到该漫画，请先下载入库"))?;
        if info
            .tasks
            .iter()
            .any(|t| !TERMINAL_STATUSES.contains(&t.status.as_str()))
        {
            return Err(JobError::validation(
                "该漫画还有未结束的任务，请先取消或等待任务结束",
            ));
        }
        if info.chapters.is_empty() {
            return Err(JobError::validation(
                "该漫画没有章节记录，请使用 force 重新下载",
            ));
        }

        let mut all_old_urls = info
            .manga
            .index_url
            .as_deref()
            .map(stored_telegraph_urls)
            .unwrap_or_default();
        let mut ch_old_urls = Vec::with_capacity(info.chapters.len());
        for ch in &info.chapters {
            let mut u = ch
                .telegraph_url
                .as_deref()
                .map(stored_telegraph_urls)
                .unwrap_or_default();
            if let Some(ref us) = ch.telegraph_urls {
                u.extend(stored_telegraph_urls(us));
            }
            let unique = dedup_vec(u);
            if unique.is_empty() {
                return Err(JobError::validation(format!(
                    "第 {} 话尚未生成 Telegraph 页面，请使用 force 重新下载",
                    ch.ordinal
                )));
            }
            all_old_urls.extend(unique.iter().cloned());
            ch_old_urls.push((ch, unique));
        }

        let disp = manga_display_id(source, source_id);
        on_progress(&format!("⏳ 正在从现有 Telegraph 页面读取 {disp} 图片..."));
        let mut ch_images = Vec::with_capacity(ch_old_urls.len());
        for (ch, urls) in ch_old_urls {
            let mut imgs = Vec::new();
            for old_u in urls {
                for img in tgc.get_page_images(&old_u).await? {
                    if !imgs.contains(&img) {
                        imgs.push(img);
                    }
                }
            }
            if imgs.is_empty() {
                return Err(JobError::validation(format!(
                    "无法从第 {} 话现有 Telegraph 页面读取图片（可能已被删除），请使用 force 重新下载",
                    ch.ordinal
                )));
            }
            ch_images.push((ch, imgs));
        }

        on_progress(&format!(
            "⏳ 正在重新生成 {disp} 的 Telegraph 页面（共 {} 话）...",
            ch_images.len()
        ));

        let mut created_urls = Vec::new();
        let mut new_ch_refs = Vec::new();
        let mut new_ch_updates = Vec::new();
        let mut domain_chs = Vec::new();

        let publish_res: Result<(i64, Option<String>), JobError> = async {
            for (ch, imgs) in &ch_images {
                let page_res = tgc
                    .create_chapter_page(&info.manga.title, &ch.title, ch.ordinal, imgs)
                    .await?;
                created_urls.extend(page_res.all_urls.iter().cloned());
                new_ch_refs.push(PublishChapterRef {
                    ordinal: ch.ordinal,
                    title: ch.title.clone(),
                    telegraph_url: page_res.primary_url.clone(),
                });
                domain_chs.push(Chapter {
                    source_id: ch.source_id.clone(),
                    ordinal: ch.ordinal,
                    title: ch.title.clone(),
                    pages: vec![],
                    telegraph_url: Some(page_res.primary_url.clone()),
                });
                new_ch_updates.push((ch.id, page_res.primary_url, page_res.all_urls));
            }

            let authors: Vec<String> =
                serde_json::from_str(&info.manga.authors).unwrap_or_default();
            let tags: Vec<String> = serde_json::from_str(&info.manga.tags).unwrap_or_default();
            let new_index = if new_ch_refs.len() > 1 {
                let idx_links: Vec<IndexChapterLink> = new_ch_refs
                    .iter()
                    .map(|c| IndexChapterLink {
                        ordinal: c.ordinal,
                        title: c.title.clone(),
                        telegraph_url: c.telegraph_url.clone(),
                    })
                    .collect();
                let u = tgc
                    .create_index_page(
                        &info.manga.title,
                        &authors,
                        &tags,
                        source_id,
                        &idx_links,
                        source,
                    )
                    .await?;
                created_urls.push(u.clone());
                Some(u)
            } else {
                None
            };

            let delay = publish_delay.max(0.0);
            let unique_cnt = dedup_vec(created_urls.clone()).len();
            if delay > 0.0 {
                on_progress(&format!(
                    "⏳ 已重新生成 {unique_cnt} 篇 Telegraph 页面，等待 {delay:.0}s 后发布到频道..."
                ));
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            on_progress("⏳ 正在发布新链接到频道...");
            let updated_manga = Manga {
                source: source.to_string(),
                source_id: source_id.to_string(),
                title: info.manga.title.clone(),
                authors,
                chapters: domain_chs,
                cover_url: info.manga.cover_url.clone(),
                tags,
                index_url: new_index.clone(),
            };
            let active_tags = self
                .db
                .get_channel_default_tags(&publisher.default_tags);
            let live_publisher = publisher.clone().with_default_tags(active_tags);
            let new_msg_id = live_publisher
                .publish(
                    &updated_manga,
                    &new_ch_refs,
                    chat_id,
                    Some(tgc.http()),
                    None,
                )
                .await?;
            Ok((new_msg_id, new_index))
        }
        .await;

        let (new_msg_id, new_index) = match publish_res {
            Ok(pair) => pair,
            Err(e) => {
                if !created_urls.is_empty() {
                    let unique = dedup_vec(created_urls);
                    let _ = tgc.delete_pages(&unique).await;
                }
                return Err(e);
            }
        };

        let target_task_id = info
            .tasks
            .iter()
            .find(|t| t.status == "COMPLETED")
            .or_else(|| info.tasks.iter().find(|t| t.status != "FAILED"))
            .or_else(|| info.tasks.first())
            .map(|t| t.id.as_str());
        if target_task_id.is_none() {
            warn!(source, source_id, new_msg_id, "republish_missing_task_row_for_channel_msg");
        }
        self.db.apply_republish_updates(
            info.manga.id,
            &new_ch_updates,
            new_index.as_deref(),
            target_task_id,
            new_msg_id,
        )?;

        let old_msg_ids: Vec<i64> = {
            let mut seen = BTreeSet::new();
            info.tasks
                .iter()
                .filter_map(|t| t.channel_message_id)
                .filter(|&id| id != new_msg_id && seen.insert(id))
                .collect()
        };
        let (del_ch, fail_ch, reason) =
            delete_channel_messages(Some(&publisher.tg), &publisher.channel_id, &old_msg_ids).await;

        let new_set: HashSet<String> = created_urls.iter().cloned().collect();
        let old_to_del: Vec<String> = dedup_vec(all_old_urls)
            .into_iter()
            .filter(|u| !new_set.contains(u))
            .collect();
        let mut del_tg = 0usize;
        let mut kept_old = false;
        if !old_to_del.is_empty() {
            if fail_ch == 0 {
                del_tg = tgc.delete_pages(&old_to_del).await;
            } else {
                kept_old = true;
            }
        }
        self.syncer.sync_to_r2(&self.db).await;

        Ok(RepublishResult {
            source: source.to_string(),
            source_id: source_id.to_string(),
            title: info.manga.title,
            new_telegraph_count: new_set.len(),
            new_preview_url: new_ch_refs[0].telegraph_url.clone(),
            new_index_url: new_index,
            new_channel_message_id: new_msg_id,
            deleted_channel_msgs: del_ch,
            failed_channel_msgs: fail_ch,
            channel_delete_reason: reason,
            deleted_telegraph_count: del_tg,
            kept_old_telegraph: kept_old,
        })
    }
}

fn stored_telegraph_urls(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return vec![];
    }
    if trimmed.starts_with('[') {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
            return arr
                .into_iter()
                .filter_map(|v| v.as_str().and_then(is_valid_telegraph_url))
                .collect();
        }
        return vec![];
    }
    is_valid_telegraph_url(trimmed).into_iter().collect()
}

fn dedup_vec(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

async fn delete_channel_messages(
    tg: Option<&TgClient>,
    channel_id: &str,
    msg_ids: &[i64],
) -> (usize, usize, Option<String>) {
    let (Some(tg), Some(target)) = (tg, normalize_chat_target(channel_id)) else {
        return (0, 0, None);
    };
    if msg_ids.is_empty() {
        return (0, 0, None);
    }
    let mut deleted = 0usize;
    let mut failed = 0usize;
    let mut reason: Option<String> = None;

    for &mid in msg_ids {
        let mut res = tg.delete_message(&target, mid).await;
        if let Err(ref e) = res {
            if let Some(wait) = e.retry_after {
                tokio::time::sleep(Duration::from_secs(wait.min(30))).await;
                res = tg.delete_message(&target, mid).await;
            }
        }
        match res {
            Ok(()) => deleted += 1,
            Err(e) if e.is_not_found() => {
                info!(message_id = mid, "channel_msg_already_deleted");
            }
            Err(e) => {
                failed += 1;
                if e.is_cant_delete_or_rights() && reason.is_none() {
                    reason = Some(
                        "受 Telegram 限制（如缺少『删除消息』权限或消息发送已超过 48 小时），需在频道手动清理"
                            .to_string(),
                    );
                }
                warn!(message_id = mid, error = %e, "delete_channel_msg_failed");
            }
        }
    }
    (deleted, failed, reason)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn remove_items(paths: Vec<PathBuf>) -> usize {
    let mut count = 0usize;
    for p in paths {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let ok = if meta.is_dir() {
            fs::remove_dir_all(&p).is_ok()
        } else if meta.is_file() {
            fs::remove_file(&p).is_ok()
        } else {
            false
        };
        if ok {
            count += 1;
        }
    }
    count
}

fn delete_local_cache(root: &Path, source: &str, source_id: &str, task_ids: &[String]) -> usize {
    if !root.is_dir() {
        return 0;
    }
    let mut candidates = Vec::new();
    let staging = root.join("staging");
    if is_real_dir(&staging) {
        for tid in task_ids {
            if task_id_hex_re().is_match(tid) {
                candidates.push(staging.join(tid));
                candidates.push(staging.join(format!("task_{tid}")));
            }
        }
    }
    let id_comp = id_component(source_id);
    let mut markers = vec![format!("[{}-{id_comp}]", id_component(source))];
    let mut legacy = Vec::new();
    if !GALLERY_SOURCES.contains(&source) {
        markers.push(format!("[{id_comp}]"));
        markers.push(format!("[JM{source_id}]"));
        markers.push(format!("_JM{source_id}"));
        legacy.push(format!("JM{source_id}"));
        legacy.push(source_id.to_string());
    }
    for dir in [
        root.to_path_buf(),
        root.join("library"),
        root.join("download"),
    ] {
        if !is_real_dir(&dir) {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let name = match p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("cbz") | Some("zip") => p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string(),
                    _ => p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string(),
                };
                if legacy.contains(&name) || markers.iter().any(|m| name.ends_with(m)) {
                    candidates.push(p);
                }
            }
        }
    }
    remove_items(candidates)
}

fn clear_storage_subdirs(root: &Path) -> usize {
    let mut candidates = Vec::new();
    for name in ["staging", "library", "download"] {
        let sub = root.join(name);
        if is_real_dir(&sub) {
            if let Ok(entries) = fs::read_dir(&sub) {
                for e in entries.flatten() {
                    candidates.push(e.path());
                }
            }
        }
    }
    remove_items(candidates)
}
