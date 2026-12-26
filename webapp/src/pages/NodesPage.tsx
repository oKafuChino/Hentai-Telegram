import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "../api/client";
import { ConfirmModal, StatusBadge, formatDuration, formatTimestamp, sourceLabel, sourceShort } from "../components/common";
import { hapticLight, hapticNotify } from "../telegram";
import type { MultiStorageStatus, NodeItem, NodesPayload, ProbesPayload, StorageTarget } from "../types";

const ALL_SOURCES = ["jmcomic", "exhentai", "ehentai", "nhentai"] as const;

const POLICY_LABELS: Record<string, string> = {
  affinity: "图源亲和优先",
  strict: "严格图源白名单",
  fifo: "FIFO 先到先得",
};

export function NodesPage({ onToast }: { onToast: (msg: string) => void }) {
  const [nodesData, setNodesData] = useState<NodesPayload | null>(null);
  const [probes, setProbes] = useState<ProbesPayload | null>(null);
  const [probing, setProbing] = useState(false);
  const [loading, setLoading] = useState(true);
  const [busyNodeId, setBusyNodeId] = useState<string | null>(null);

  const [storageStatus, setStorageStatus] = useState<MultiStorageStatus | null>(null);
  const [storageDraft, setStorageDraft] = useState<{
    local_enabled: boolean;
    cloud_enabled: boolean;
    primary: StorageTarget;
    backup_enabled: boolean;
    backup_media: boolean;
  } | null>(null);
  const [savingStorage, setSavingStorage] = useState(false);
  const [backingUpStorage, setBackingUpStorage] = useState(false);
  const [showRestoreModal, setShowRestoreModal] = useState(false);
  const [restoreTarget, setRestoreTarget] = useState<"auto" | "local" | "cloud">("auto");
  const [restoreOverwrite, setRestoreOverwrite] = useState(false);
  const [restoringStorage, setRestoringStorage] = useState(false);

  const [showCreateModal, setShowCreateModal] = useState(false);
  const [newNodeName, setNewNodeName] = useState("");
  const [newNodeCaps, setNewNodeCaps] = useState<string[]>([...ALL_SOURCES]);
  const [newNodePriority, setNewNodePriority] = useState("0");
  const [creating, setCreating] = useState(false);

  const [issuedTokenInfo, setIssuedTokenInfo] = useState<{
    node: NodeItem;
    token: string;
    rotated?: boolean;
  } | null>(null);

  const [editingCapsNode, setEditingCapsNode] = useState<NodeItem | null>(null);
  const [editingCaps, setEditingCaps] = useState<string[]>([]);
  const [savingCaps, setSavingCaps] = useState(false);

  const [editingPriorityNode, setEditingPriorityNode] = useState<NodeItem | null>(null);
  const [editingPriority, setEditingPriority] = useState("0");
  const [savingPriority, setSavingPriority] = useState(false);

  const [confirmRotateNode, setConfirmRotateNode] = useState<NodeItem | null>(null);
  const [confirmDeleteNode, setConfirmDeleteNode] = useState<NodeItem | null>(null);
  const [uninstallConfirmed, setUninstallConfirmed] = useState(false);

  const [logs, setLogs] = useState<string[]>([]);
  const [logLevel, setLogLevel] = useState("ALL");
  const [logQuery, setLogQuery] = useState("");
  const [loadingLogs, setLoadingLogs] = useState(false);
  const mountedRef = useRef(true);
  const nodesReqIdRef = useRef(0);
  const logsReqIdRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadNodes = async (silent = false) => {
    const reqId = ++nodesReqIdRef.current;
    if (!silent) setLoading(true);
    try {
      const res = await api.getNodes();
      if (!mountedRef.current || reqId !== nodesReqIdRef.current) return;
      setNodesData(res);
    } catch (err) {
      if (mountedRef.current && reqId === nodesReqIdRef.current && !silent) {
        onToast(err instanceof Error ? err.message : "加载节点状态失败");
      }
    } finally {
      if (mountedRef.current && reqId === nodesReqIdRef.current) setLoading(false);
    }
  };

  const loadProbes = async (force = false) => {
    if (force) hapticLight();
    setProbing(true);
    try {
      const res = await api.runNodeProbes(force);
      if (!mountedRef.current) return;
      setProbes(res);
      if (force) {
        hapticNotify("success");
        onToast("依赖探测已完成");
      }
    } catch (err) {
      if (mountedRef.current && force) {
        onToast(err instanceof Error ? err.message : "依赖探测失败");
      }
    } finally {
      if (mountedRef.current) setProbing(false);
    }
  };

  const loadLogs = async () => {
    const reqId = ++logsReqIdRef.current;
    setLoadingLogs(true);
    try {
      const res = await api.getLogs(logLevel, logQuery);
      if (!mountedRef.current || reqId !== logsReqIdRef.current) return;
      setLogs(res.lines);
    } catch (err) {
      if (mountedRef.current && reqId === logsReqIdRef.current) {
        onToast(err instanceof Error ? err.message : "读取日志失败");
      }
    } finally {
      if (mountedRef.current && reqId === logsReqIdRef.current) setLoadingLogs(false);
    }
  };

  const loadStorage = async (silent = false, syncDraft = true) => {
    try {
      const res = await api.getStorage();
      if (!mountedRef.current) return;
      setStorageStatus(res);
      if (syncDraft) {
        setStorageDraft({ ...res.config });
      }
    } catch (err) {
      if (mountedRef.current && !silent) {
        onToast(err instanceof Error ? err.message : "加载存储配置失败");
      }
    }
  };

  useEffect(() => {
    loadNodes();
    loadProbes(false);
    loadStorage(true);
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

  const handleSaveStorage = async () => {
    if (!storageDraft) return;
    hapticLight();
    setSavingStorage(true);
    try {
      const res = await api.updateStorage(storageDraft);
      setStorageStatus(res);
      setStorageDraft({ ...res.config });
      hapticNotify("success");
      onToast(
        res.effective_backup
          ? `已保存：主用${res.effective_primary === "local" ? "本地存储" : "云端对象存储"}，备用${
              res.effective_backup === "local" ? "本地存储" : "云端对象存储"
            }`
          : `已保存：仅使用${res.effective_primary === "local" ? "本地存储" : "云端对象存储"}`,
      );
      loadProbes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "保存存储配置失败");
    } finally {
      setSavingStorage(false);
    }
  };

  const handleBackupStorage = async () => {
    hapticLight();
    setBackingUpStorage(true);
    try {
      const res = await api.backupR2();
      hapticNotify("success");
      const summary = Array.isArray(res.results) && res.results.length > 0
        ? res.results
            .map((r) => `${r.target === "cloud" ? "云端" : "本地"}${r.ok ? "✓" : "✗"}`)
            .join(" / ")
        : res.key;
      onToast(`备份完成：${res.manga_count} 本（${summary}）`);
      loadStorage(true, false);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "备份失败");
    } finally {
      setBackingUpStorage(false);
    }
  };

  const handleRestoreStorage = async () => {
    hapticLight();
    setRestoringStorage(true);
    try {
      const res = await api.restoreLibrary({ target: restoreTarget, overwrite: restoreOverwrite });
      hapticNotify("success");
      setShowRestoreModal(false);
      const srcLabel = res.source_target === "local" ? "本地存储" : "云端对象存储";
      const fb = res.fallback_used ? "（已自动回退备用库）" : "";
      onToast(`从${srcLabel}恢复 ${res.imported_manga} 本（跳过 ${res.skipped_manga} 本）${fb}`);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "恢复失败");
    } finally {
      setRestoringStorage(false);
    }
  };

  const copyText = async (text: string, successMsg: string) => {
    try {
      await navigator.clipboard.writeText(text);
      hapticNotify("success");
      onToast(successMsg);
    } catch {
      onToast("当前环境不支持一键复制，请手动复制");
    }
  };

  const copyLogs = async () => {
    if (!logs.length) return;
    await copyText(logs.join("\n"), `已复制 ${logs.length} 条脱敏日志`);
  };

  const toggleSourceInList = (list: string[], src: string): string[] => {
    if (list.includes(src)) {
      if (list.length <= 1) return list;
      return list.filter((s) => s !== src);
    }
    return [...list, src];
  };

  const parsePriorityInput = (raw: string): number | null => {
    const trimmed = raw.trim();
    if (!/^[+-]?\d+$/.test(trimmed)) return null;
    const val = Number.parseInt(trimmed, 10);
    if (!Number.isInteger(val) || val < -100 || val > 100) return null;
    return val;
  };

  const handleCreateNode = async () => {
    const cleanName = newNodeName.trim();
    if (!cleanName) {
      onToast("请输入节点名称");
      return;
    }
    const prio = parsePriorityInput(newNodePriority);
    if (prio === null) {
      onToast("优先级必须是 -100 到 100 之间的整数");
      return;
    }
    hapticLight();
    setCreating(true);
    try {
      const res = await api.createNode({ name: cleanName, capabilities: newNodeCaps, priority: prio });
      hapticNotify("success");
      setShowCreateModal(false);
      setNewNodeName("");
      setNewNodeCaps([...ALL_SOURCES]);
      setNewNodePriority("0");
      setIssuedTokenInfo({ node: res.node, token: res.token, rotated: false });
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "创建节点失败");
    } finally {
      setCreating(false);
    }
  };

  const handleToggleDrain = async (node: NodeItem) => {
    hapticLight();
    setBusyNodeId(node.id);
    try {
      const nextDrain = !node.drain_requested;
      await api.updateNode(node.id, { drain_requested: nextDrain });
      hapticNotify("success");
      onToast(nextDrain ? `已排空节点「${node.name}」（不再接新书）` : `已恢复节点「${node.name}」接单`);
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "更新节点状态失败");
    } finally {
      setBusyNodeId(null);
    }
  };

  const handleToggleEnabled = async (node: NodeItem) => {
    hapticLight();
    setBusyNodeId(node.id);
    try {
      const nextEnabled = !(node.enabled ?? true);
      await api.updateNode(node.id, { enabled: nextEnabled });
      hapticNotify("success");
      onToast(nextEnabled ? `已启用节点「${node.name}」` : `已禁用节点「${node.name}」`);
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "切换节点启停失败");
    } finally {
      setBusyNodeId(null);
    }
  };

  const handleSaveCaps = async () => {
    if (!editingCapsNode) return;
    hapticLight();
    setSavingCaps(true);
    try {
      await api.updateNode(editingCapsNode.id, { capabilities: editingCaps });
      hapticNotify("success");
      onToast(`已更新「${editingCapsNode.name}」支持的图源`);
      setEditingCapsNode(null);
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "更新图源配置失败");
    } finally {
      setSavingCaps(false);
    }
  };

  const handleSavePriority = async () => {
    if (!editingPriorityNode) return;
    const prio = parsePriorityInput(editingPriority);
    if (prio === null) {
      onToast("优先级必须是 -100 到 100 之间的整数");
      return;
    }
    hapticLight();
    setSavingPriority(true);
    try {
      await api.updateNode(editingPriorityNode.id, { priority: prio });
      hapticNotify("success");
      onToast(`已将「${editingPriorityNode.name}」优先级设为 ${prio}`);
      setEditingPriorityNode(null);
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "更新节点优先级失败");
    } finally {
      setSavingPriority(false);
    }
  };

  const handleRotateToken = async () => {
    if (!confirmRotateNode) return;
    const target = confirmRotateNode;
    setBusyNodeId(target.id);
    try {
      const res = await api.rotateNodeToken(target.id);
      hapticNotify("success");
      setConfirmRotateNode(null);
      setIssuedTokenInfo({ node: res.node, token: res.token, rotated: true });
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "轮换令牌失败");
    } finally {
      setBusyNodeId(null);
    }
  };

  const handleDeleteNode = async () => {
    if (!confirmDeleteNode || !uninstallConfirmed) return;
    const target = confirmDeleteNode;
    setBusyNodeId(target.id);
    try {
      await api.deleteNode(target.id);
      hapticNotify("success");
      onToast(`已删除节点「${target.name}」`);
      setConfirmDeleteNode(null);
      setUninstallConfirmed(false);
      loadNodes(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "删除节点失败");
    } finally {
      setBusyNodeId(null);
    }
  };

  const buildWorkerUninstallCommand = () =>
    `sh -c 'S=hentai-telegram-agent; ` +
    `if command -v systemctl >/dev/null 2>&1; then ` +
    `systemctl disable --now "$S" 2>/dev/null || true; ` +
    `rm -f "/etc/systemd/system/$S.service"; ` +
    `systemctl daemon-reload 2>/dev/null || true; fi; ` +
    `if command -v rc-service >/dev/null 2>&1; then ` +
    `rc-service "$S" stop 2>/dev/null || true; ` +
    `rc-update del "$S" default 2>/dev/null || true; ` +
    `rm -f "/etc/init.d/$S" "/run/$S.pid"; fi; ` +
    `pkill -x hentai-telegram 2>/dev/null || true; ` +
    `rm -rf "/usr/local/bin/$S" "/etc/$S" "/var/lib/$S" "/var/log/$S.log" ` +
    `"\${HOME}/.local/bin/$S" "\${XDG_CONFIG_HOME:-$HOME/.config}/$S" ` +
    `"\${XDG_DATA_HOME:-$HOME/.local/share}/$S" && echo "✅ 已卸载 $S"'`;

  const buildWorkerInstallCommand = (info: { node: NodeItem; token: string }) => {
    const shQuote = (v: string) => `'${v.replace(/'/g, "'\\''")}'`;
    const masterUrl = (nodesData?.summary.public_url || window.location.origin).replace(/\/+$/, "");
    const sources = info.node.capabilities.join(",");
    const scriptUrl = `${masterUrl}/worker/install.sh`;
    return (
      `curl -fsSL ${shQuote(scriptUrl)} | sh -s -- ` +
      `--master ${shQuote(masterUrl)} ` +
      `--token ${shQuote(info.token)} ` +
      `--sources ${shQuote(sources)}`
    );
  };

  const multiNodeEnabled = Boolean(nodesData?.summary.multi_node_enabled);
  const policyKey = nodesData?.summary.dispatch_policy || "affinity";

  return (
    <div>
      {nodesData && (
        <div class="kpi-grid">
          <div class="kpi-card">
            <div class="kpi-label">在线节点</div>
            <div class="kpi-value" style={{ color: "var(--ok)" }}>
              {nodesData.summary.online_nodes}/{nodesData.summary.total_nodes}
            </div>
            <div class="kpi-sub">
              {multiNodeEnabled ? "多节点调度已启用" : "单节点模式（需开启 MULTI_NODE_ENABLED）"}
            </div>
          </div>
          <div class="kpi-card">
            <div class="kpi-label">并发下载槽位</div>
            <div class="kpi-value">{nodesData.summary.total_concurrency}</div>
            <div class="kpi-sub">
              每节点 1 本 · 运行 {nodesData.summary.running_tasks} · 排队 {nodesData.summary.queued_tasks}
            </div>
          </div>
          <div class="kpi-card">
            <div class="kpi-label">调度策略</div>
            <div class="kpi-value" style={{ fontSize: "15px", paddingTop: "4px" }}>
              {POLICY_LABELS[policyKey] || policyKey}
            </div>
            <div class="kpi-sub">
              主节点下载：{nodesData.summary.local_worker_enabled !== false ? "参与抢单" : "仅调度发布"}
            </div>
          </div>
        </div>
      )}

      <div class="card">
        <div class="card-header">
          <div>
            <h2 class="card-title">多节点下载集群</h2>
            <div class="top-sub">每个节点同时只负责下载 1 本漫画，上传完后由主节点统一建页与发布。</div>
          </div>
          <button
            class="btn btn-primary btn-sm"
            onClick={() => {
              hapticLight();
              setShowCreateModal(true);
            }}
          >
            + 新增节点
          </button>
        </div>

        {nodesData && !multiNodeEnabled && (
          <div
            style={{
              background: "var(--warn-bg)",
              color: "var(--warn)",
              borderRadius: "10px",
              padding: "9px 11px",
              fontSize: "12px",
            }}
          >
            当前 Master 尚未开启 <code>MULTI_NODE_ENABLED=true</code>，远端工作节点暂不会领取任务。你可以先提前创建节点与令牌，开启环境变量并重启后立即生效。
          </div>
        )}
      </div>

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
          const isLocal = node.id === "local";
          const isBusy = busyNodeId === node.id;

          return (
            <div key={node.id} class="card">
              <div class="card-header">
                <div class="row wrap">
                  <h2 class="card-title">{node.name}</h2>
                  <span class="badge badge-info">{node.role.toUpperCase()}</span>
                  <StatusBadge status={node.status} />
                  <span class="badge badge-muted">
                    {node.concurrency_limit > 0 ? `${node.active_tasks}/1 本` : "仅调度发布"}
                  </span>
                  <span
                    class={`badge ${
                      (node.priority ?? 0) > 0
                        ? "badge-ok"
                        : (node.priority ?? 0) < 0
                          ? "badge-warn"
                          : "badge-muted"
                    }`}
                    title="数值越高，空闲时越优先领取任务"
                  >
                    优先级 {node.priority ?? 0}
                  </span>
                </div>
                <span class="top-sub">
                  {node.heartbeat_age_seconds != null ? `心跳 ${node.heartbeat_age_seconds}s 前` : "尚未连接"}
                </span>
              </div>

              <div class="grid-2" style={{ marginBottom: "10px" }}>
                <div>
                  <div class="row-between" style={{ fontSize: "12px", marginBottom: "4px" }}>
                    <span style={{ color: "var(--hint)" }}>缓存磁盘 ({disk?.free_gb ?? "--"} GiB 可用)</span>
                    <span class="mono">{disk?.used_percent != null ? `${disk.used_percent}%` : "--"}</span>
                  </div>
                  <div class="progress-track">
                    <div
                      class="progress-fill"
                      style={{ width: `${Math.min(100, Math.max(0, disk?.used_percent ?? 0))}%` }}
                    />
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
                <span>页并发：{node.download_concurrency ?? "--"}</span>
                {node.meta.image_format && <span>图片格式：{node.meta.image_format}</span>}
                <span>
                  运行环境：{node.meta.platform || "--"} /{" "}
                  {node.meta.python_version?.startsWith("rust")
                    ? node.meta.python_version
                    : `Python ${node.meta.python_version || "--"}`}
                </span>
                {node.meta.git_revision && <span class="mono">版本：{node.meta.git_revision}</span>}
                {node.token_prefix && <span class="mono">令牌：{node.token_prefix}…</span>}
              </div>

              <div class="row wrap" style={{ gap: "6px", marginBottom: "10px" }}>
                <span class="top-sub">支持图源：</span>
                {node.capabilities.map((cap) => {
                  const reported =
                    isLocal ||
                    !node.worker_capabilities ||
                    node.worker_capabilities.includes(cap);
                  return (
                    <span
                      key={cap}
                      class={`badge ${reported ? "badge-muted" : "badge-warn"}`}
                      title={
                        reported
                          ? "节点已就绪该图源"
                          : "节点未上报该图源能力，不会领取此图源任务"
                      }
                    >
                      {sourceShort(cap)}
                      {!reported ? " (未就绪)" : ""}
                    </span>
                  );
                })}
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
                  <strong>当前负责本子：</strong>
                  <span class="mono">{node.meta.current_task.source_id}</span> {node.meta.current_task.title}
                  {node.meta.current_task.progress && (
                    <div class="top-sub">{node.meta.current_task.progress}</div>
                  )}
                </div>
              )}

              {node.last_error && (
                <div
                  style={{
                    background: "var(--danger-bg)",
                    color: "var(--danger)",
                    borderRadius: "10px",
                    padding: "7px 10px",
                    marginBottom: "10px",
                    fontSize: "12px",
                  }}
                >
                  最近错误：{node.last_error}
                </div>
              )}

              <div class="row wrap" style={{ paddingTop: "8px", borderTop: "1px solid var(--sep)" }}>
                <button
                  class="btn btn-sm"
                  disabled={isBusy}
                  onClick={() => handleToggleDrain(node)}
                >
                  {node.drain_requested ? "恢复接单" : "排空节点"}
                </button>
                <button
                  class="btn btn-sm"
                  disabled={isBusy}
                  onClick={() => {
                    hapticLight();
                    setEditingPriorityNode(node);
                    setEditingPriority(String(node.priority ?? 0));
                  }}
                >
                  优先级
                </button>
                {!isLocal && (
                  <>
                    <button
                      class="btn btn-sm"
                      disabled={isBusy}
                      onClick={() => handleToggleEnabled(node)}
                    >
                      {node.enabled === false ? "启用节点" : "禁用节点"}
                    </button>
                    <button
                      class="btn btn-sm"
                      disabled={isBusy}
                      onClick={() => {
                        hapticLight();
                        setEditingCapsNode(node);
                        setEditingCaps([...node.capabilities]);
                      }}
                    >
                      配置图源
                    </button>
                    <button
                      class="btn btn-sm"
                      disabled={isBusy}
                      onClick={() => setConfirmRotateNode(node)}
                    >
                      轮换令牌
                    </button>
                    <button
                      class="btn btn-sm btn-danger"
                      disabled={isBusy || node.active_tasks > 0}
                      title={node.active_tasks > 0 ? "节点仍有任务执行中" : "生成卸载指令并删除该节点"}
                      onClick={() => {
                        hapticLight();
                        setUninstallConfirmed(false);
                        setConfirmDeleteNode(node);
                      }}
                    >
                      删除
                    </button>
                  </>
                )}
              </div>
            </div>
          );
        })
      )}

      {storageStatus && storageDraft && (
        <div class="card">
          <div class="card-header">
            <h2 class="card-title">多库共用与存储策略</h2>
            <span
              class={`badge ${
                storageStatus.mode === "dual"
                  ? "badge-ok"
                  : storageStatus.mode === "cloud"
                    ? "badge-info"
                    : "badge-muted"
              }`}
            >
              {storageStatus.mode === "dual"
                ? "双库共用"
                : storageStatus.mode === "cloud"
                  ? "单库·云端"
                  : "单库·本地"}
            </span>
          </div>

          <div class="list-item">
            <div class="row-between wrap" style={{ marginBottom: "8px" }}>
              <div>
                <strong>启用本地存储</strong>
                <div class="top-sub">
                  {storageStatus.local?.backup_exists
                    ? `备份已生成（${Math.round((storageStatus.local.backup_size_bytes || 0) / 1024)} KB · ${formatTimestamp(
                        storageStatus.local.backup_updated_at || 0,
                      )}）`
                    : "本地备份文件尚未生成"}
                </div>
              </div>
              <label class="row" style={{ gap: "6px", cursor: "pointer" }}>
                <input
                  type="checkbox"
                  checked={storageDraft.local_enabled}
                  disabled={!storageStatus.local_available || (!storageDraft.cloud_enabled && storageDraft.local_enabled)}
                  onChange={(e) => {
                    const checked = (e.target as HTMLInputElement).checked;
                    setStorageDraft((prev) => {
                      if (!prev) return prev;
                      const nextPrimary = !checked && prev.primary === "local" ? "cloud" : prev.primary;
                      return { ...prev, local_enabled: checked, primary: nextPrimary };
                    });
                  }}
                />
                <span class="top-sub">
                  {storageDraft.local_enabled
                    ? storageDraft.primary === "local"
                      ? "主用"
                      : storageDraft.backup_enabled && storageDraft.cloud_enabled
                        ? "备用备份"
                        : "已启用"
                    : "已禁用"}
                </span>
              </label>
            </div>
            {storageStatus.local?.public_url ? (
              <div class="top-sub mono truncate">公网图片地址：{storageStatus.local.public_url}</div>
            ) : (
              <div class="top-sub">未配置公网图片地址（主用本地时，Telegraph 图片会自动回退云端或 Catbox）</div>
            )}
          </div>

          <div class="list-item">
            <div class="row-between wrap">
              <div>
                <strong>启用云端对象存储 (S3 / R2 / B2)</strong>
                <div class="top-sub">
                  {storageStatus.cloud_available && storageStatus.cloud
                    ? `Bucket: ${storageStatus.cloud.bucket} (${storageStatus.cloud.region})`
                    : "未配置 S3/R2 环境变量"}
                </div>
              </div>
              <label class="row" style={{ gap: "6px", cursor: "pointer" }}>
                <input
                  type="checkbox"
                  checked={storageDraft.cloud_enabled}
                  disabled={!storageStatus.cloud_available || (!storageDraft.local_enabled && storageDraft.cloud_enabled)}
                  onChange={(e) => {
                    const checked = (e.target as HTMLInputElement).checked;
                    setStorageDraft((prev) => {
                      if (!prev) return prev;
                      const nextPrimary = !checked && prev.primary === "cloud" ? "local" : prev.primary;
                      return { ...prev, cloud_enabled: checked, primary: nextPrimary };
                    });
                  }}
                />
                <span class="top-sub">
                  {!storageStatus.cloud_available
                    ? "未配置"
                    : storageDraft.cloud_enabled
                      ? storageDraft.primary === "cloud"
                        ? "主用"
                        : storageDraft.backup_enabled && storageDraft.local_enabled
                          ? "备用备份"
                          : "已启用"
                      : "已禁用"}
                </span>
              </label>
            </div>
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
                  class={storageDraft.primary === "local" ? "active" : ""}
                  disabled={!storageDraft.local_enabled}
                  onClick={() =>
                    setStorageDraft((prev) => (prev ? { ...prev, primary: "local" } : prev))
                  }
                >
                  本地存储
                </button>
                <button
                  type="button"
                  class={storageDraft.primary === "cloud" ? "active" : ""}
                  disabled={!storageDraft.cloud_enabled || !storageStatus.cloud_available}
                  onClick={() =>
                    setStorageDraft((prev) => (prev ? { ...prev, primary: "cloud" } : prev))
                  }
                >
                  云端对象存储
                </button>
              </div>
            </div>
          </div>

          <div class="list-item">
            <label class="row-between wrap" style={{ gap: "8px", cursor: "pointer", marginBottom: "8px" }}>
              <div>
                <strong>元数据自动备份至备用库</strong>
                <div class="top-sub">入库、编辑或删除后自动同步 library.json 至主库和备用库</div>
              </div>
              <input
                type="checkbox"
                checked={storageDraft.backup_enabled}
                onChange={(e) =>
                  setStorageDraft((prev) =>
                    prev ? { ...prev, backup_enabled: (e.target as HTMLInputElement).checked } : prev,
                  )
                }
              />
            </label>
            <label class="row-between wrap" style={{ gap: "8px", cursor: "pointer" }}>
              <div>
                <strong>图片文件同步备份至备用库</strong>
                <div class="top-sub">开启后下载的新图片同时保存至主库和备用库（占用额外磁盘或流量）</div>
              </div>
              <input
                type="checkbox"
                checked={storageDraft.backup_media}
                onChange={(e) =>
                  setStorageDraft((prev) =>
                    prev ? { ...prev, backup_media: (e.target as HTMLInputElement).checked } : prev,
                  )
                }
              />
            </label>
          </div>

          <div class="row wrap" style={{ marginTop: "10px", gap: "8px" }}>
            <button
              class="btn btn-primary btn-sm"
              disabled={savingStorage}
              onClick={handleSaveStorage}
            >
              {savingStorage ? "保存中..." : "保存存储策略"}
            </button>
            <button
              class="btn btn-sm"
              disabled={backingUpStorage}
              onClick={handleBackupStorage}
            >
              {backingUpStorage ? "备份中..." : "立即备份漫画库"}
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
          </div>
        </div>
      )}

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
                  <strong>
                    存储库 (
                    {probes.storage.mode === "dual"
                      ? `双库共用 · 主${probes.storage.primary === "local" ? "本地" : "云端"}`
                      : probes.storage.mode === "s3"
                        ? "R2 / S3 云端"
                        : probes.storage.mode === "local"
                          ? "本地存储"
                          : "Catbox 回退"}
                    )
                  </strong>
                  <div class="top-sub">
                    {probes.storage.local && (
                      <div>
                        本地：{probes.storage.local.ok ? "可写正常" : probes.storage.local.error || "异常"}
                        {probes.storage.local.latency_ms != null ? ` (${probes.storage.local.latency_ms}ms)` : ""}
                      </div>
                    )}
                    {probes.storage.cloud ? (
                      <div>
                        云端：
                        {probes.storage.cloud.ok
                          ? `Bucket ${probes.storage.cloud.bucket} (${probes.storage.cloud.region})`
                          : probes.storage.cloud.error || "异常"}
                        {probes.storage.cloud.latency_ms != null ? ` (${probes.storage.cloud.latency_ms}ms)` : ""}
                      </div>
                    ) : probes.storage.mode === "catbox" ? (
                      "未配置 S3/R2，当前使用 Catbox"
                    ) : null}
                  </div>
                </div>
                <div class="row">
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

      {showCreateModal && (
        <div class="modal-backdrop" onClick={() => !creating && setShowCreateModal(false)}>
          <div class="sheet" style={{ maxWidth: "480px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 10px", fontSize: "16px" }}>新增远程下载节点</h3>
            <div style={{ marginBottom: "12px" }}>
              <div class="top-sub" style={{ marginBottom: "5px" }}>
                节点名称（例如：Tokyo-01、JP-VPS）
              </div>
              <input
                class="input"
                value={newNodeName}
                onInput={(e) => setNewNodeName((e.target as HTMLInputElement).value)}
                placeholder="输入节点名称"
                autoFocus
              />
            </div>
            <div style={{ marginBottom: "14px" }}>
              <div class="top-sub" style={{ marginBottom: "6px" }}>
                允许领取的图源（至少选一项）：
              </div>
              <div class="chips">
                {ALL_SOURCES.map((src) => {
                  const active = newNodeCaps.includes(src);
                  return (
                    <button
                      key={src}
                      type="button"
                      class={`chip ${active ? "active" : ""}`}
                      onClick={() => setNewNodeCaps(toggleSourceInList(newNodeCaps, src))}
                    >
                      {sourceLabel(src)}
                    </button>
                  );
                })}
              </div>
            </div>
            <div style={{ marginBottom: "14px" }}>
              <div class="top-sub" style={{ marginBottom: "6px" }}>
                节点优先级（-100 ~ 100，数值越高越优先抢单）：
              </div>
              <div class="row wrap" style={{ gap: "8px" }}>
                <input
                  class="input mono"
                  type="number"
                  min={-100}
                  max={100}
                  step={1}
                  style={{ width: "110px" }}
                  value={newNodePriority}
                  onInput={(e) => setNewNodePriority((e.target as HTMLInputElement).value)}
                />
                <div class="chips">
                  {[
                    { label: "高 (+10)", val: "10" },
                    { label: "默认 (0)", val: "0" },
                    { label: "低 (-10)", val: "-10" },
                  ].map((preset) => (
                    <button
                      key={preset.val}
                      type="button"
                      class={`chip ${newNodePriority.trim() === preset.val ? "active" : ""}`}
                      onClick={() => setNewNodePriority(preset.val)}
                    >
                      {preset.label}
                    </button>
                  ))}
                </div>
              </div>
            </div>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button
                class="btn"
                disabled={creating}
                onClick={() => {
                  setShowCreateModal(false);
                  setNewNodeName("");
                  setNewNodeCaps(["jmcomic", "ehentai", "exhentai", "nhentai"]);
                  setNewNodePriority("0");
                }}
              >
                取消
              </button>
              <button class="btn btn-primary" disabled={creating} onClick={handleCreateNode}>
                {creating ? "创建中..." : "创建并生成令牌"}
              </button>
            </div>
          </div>
        </div>
      )}

      {issuedTokenInfo && (
        <div class="modal-backdrop" onClick={() => setIssuedTokenInfo(null)}>
          <div class="sheet" style={{ maxWidth: "560px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 6px", fontSize: "16px" }}>
              {issuedTokenInfo.rotated ? "节点令牌已轮换" : "工作节点创建成功"}
            </h3>
            <p style={{ margin: "0 0 10px", color: "var(--warn)", fontSize: "12px" }}>
              ⚠️ 明文令牌仅显示这一次，关闭弹窗后无法再次查看，请妥善保存。
            </p>
            <div style={{ marginBottom: "10px" }}>
              <div class="top-sub" style={{ marginBottom: "4px" }}>
                WORKER_TOKEN
              </div>
              <div class="row">
                <input class="input mono" readOnly value={issuedTokenInfo.token} />
                <button
                  class="btn btn-sm"
                  onClick={() => copyText(issuedTokenInfo.token, "已复制 WORKER_TOKEN")}
                >
                  复制
                </button>
              </div>
            </div>
            <div style={{ marginBottom: "12px" }}>
              <div class="top-sub" style={{ marginBottom: "4px" }}>
                附属节点一键安装命令（适配 Ubuntu / Debian / Alpine，原生运行轻量 Rust Agent，无需 Docker）
              </div>
              <div class="log-box" style={{ maxHeight: "150px", marginBottom: "6px" }}>
                {buildWorkerInstallCommand(issuedTokenInfo)}
              </div>
              <div class="top-sub" style={{ marginBottom: "6px" }}>
                自动配置 systemd / OpenRC 服务并将令牌写入 <code>chmod 600</code> 的独立环境文件；如需启用 ExHentai，可在末尾追加 <code>--ex-cookie &apos;...&apos;</code>。
              </div>
              <button
                class="btn btn-primary btn-sm"
                onClick={() => copyText(buildWorkerInstallCommand(issuedTokenInfo), "已复制一键安装命令")}
              >
                复制一键安装命令
              </button>
            </div>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button class="btn btn-primary" onClick={() => setIssuedTokenInfo(null)}>
                我已保存
              </button>
            </div>
          </div>
        </div>
      )}

      {editingCapsNode && (
        <div class="modal-backdrop" onClick={() => !savingCaps && setEditingCapsNode(null)}>
          <div class="sheet" style={{ maxWidth: "460px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 8px", fontSize: "16px" }}>配置图源亲和 · {editingCapsNode.name}</h3>
            <p style={{ margin: "0 0 10px", color: "var(--hint)", fontSize: "12px" }}>
              仅当节点在管理端配置和节点本地 WORKER_SOURCES 同时包含该图源时，才会领取该图源的漫画任务。
            </p>
            <div class="chips" style={{ marginBottom: "14px" }}>
              {ALL_SOURCES.map((src) => {
                const active = editingCaps.includes(src);
                return (
                  <button
                    key={src}
                    type="button"
                    class={`chip ${active ? "active" : ""}`}
                    onClick={() => setEditingCaps(toggleSourceInList(editingCaps, src))}
                  >
                    {sourceLabel(src)}
                  </button>
                );
              })}
            </div>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button class="btn" disabled={savingCaps} onClick={() => setEditingCapsNode(null)}>
                取消
              </button>
              <button class="btn btn-primary" disabled={savingCaps} onClick={handleSaveCaps}>
                {savingCaps ? "保存中..." : "保存配置"}
              </button>
            </div>
          </div>
        </div>
      )}

      {editingPriorityNode && (
        <div class="modal-backdrop" onClick={() => !savingPriority && setEditingPriorityNode(null)}>
          <div class="sheet" style={{ maxWidth: "460px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 8px", fontSize: "16px" }}>设置节点优先级 · {editingPriorityNode.name}</h3>
            <p style={{ margin: "0 0 10px", color: "var(--hint)", fontSize: "12px" }}>
              空闲且在线时，数值越高的节点优先领取任务（范围 -100 ~ 100）。高优先级节点忙碌或离线时，其他节点会自动并行接单。
            </p>
            <div class="row wrap" style={{ gap: "8px", marginBottom: "14px" }}>
              <input
                class="input mono"
                type="number"
                min={-100}
                max={100}
                step={1}
                style={{ width: "120px" }}
                value={editingPriority}
                onInput={(e) => setEditingPriority((e.target as HTMLInputElement).value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !savingPriority) handleSavePriority();
                }}
                autoFocus
              />
              <div class="chips">
                {[
                  { label: "最高 (+50)", val: "50" },
                  { label: "高 (+10)", val: "10" },
                  { label: "默认 (0)", val: "0" },
                  { label: "低 (-10)", val: "-10" },
                ].map((preset) => (
                  <button
                    key={preset.val}
                    type="button"
                    class={`chip ${editingPriority.trim() === preset.val ? "active" : ""}`}
                    onClick={() => setEditingPriority(preset.val)}
                  >
                    {preset.label}
                  </button>
                ))}
              </div>
            </div>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button class="btn" disabled={savingPriority} onClick={() => setEditingPriorityNode(null)}>
                取消
              </button>
              <button class="btn btn-primary" disabled={savingPriority} onClick={handleSavePriority}>
                {savingPriority ? "保存中..." : "保存优先级"}
              </button>
            </div>
          </div>
        </div>
      )}

      {confirmRotateNode && (
        <ConfirmModal
          title="轮换节点接入令牌"
          message={`确认轮换「${confirmRotateNode.name}」的 WORKER_TOKEN？旧令牌将立即失效，远程节点需更新环境变量后重启。`}
          confirmText="确认轮换"
          danger
          busy={busyNodeId === confirmRotateNode.id}
          onConfirm={handleRotateToken}
          onCancel={() => setConfirmRotateNode(null)}
        />
      )}

      {showRestoreModal && (
        <div class="modal-backdrop" onClick={() => !restoringStorage && setShowRestoreModal(false)}>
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
            <label class="row" style={{ gap: "8px", marginBottom: "14px", fontSize: "13px", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={restoreOverwrite}
                disabled={restoringStorage}
                onChange={(e) => setRestoreOverwrite((e.target as HTMLInputElement).checked)}
              />
              <span>覆盖本地已存在的漫画记录（进行中的任务会自动跳过）</span>
            </label>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button class="btn" disabled={restoringStorage} onClick={() => setShowRestoreModal(false)}>
                取消
              </button>
              <button class="btn btn-primary" disabled={restoringStorage} onClick={handleRestoreStorage}>
                {restoringStorage ? "恢复中..." : "开始恢复"}
              </button>
            </div>
          </div>
        </div>
      )}

      {confirmDeleteNode && (
        <div
          class="modal-backdrop"
          onClick={() => {
            if (busyNodeId !== confirmDeleteNode.id) {
              setConfirmDeleteNode(null);
              setUninstallConfirmed(false);
            }
          }}
        >
          <div class="sheet" style={{ maxWidth: "560px" }} onClick={(e) => e.stopPropagation()}>
            <h3 style={{ margin: "0 0 6px", fontSize: "16px" }}>
              卸载并删除节点 · {confirmDeleteNode.name}
            </h3>
            <p style={{ margin: "0 0 10px", color: "var(--warn)", fontSize: "12px" }}>
              请先在附属节点上执行下方卸载指令，完成后再手动勾选确认删除。删除后该节点接入令牌将立即失效。
            </p>
            <div style={{ marginBottom: "12px" }}>
              <div class="top-sub" style={{ marginBottom: "4px" }}>
                第 1 步：在附属节点运行卸载指令（适配 Ubuntu / Debian / Alpine）
              </div>
              <div class="log-box" style={{ maxHeight: "150px", marginBottom: "6px" }}>
                {buildWorkerUninstallCommand()}
              </div>
              <div class="top-sub" style={{ marginBottom: "6px" }}>
                将自动停止并移除 systemd / OpenRC 服务、二进制文件、配置、默认缓存目录及日志；若安装时自定义了 <code>--cache-dir</code>，请按需手动删除。
              </div>
              <button
                class="btn btn-sm"
                onClick={() => copyText(buildWorkerUninstallCommand(), "已复制卸载指令")}
              >
                复制卸载指令
              </button>
            </div>
            <label
              class="row"
              style={{
                gap: "8px",
                marginBottom: "14px",
                fontSize: "13px",
                cursor: "pointer",
                userSelect: "none",
              }}
            >
              <input
                type="checkbox"
                checked={uninstallConfirmed}
                disabled={busyNodeId === confirmDeleteNode.id}
                onChange={(e) => setUninstallConfirmed((e.target as HTMLInputElement).checked)}
              />
              <span>第 2 步：我已在附属节点执行卸载指令（或确认节点已下线），确认删除该节点</span>
            </label>
            <div class="row" style={{ justifyContent: "flex-end" }}>
              <button
                class="btn"
                disabled={busyNodeId === confirmDeleteNode.id}
                onClick={() => {
                  setConfirmDeleteNode(null);
                  setUninstallConfirmed(false);
                }}
              >
                取消
              </button>
              <button
                class="btn btn-danger"
                disabled={!uninstallConfirmed || busyNodeId === confirmDeleteNode.id}
                onClick={handleDeleteNode}
              >
                {busyNodeId === confirmDeleteNode.id ? "删除中..." : "确认删除节点"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
