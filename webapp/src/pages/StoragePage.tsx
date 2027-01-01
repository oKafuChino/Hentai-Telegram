import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "../api/client";
import { StatusBadge, formatTimestamp } from "../components/common";
import { hapticLight, hapticNotify } from "../telegram";
import type {
  AdminJob,
  FullLibrarySyncResult,
  MultiStorageStatus,
  PullFromCloudResult,
  StorageScanReport,
  StorageTarget,
  SyncDirection,
} from "../types";

function formatBytes(bytes?: number | null): string {
  if (bytes == null || bytes < 0) return "--";
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(2)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}

const DIRECTION_LABELS: Record<string, string> = {
  primary_to_backup: "主库 → 备库",
  bidirectional: "双向补齐",
  local_to_cloud: "本地 → 云端",
  cloud_to_local: "云端 → 本地",
};

export function StoragePage({
  onToast,
  onRefreshMe,
}: {
  onToast: (msg: string) => void;
  onRefreshMe?: () => void;
}) {
  const [status, setStatus] = useState<MultiStorageStatus | null>(null);
  const [draft, setDraft] = useState<{
    local_enabled: boolean;
    cloud_enabled: boolean;
    primary: StorageTarget;
    backup_enabled: boolean;
    backup_media: boolean;
  } | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);

  const [scanReport, setScanReport] = useState<StorageScanReport | null>(null);
  const [scanning, setScanning] = useState(false);

  const [syncDirection, setSyncDirection] = useState<SyncDirection>("primary_to_backup");
  const [syncIncludeMedia, setSyncIncludeMedia] = useState(true);
  const [syncJob, setSyncJob] = useState<AdminJob | null>(null);
  const [lastSyncResult, setLastSyncResult] = useState<FullLibrarySyncResult | null>(null);

  const [pullIncludeBackup, setPullIncludeBackup] = useState(true);
  const [pullOverwrite, setPullOverwrite] = useState(false);
  const [pullRestoreDb, setPullRestoreDb] = useState(false);
  const [pullJob, setPullJob] = useState<AdminJob | null>(null);
  const [lastPullResult, setLastPullResult] = useState<PullFromCloudResult | null>(null);

  const [backingUp, setBackingUp] = useState(false);
  const [cleaningStaging, setCleaningStaging] = useState(false);

  const [showRestoreModal, setShowRestoreModal] = useState(false);
  const [restoreTarget, setRestoreTarget] = useState<"auto" | "local" | "cloud">("auto");
  const [restoreOverwrite, setRestoreOverwrite] = useState(false);
  const [restoring, setRestoring] = useState(false);

  const syncPollRef = useRef<number | null>(null);
  const pullPollRef = useRef<number | null>(null);
  const storageReqIdRef = useRef(0);
  const dirtyRef = useRef(false);
  const startingSyncRef = useRef(false);
  const startingPullRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (syncPollRef.current !== null) {
        window.clearInterval(syncPollRef.current);
        syncPollRef.current = null;
      }
      if (pullPollRef.current !== null) {
        window.clearInterval(pullPollRef.current);
        pullPollRef.current = null;
      }
    };
  }, []);

  const loadStorage = async (silent = false, forceResetDraft = false) => {
    const reqId = ++storageReqIdRef.current;
    if (!silent) setLoading(true);
    try {
      const res = await api.getStorage();
      if (!mountedRef.current || reqId !== storageReqIdRef.current) return;
      setStatus(res);
      if (forceResetDraft || !dirtyRef.current) {
        setDraft({ ...res.config });
        dirtyRef.current = false;
      }
    } catch (err) {
      if (mountedRef.current && reqId === storageReqIdRef.current && !silent) {
        onToast(err instanceof Error ? err.message : "加载存储信息失败");
      }
    } finally {
      if (mountedRef.current && reqId === storageReqIdRef.current && !silent) setLoading(false);
    }
  };

  useEffect(() => {
    loadStorage();
  }, []);

  const handleSaveConfig = async () => {
    if (!draft) return;
    hapticLight();
    setSaving(true);
    try {
      const res = await api.updateStorage(draft);
      storageReqIdRef.current += 1;
      dirtyRef.current = false;
      if (!mountedRef.current) return;
      setStatus(res);
      setDraft({ ...res.config });
      hapticNotify("success");
      onToast(
        res.effective_backup
          ? `已保存：主用${res.effective_primary === "local" ? "本地存储" : "云端对象存储"}，备用${
              res.effective_backup === "local" ? "本地存储" : "云端对象存储"
            }`
          : `已保存：仅使用${res.effective_primary === "local" ? "本地存储" : "云端对象存储"}`,
      );
      onRefreshMe?.();
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "保存存储策略失败");
    } finally {
      if (mountedRef.current) setSaving(false);
    }
  };

  const handleScan = async (includeCloud = true) => {
    hapticLight();
    setScanning(true);
    try {
      const res = await api.scanStorage(includeCloud);
      if (!mountedRef.current) return;
      setScanReport(res);
      hapticNotify("success");
      if (res.cloud_error) {
        onToast(`本地扫描完成，云端扫描提示：${res.cloud_error}`);
      } else if (res.cloud_scanned) {
        onToast(
          `扫描完成：一致 ${res.in_sync_count} · 仅本地 ${res.local_only_count} · 仅云端 ${res.cloud_only_count}`,
        );
      } else {
        onToast(`本地扫描完成：共 ${res.local_file_count} 个图片文件`);
      }
      loadStorage(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "扫描存储库失败");
    } finally {
      if (mountedRef.current) setScanning(false);
    }
  };

  const handleOneClickSync = async () => {
    if (
      startingSyncRef.current ||
      startingPullRef.current ||
      syncJob?.status === "RUNNING" ||
      pullJob?.status === "RUNNING"
    ) {
      return;
    }
    startingSyncRef.current = true;
    hapticLight();
    try {
      const job = await api.syncLibrary({
        include_media: syncIncludeMedia,
        direction: syncDirection,
      });
      if (!mountedRef.current) return;
      setSyncJob(job);
      setLastSyncResult(null);
      if (syncPollRef.current !== null) {
        window.clearInterval(syncPollRef.current);
      }
      let syncErrs = 0;
      let syncInFlight = false;
      syncPollRef.current = window.setInterval(async () => {
        if (syncInFlight) return;
        syncInFlight = true;
        try {
          const latest = await api.getJob(job.id);
          syncErrs = 0;
          if (!mountedRef.current) return;
          setSyncJob(latest);
          if (latest.status !== "RUNNING") {
            if (syncPollRef.current !== null) {
              window.clearInterval(syncPollRef.current);
              syncPollRef.current = null;
            }
            if (latest.status === "COMPLETED") {
              const result = latest.result as FullLibrarySyncResult | null;
              setLastSyncResult(result);
              hapticNotify(result?.ok === false ? "warning" : "success");
              onToast(latest.progress || "漫画库同步完成");
              loadStorage(true);
              if (status?.cloud_available && syncIncludeMedia) {
                api.scanStorage(true)
                  .then((r) => {
                    if (mountedRef.current) setScanReport(r);
                  })
                  .catch(() => {});
              }
            } else {
              hapticNotify("error");
              onToast(latest.error || "同步失败");
            }
          }
        } catch {
          syncErrs += 1;
          if (syncErrs >= 3 && syncPollRef.current !== null) {
            window.clearInterval(syncPollRef.current);
            syncPollRef.current = null;
            if (mountedRef.current) onToast("同步进度轮询中断，请稍后刷新查看");
          }
        } finally {
          syncInFlight = false;
        }
      }, 1000);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "启动同步失败");
    } finally {
      startingSyncRef.current = false;
    }
  };

  const handlePullAllFromCloud = async () => {
    if (
      startingPullRef.current ||
      startingSyncRef.current ||
      pullJob?.status === "RUNNING" ||
      syncJob?.status === "RUNNING"
    ) {
      return;
    }
    startingPullRef.current = true;
    hapticLight();
    try {
      const job = await api.pullAllFromCloud({
        overwrite: pullOverwrite,
        include_backup: pullIncludeBackup,
        restore_db: pullRestoreDb,
      });
      if (!mountedRef.current) return;
      setPullJob(job);
      setLastPullResult(null);
      if (pullPollRef.current !== null) {
        window.clearInterval(pullPollRef.current);
      }
      let pullErrs = 0;
      let pullInFlight = false;
      pullPollRef.current = window.setInterval(async () => {
        if (pullInFlight) return;
        pullInFlight = true;
        try {
          const latest = await api.getJob(job.id);
          pullErrs = 0;
          if (!mountedRef.current) return;
          setPullJob(latest);
          if (latest.status !== "RUNNING") {
            if (pullPollRef.current !== null) {
              window.clearInterval(pullPollRef.current);
              pullPollRef.current = null;
            }
            if (latest.status === "COMPLETED") {
              const result = latest.result as PullFromCloudResult | null;
              setLastPullResult(result);
              hapticNotify(result?.ok === false ? "warning" : "success");
              onToast(latest.progress || "云端漫画文件拉取完成");
              loadStorage(true);
              if (status?.cloud_available) {
                api.scanStorage(true)
                  .then((r) => {
                    if (mountedRef.current) setScanReport(r);
                  })
                  .catch(() => {});
              }
            } else {
              hapticNotify("error");
              onToast(latest.error || "拉取失败");
            }
          }
        } catch {
          pullErrs += 1;
          if (pullErrs >= 3 && pullPollRef.current !== null) {
            window.clearInterval(pullPollRef.current);
            pullPollRef.current = null;
            if (mountedRef.current) onToast("拉取进度轮询中断，请稍后刷新查看");
          }
        } finally {
          pullInFlight = false;
        }
      }, 1000);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "启动拉取失败");
    } finally {
      startingPullRef.current = false;
    }
  };

  const handleQuickBackup = async () => {
    if (backingUp) return;
    hapticLight();
    setBackingUp(true);
    try {
      const res = await api.backupR2();
      const summary =
        Array.isArray(res.results) && res.results.length > 0
          ? res.results
              .map((r) => `${r.target === "cloud" ? "云端" : "本地"}${r.ok ? "✓" : "✗"}`)
              .join(" / ")
          : res.key;
      if (res.ok === false) {
        hapticNotify("error");
        onToast(`元数据备份失败（${summary}）`);
      } else {
        hapticNotify("success");
        onToast(`元数据备份完成：${res.manga_count} 本（${summary}）`);
      }
      loadStorage(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "备份失败");
    } finally {
      setBackingUp(false);
    }
  };

  const handleCleanupStaging = async () => {
    hapticLight();
    setCleaningStaging(true);
    try {
      const res = await api.cleanupStaging();
      hapticNotify("success");
      onToast(`已清理 ${res.removed_entries} 项孤立缓存，释放 ${formatBytes(res.freed_bytes)}`);
      loadStorage(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "清理缓存失败");
    } finally {
      setCleaningStaging(false);
    }
  };

  const handleRestore = async () => {
    hapticLight();
    setRestoring(true);
    try {
      const res = await api.restoreLibrary({
        target: restoreTarget,
        overwrite: restoreOverwrite,
      });
      hapticNotify("success");
      setShowRestoreModal(false);
      const srcLabel = res.source_target === "local" ? "本地存储" : "云端对象存储";
      const fb = res.fallback_used ? "（已自动回退备用库）" : "";
      onToast(`已从${srcLabel}恢复 ${res.imported_manga} 本（跳过 ${res.skipped_manga} 本）${fb}`);
      loadStorage(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "恢复失败");
    } finally {
      setRestoring(false);
    }
  };

  if (loading && !status) {
    return <div class="card empty-state">正在加载存储管理...</div>;
  }

  if (!status || !draft) {
    return (
      <div class="card empty-state">
        <div style={{ marginBottom: "10px" }}>无法获取存储配置信息</div>
        <button class="btn btn-primary btn-sm" onClick={() => loadStorage()}>
          重试
        </button>
      </div>
    );
  }

  const dualReady = status.config.local_enabled && status.config.cloud_enabled && status.cloud_available;
  const inv = status.local_inventory;
  const isSyncing = syncJob?.status === "RUNNING";
  const isPulling = pullJob?.status === "RUNNING";

  return (
    <div>
      <div class="kpi-grid">
        <div class="kpi-card">
          <div class="kpi-label">存储模式</div>
          <div class="kpi-value" style={{ fontSize: "17px", paddingTop: "2px" }}>
            {status.mode === "dual"
              ? "双库共用"
              : status.mode === "cloud"
                ? "单库 · 云端"
                : "单库 · 本地"}
          </div>
          <div class="kpi-sub">
            主：{status.effective_primary === "local" ? "本地存储" : "云端对象存储"}
            {status.effective_backup
              ? ` · 备：${status.effective_backup === "local" ? "本地" : "云端"}`
              : ""}
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-label">本地图片库</div>
          <div class="kpi-value" style={{ fontSize: "18px", paddingTop: "2px" }}>
            {inv ? formatBytes(inv.total_bytes) : "--"}
          </div>
          <div class="kpi-sub">
            {inv ? `${inv.file_count} 个文件 · ${inv.manga_dir_count} 本目录` : "暂无统计"}
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-label">磁盘剩余空间</div>
          <div class="kpi-value" style={{ fontSize: "18px", paddingTop: "2px" }}>
            {status.disk?.free_gb != null ? `${status.disk.free_gb}G` : "--"}
          </div>
          <div class="kpi-sub">
            {status.disk?.total_gb != null
              ? `共 ${status.disk.total_gb}G（已用 ${status.disk.used_percent}%）`
              : "磁盘统计不可用"}
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-label">云端对象存储</div>
          <div class="kpi-value" style={{ fontSize: "17px", paddingTop: "2px" }}>
            {status.cloud_available && status.cloud
              ? scanReport?.cloud_scanned
                ? formatBytes(scanReport.cloud_total_bytes)
                : status.cloud.bucket
              : "未配置"}
          </div>
          <div class="kpi-sub truncate">
            {status.cloud_available && status.cloud
              ? scanReport?.cloud_scanned
                ? `${scanReport.cloud_file_count} 个图片对象 · ${status.cloud.region}`
                : `${status.cloud.region} · 点扫描查看体积`
              : "未配置 S3/R2 环境变量"}
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-label">本地元数据备份</div>
          <div class="kpi-value" style={{ fontSize: "17px", paddingTop: "2px" }}>
            {status.local?.backup_exists ? formatBytes(status.local.backup_size_bytes) : "未生成"}
          </div>
          <div class="kpi-sub">
            {status.local?.backup_updated_at
              ? formatTimestamp(status.local.backup_updated_at)
              : "点击同步或备份生成"}
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-label">临时缓存 (staging)</div>
          <div class="kpi-value" style={{ fontSize: "17px", paddingTop: "2px" }}>
            {inv ? formatBytes(inv.staging_bytes) : "--"}
          </div>
          <div class="kpi-sub">{inv ? `${inv.staging_file_count} 个临时文件` : "暂无统计"}</div>
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">一键同步漫画库</h2>
          {scanReport?.cloud_scanned && (
            <span
              class={`badge ${
                scanReport.local_only_count === 0 && scanReport.cloud_only_count === 0
                  ? "badge-ok"
                  : "badge-warn"
              }`}
            >
              {scanReport.local_only_count === 0 && scanReport.cloud_only_count === 0
                ? "两端已一致"
                : `待补齐：本地+${scanReport.local_only_count} / 云端+${scanReport.cloud_only_count}`}
            </span>
          )}
        </div>

        <p class="top-sub" style={{ margin: "0 0 10px" }}>
          将数据库漫画库元数据 (<code>library.json</code>) 一键同步至全部已启用存储库；双库同时启用时，还可按所选方向增量补齐缺失的漫画图片文件。
        </p>

        {dualReady && (
          <div style={{ marginBottom: "10px" }}>
            <div class="top-sub" style={{ marginBottom: "6px" }}>图片同步方向：</div>
            <div class="chips" style={{ marginBottom: "8px" }}>
              {(
                [
                  { id: "primary_to_backup", label: "主库 → 备库" },
                  { id: "bidirectional", label: "双向补齐" },
                  { id: "local_to_cloud", label: "本地 → 云端" },
                  { id: "cloud_to_local", label: "云端 → 本地" },
                ] as const
              ).map((opt) => (
                <button
                  key={opt.id}
                  type="button"
                  class={`chip ${syncDirection === opt.id ? "active" : ""}`}
                  disabled={isSyncing}
                  onClick={() => setSyncDirection(opt.id)}
                >
                  {opt.label}
                </button>
              ))}
            </div>
            <label class="row" style={{ gap: "8px", fontSize: "13px", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={syncIncludeMedia}
                disabled={isSyncing}
                onChange={(e) => setSyncIncludeMedia((e.target as HTMLInputElement).checked)}
              />
              <span>同时同步缺失的漫画图片文件（自动跳过两端均已存在的文件）</span>
            </label>
          </div>
        )}

        <div class="row wrap" style={{ gap: "8px" }}>
          <button
            class="btn btn-primary"
            disabled={isSyncing || isPulling}
            onClick={handleOneClickSync}
          >
            {isSyncing ? "同步中..." : "一键同步漫画库"}
          </button>
          <button
            class="btn btn-sm"
            disabled={scanning || isSyncing || isPulling}
            onClick={() => handleScan(status.cloud_available)}
          >
            {scanning ? "扫描中..." : status.cloud_available ? "扫描两端差异" : "刷新本地统计"}
          </button>
        </div>

        {syncJob && (
          <div
            style={{
              marginTop: "12px",
              padding: "10px",
              borderRadius: "10px",
              background: "var(--bg)",
              border: "1px solid var(--sep)",
            }}
          >
            <div class="row-between wrap" style={{ marginBottom: "6px" }}>
              <strong style={{ fontSize: "13px" }}>
                {syncJob.status === "RUNNING" ? "正在执行同步..." : "同步结果"}
              </strong>
              <StatusBadge status={syncJob.status} />
            </div>
            <div class="top-sub" style={{ marginBottom: syncJob.status === "RUNNING" ? "6px" : 0 }}>
              {syncJob.error || syncJob.progress}
            </div>
            {syncJob.status === "RUNNING" && (
              <div class="progress-track">
                <div class="progress-fill" style={{ width: "65%" }} />
              </div>
            )}
            {lastSyncResult && (
              <div style={{ marginTop: "8px", fontSize: "12px" }}>
                <div class="row wrap" style={{ gap: "6px", marginBottom: "4px" }}>
                  <span class="badge badge-muted">元数据 {lastSyncResult.metadata.manga_count} 本</span>
                  <span class="badge badge-muted">耗时 {(lastSyncResult.elapsed_ms / 1000).toFixed(1)}s</span>
                  {lastSyncResult.metadata.results.map((r) => (
                    <span
                      key={r.target}
                      class={`badge ${r.ok ? "badge-ok" : "badge-danger"}`}
                    >
                      {r.target === "cloud" ? "云端" : "本地"}（{r.role === "primary" ? "主" : "备"}）
                      {r.ok ? " ✓" : " ✗"}
                    </span>
                  ))}
                </div>
                {lastSyncResult.media && (
                  <div class="top-sub">
                    {lastSyncResult.media.skipped_reason ? (
                      <>图片同步已跳过：{lastSyncResult.media.skipped_reason}</>
                    ) : (
                      <>
                        图片同步（{DIRECTION_LABELS[lastSyncResult.media.direction] || lastSyncResult.media.direction}）：
                        上传 {lastSyncResult.media.copied_to_cloud} · 拉取 {lastSyncResult.media.copied_to_local} ·
                        跳过 {lastSyncResult.media.skipped_existing} · 失败 {lastSyncResult.media.failed_count} ·
                        传输 {formatBytes(lastSyncResult.media.bytes_transferred)}
                      </>
                    )}
                  </div>
                )}
                {lastSyncResult.media && lastSyncResult.media.errors.length > 0 && (
                  <div class="log-box" style={{ marginTop: "6px", maxHeight: "120px" }}>
                    {lastSyncResult.media.errors.join("\n")}
                  </div>
                )}
              </div>
            )}
          </div>
        )}

        {scanReport && (
          <div
            style={{
              marginTop: "12px",
              padding: "10px",
              borderRadius: "10px",
              background: "var(--bg)",
              border: "1px solid var(--sep)",
              fontSize: "12px",
            }}
          >
            <div class="row-between wrap" style={{ marginBottom: "4px" }}>
              <strong>最近扫描结果</strong>
              <span class="top-sub">{formatTimestamp(scanReport.scanned_at)}</span>
            </div>
            <div class="top-sub">
              本地：{scanReport.local_file_count} 个文件 ({formatBytes(scanReport.local_total_bytes)}) ·
              云端：
              {scanReport.cloud_scanned
                ? `${scanReport.cloud_file_count} 个文件 (${formatBytes(scanReport.cloud_total_bytes)})`
                : scanReport.cloud_error || "未扫描"}
            </div>
            {scanReport.cloud_scanned && (
              <div class="top-sub" style={{ marginTop: "2px" }}>
                两端一致：{scanReport.in_sync_count} · 仅本地：{scanReport.local_only_count} (
                {formatBytes(scanReport.local_only_bytes)}) · 仅云端：{scanReport.cloud_only_count} (
                {formatBytes(scanReport.cloud_only_bytes)})
                {scanReport.cloud_backup_exists != null
                  ? ` · 云端元数据备份：${
                      scanReport.cloud_backup_exists
                        ? formatBytes(scanReport.cloud_backup_size_bytes)
                        : "未生成"
                    }`
                  : ""}
                {scanReport.truncated ? " · 已达单次扫描上限" : ""}
              </div>
            )}
          </div>
        )}
      </div>

      {status.cloud_available && (
        <div class="card">
          <div class="card-header">
            <h2 class="card-title">从云端拉取全部漫画到本地</h2>
            <span class="badge badge-info">离线全量备份</span>
          </div>
          <p class="top-sub" style={{ margin: "0 0 10px" }}>
            扫描云端对象存储（{status.cloud?.bucket || "S3/R2"}）中的全部漫画图片并保存至本地{" "}
            <code class="mono">STORAGE_ROOT/library/</code>。即使当前已关闭云端上传，只要配置了对象存储凭据即可一键拉取。
          </p>

          <div style={{ marginBottom: "10px" }}>
            <label class="switch-row">
              <div>
                <strong>同时拉取云端元数据备份</strong>
                <div class="top-sub">将云端 library.json 同步保存到本地 _backup/library.json</div>
              </div>
              <input
                type="checkbox"
                checked={pullIncludeBackup}
                disabled={isPulling}
                onChange={(e) => setPullIncludeBackup((e.target as HTMLInputElement).checked)}
              />
            </label>
            <label class="switch-row">
              <div>
                <strong>覆盖本地已存在的同名文件</strong>
                <div class="top-sub">关闭时仅拉取缺失或大小不一致的文件（自动修复损坏文件）</div>
              </div>
              <input
                type="checkbox"
                checked={pullOverwrite}
                disabled={isPulling}
                onChange={(e) => setPullOverwrite((e.target as HTMLInputElement).checked)}
              />
            </label>
            <label class="switch-row">
              <div>
                <strong>同时将云端元数据导入本地数据库</strong>
                <div class="top-sub">勾选后会将云端备份中的漫画记录合并至本地 SQLite</div>
              </div>
              <input
                type="checkbox"
                checked={pullRestoreDb}
                disabled={isPulling}
                onChange={(e) => setPullRestoreDb((e.target as HTMLInputElement).checked)}
              />
            </label>
          </div>

          <button
            class="btn btn-primary"
            disabled={isPulling || isSyncing || !status.local_available}
            onClick={handlePullAllFromCloud}
          >
            {isPulling ? "拉取中..." : "拉取云端全部到本地"}
          </button>

          {pullJob && (
            <div
              style={{
                marginTop: "12px",
                padding: "10px",
                borderRadius: "10px",
                background: "var(--bg)",
                border: "1px solid var(--sep)",
              }}
            >
              <div class="row-between wrap" style={{ marginBottom: "6px" }}>
                <strong style={{ fontSize: "13px" }}>
                  {pullJob.status === "RUNNING" ? "正在拉取云端文件..." : "拉取结果"}
                </strong>
                <StatusBadge status={pullJob.status} />
              </div>
              <div class="top-sub" style={{ marginBottom: pullJob.status === "RUNNING" ? "6px" : 0 }}>
                {pullJob.error || pullJob.progress}
              </div>
              {pullJob.status === "RUNNING" && (
                <div class="progress-track">
                  <div class="progress-fill" style={{ width: "65%" }} />
                </div>
              )}
              {lastPullResult && (
                <div style={{ marginTop: "8px", fontSize: "12px" }}>
                  <div class="row wrap" style={{ gap: "6px", marginBottom: "4px" }}>
                    <span class="badge badge-muted">扫描云端 {lastPullResult.scanned_cloud}</span>
                    <span class="badge badge-ok">下载 {lastPullResult.downloaded_files}</span>
                    {lastPullResult.overwritten_files > 0 && (
                      <span class="badge badge-warn">覆盖 {lastPullResult.overwritten_files}</span>
                    )}
                    <span class="badge badge-muted">跳过 {lastPullResult.skipped_existing}</span>
                    {lastPullResult.failed_count > 0 && (
                      <span class="badge badge-danger">失败 {lastPullResult.failed_count}</span>
                    )}
                  </div>
                  <div class="top-sub">
                    传输体积：{formatBytes(lastPullResult.bytes_transferred)} · 耗时{" "}
                    {(lastPullResult.elapsed_ms / 1000).toFixed(1)}s
                    {lastPullResult.backup_pulled
                      ? ` · 已拉取元数据备份 (${formatBytes(lastPullResult.backup_size_bytes)})`
                      : ""}
                    {lastPullResult.db_imported_manga != null
                      ? ` · 数据库导入 ${lastPullResult.db_imported_manga} 本（跳过 ${lastPullResult.db_skipped_manga ?? 0} 本）`
                      : ""}
                    {lastPullResult.truncated ? " · 已达单次扫描上限" : ""}
                  </div>
                  {lastPullResult.errors.length > 0 && (
                    <div class="log-box" style={{ marginTop: "6px", maxHeight: "120px" }}>
                      {lastPullResult.errors.join("\n")}
                    </div>
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      )}

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">多库共用与主备策略</h2>
          <button
            class="btn btn-sm"
            onClick={() => loadStorage(false, true)}
          >
            刷新
          </button>
        </div>

        <div class="list-item">
          <div class="row-between wrap" style={{ marginBottom: "6px" }}>
            <div>
              <strong>启用本地存储</strong>
              <div class="top-sub mono truncate" style={{ maxWidth: "280px" }}>
                {status.local?.root || "STORAGE_ROOT"}
              </div>
            </div>
            <label class="row" style={{ gap: "6px", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={draft.local_enabled}
                disabled={!status.local_available || (!draft.cloud_enabled && draft.local_enabled)}
                onChange={(e) => {
                  dirtyRef.current = true;
                  const checked = (e.target as HTMLInputElement).checked;
                  setDraft((prev) => {
                    if (!prev) return prev;
                    const nextPrimary = !checked && prev.primary === "local" ? "cloud" : prev.primary;
                    return { ...prev, local_enabled: checked, primary: nextPrimary };
                  });
                }}
              />
              <span class="top-sub">
                {draft.local_enabled
                  ? draft.primary === "local"
                    ? "主用"
                    : draft.backup_enabled && draft.cloud_enabled
                      ? "备用备份"
                      : "已启用"
                  : "已禁用"}
              </span>
            </label>
          </div>
          <div class="top-sub">
            {status.local?.public_url ? (
              <span class="mono truncate" style={{ display: "block" }}>
                公网图片地址：{status.local.public_url}
              </span>
            ) : (
              "未配置公网图片地址（主用本地时，Telegraph 图片会自动回退云端或 Catbox）"
            )}
          </div>
        </div>

        <div class="list-item">
          <div class="row-between wrap">
            <div>
              <strong>启用云端对象存储 (S3 / R2 / B2)</strong>
              <div class="top-sub">
                {status.cloud_available && status.cloud
                  ? `Bucket: ${status.cloud.bucket} (${status.cloud.region})`
                  : "未配置 S3/R2 环境变量"}
              </div>
            </div>
            <label class="row" style={{ gap: "6px", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={draft.cloud_enabled}
                disabled={!status.cloud_available || (!draft.local_enabled && draft.cloud_enabled)}
                onChange={(e) => {
                  dirtyRef.current = true;
                  const checked = (e.target as HTMLInputElement).checked;
                  setDraft((prev) => {
                    if (!prev) return prev;
                    const nextPrimary = !checked && prev.primary === "cloud" ? "local" : prev.primary;
                    return { ...prev, cloud_enabled: checked, primary: nextPrimary };
                  });
                }}
              />
              <span class="top-sub">
                {!status.cloud_available
                  ? "未配置"
                  : draft.cloud_enabled
                    ? draft.primary === "cloud"
                      ? "主用"
                      : draft.backup_enabled && draft.local_enabled
                        ? "备用备份"
                        : "已启用"
                    : "已禁用"}
              </span>
            </label>
          </div>
          {status.cloud?.key_prefix && (
            <div class="top-sub mono" style={{ marginTop: "4px" }}>
              前缀：{status.cloud.key_prefix} · 备份键：{status.cloud.backup_key}
            </div>
          )}
        </div>

        <div class="list-item">
          <div class="row-between wrap" style={{ gap: "8px" }}>
            <div>
              <strong>主要使用对象</strong>
              <div class="top-sub">另一个已启用的存储库将自动作为备用备份方式</div>
            </div>
            <div class="segmented">
              <button
                type="button"
                class={draft.primary === "local" ? "active" : ""}
                disabled={!draft.local_enabled}
                onClick={() => {
                  dirtyRef.current = true;
                  setDraft((prev) => (prev ? { ...prev, primary: "local" } : prev));
                }}
              >
                本地存储
              </button>
              <button
                type="button"
                class={draft.primary === "cloud" ? "active" : ""}
                disabled={!draft.cloud_enabled || !status.cloud_available}
                onClick={() => {
                  dirtyRef.current = true;
                  setDraft((prev) => (prev ? { ...prev, primary: "cloud" } : prev));
                }}
              >
                云端对象存储
              </button>
            </div>
          </div>
        </div>

        <div class="list-item">
          <label class="switch-row">
            <div>
              <strong>元数据自动备份至备用库</strong>
              <div class="top-sub">入库、编辑或删除后自动同步 library.json 至主库和备用库</div>
            </div>
            <input
              type="checkbox"
              checked={draft.backup_enabled}
              onChange={(e) => {
                dirtyRef.current = true;
                setDraft((prev) =>
                  prev ? { ...prev, backup_enabled: (e.target as HTMLInputElement).checked } : prev,
                );
              }}
            />
          </label>
          <label class="switch-row">
            <div>
              <strong>新下载图片自动备份至备用库</strong>
              <div class="top-sub">下载新漫画时同时将图片保存至主库与备用库</div>
            </div>
            <input
              type="checkbox"
              checked={draft.backup_media}
              onChange={(e) => {
                dirtyRef.current = true;
                setDraft((prev) =>
                  prev ? { ...prev, backup_media: (e.target as HTMLInputElement).checked } : prev,
                );
              }}
            />
          </label>
        </div>

        <div class="row wrap" style={{ marginTop: "10px", gap: "8px" }}>
          <button class="btn btn-primary btn-sm" disabled={saving} onClick={handleSaveConfig}>
            {saving ? "保存中..." : "保存存储策略"}
          </button>
          <button class="btn btn-sm" disabled={backingUp} onClick={handleQuickBackup}>
            {backingUp ? "备份中..." : "仅备份元数据"}
          </button>
          <button
            class="btn btn-sm"
            onClick={() => {
              hapticLight();
              setRestoreTarget("auto");
              setRestoreOverwrite(false);
              setShowRestoreModal(true);
            }}
          >
            从备份恢复
          </button>
          <button
            class="btn btn-sm"
            disabled={cleaningStaging || !status.local_available}
            onClick={handleCleanupStaging}
          >
            {cleaningStaging ? "清理中..." : "清理孤立缓存"}
          </button>
        </div>
      </div>

      {showRestoreModal && (
        <div class="modal-backdrop" onClick={() => !restoring && setShowRestoreModal(false)}>
          <div class="sheet" style={{ maxWidth: "460px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 8px", fontSize: "16px" }}>从备份恢复漫画库</h3>
            <p style={{ margin: "0 0 10px", color: "var(--hint)", fontSize: "12px" }}>
              选择「自动」时优先从当前主要使用对象读取备份；若主库不可用或无备份，将自动回退到备用库恢复。
            </p>
            <div style={{ marginBottom: "12px" }}>
              <div class="top-sub" style={{ marginBottom: "6px" }}>恢复来源：</div>
              <div class="segmented">
                {(
                  [
                    { id: "auto", label: "自动(主用优先)" },
                    { id: "local", label: "本地存储" },
                    { id: "cloud", label: "云端对象存储" },
                  ] as const
                ).map((opt) => (
                  <button
                    key={opt.id}
                    type="button"
                    class={restoreTarget === opt.id ? "active" : ""}
                    onClick={() => setRestoreTarget(opt.id)}
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            </div>
            <label
              class="row"
              style={{ gap: "8px", marginBottom: "14px", fontSize: "13px", cursor: "pointer" }}
            >
              <input
                type="checkbox"
                checked={restoreOverwrite}
                disabled={restoring}
                onChange={(e) => setRestoreOverwrite((e.target as HTMLInputElement).checked)}
              />
              <span>覆盖本地已存在的漫画记录（进行中的任务会自动跳过）</span>
            </label>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button class="btn" disabled={restoring} onClick={() => setShowRestoreModal(false)}>
                取消
              </button>
              <button class="btn btn-primary" disabled={restoring} onClick={handleRestore}>
                {restoring ? "恢复中..." : "开始恢复"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
