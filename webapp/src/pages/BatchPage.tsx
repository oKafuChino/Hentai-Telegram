import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "../api/client";
import { StatusBadge, formatTimestamp, isTerminalStatus, sourceShort } from "../components/common";
import { hapticLight, hapticNotify, openExternalUrl } from "../telegram";
import type { BatchPreviewPayload, BatchRecord, MePayload, TaskSummary } from "../types";

export function BatchPage({
  me,
  onToast,
}: {
  me: MePayload;
  onToast: (msg: string) => void;
}) {
  const [rawText, setRawText] = useState("");
  const [gallerySource, setGallerySource] = useState("");
  const [force, setForce] = useState(false);
  const [notifyBot, setNotifyBot] = useState(me.send_bot_notifications);
  const [preview, setPreview] = useState<BatchPreviewPayload | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [submitting, setSubmitting] = useState(false);

  const [subTab, setSubTab] = useState<"active" | "history" | "tasks">("active");
  const [batches, setBatches] = useState<BatchRecord[]>([]);
  const [tasks, setTasks] = useState<TaskSummary[]>([]);
  const [expandedIds, setExpandedIds] = useState<Record<string, boolean>>({});
  const [loadingList, setLoadingList] = useState(true);
  const reqIdRef = useRef(0);
  const previewReqIdRef = useRef(0);
  const loadInFlightRef = useRef(false);
  const mountedRef = useRef(true);
  const busyActionRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const hasRunning =
    subTab === "tasks"
      ? tasks.some((t) => !isTerminalStatus(t.status))
      : batches.some((b) => b.has_active || b.submit_state === "SUBMITTING");

  const loadList = async (silent = false) => {
    if (silent && loadInFlightRef.current) return;
    loadInFlightRef.current = true;
    const reqId = ++reqIdRef.current;
    if (!silent) setLoadingList(true);
    try {
      if (subTab === "tasks") {
        const res = await api.listTasks(false, 50);
        if (!mountedRef.current || reqId !== reqIdRef.current) return;
        setTasks(res);
      } else {
        const res = await api.listBatches(subTab, 1, 20);
        if (!mountedRef.current || reqId !== reqIdRef.current) return;
        setBatches(res.items);
      }
    } catch (err) {
      if (mountedRef.current && reqId === reqIdRef.current && !silent) {
        onToast(err instanceof Error ? err.message : "加载任务列表失败");
      }
    } finally {
      loadInFlightRef.current = false;
      if (mountedRef.current && reqId === reqIdRef.current) setLoadingList(false);
    }
  };

  useEffect(() => {
    loadList();
  }, [subTab]);

  useEffect(() => {
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") {
        loadList(true);
      }
    }, hasRunning ? 2000 : 10000);
    return () => window.clearInterval(timer);
  }, [subTab, hasRunning]);

  const handlePreview = async () => {
    const reqId = ++previewReqIdRef.current;
    if (!rawText.trim()) {
      setPreview(null);
      return;
    }
    hapticLight();
    setPreviewing(true);
    try {
      const res = await api.previewBatch(rawText, gallerySource);
      if (!mountedRef.current || reqId !== previewReqIdRef.current) return;
      setPreview(res);
    } catch (err) {
      if (mountedRef.current && reqId === previewReqIdRef.current) {
        onToast(err instanceof Error ? err.message : "预检解析失败");
      }
    } finally {
      if (mountedRef.current && reqId === previewReqIdRef.current) {
        setPreviewing(false);
      }
    }
  };

  const handleSubmit = async () => {
    if (submitting || busyActionRef.current) return;
    if (!rawText.trim()) {
      onToast("请先输入要下载的漫画 ID 或链接");
      return;
    }
    previewReqIdRef.current += 1;
    busyActionRef.current = true;
    hapticLight();
    setSubmitting(true);
    try {
      const created = await api.createBatch({
        text: rawText,
        force,
        notify_bot: notifyBot,
        gallery_source: gallerySource,
      });
      if (!mountedRef.current) return;
      hapticNotify("success");
      setRawText("");
      setPreview(null);
      setSubTab("active");
      setExpandedIds((prev) => ({ ...prev, [created.id]: true }));
      onToast(`已提交批次（共 ${created.stats.total} 条），正在后台解析入队`);
      loadList(true);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "提交批量任务失败");
    } finally {
      busyActionRef.current = false;
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const handleCancelBatch = async (batchId: string) => {
    hapticLight();
    try {
      const res = await api.cancelBatch(batchId);
      if (!mountedRef.current) return;
      onToast(`已请求取消 ${res.cancelled_count} 个未完成任务`);
      loadList(true);
    } catch (err) {
      if (mountedRef.current) onToast(err instanceof Error ? err.message : "取消批次失败");
    }
  };

  const handleRefillFailed = (batch: BatchRecord) => {
    const failedLines = batch.items
      .filter((it) => it.state === "failed" || it.task_status === "FAILED")
      .map((it) => it.raw)
      .filter(Boolean);
    if (!failedLines.length) {
      onToast("该批次暂无失败条目");
      return;
    }
    previewReqIdRef.current += 1;
    setRawText(failedLines.join("\n"));
    setPreview(null);
    window.scrollTo({ top: 0, behavior: "smooth" });
    onToast(`已回填 ${failedLines.length} 条失败记录到输入框`);
  };

  const handleCancelTask = async (taskId: string) => {
    hapticLight();
    try {
      await api.cancelTask(taskId);
      onToast("已请求取消任务");
      loadList(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "取消失败");
    }
  };

  const handleRetryTask = async (taskId: string) => {
    hapticLight();
    try {
      await api.retryTask(taskId);
      hapticNotify("success");
      onToast("已重新入队");
      loadList(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "重试失败");
    }
  };

  const toggleExpand = (id: string) => {
    setExpandedIds((prev) => ({ ...prev, [id]: !prev[id] }));
  };

  return (
    <div>
      <div class="card">
        <div class="card-header">
          <h2 class="card-title">新建批量下载</h2>
          <span class="top-sub">单次上限 {me.max_batch_items} 条</span>
        </div>

        <textarea
          class="textarea"
          value={rawText}
          onInput={(e) => {
            previewReqIdRef.current += 1;
            setRawText((e.target as HTMLTextAreaElement).value);
            if (preview) setPreview(null);
          }}
          placeholder={
            "每行输入一个车牌号或漫画链接（支持混用）：\n123456\nJM234567 force\nNH345678\nhttps://exhentai.org/g/123456/0123456789/\nhttps://e-hentai.org/g/123456/0123456789/"
          }
        />

        <div class="grid-2" style={{ marginTop: "10px" }}>
          <div>
            <div class="top-sub" style={{ marginBottom: "4px" }}>
              强制指定图源（可选）
            </div>
            <select
              class="select"
              value={gallerySource}
              onChange={(e) => {
                previewReqIdRef.current += 1;
                setGallerySource((e.target as HTMLSelectElement).value);
                setPreview(null);
              }}
            >
              <option value="">自动识别混合图源（默认）</option>
              <option value="jmcomic">仅 JMComic</option>
              <option value="exhentai">仅 ExHentai</option>
              <option value="ehentai">仅 E-Hentai</option>
              <option value="nhentai">仅 nHentai</option>
            </select>
          </div>
          <div>
            <div class="top-sub" style={{ marginBottom: "4px" }}>
              节点调度模式
            </div>
            <select class="select" disabled value={me.features.multi_node ? "multi" : "local"}>
              <option value="multi">多节点自动调度（每节点 1 本）</option>
              <option value="local">主节点单机队列顺序调度</option>
            </select>
          </div>
        </div>

        <div style={{ marginTop: "8px" }}>
          <label class="switch-row">
            <span>强制重新抓取覆盖已发布漫画（force）</span>
            <input type="checkbox" checked={force} onChange={(e) => setForce((e.target as HTMLInputElement).checked)} />
          </label>
          <label class="switch-row">
            <span>同步在 Bot 私聊推送进度卡片</span>
            <input
              type="checkbox"
              checked={notifyBot}
              onChange={(e) => setNotifyBot((e.target as HTMLInputElement).checked)}
            />
          </label>
        </div>

        <div class="row wrap" style={{ marginTop: "10px" }}>
          <button class="btn" disabled={!rawText.trim() || previewing || submitting} onClick={handlePreview}>
            {previewing ? "解析中..." : "格式预检"}
          </button>
          <button
            class="btn btn-primary"
            style={{ flex: 1 }}
            disabled={!rawText.trim() || submitting}
            onClick={handleSubmit}
          >
            {submitting ? "正在创建批次..." : "提交批量下载"}
          </button>
        </div>

        {preview && (
          <div style={{ marginTop: "12px", paddingTop: "10px", borderTop: "1px solid var(--sep)" }}>
            <div class="row wrap" style={{ gap: "6px", marginBottom: "8px" }}>
              <span class="badge badge-info">共 {preview.total} 条</span>
              <span class="badge badge-ok">可提交 {preview.valid_count}</span>
              {preview.duplicate_count > 0 && <span class="badge badge-warn">批内重复 {preview.duplicate_count}</span>}
              {preview.invalid_count > 0 && <span class="badge badge-danger">格式无效 {preview.invalid_count}</span>}
              {preview.exceeds_limit && (
                <span class="badge badge-danger">超出单批上限 {preview.max_items} 条</span>
              )}
            </div>
            <div style={{ maxHeight: "180px", overflowY: "auto" }}>
              {preview.items.map((item) => (
                <div key={item.index} class="list-item" style={{ padding: "6px 0" }}>
                  <div class="row-between wrap">
                    <div class="row" style={{ gap: "6px", minWidth: 0 }}>
                      <span class="top-sub mono">{item.index}.</span>
                      <code class="mono" style={{ fontSize: "12px" }}>
                        {item.display_id}
                      </code>
                      {item.force && <span class="badge badge-warn">FORCE</span>}
                    </div>
                    {!item.valid ? (
                      <span class="badge badge-danger">{item.reason}</span>
                    ) : item.reason ? (
                      <span class="badge badge-warn">{item.reason}</span>
                    ) : (
                      <span class="badge badge-ok">就绪</span>
                    )}
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}
      </div>

      <div class="row-between wrap" style={{ marginBottom: "10px" }}>
        <div class="segmented">
          <button class={subTab === "active" ? "active" : ""} onClick={() => setSubTab("active")}>
            活跃批次
          </button>
          <button class={subTab === "history" ? "active" : ""} onClick={() => setSubTab("history")}>
            历史批次
          </button>
          <button class={subTab === "tasks" ? "active" : ""} onClick={() => setSubTab("tasks")}>
            任务流水
          </button>
        </div>
        <button class="btn btn-sm" onClick={() => loadList()}>
          刷新
        </button>
      </div>

      {loadingList ? (
        <div class="card empty-state">加载中...</div>
      ) : subTab === "tasks" ? (
        tasks.length === 0 ? (
          <div class="card empty-state">暂无任务</div>
        ) : (
          <div class="card">
            {tasks.map((t) => (
              <div key={t.id} class="list-item">
                <div class="row-between wrap">
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div class="row wrap" style={{ gap: "6px" }}>
                      <span class="badge badge-muted">{sourceShort(t.source)}</span>
                      {(t.assigned_node_name || t.assigned_node_id) && (
                        <span class="badge badge-info">{t.assigned_node_name || t.assigned_node_id}</span>
                      )}
                      <code class="mono" style={{ fontSize: "12px" }}>
                        {t.display_id || t.id.slice(0, 8)}
                      </code>
                      <strong>{t.title || "未命名"}</strong>
                    </div>
                    <div class="top-sub" style={{ marginTop: "3px" }}>
                      {formatTimestamp(t.updated_at)}
                      {t.progress ? ` · ${t.progress}` : ""}
                      {t.error ? ` · ${t.error}` : ""}
                    </div>
                  </div>
                  <div class="row" style={{ gap: "6px" }}>
                    <StatusBadge status={t.status} />
                    {!isTerminalStatus(t.status) && (
                      <button class="btn btn-sm btn-danger" onClick={() => handleCancelTask(t.id)}>
                        取消
                      </button>
                    )}
                    {t.status === "FAILED" && (
                      <button class="btn btn-sm" onClick={() => handleRetryTask(t.id)}>
                        重试
                      </button>
                    )}
                    {t.channel_link && (
                      <button class="btn btn-sm" onClick={() => openExternalUrl(t.channel_link!)}>
                        推文
                      </button>
                    )}
                  </div>
                </div>
              </div>
            ))}
          </div>
        )
      ) : batches.length === 0 ? (
        <div class="card empty-state">{subTab === "active" ? "当前没有运行中的批次" : "暂无历史批次"}</div>
      ) : (
        batches.map((b) => {
          const isOpen = !!expandedIds[b.id];
          const doneCount = b.stats.completed + b.stats.skipped + b.stats.submit_failed + b.stats.failed + b.stats.cancelled;
          const pct = b.stats.total > 0 ? Math.min(100, Math.max(0, Math.round((doneCount / b.stats.total) * 100))) : 0;
          const hasRetryable = b.stats.submit_failed > 0 || b.stats.failed > 0;

          return (
            <div key={b.id} class="card">
              <div class="row-between wrap" style={{ marginBottom: "8px" }}>
                <div>
                  <div class="row wrap" style={{ gap: "6px" }}>
                    <strong class="mono">批次 #{b.id.slice(0, 8)}</strong>
                    {b.submit_state === "SUBMITTING" ? (
                      <span class="badge badge-info">解析入队中 {b.submit_progress}</span>
                    ) : b.has_active ? (
                      <span class="badge badge-info">执行中</span>
                    ) : (
                      <span class="badge badge-ok">已结束</span>
                    )}
                  </div>
                  <div class="top-sub" style={{ marginTop: "3px" }}>
                    {formatTimestamp(b.created_at)} · 共 {b.stats.total} 条（完成 {b.stats.completed} / 跳过{" "}
                    {b.stats.skipped} / 失败 {b.stats.failed + b.stats.submit_failed}）
                  </div>
                </div>
                <div class="row wrap" style={{ gap: "6px" }}>
                  {b.has_active && (
                    <button class="btn btn-sm btn-danger" onClick={() => handleCancelBatch(b.id)}>
                      取消剩余
                    </button>
                  )}
                  {hasRetryable && (
                    <button class="btn btn-sm" onClick={() => handleRefillFailed(b)}>
                      失败重填
                    </button>
                  )}
                  <button class="btn btn-sm" onClick={() => toggleExpand(b.id)}>
                    {isOpen ? "收起" : "明细"}
                  </button>
                </div>
              </div>

              <div class="progress-track">
                <div class="progress-fill" style={{ width: `${pct}%` }} />
              </div>

              {isOpen && (
                <div style={{ marginTop: "10px", paddingTop: "8px", borderTop: "1px solid var(--sep)" }}>
                  {b.items.map((item) => (
                    <div key={item.index} class="list-item">
                      <div class="row-between wrap">
                        <div style={{ minWidth: 0, flex: 1 }}>
                          <div class="row wrap" style={{ gap: "6px" }}>
                            <span class="top-sub mono">{item.index}.</span>
                            {item.source && <span class="badge badge-muted">{sourceShort(item.source)}</span>}
                            {(item.assigned_node_name || item.assigned_node_id) && (
                              <span class="badge badge-info">{item.assigned_node_name || item.assigned_node_id}</span>
                            )}
                            <code class="mono" style={{ fontSize: "12px" }}>
                              {item.display_id}
                            </code>
                            {item.title && <span style={{ fontWeight: 600 }}>{item.title}</span>}
                          </div>
                          <div class="top-sub" style={{ marginTop: "2px" }}>
                            {item.reason || item.error || item.progress || (item.state === "pending" ? "等待入队..." : "")}
                          </div>
                        </div>
                        <div class="row" style={{ gap: "6px" }}>
                          {item.task_status ? (
                            <StatusBadge status={item.task_status} />
                          ) : item.state === "skipped" ? (
                            <span class="badge badge-warn">已跳过</span>
                          ) : item.state === "failed" ? (
                            <span class="badge badge-danger">提交失败</span>
                          ) : (
                            <span class="badge badge-muted">解析中</span>
                          )}
                          {item.task_id && item.task_status && !isTerminalStatus(item.task_status) && (
                            <button class="btn btn-sm btn-danger" onClick={() => handleCancelTask(item.task_id!)}>
                              取消
                            </button>
                          )}
                          {item.task_id && item.task_status === "FAILED" && (
                            <button class="btn btn-sm" onClick={() => handleRetryTask(item.task_id!)}>
                              重试
                            </button>
                          )}
                          {item.channel_link && (
                            <button class="btn btn-sm" onClick={() => openExternalUrl(item.channel_link!)}>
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
          );
        })
      )}
    </div>
  );
}
