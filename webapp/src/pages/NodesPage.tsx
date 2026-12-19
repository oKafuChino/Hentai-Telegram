import { useEffect, useState } from "preact/hooks";
import { api } from "../api/client";
import { StatusBadge, formatDuration, sourceShort } from "../components/common";
import { hapticLight, hapticNotify } from "../telegram";
import type { NodesPayload, ProbesPayload } from "../types";

export function NodesPage({ onToast }: { onToast: (msg: string) => void }) {
  const [nodesData, setNodesData] = useState<NodesPayload | null>(null);
  const [probes, setProbes] = useState<ProbesPayload | null>(null);
  const [probing, setProbing] = useState(false);
  const [loading, setLoading] = useState(true);

  const [logs, setLogs] = useState<string[]>([]);
  const [logLevel, setLogLevel] = useState("ALL");
  const [logQuery, setLogQuery] = useState("");
  const [loadingLogs, setLoadingLogs] = useState(false);

  const loadNodes = async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const res = await api.getNodes();
      setNodesData(res);
    } catch (err) {
      if (!silent) onToast(err instanceof Error ? err.message : "加载节点状态失败");
    } finally {
      setLoading(false);
    }
  };

  const loadProbes = async (force = false) => {
    if (force) hapticLight();
    setProbing(true);
    try {
      const res = await api.runNodeProbes(force);
      setProbes(res);
      if (force) {
        hapticNotify("success");
        onToast("依赖探测已完成");
      }
    } catch (err) {
      if (force) onToast(err instanceof Error ? err.message : "依赖探测失败");
    } finally {
      setProbing(false);
    }
  };

  const loadLogs = async () => {
    setLoadingLogs(true);
    try {
      const res = await api.getLogs(logLevel, logQuery);
      setLogs(res.lines);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "读取日志失败");
    } finally {
      setLoadingLogs(false);
    }
  };

  useEffect(() => {
    loadNodes();
    loadProbes(false);
  }, []);

  useEffect(() => {
    loadLogs();
  }, [logLevel]);

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        loadNodes(true);
      }
    }, 5000);
    return () => window.clearInterval(timer);
  }, []);

  const copyLogs = async () => {
    if (!logs.length) return;
    try {
      await navigator.clipboard.writeText(logs.join("\n"));
      hapticNotify("success");
      onToast(`已复制 ${logs.length} 条脱敏日志`);
    } catch {
      onToast("当前环境不支持一键复制");
    }
  };

  return (
    <div>
      {nodesData && (
        <div class="kpi-grid">
          <div class="kpi-card">
            <div class="kpi-label">在线节点</div>
            <div class="kpi-value" style={{ color: "var(--ok)" }}>
              {nodesData.summary.online_nodes}/{nodesData.summary.total_nodes}
            </div>
            <div class="kpi-sub">单节点模式（多节点已预留）</div>
          </div>
          <div class="kpi-card">
            <div class="kpi-label">总调度并发槽位</div>
            <div class="kpi-value">{nodesData.summary.total_concurrency}</div>
            <div class="kpi-sub">运行 {nodesData.summary.running_tasks} · 排队 {nodesData.summary.queued_tasks}</div>
          </div>
          <div class="kpi-card">
            <div class="kpi-label">多节点扩展</div>
            <div class="kpi-value" style={{ fontSize: "15px", paddingTop: "4px" }}>
              即将支持
            </div>
            <div class="kpi-sub">Pull-based Worker 架构</div>
          </div>
        </div>
      )}

      {loading && !nodesData ? (
        <div class="card empty-state">正在读取节点信息...</div>
      ) : (
        nodesData?.nodes.map((node) => {
          const disk = node.meta.disk;
          const mem = node.meta.memory;
          const memPct =
            mem?.rss_mb != null && mem?.limit_mb != null && mem.limit_mb > 0
              ? Math.min(100, Math.round((mem.rss_mb / mem.limit_mb) * 100))
              : null;

          return (
            <div key={node.id} class="card">
              <div class="card-header">
                <div class="row wrap">
                  <h2 class="card-title">{node.name}</h2>
                  <span class="badge badge-info">{node.role.toUpperCase()}</span>
                  <StatusBadge status={node.status} />
                </div>
                <span class="top-sub">心跳 {node.heartbeat_age_seconds ?? "--"}s 前</span>
              </div>

              <div class="grid-2" style={{ marginBottom: "10px" }}>
                <div>
                  <div class="row-between" style={{ fontSize: "12px", marginBottom: "4px" }}>
                    <span style={{ color: "var(--hint)" }}>缓存磁盘 ({disk?.free_gb ?? "--"} GiB 可用)</span>
                    <span class="mono">{disk?.used_percent != null ? `${disk.used_percent}%` : "--"}</span>
                  </div>
                  <div class="progress-track">
                    <div class="progress-fill" style={{ width: `${disk?.used_percent ?? 0}%` }} />
                  </div>
                </div>
                <div>
                  <div class="row-between" style={{ fontSize: "12px", marginBottom: "4px" }}>
                    <span style={{ color: "var(--hint)" }}>
                      进程内存 {mem?.rss_mb != null ? `${mem.rss_mb} MB` : "仅 Linux 容器可用"}
                    </span>
                    <span class="mono">{mem?.limit_mb != null ? `/ ${mem.limit_mb} MB` : ""}</span>
                  </div>
                  <div class="progress-track">
                    <div class="progress-fill" style={{ width: `${memPct ?? 0}%` }} />
                  </div>
                </div>
              </div>

              <div class="row wrap" style={{ gap: "12px", fontSize: "12px", color: "var(--hint)", marginBottom: "10px" }}>
                <span>运行时长：{formatDuration(node.meta.uptime_seconds)}</span>
                <span>下载并发：{node.download_concurrency ?? node.concurrency_limit}</span>
                <span>图片格式：{node.meta.image_format || "WEBP"}</span>
                <span>
                  运行环境：{node.meta.platform || "--"} / Python {node.meta.python_version || "--"}
                </span>
                {node.meta.git_revision && <span class="mono">版本：{node.meta.git_revision}</span>}
              </div>

              <div class="row wrap" style={{ gap: "6px", marginBottom: "10px" }}>
                <span class="top-sub">支持图源：</span>
                {node.capabilities.map((cap) => (
                  <span key={cap} class="badge badge-muted">
                    {sourceShort(cap)}
                  </span>
                ))}
              </div>

              {node.meta.current_task && (
                <div
                  style={{
                    background: "var(--bg)",
                    borderRadius: "10px",
                    padding: "8px 10px",
                    marginBottom: "10px",
                    fontSize: "12px",
                  }}
                >
                  <strong>当前任务：</strong>
                  <span class="mono">{node.meta.current_task.source_id}</span> {node.meta.current_task.title}
                  {node.meta.current_task.progress && (
                    <div class="top-sub">{node.meta.current_task.progress}</div>
                  )}
                </div>
              )}

              <div class="row wrap" style={{ paddingTop: "8px", borderTop: "1px solid var(--sep)" }}>
                <button class="btn btn-sm" disabled title="多节点功能预留">
                  排空节点 (预留)
                </button>
                <button class="btn btn-sm" disabled title="多节点功能预留">
                  调整并发 (预留)
                </button>
                <button class="btn btn-sm" disabled title="多节点功能预留">
                  配置图源亲和 (预留)
                </button>
              </div>
            </div>
          );
        })
      )}

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">多节点下载架构预留</h2>
          <span class="badge badge-muted">Phase 3 规划</span>
        </div>
        <p style={{ margin: "0 0 10px", color: "var(--hint)", fontSize: "12px" }}>
          数据库已预留 <code>nodes</code> 节点表及任务租约字段。后续版本将支持通过 HTTPS Token 接入海外/本地下载节点，实现按图源亲和调度（如 EX/NH 走海外节点）与 R2 直传汇总发布。
        </p>
        <div class="row wrap">
          <button class="btn btn-sm" disabled>
            + 生成 Worker 接入令牌（即将支持）
          </button>
          <select class="select" style={{ maxWidth: "240px" }} disabled value="affinity">
            <option value="affinity">调度策略：图源亲和 + 最少负载（预留）</option>
          </select>
        </div>
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">外部依赖与图源状态</h2>
          <button class="btn btn-sm" disabled={probing} onClick={() => loadProbes(true)}>
            {probing ? "探测中..." : "重新探测"}
          </button>
        </div>

        {probes ? (
          <div style={{ marginBottom: "10px" }}>
            <div class="list-item">
              <div class="row-between wrap">
                <div>
                  <strong>Telegram 发布频道</strong>
                  <div class="top-sub">
                    {probes.channel.ok
                      ? `${probes.channel.title || probes.channel.id} · ${
                          probes.channel.can_delete_messages ? "具备删帖权限" : "缺少删帖权限"
                        }`
                      : probes.channel.error || "未配置或异常"}
                  </div>
                </div>
                <div class="row">
                  {probes.channel.latency_ms != null && <span class="top-sub mono">{probes.channel.latency_ms}ms</span>}
                  <span class={`badge ${probes.channel.ok ? "badge-ok" : "badge-danger"}`}>
                    {probes.channel.ok ? "正常" : "异常"}
                  </span>
                </div>
              </div>
            </div>

            <div class="list-item">
              <div class="row-between wrap">
                <div>
                  <strong>图片存储 ({probes.storage.mode === "s3" ? "R2 / S3" : "Catbox 回退"})</strong>
                  <div class="top-sub">
                    {probes.storage.mode === "s3"
                      ? probes.storage.ok
                        ? `Bucket: ${probes.storage.bucket} (${probes.storage.region})`
                        : probes.storage.error
                      : "未配置 S3/R2，当前使用 Catbox"}
                  </div>
                </div>
                <div class="row">
                  {probes.storage.latency_ms != null && <span class="top-sub mono">{probes.storage.latency_ms}ms</span>}
                  <span class={`badge ${probes.storage.ok ? "badge-ok" : "badge-danger"}`}>
                    {probes.storage.ok ? "正常" : "异常"}
                  </span>
                </div>
              </div>
            </div>

            <div class="list-item">
              <div class="row-between wrap">
                <div>
                  <strong>Telegraph 接口</strong>
                  <div class="top-sub">
                    {probes.telegraph.api_url} · {probes.telegraph.token_ready ? "Token 已就绪" : "首次发布自动注册"}
                  </div>
                </div>
                <div class="row">
                  {probes.telegraph.latency_ms != null && (
                    <span class="top-sub mono">{probes.telegraph.latency_ms}ms</span>
                  )}
                  <span class={`badge ${probes.telegraph.ok ? "badge-ok" : "badge-danger"}`}>
                    {probes.telegraph.ok ? "可达" : "不可达"}
                  </span>
                </div>
              </div>
            </div>
          </div>
        ) : (
          <div class="top-sub" style={{ marginBottom: "10px" }}>
            正在探测依赖连通性...
          </div>
        )}

        {nodesData && (
          <div class="row wrap" style={{ gap: "6px" }}>
            {Object.entries(nodesData.sources_config).map(([key, cfg]) => (
              <span key={key} class={`badge ${cfg.configured ? "badge-ok" : "badge-warn"}`}>
                {cfg.label}：{cfg.configured ? "已就绪" : "未配置 Cookie"}
              </span>
            ))}
          </div>
        )}
      </div>

      <div class="card">
        <div class="card-header">
          <h2 class="card-title">系统日志（已自动脱敏）</h2>
          <div class="row" style={{ gap: "6px" }}>
            <button class="btn btn-sm" onClick={copyLogs} disabled={!logs.length}>
              复制
            </button>
            <button class="btn btn-sm" onClick={loadLogs} disabled={loadingLogs}>
              {loadingLogs ? "读取中..." : "刷新"}
            </button>
          </div>
        </div>
        <div class="row wrap" style={{ marginBottom: "8px" }}>
          <div class="segmented">
            {["ALL", "INFO", "WARNING", "ERROR"].map((lvl) => (
              <button key={lvl} class={logLevel === lvl ? "active" : ""} onClick={() => setLogLevel(lvl)}>
                {lvl}
              </button>
            ))}
          </div>
          <input
            class="input"
            style={{ flex: 1, minWidth: "150px" }}
            value={logQuery}
            onInput={(e) => setLogQuery((e.target as HTMLInputElement).value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") loadLogs();
            }}
            placeholder="关键词过滤（回车搜索）"
          />
        </div>
        <div class="log-box">{logs.length ? logs.join("\n") : "暂无匹配日志"}</div>
      </div>
    </div>
  );
}
