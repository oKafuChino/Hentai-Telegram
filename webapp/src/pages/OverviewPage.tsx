import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "../api/client";
import {
  ConfirmModal,
  SOURCE_META,
  StatusBadge,
  SvgDistributionBar,
  formatDuration,
  formatTimestamp,
  isTerminalStatus,
} from "../components/common";
import { hapticLight, hapticNotify, openExternalUrl } from "../telegram";
import type { MePayload, OverviewPayload, TabKey } from "../types";

export function OverviewPage({
  me,
  onNavigate,
  onToast,
}: {
  me: MePayload;
  onNavigate: (tab: TabKey) => void;
  onToast: (msg: string) => void;
}) {
  const [data, setData] = useState<OverviewPayload | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [confirmUpdate, setConfirmUpdate] = useState(false);
  const [channelTagsInput, setChannelTagsInput] = useState("");
  const [channelTagsSaved, setChannelTagsSaved] = useState<string[]>([]);
  const [channelTagsLoaded, setChannelTagsLoaded] = useState(false);
  const [savingChannelTags, setSavingChannelTags] = useState(false);
  const updatePollRef = useRef<number | null>(null);
  const syncPollRef = useRef<number | null>(null);
  const busyTaskIdsRef = useRef<Set<string>>(new Set());
  const busyActionRef = useRef<string | null>(null);
  const loadInFlightRef = useRef(false);
  const mountedRef = useRef(true);
  const loadReqIdRef = useRef(0);

  const setBusyActionSync = (next: string | null) => {
    busyActionRef.current = next;
    setBusyAction(next);
  };

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (updatePollRef.current !== null) {
        window.clearInterval(updatePollRef.current);
        updatePollRef.current = null;
      }
      if (syncPollRef.current !== null) {
        window.clearInterval(syncPollRef.current);
        syncPollRef.current = null;
      }
    };
  }, []);

  const load = async (silent = false) => {
    if (silent && loadInFlightRef.current) return;
    loadInFlightRef.current = true;
    const reqId = ++loadReqIdRef.current;
    if (!silent) setLoading(true);
    try {
      const res = await api.getOverview();
      if (!mountedRef.current || reqId !== loadReqIdRef.current) return;
      setData(res);
      setError(null);
    } catch (err) {
      if (!mountedRef.current || reqId !== loadReqIdRef.current) return;
      setError(err instanceof Error ? err.message : "加载总览失败");
    } finally {
      loadInFlightRef.current = false;
      if (mountedRef.current && reqId === loadReqIdRef.current) {
        setLoading(false);
      }
    }
  };

  useEffect(() => {
    load();
    api
      .getChannelTags()
      .then((res) => {
        if (!mountedRef.current) return;
        setChannelTagsSaved(res.default_tags);
        setChannelTagsInput(res.default_tags.join(", "));
        setChannelTagsLoaded(true);
      })
      .catch(() => {
        if (mountedRef.current) setChannelTagsLoaded(true);
      });
  }, []);

  const handleSaveChannelTags = async () => {
    if (savingChannelTags) return;
    hapticLight();
    setSavingChannelTags(true);
    try {
      const res = await api.updateChannelTags(channelTagsInput);
      if (!mountedRef.current) return;
      setChannelTagsSaved(res.default_tags);
      setChannelTagsInput(res.default_tags.join(", "));
      hapticNotify("success");
      onToast(
        res.default_tags.length > 0
          ? `已保存频道默认标签：${res.default_tags.map((t) => `#${t.replace(/\s+/g, "_")}`).join(" ")}`
          : "已清空频道默认标签",
      );
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "保存默认标签失败");
    } finally {
      if (mountedRef.current) setSavingChannelTags(false);
    }
  };

  useEffect(() => {
    const hasActive = (data?.stats.active_tasks || 0) > 0 || (data?.stats.active_batches || 0) > 0;
    const ms = hasActive ? 2500 : 12000;
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        load(true);
      }
    }, ms);
    return () => window.clearInterval(timer);
  }, [data?.stats.active_tasks, data?.stats.active_batches]);

  const handleQuickSync = async () => {
    if (busyActionRef.current) return;
    hapticLight();
    setBusyActionSync("sync");
    try {
      const job = await api.syncLibrary({
        include_media: true,
        direction: "primary_to_backup",
      });
      if (!mountedRef.current) return;
      onToast(job.progress || "已启动一键同步漫画库...");
      if (syncPollRef.current !== null) {
        window.clearInterval(syncPollRef.current);
      }
      let pollErrs = 0;
      let pollInFlight = false;
      syncPollRef.current = window.setInterval(async () => {
        if (pollInFlight) return;
        pollInFlight = true;
        try {
          const latest = await api.getJob(job.id);
          pollErrs = 0;
          if (latest.status !== "RUNNING") {
            if (syncPollRef.current !== null) {
              window.clearInterval(syncPollRef.current);
              syncPollRef.current = null;
            }
            if (!mountedRef.current) return;
            setBusyActionSync(null);
            if (latest.status === "COMPLETED") {
              hapticNotify("success");
              onToast(latest.progress || "漫画库同步完成");
            } else {
              hapticNotify("error");
              onToast(latest.error || "漫画库同步失败");
            }
          }
        } catch {
          pollErrs += 1;
          if (pollErrs >= 3) {
            if (syncPollRef.current !== null) {
              window.clearInterval(syncPollRef.current);
              syncPollRef.current = null;
            }
            if (mountedRef.current) {
              setBusyActionSync(null);
              onToast("同步进度查询中断，请稍后刷新查看");
            }
          }
        } finally {
          pollInFlight = false;
        }
      }, 1000);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "启动同步失败");
      setBusyActionSync(null);
    }
  };

  const handleBackup = async () => {
    if (busyActionRef.current) return;
    hapticLight();
    setBusyActionSync("backup");
    try {
      const res = await api.backupR2();
      if (!mountedRef.current) return;
      const summary = Array.isArray(res.results) && res.results.length > 0
        ? res.results
            .map((r) => `${r.target === "cloud" ? "云端" : "本地"}${r.ok ? "✓" : "✗"}`)
            .join(" / ")
        : res.key;
      if (res.ok === false) {
        hapticNotify("error");
        onToast(`漫画库备份失败（${summary}）`);
      } else {
        hapticNotify("success");
        onToast(`漫画库备份完成：${res.manga_count} 本（${summary}）`);
      }
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "备份失败");
    } finally {
      if (mountedRef.current) setBusyActionSync(null);
    }
  };

  const handleProbeChannel = async () => {
    if (busyActionRef.current) return;
    hapticLight();
    setBusyActionSync("channel");
    try {
      const probes = await api.runNodeProbes(true);
      if (!mountedRef.current) return;
      if (probes.channel.ok) {
        hapticNotify("success");
        const delHint = probes.channel.can_delete_messages ? "含删帖权限" : "无删帖权限";
        onToast(`频道正常：${probes.channel.title || probes.channel.id}（${delHint}，${probes.channel.latency_ms}ms）`);
      } else {
        hapticNotify("error");
        onToast(`频道异常：${probes.channel.error || "不可达"}`);
      }
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "探测失败");
    } finally {
      if (mountedRef.current) setBusyActionSync(null);
    }
  };

  const handleUpdate = async () => {
    if (busyActionRef.current) return;
    setBusyActionSync("update");
    try {
      const job = await api.triggerUpdate(false);
      if (!mountedRef.current) return;
      setConfirmUpdate(false);
      onToast(job.progress || "已触发更新检查...");
      if (updatePollRef.current !== null) {
        window.clearInterval(updatePollRef.current);
      }
      let pollInFlight = false;
      updatePollRef.current = window.setInterval(async () => {
        if (pollInFlight) return;
        pollInFlight = true;
        try {
          const latest = await api.getJob(job.id);
          if (latest.status !== "RUNNING") {
            if (updatePollRef.current !== null) {
              window.clearInterval(updatePollRef.current);
              updatePollRef.current = null;
            }
            if (!mountedRef.current) return;
            setBusyActionSync(null);
            if (latest.status === "COMPLETED") {
              hapticNotify("success");
              onToast(latest.progress || "更新完成");
            } else {
              hapticNotify("error");
              onToast(latest.error || "更新失败");
            }
          }
        } catch (err) {
          if (updatePollRef.current !== null) {
            window.clearInterval(updatePollRef.current);
            updatePollRef.current = null;
          }
          if (mountedRef.current) {
            setBusyActionSync(null);
            onToast(
              err instanceof Error
                ? `更新状态查询中断（若正在重启请稍后刷新）：${err.message}`
                : "更新状态查询中断，若正在重启请稍后刷新",
            );
          }
        } finally {
          pollInFlight = false;
        }
      }, 1500);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "触发更新失败");
      setBusyActionSync(null);
    }
  };

  const handleCancelTask = async (taskId: string) => {
    if (busyTaskIdsRef.current.has(taskId)) return;
    busyTaskIdsRef.current.add(taskId);
    hapticLight();
    try {
      await api.cancelTask(taskId);
      onToast("已请求取消任务");
      load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "取消失败");
    } finally {
      busyTaskIdsRef.current.delete(taskId);
    }
  };

  const handleRetryTask = async (taskId: string) => {
    if (busyTaskIdsRef.current.has(taskId)) return;
    busyTaskIdsRef.current.add(taskId);
    hapticLight();
    try {
      await api.retryTask(taskId);
      hapticNotify("success");
      onToast("任务已重新入队");
      load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "重试失败");
    } finally {
      busyTaskIdsRef.current.delete(taskId);
    }
  };

  if (loading && !data) {
    return <div class="card empty-state">正在加载系统总览...</div>;
  }

  if (error && !data) {
    return (
      <div class="card empty-state">
        <div style={{ marginBottom: "10px", color: "var(--danger)" }}>{error}</div>
        <button class="btn btn-primary" onClick={() => load()}>
          重试
        </button>
      </div>
    );
  }

  if (!data) return null;
  const { stats, local_node, recent_tasks } = data;
  const disk = local_node.meta.disk;
  const currentTask = local_node.meta.current_task;

  const sourceSegments = Object.entries(stats.manga_by_source).map(([k, v]) => {
    const meta = SOURCE_META[k.toLowerCase()] || { label: k, color: "#64748b" };
    return { key: k, label: meta.label, value: v, color: meta.color };
  });

  const taskSegments = [
    { key: "completed", label: "已完成", value: stats.completed_tasks, color: "#10b981" },
    { key: "active", label: "活动/排队", value: stats.active_tasks, color: "#3b82f6" },
    { key: "failed", label: "失败", value: stats.failed_tasks, color: "#ef4444" },
    { key: "cancelled", label: "已取消", value: stats.cancelled_tasks, color: "#9ca3af" },
  ];

  return (
    <div>
      <div class="card">
        <div class="row-between wrap">
          <div class="row wrap">
            <StatusBadge status={local_node.status} />
            <span style={{ fontWeight: 700 }}>主节点运行中</span>
            {me.git_revision && <span class="badge badge-muted mono">{me.git_revision}</span>}
          </div>
          <div class="top-sub">
            运行时长 {formatDuration(local_node.meta.uptime_seconds)} · 心跳 {local_node.heartbeat_age_seconds ?? 0}s 前
          </div>
        </div>
      </div>

      <div class="kpi-grid">
        <div class="kpi-card">
          <div class="kpi-label">在库漫画</div>
          <div class="kpi-value">{stats.manga_total}</div>
          <div class="kpi-sub">共 {stats.chapter_total} 话</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">进行中 / 排队</div>
          <div class="kpi-value" style={{ color: stats.active_tasks > 0 ? "var(--info)" : undefined }}>
            {stats.active_tasks}
          </div>
          <div class="kpi-sub">
            执行 {stats.running_tasks} · 排队 {stats.queued_tasks}
          </div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">今日完成</div>
          <div class="kpi-value" style={{ color: "var(--ok)" }}>
            {stats.completed_today}
          </div>
          <div class="kpi-sub">累计完成 {stats.completed_tasks}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">失败任务</div>
          <div class="kpi-value" style={{ color: stats.failed_tasks > 0 ? "var(--danger)" : undefined }}>
            {stats.failed_tasks}
          </div>
          <div class="kpi-sub">活跃批次 {stats.active_batches}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">缓存可用空间</div>
          <div class="kpi-value">{disk?.free_gb != null ? `${disk.free_gb}G` : "--"}</div>
          <div class="kpi-sub">
            {disk?.total_gb != null ? `共 ${disk.total_gb} GiB（已用 ${disk.used_percent}%）` : "磁盘统计不可用"}
          </div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">存储与频道</div>
          <div class="kpi-value" style={{ fontSize: "15px", paddingTop: "3px" }}>
            {me.storage_mode === "dual"
              ? `双库·主${me.storage_primary === "local" ? "本地" : "云端"}`
              : me.storage_primary === "local"
                ? "本地存储"
                : me.r2_configured
                  ? "R2 / S3"
                  : "Catbox"}
          </div>
          <div class="kpi-sub truncate">{me.channel_id || "未配置发布频道"}</div>
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">当前执行任务</h2>
          <button class="btn btn-sm" onClick={() => onNavigate("batch")}>
            打开批量队列
          </button>
        </div>
        {currentTask ? (
          <div>
            <div class="row-between wrap" style={{ marginBottom: "6px" }}>
              <div style={{ fontWeight: 600 }}>
                <span class="mono" style={{ marginRight: "6px", color: "var(--hint)" }}>
                  {currentTask.source.toUpperCase()} {currentTask.source_id}
                </span>
                {currentTask.title || "正在处理"}
              </div>
              <StatusBadge status={currentTask.status} />
            </div>
            <div class="top-sub" style={{ marginBottom: "8px" }}>
              {currentTask.progress || "处理中..."}
            </div>
            <button class="btn btn-sm btn-danger" onClick={() => handleCancelTask(currentTask.id)}>
              请求取消
            </button>
          </div>
        ) : (
          <div class="top-sub">当前空闲，等待新任务入队。</div>
        )}
      </div>

      <div class="grid-2">
        <div class="card">
          <div class="card-header">
            <h2 class="card-title">在库图源分布</h2>
          </div>
          <SvgDistributionBar segments={sourceSegments} />
        </div>
        <div class="card">
          <div class="card-header">
            <h2 class="card-title">历史任务分布</h2>
          </div>
          <SvgDistributionBar segments={taskSegments} />
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">快捷运维</h2>
        </div>
        <div class="row wrap">
          <button
            class="btn btn-primary btn-sm"
            disabled={(!me.r2_configured && !me.local_storage_enabled) || busyAction !== null}
            onClick={handleQuickSync}
          >
            {busyAction === "sync" ? "同步中..." : "一键同步漫画库"}
          </button>
          <button
            class="btn btn-sm"
            disabled={(!me.r2_configured && !me.local_storage_enabled) || busyAction !== null}
            onClick={handleBackup}
          >
            {busyAction === "backup" ? "备份中..." : "仅备份元数据"}
          </button>
          <button class="btn btn-sm" onClick={() => onNavigate("storage")}>
            存储管理
          </button>
          <button class="btn btn-sm" disabled={busyAction !== null} onClick={handleProbeChannel}>
            {busyAction === "channel" ? "探测中..." : "校验频道权限"}
          </button>
          {me.updater_configured && (
            <button class="btn btn-sm" disabled={busyAction !== null} onClick={() => setConfirmUpdate(true)}>
              检查代码更新
            </button>
          )}
          <button class="btn btn-sm" onClick={() => onNavigate("nodes")}>
            节点与日志
          </button>
          {me.channel_url && (
            <button class="btn btn-sm" onClick={() => openExternalUrl(me.channel_url!)}>
              打开目标频道
            </button>
          )}
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">频道默认标签</h2>
          {channelTagsSaved.length > 0 && (
            <span class="badge badge-info">{channelTagsSaved.length} 个</span>
          )}
        </div>
        <div class="top-sub" style={{ marginBottom: "8px" }}>
          发布到频道时自动前置附加这些标签（不影响数据库原始标签），多个标签用逗号或换行分隔，留空保存可清空。
        </div>
        <div class="row wrap" style={{ gap: "8px" }}>
          <input
            type="text"
            class="input"
            style={{ flex: 1, minWidth: "180px" }}
            placeholder="例如：原创, 汉化, 全彩"
            value={channelTagsInput}
            disabled={!channelTagsLoaded || savingChannelTags}
            onInput={(e) => setChannelTagsInput((e.target as HTMLInputElement).value)}
          />
          <button
            class="btn btn-sm btn-primary"
            disabled={!channelTagsLoaded || savingChannelTags}
            onClick={handleSaveChannelTags}
          >
            {savingChannelTags ? "保存中..." : "保存"}
          </button>
        </div>
        {channelTagsSaved.length > 0 && (
          <div class="row wrap" style={{ gap: "6px", marginTop: "8px" }}>
            {channelTagsSaved.map((tag) => (
              <span key={tag} class="badge badge-muted">
                #{tag.replace(/\s+/g, "_")}
              </span>
            ))}
          </div>
        )}
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">最近任务动态</h2>
          <button class="btn btn-sm" onClick={() => load()}>
            刷新
          </button>
        </div>
        {recent_tasks.length === 0 ? (
          <div class="empty-state">暂无任务记录</div>
        ) : (
          <div>
            {recent_tasks.map((task) => (
              <div key={task.id} class="list-item">
                <div class="row-between wrap">
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div class="row wrap" style={{ gap: "6px" }}>
                      <code class="mono" style={{ fontSize: "12px", color: "var(--link)" }}>
                        {task.display_id || task.id.slice(0, 8)}
                      </code>
                      {(task.assigned_node_name || task.assigned_node_id) && (
                        <span class="badge badge-muted">{task.assigned_node_name || task.assigned_node_id}</span>
                      )}
                      <strong class="truncate" style={{ maxWidth: "240px" }}>
                        {task.title || "未命名任务"}
                      </strong>
                    </div>
                    <div class="top-sub" style={{ marginTop: "3px" }}>
                      {formatTimestamp(task.updated_at)}
                      {task.progress ? ` · ${task.progress}` : ""}
                      {task.error ? ` · ${task.error}` : ""}
                    </div>
                  </div>
                  <div class="row" style={{ gap: "6px" }}>
                    <StatusBadge status={task.status} />
                    {!isTerminalStatus(task.status) && (
                      <button class="btn btn-sm btn-danger" onClick={() => handleCancelTask(task.id)}>
                        取消
                      </button>
                    )}
                    {task.status === "FAILED" && (
                      <button class="btn btn-sm" onClick={() => handleRetryTask(task.id)}>
                        重试
                      </button>
                    )}
                    {task.channel_link && (
                      <button class="btn btn-sm" onClick={() => openExternalUrl(task.channel_link!)}>
                        推文
                      </button>
                    )}
                  </div>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {confirmUpdate && (
        <ConfirmModal
          title="检查并更新机器人"
          message="将执行代码拉取与重启检查。若当前有未完成任务，默认会阻止更新。确认继续？"
          confirmText="开始检查更新"
          busy={busyAction === "update"}
          onConfirm={handleUpdate}
          onCancel={() => setConfirmUpdate(false)}
        />
      )}
    </div>
  );
}
