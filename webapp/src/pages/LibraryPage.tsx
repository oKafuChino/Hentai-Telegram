import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "../api/client";
import {
  ConfirmModal,
  StatusBadge,
  formatTimestamp,
  isTerminalStatus,
  sourceShort,
} from "../components/common";
import { hapticLight, hapticNotify, openExternalUrl } from "../telegram";
import type { AdminJob, MangaDetailPayload, MangaListItem } from "../types";

export function LibraryPage({ onToast }: { onToast: (msg: string) => void }) {
  const [query, setQuery] = useState("");
  const [debouncedQuery, setDebouncedQuery] = useState("");
  const [source, setSource] = useState("all");
  const [status, setStatus] = useState("all");
  const [sort, setSort] = useState("newest");
  const [page, setPage] = useState(1);

  const [items, setItems] = useState<MangaListItem[]>([]);
  const [total, setTotal] = useState(0);
  const [totalPages, setTotalPages] = useState(1);
  const [loading, setLoading] = useState(true);
  const [exporting, setExporting] = useState(false);

  const [detail, setDetail] = useState<MangaDetailPayload | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [brokenCovers, setBrokenCovers] = useState<Record<number, boolean>>({});

  const [editing, setEditing] = useState(false);
  const [editTitle, setEditTitle] = useState("");
  const [editAuthors, setEditAuthors] = useState("");
  const [editTags, setEditTags] = useState("");
  const [savingEdit, setSavingEdit] = useState(false);

  const [activeJob, setActiveJob] = useState<AdminJob | null>(null);
  const [startingRepublish, setStartingRepublish] = useState(false);
  const [redownloading, setRedownloading] = useState(false);
  const [confirmDeleteOne, setConfirmDeleteOne] = useState<MangaDetailPayload | null>(null);
  const [deletingOne, setDeletingOne] = useState(false);

  const [showDangerZone, setShowDangerZone] = useState(false);
  const [confirmDeleteAll, setConfirmDeleteAll] = useState(false);
  const [startingDeleteAll, setStartingDeleteAll] = useState(false);
  const [deleteAllJob, setDeleteAllJob] = useState<AdminJob | null>(null);
  const listReqIdRef = useRef(0);
  const detailReqIdRef = useRef(0);
  const currentDetailKeyRef = useRef<string | null>(null);
  const detailPollRef = useRef<number | null>(null);
  const deleteAllPollRef = useRef<number | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (detailPollRef.current !== null) window.clearInterval(detailPollRef.current);
      if (deleteAllPollRef.current !== null) window.clearInterval(deleteAllPollRef.current);
    };
  }, []);

  useEffect(() => {
    if (query === debouncedQuery) return;
    const t = window.setTimeout(() => {
      setPage(1);
      setDebouncedQuery(query);
    }, 300);
    return () => window.clearTimeout(t);
  }, [query, debouncedQuery]);

  const loadList = async (silent = false) => {
    const reqId = ++listReqIdRef.current;
    if (!silent) setLoading(true);
    try {
      const res = await api.listManga({
        q: debouncedQuery,
        source: source === "all" ? "" : source,
        status: status === "all" ? "" : status,
        sort,
        page,
        page_size: 20,
      });
      if (reqId !== listReqIdRef.current) return;
      setItems(res.items);
      setTotal(res.total);
      setTotalPages(res.total_pages);
    } catch (err) {
      if (reqId === listReqIdRef.current && !silent) {
        onToast(err instanceof Error ? err.message : "加载漫画列表失败");
      }
    } finally {
      if (reqId === listReqIdRef.current) setLoading(false);
    }
  };

  useEffect(() => {
    loadList();
  }, [debouncedQuery, source, status, sort, page]);

  const closeDetail = () => {
    detailReqIdRef.current += 1;
    currentDetailKeyRef.current = null;
    if (detailPollRef.current !== null) {
      window.clearInterval(detailPollRef.current);
      detailPollRef.current = null;
    }
    setLoadingDetail(false);
    setDetail(null);
    setActiveJob(null);
  };

  const openDetail = async (item: MangaListItem) => {
    hapticLight();
    const reqId = ++detailReqIdRef.current;
    const key = `${item.source}:${item.source_id}`;
    currentDetailKeyRef.current = key;
    if (detailPollRef.current !== null) {
      window.clearInterval(detailPollRef.current);
      detailPollRef.current = null;
    }
    setDetail(null);
    setLoadingDetail(true);
    setEditing(false);
    setActiveJob(null);
    try {
      const res = await api.getMangaDetail(item.source, item.source_id);
      if (reqId !== detailReqIdRef.current) return;
      setDetail(res);
      setEditTitle(res.title);
      setEditAuthors(res.authors.join(", "));
      setEditTags(res.tags.join(", "));
    } catch (err) {
      if (reqId === detailReqIdRef.current) {
        onToast(err instanceof Error ? err.message : "读取漫画详情失败");
      }
    } finally {
      if (reqId === detailReqIdRef.current) setLoadingDetail(false);
    }
  };

  const pollJob = (
    timerRef: { current: number | null },
    job: AdminJob,
    onUpdate: (j: AdminJob) => void,
    onDone: (j: AdminJob) => void,
    expectedKey?: string,
  ) => {
    if (timerRef.current !== null) window.clearInterval(timerRef.current);
    onUpdate(job);
    let pollErrs = 0;
    timerRef.current = window.setInterval(async () => {
      if (!mountedRef.current || (expectedKey && currentDetailKeyRef.current !== expectedKey)) {
        if (timerRef.current !== null) {
          window.clearInterval(timerRef.current);
          timerRef.current = null;
        }
        return;
      }
      try {
        const latest = await api.getJob(job.id);
        pollErrs = 0;
        if (!mountedRef.current || (expectedKey && currentDetailKeyRef.current !== expectedKey)) {
          if (timerRef.current !== null) {
            window.clearInterval(timerRef.current);
            timerRef.current = null;
          }
          return;
        }
        onUpdate(latest);
        if (latest.status !== "RUNNING") {
          if (timerRef.current !== null) {
            window.clearInterval(timerRef.current);
            timerRef.current = null;
          }
          onDone(latest);
        }
      } catch {
        pollErrs += 1;
        if (pollErrs >= 3) {
          if (timerRef.current !== null) {
            window.clearInterval(timerRef.current);
            timerRef.current = null;
          }
          if (mountedRef.current && (!expectedKey || currentDetailKeyRef.current === expectedKey)) {
            onUpdate({ ...job, status: "FAILED", error: "进度轮询中断，请刷新查看结果" });
            onToast("进度轮询中断，请稍后刷新查看");
          }
        }
      }
    }, 1500);
  };

  const handleSaveEdit = async () => {
    if (!detail) return;
    const expectedKey = `${detail.source}:${detail.source_id}`;
    setSavingEdit(true);
    try {
      const updated = await api.patchManga(detail.source, detail.source_id, {
        title: editTitle,
        authors: editAuthors.split(/[,，、\n]/).map((s) => s.trim()).filter(Boolean),
        tags: editTags.split(/[,，、\n]/).map((s) => s.trim()).filter(Boolean),
      });
      if (!mountedRef.current) return;
      if (currentDetailKeyRef.current === expectedKey) {
        setDetail(updated);
        setEditing(false);
      }
      hapticNotify("success");
      onToast("元数据已更新");
      loadList(true);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "保存失败");
    } finally {
      if (mountedRef.current) setSavingEdit(false);
    }
  };

  const handleRepublish = async () => {
    if (!detail || startingRepublish || activeJob?.status === "RUNNING") return;
    const targetSource = detail.source;
    const targetId = detail.source_id;
    const targetKey = `${targetSource}:${targetId}`;
    hapticLight();
    setStartingRepublish(true);
    try {
      const job = await api.republishManga(targetSource, targetId);
      pollJob(
        detailPollRef,
        job,
        setActiveJob,
        (finished) => {
          if (finished.status === "COMPLETED") {
            hapticNotify("success");
            onToast("Telegraph 已重新生成并发布");
            api.getMangaDetail(targetSource, targetId)
              .then((fresh) => {
                if (mountedRef.current && currentDetailKeyRef.current === targetKey) {
                  setDetail(fresh);
                }
              })
              .catch(() => {});
            loadList(true);
          } else {
            hapticNotify("error");
            onToast(finished.error || "重新生成失败");
          }
        },
        targetKey,
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : "启动重发任务失败");
    } finally {
      if (mountedRef.current) setStartingRepublish(false);
    }
  };

  const handleRedownload = async () => {
    if (!detail || redownloading) return;
    const targetSource = detail.source;
    const targetId = detail.source_id;
    const expectedKey = `${targetSource}:${targetId}`;
    hapticLight();
    setRedownloading(true);
    try {
      await api.redownloadManga(targetSource, targetId);
      if (!mountedRef.current) return;
      hapticNotify("success");
      onToast("已创建强制重新抓取任务");
      const fresh = await api.getMangaDetail(targetSource, targetId);
      if (mountedRef.current && currentDetailKeyRef.current === expectedKey) {
        setDetail(fresh);
      }
      loadList(true);
    } catch (err) {
      if (!mountedRef.current) return;
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "重下失败");
    } finally {
      if (mountedRef.current) setRedownloading(false);
    }
  };

  const handleConfirmDeleteOne = async () => {
    if (!confirmDeleteOne) return;
    setDeletingOne(true);
    try {
      const res = await api.deleteManga(confirmDeleteOne.source, confirmDeleteOne.source_id);
      hapticNotify("success");
      setConfirmDeleteOne(null);
      closeDetail();
      onToast(
        `已删除：Telegraph ${res.deleted_telegraph_count ?? 0} 篇 · 频道 ${
          res.deleted_channel_msgs ?? 0
        } 条 · 云端对象存储 (S3/R2) ${res.deleted_r2_count ?? 0} 个文件`,
      );
      loadList(true);
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "删除失败");
    } finally {
      setDeletingOne(false);
    }
  };

  const handleExport = async () => {
    hapticLight();
    setExporting(true);
    try {
      const res = await api.exportManga();
      if (res.sent) {
        hapticNotify("success");
        onToast(`已通过 Bot 私聊发送 Excel（${res.count} 本）`);
      } else {
        onToast(res.message || "暂无可导出内容");
      }
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "导出失败");
    } finally {
      setExporting(false);
    }
  };

  const handleDeleteAll = async (phrase: string) => {
    if (startingDeleteAll || deleteAllJob?.status === "RUNNING") return;
    setStartingDeleteAll(true);
    try {
      const job = await api.deleteAll(phrase);
      setConfirmDeleteAll(false);
      pollJob(deleteAllPollRef, job, setDeleteAllJob, (finished) => {
        if (finished.status === "COMPLETED") {
          hapticNotify("success");
          onToast("漫画库已全部清空");
          closeDetail();
          setPage(1);
          loadList();
        } else {
          hapticNotify("error");
          onToast(finished.error || "清空失败");
        }
      });
    } catch (err) {
      hapticNotify("error");
      onToast(err instanceof Error ? err.message : "清空操作失败");
    } finally {
      if (mountedRef.current) setStartingDeleteAll(false);
    }
  };

  const handleCancelOrRetryTask = async (taskId: string, action: "cancel" | "retry") => {
    hapticLight();
    try {
      if (action === "cancel") {
        await api.cancelTask(taskId);
        onToast("已请求取消任务");
      } else {
        await api.retryTask(taskId);
        onToast("已重新入队");
      }
      if (detail) {
        const key = `${detail.source}:${detail.source_id}`;
        const fresh = await api.getMangaDetail(detail.source, detail.source_id);
        if (mountedRef.current && currentDetailKeyRef.current === key) {
          setDetail(fresh);
        }
      }
      loadList(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : "操作失败");
    }
  };

  return (
    <div>
      <div class="card">
        <div class="row wrap" style={{ marginBottom: "10px" }}>
          <input
            class="input"
            style={{ flex: 1, minWidth: "180px" }}
            value={query}
            onInput={(e) => setQuery((e.target as HTMLInputElement).value)}
            placeholder="搜索标题、作者、标签或 ID (如 JM123456)..."
          />
          <button class="btn btn-sm" disabled={exporting} onClick={handleExport}>
            {exporting ? "导出中..." : "导出 Excel"}
          </button>
          <button class="btn btn-sm" onClick={() => loadList()}>
            刷新
          </button>
        </div>

        <div class="chips" style={{ marginBottom: "10px" }}>
          {[
            { id: "all", label: "全部图源" },
            { id: "jmcomic", label: "JMComic" },
            { id: "exhentai", label: "ExHentai" },
            { id: "ehentai", label: "E-Hentai" },
            { id: "nhentai", label: "nHentai" },
          ].map((s) => (
            <button
              key={s.id}
              class={`chip ${source === s.id ? "active" : ""}`}
              onClick={() => {
                setPage(1);
                setSource(s.id);
              }}
            >
              {s.label}
            </button>
          ))}
        </div>

        <div class="grid-2">
          <select
            class="select"
            value={status}
            onChange={(e) => {
              setPage(1);
              setStatus((e.target as HTMLSelectElement).value);
            }}
          >
            <option value="all">状态：全部</option>
            <option value="completed">已完成发布</option>
            <option value="active">处理中 / 排队中</option>
            <option value="failed">失败 / 已取消</option>
            <option value="no_telegraph">缺少 Telegraph 页面</option>
          </select>
          <select
            class="select"
            value={sort}
            onChange={(e) => {
              setPage(1);
              setSort((e.target as HTMLSelectElement).value);
            }}
          >
            <option value="newest">排序：最新入库</option>
            <option value="oldest">排序：最早入库</option>
            <option value="title">排序：标题 A-Z</option>
            <option value="chapters">排序：章节最多</option>
          </select>
        </div>
      </div>

      {deleteAllJob && deleteAllJob.status === "RUNNING" && (
        <div class="card" style={{ borderColor: "var(--danger)" }}>
          <strong>正在清空全部内容...</strong>
          <div class="top-sub" style={{ marginTop: "4px" }}>
            {deleteAllJob.progress}
          </div>
        </div>
      )}

      {loading ? (
        <div class="card empty-state">正在加载在库漫画...</div>
      ) : items.length === 0 ? (
        <div class="card empty-state">未找到匹配的漫画记录</div>
      ) : (
        <div>
          {items.map((item) => {
            const hasCover =
              Boolean(item.cover_url && /^https?:\/\//i.test(item.cover_url)) && !brokenCovers[item.id];
            return (
              <div key={item.id} class="manga-card" onClick={() => openDetail(item)}>
                <div class="manga-cover">
                  {hasCover ? (
                    <img
                      src={item.cover_url!}
                      alt={item.title}
                      loading="lazy"
                      referrerPolicy="no-referrer"
                      onError={() => setBrokenCovers((prev) => ({ ...prev, [item.id]: true }))}
                    />
                  ) : (
                    <span>{sourceShort(item.source)}</span>
                  )}
                </div>
                <div style={{ minWidth: 0, flex: 1 }}>
                  <div class="row-between" style={{ alignItems: "flex-start", gap: "8px" }}>
                    <strong style={{ fontSize: "14px", wordBreak: "break-word" }}>{item.title}</strong>
                    <StatusBadge status={item.latest_task?.status || "COMPLETED"} />
                  </div>
                  <div class="row wrap" style={{ gap: "6px", marginTop: "4px" }}>
                    <span class="badge badge-muted">{sourceShort(item.source)}</span>
                    <code class="mono" style={{ fontSize: "12px", color: "var(--link)" }}>
                      {item.display_id}
                    </code>
                    <span class="top-sub">
                      {item.uploaded_chapter_count}/{item.chapter_count} 话
                      {item.total_pages > 0 ? ` · ${item.total_pages} 页` : ""}
                    </span>
                  </div>
                  {item.authors.length > 0 && (
                    <div class="top-sub truncate" style={{ marginTop: "4px" }}>
                      作者：{item.authors.join("、")}
                    </div>
                  )}
                  <div class="row-between wrap" style={{ marginTop: "6px" }}>
                    <span class="top-sub">{formatTimestamp(item.created_at)}</span>
                    <div class="row" style={{ gap: "6px" }} onClick={(e) => e.stopPropagation()}>
                      {item.telegraph_preview_url && (
                        <button
                          class="btn btn-sm"
                          onClick={() => openExternalUrl(item.telegraph_preview_url!)}
                        >
                          阅读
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
              </div>
            );
          })}

          <div class="row-between card">
            <span class="top-sub">
              第 {page} / {totalPages} 页 · 共 {total} 本
            </span>
            <div class="row">
              <button class="btn btn-sm" disabled={page <= 1} onClick={() => setPage((p) => Math.max(1, p - 1))}>
                上一页
              </button>
              <button
                class="btn btn-sm"
                disabled={page >= totalPages}
                onClick={() => setPage((p) => Math.min(totalPages, p + 1))}
              >
                下一页
              </button>
            </div>
          </div>
        </div>
      )}

      <div class="card">
        <div class="row-between" style={{ cursor: "pointer" }} onClick={() => setShowDangerZone((v) => !v)}>
          <strong style={{ color: "var(--danger)", fontSize: "13px" }}>危险操作区 (/delall)</strong>
          <span class="top-sub">{showDangerZone ? "收起" : "展开"}</span>
        </div>
        {showDangerZone && (
          <div style={{ marginTop: "10px", paddingTop: "10px", borderTop: "1px solid var(--sep)" }}>
            <p class="top-sub" style={{ margin: "0 0 10px" }}>
              将彻底移除在库全部漫画记录、本地缓存、云端对象存储 (S3/R2) 文件、Telegraph 页面及频道推文。此操作不可逆！
            </p>
            <button
              class="btn btn-danger btn-sm"
              disabled={startingDeleteAll || deleteAllJob?.status === "RUNNING"}
              onClick={() => setConfirmDeleteAll(true)}
            >
              清空全库内容
            </button>
          </div>
        )}
      </div>

      {(loadingDetail || detail) && (
        <div class="modal-backdrop" onClick={closeDetail}>
          <div class="sheet" onClick={(e) => e.stopPropagation()}>
            {loadingDetail && !detail ? (
              <div class="empty-state">加载详情中...</div>
            ) : (
              detail && (
                <div>
                  <div class="row-between wrap" style={{ marginBottom: "10px" }}>
                    <div class="row wrap" style={{ gap: "6px" }}>
                      <span class="badge badge-muted">{sourceShort(detail.source)}</span>
                      <code class="mono" style={{ color: "var(--link)" }}>
                        {detail.display_id}
                      </code>
                    </div>
                    <button class="btn btn-sm" onClick={closeDetail}>
                      关闭
                    </button>
                  </div>

                  {editing ? (
                    <div style={{ marginBottom: "12px" }}>
                      <div class="top-sub" style={{ marginBottom: "4px" }}>标题</div>
                      <input
                        class="input"
                        style={{ marginBottom: "8px" }}
                        value={editTitle}
                        onInput={(e) => setEditTitle((e.target as HTMLInputElement).value)}
                      />
                      <div class="top-sub" style={{ marginBottom: "4px" }}>作者（逗号分隔）</div>
                      <input
                        class="input"
                        style={{ marginBottom: "8px" }}
                        value={editAuthors}
                        onInput={(e) => setEditAuthors((e.target as HTMLInputElement).value)}
                      />
                      <div class="top-sub" style={{ marginBottom: "4px" }}>标签（逗号分隔）</div>
                      <input
                        class="input"
                        style={{ marginBottom: "10px" }}
                        value={editTags}
                        onInput={(e) => setEditTags((e.target as HTMLInputElement).value)}
                      />
                      <div class="row">
                        <button class="btn btn-primary btn-sm" disabled={savingEdit} onClick={handleSaveEdit}>
                          {savingEdit ? "保存中..." : "保存元数据"}
                        </button>
                        <button class="btn btn-sm" disabled={savingEdit} onClick={() => setEditing(false)}>
                          取消编辑
                        </button>
                      </div>
                    </div>
                  ) : (
                    <div style={{ marginBottom: "12px" }}>
                      <h3 style={{ margin: "0 0 6px", fontSize: "16px" }}>{detail.title}</h3>
                      <div class="top-sub" style={{ marginBottom: "6px" }}>
                        作者：{detail.authors.length ? detail.authors.join("、") : "未知"} · 入库：
                        {formatTimestamp(detail.created_at)}
                      </div>
                      {detail.tags.length > 0 && (
                        <div class="row wrap" style={{ gap: "4px", marginBottom: "8px" }}>
                          {detail.tags.slice(0, 20).map((tag) => (
                            <span key={tag} class="badge badge-muted">
                              #{tag}
                            </span>
                          ))}
                        </div>
                      )}
                    </div>
                  )}

                  {activeJob && (
                    <div
                      style={{
                        background: "var(--bg)",
                        borderRadius: "10px",
                        padding: "8px 10px",
                        marginBottom: "10px",
                        fontSize: "12px",
                      }}
                    >
                      <div class="row-between">
                        <strong>{activeJob.status === "RUNNING" ? "正在执行..." : "执行结果"}</strong>
                        <StatusBadge status={activeJob.status} />
                      </div>
                      <div class="top-sub" style={{ marginTop: "3px" }}>
                        {activeJob.error || activeJob.progress}
                      </div>
                    </div>
                  )}

                  <div class="row wrap" style={{ marginBottom: "14px" }}>
                    {detail.telegraph_preview_url && (
                      <button
                        class="btn btn-primary btn-sm"
                        onClick={() => openExternalUrl(detail.telegraph_preview_url!)}
                      >
                        打开 Telegraph
                      </button>
                    )}
                    {detail.channel_link && (
                      <button class="btn btn-sm" onClick={() => openExternalUrl(detail.channel_link!)}>
                        频道推文
                      </button>
                    )}
                    {detail.source_url && (
                      <button class="btn btn-sm" onClick={() => openExternalUrl(detail.source_url!)}>
                        源站链接
                      </button>
                    )}
                    {!editing && (
                      <button class="btn btn-sm" onClick={() => setEditing(true)}>
                        编辑信息
                      </button>
                    )}
                    <button
                      class="btn btn-sm"
                      disabled={startingRepublish || activeJob?.status === "RUNNING"}
                      onClick={handleRepublish}
                    >
                      重发 Telegraph
                    </button>
                    <button
                      class="btn btn-sm"
                      disabled={redownloading || activeJob?.status === "RUNNING"}
                      onClick={handleRedownload}
                    >
                      {redownloading ? "重下中..." : "强制重下"}
                    </button>
                    <button class="btn btn-sm btn-danger" onClick={() => setConfirmDeleteOne(detail)}>
                      删除漫画
                    </button>
                  </div>

                  <div style={{ marginBottom: "12px" }}>
                    <h4 style={{ margin: "0 0 8px", fontSize: "13px" }}>
                      章节列表 ({detail.chapters.length})
                    </h4>
                    {detail.chapters.length === 0 ? (
                      <div class="top-sub">暂无章节记录</div>
                    ) : (
                      detail.chapters.map((ch) => (
                        <div key={ch.id} class="list-item">
                          <div class="row-between wrap">
                            <div style={{ minWidth: 0, flex: 1 }}>
                              <div style={{ fontWeight: 600 }}>
                                {ch.ordinal}. {ch.title}
                              </div>
                              <div class="top-sub">
                                {ch.page_count} 页 · {ch.status}
                              </div>
                            </div>
                            <div class="row wrap" style={{ gap: "4px" }}>
                              {ch.telegraph_urls.map((url, idx) => (
                                <button key={`${url}-${idx}`} class="btn btn-sm" onClick={() => openExternalUrl(url)}>
                                  {ch.telegraph_urls.length > 1 ? `阅读 ${idx + 1}` : "阅读"}
                                </button>
                              ))}
                            </div>
                          </div>
                        </div>
                      ))
                    )}
                  </div>

                  <div>
                    <h4 style={{ margin: "0 0 8px", fontSize: "13px" }}>
                      任务记录 ({detail.tasks.length})
                    </h4>
                    {detail.tasks.length === 0 ? (
                      <div class="top-sub">暂无任务记录</div>
                    ) : (
                      detail.tasks.map((t) => (
                        <div key={t.id} class="list-item">
                          <div class="row-between wrap">
                            <div style={{ minWidth: 0, flex: 1 }}>
                              <div class="row wrap" style={{ gap: "6px" }}>
                                <code class="mono" style={{ fontSize: "11px" }}>
                                  {t.id.slice(0, 8)}
                                </code>
                                <StatusBadge status={t.status} />
                              </div>
                              <div class="top-sub" style={{ marginTop: "2px" }}>
                                {formatTimestamp(t.updated_at)}
                                {t.error ? ` · ${t.error}` : t.progress ? ` · ${t.progress}` : ""}
                              </div>
                            </div>
                            <div class="row" style={{ gap: "6px" }}>
                              {!isTerminalStatus(t.status) && (
                                <button
                                  class="btn btn-sm btn-danger"
                                  onClick={() => handleCancelOrRetryTask(t.id, "cancel")}
                                >
                                  取消
                                </button>
                              )}
                              {t.status === "FAILED" && (
                                <button class="btn btn-sm" onClick={() => handleCancelOrRetryTask(t.id, "retry")}>
                                  重试
                                </button>
                              )}
                            </div>
                          </div>
                        </div>
                      ))
                    )}
                  </div>
                </div>
              )
            )}
          </div>
        </div>
      )}

      {confirmDeleteOne && (
        <ConfirmModal
          title={`确认删除 ${confirmDeleteOne.display_id}？`}
          message={`将清除《${confirmDeleteOne.title}》的：\n• 本地数据库记录与缓存文件\n• 云端对象存储 (S3/R2) 图片\n• Telegraph 页面内容\n• 尝试撤回 Telegram 频道消息（若 Bot 缺权限或消息已超 48 小时，需在频道手动清理）`}
          confirmText="彻底删除"
          danger
          busy={deletingOne}
          onConfirm={handleConfirmDeleteOne}
          onCancel={() => setConfirmDeleteOne(null)}
        />
      )}

      {confirmDeleteAll && (
        <ConfirmModal
          title="危险：清空全库所有内容"
          message="此操作将删除数据库中的所有漫画、缓存、云端对象存储 (S3/R2) 对象、Telegraph 页面及频道消息，且无法恢复！"
          confirmText="确认全部清空"
          danger
          busy={startingDeleteAll}
          requiredPhrase="DELETE ALL"
          onConfirm={handleDeleteAll}
          onCancel={() => setConfirmDeleteAll(false)}
        />
      )}
    </div>
  );
}
