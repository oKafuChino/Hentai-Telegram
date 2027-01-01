import { getInitData } from "../telegram";
import type {
  AdminJob,
  BackupSyncResult,
  BatchesListPayload,
  BatchPreviewPayload,
  BatchRecord,
  ChannelTagsSetting,
  MangaDetailPayload,
  MangaListPayload,
  MePayload,
  MultiStorageStatus,
  NodeItem,
  NodesPayload,
  OverviewPayload,
  ProbesPayload,
  RestoreLibraryResult,
  StorageConfig,
  StorageScanReport,
  SyncDirection,
  TaskSummary,
} from "../types";

export class ApiError extends Error {
  status: number;
  code: string;

  constructor(message: string, status: number, code: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  const initData = getInitData();
  if (initData) {
    headers.set("X-Telegram-Init-Data", initData);
  }
  if (init.body && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }

  const controller = new AbortController();
  const isLongOp =
    path.includes("/scan") ||
    path.includes("/backup") ||
    path.includes("/restore") ||
    path.includes("/probes") ||
    init.method === "DELETE";
  const timeoutMs = isLongOp
    ? 90000
    : init.method === "POST" || init.method === "PATCH"
      ? 45000
      : 25000;
  const timer = init.signal ? null : window.setTimeout(() => controller.abort(), timeoutMs);
  let resp: Response;
  try {
    resp = await fetch(path, { ...init, headers, signal: init.signal ?? controller.signal });
  } catch (err) {
    if (err instanceof DOMException && err.name === "AbortError") {
      throw new ApiError("请求超时，请稍后重试", 408, "TIMEOUT");
    }
    throw err;
  } finally {
    if (timer !== null) window.clearTimeout(timer);
  }
  let payload: { ok?: boolean; data?: T; error?: string; code?: string } | null = null;
  try {
    payload = await resp.json();
  } catch {
    payload = null;
  }

  if (!resp.ok || !payload?.ok) {
    throw new ApiError(
      payload?.error || `请求失败 (HTTP ${resp.status})`,
      resp.status,
      payload?.code || "HTTP_ERROR",
    );
  }
  return payload.data as T;
}

export const api = {
  getMe: () => request<MePayload>("/api/v1/me"),
  getOverview: () => request<OverviewPayload>("/api/v1/overview"),

  previewBatch: (text: string, gallerySource = "") =>
    request<BatchPreviewPayload>("/api/v1/batches/preview", {
      method: "POST",
      body: JSON.stringify({ text, gallery_source: gallerySource }),
    }),
  createBatch: (params: {
    text: string;
    force: boolean;
    notify_bot: boolean;
    gallery_source?: string;
  }) =>
    request<BatchRecord>("/api/v1/batches", {
      method: "POST",
      body: JSON.stringify(params),
    }),
  listBatches: (status: "all" | "active" | "history", page = 1, pageSize = 20) =>
    request<BatchesListPayload>(
      `/api/v1/batches?status=${encodeURIComponent(status)}&page=${page}&page_size=${pageSize}`,
    ),
  getBatch: (batchId: string) => request<BatchRecord>(`/api/v1/batches/${encodeURIComponent(batchId)}`),
  cancelBatch: (batchId: string) =>
    request<{ batch_id: string; cancelled_count: number }>(
      `/api/v1/batches/${encodeURIComponent(batchId)}/cancel`,
      { method: "POST" },
    ),

  listTasks: (activeOnly = false, limit = 50) =>
    request<TaskSummary[]>(`/api/v1/tasks?active_only=${activeOnly}&limit=${limit}`),
  cancelTask: (taskId: string) =>
    request<TaskSummary>(`/api/v1/tasks/${encodeURIComponent(taskId)}/cancel`, { method: "POST" }),
  retryTask: (taskId: string) =>
    request<TaskSummary>(`/api/v1/tasks/${encodeURIComponent(taskId)}/retry`, { method: "POST" }),

  getNodes: () => request<NodesPayload>("/api/v1/nodes"),
  createNode: (params: { name: string; capabilities: string[]; priority?: number }) =>
    request<{ node: NodeItem; token: string }>("/api/v1/nodes", {
      method: "POST",
      body: JSON.stringify(params),
    }),
  updateNode: (
    nodeId: string,
    patch: {
      name?: string;
      capabilities?: string[];
      drain_requested?: boolean;
      enabled?: boolean;
      priority?: number;
      compress_enabled?: boolean | null;
      compress_threads?: number | null;
    },
  ) =>
    request<{ node: NodeItem }>(`/api/v1/nodes/${encodeURIComponent(nodeId)}`, {
      method: "PATCH",
      body: JSON.stringify(patch),
    }),
  rotateNodeToken: (nodeId: string) =>
    request<{ node: NodeItem; token: string }>(
      `/api/v1/nodes/${encodeURIComponent(nodeId)}/rotate-token`,
      { method: "POST" },
    ),
  deleteNode: (nodeId: string) =>
    request<{ deleted: boolean; node_id: string }>(
      `/api/v1/nodes/${encodeURIComponent(nodeId)}`,
      { method: "DELETE" },
    ),
  runNodeProbes: (force = true) =>
    request<ProbesPayload>("/api/v1/nodes/probes", {
      method: "POST",
      body: JSON.stringify({ force }),
    }),
  updateSharding: (patch: { enabled?: boolean; shard_pages?: number }) =>
    request<{ enabled: boolean; shard_pages: number }>("/api/v1/settings/sharding", {
      method: "PATCH",
      body: JSON.stringify(patch),
    }),
  updateWorkerCompression: (patch: {
    compress_on_master?: boolean;
    worker_compress_enabled?: boolean;
  }) =>
    request<{ compress_on_master: boolean; worker_compress_enabled: boolean }>(
      "/api/v1/settings/worker-compression",
      {
        method: "PATCH",
        body: JSON.stringify(patch),
      },
    ),
  getLogs: (level = "ALL", q = "") =>
    request<{ lines: string[]; total: number }>(
      `/api/v1/logs?level=${encodeURIComponent(level)}&q=${encodeURIComponent(q)}`,
    ),

  listManga: (params: {
    q?: string;
    source?: string;
    status?: string;
    sort?: string;
    page?: number;
    page_size?: number;
  }) => {
    const qs = new URLSearchParams();
    if (params.q) qs.set("q", params.q);
    if (params.source) qs.set("source", params.source);
    if (params.status) qs.set("status", params.status);
    if (params.sort) qs.set("sort", params.sort);
    qs.set("page", String(params.page || 1));
    qs.set("page_size", String(params.page_size || 20));
    return request<MangaListPayload>(`/api/v1/manga?${qs.toString()}`);
  },
  getMangaDetail: (source: string, sourceId: string) =>
    request<MangaDetailPayload>(
      `/api/v1/manga/${encodeURIComponent(source)}/${encodeURIComponent(sourceId)}`,
    ),
  patchManga: (
    source: string,
    sourceId: string,
    patch: { title?: string; authors?: string[]; tags?: string[] },
  ) =>
    request<MangaDetailPayload>(
      `/api/v1/manga/${encodeURIComponent(source)}/${encodeURIComponent(sourceId)}`,
      { method: "PATCH", body: JSON.stringify(patch) },
    ),
  republishManga: (source: string, sourceId: string) =>
    request<AdminJob>(
      `/api/v1/manga/${encodeURIComponent(source)}/${encodeURIComponent(sourceId)}/republish`,
      { method: "POST" },
    ),
  redownloadManga: (source: string, sourceId: string) =>
    request<TaskSummary>(
      `/api/v1/manga/${encodeURIComponent(source)}/${encodeURIComponent(sourceId)}/redownload`,
      { method: "POST" },
    ),
  deleteManga: (source: string, sourceId: string) =>
    request<Record<string, unknown>>(
      `/api/v1/manga/${encodeURIComponent(source)}/${encodeURIComponent(sourceId)}`,
      { method: "DELETE" },
    ),
  exportManga: () =>
    request<{ sent: boolean; count: number; filename?: string; message?: string }>(
      "/api/v1/manga/export",
      { method: "POST" },
    ),

  getStorage: () => request<MultiStorageStatus>("/api/v1/storage"),
  updateStorage: (patch: Partial<StorageConfig>) =>
    request<MultiStorageStatus>("/api/v1/storage", {
      method: "PATCH",
      body: JSON.stringify(patch),
    }),
  scanStorage: (includeCloud = true) =>
    request<StorageScanReport>("/api/v1/storage/scan", {
      method: "POST",
      body: JSON.stringify({ include_cloud: includeCloud }),
    }),
  syncLibrary: (params: { include_media?: boolean; direction?: SyncDirection }) =>
    request<AdminJob>("/api/v1/storage/sync", {
      method: "POST",
      body: JSON.stringify(params),
    }),
  pullAllFromCloud: (params: {
    overwrite?: boolean;
    include_backup?: boolean;
    restore_db?: boolean;
  }) =>
    request<AdminJob>("/api/v1/storage/pull-cloud", {
      method: "POST",
      body: JSON.stringify(params),
    }),
  cleanupStaging: () =>
    request<{ removed_entries: number; freed_bytes: number }>("/api/v1/storage/cleanup-staging", {
      method: "POST",
    }),
  backupR2: () =>
    request<BackupSyncResult>("/api/v1/system/backup", { method: "POST" }),
  restoreLibrary: (params: { target?: "auto" | "local" | "cloud"; overwrite?: boolean }) =>
    request<RestoreLibraryResult>("/api/v1/system/restore", {
      method: "POST",
      body: JSON.stringify(params),
    }),
  triggerUpdate: (force = false) =>
    request<AdminJob>("/api/v1/system/update", {
      method: "POST",
      body: JSON.stringify({ force }),
    }),
  deleteAll: (confirmPhrase: string) =>
    request<AdminJob>("/api/v1/system/delete-all", {
      method: "POST",
      body: JSON.stringify({ confirm_phrase: confirmPhrase }),
    }),
  getJob: (jobId: string) => request<AdminJob>(`/api/v1/jobs/${encodeURIComponent(jobId)}`),
  getChannelTags: () => request<ChannelTagsSetting>("/api/v1/settings/channel-tags"),
  updateChannelTags: (raw: string) =>
    request<ChannelTagsSetting>("/api/v1/settings/channel-tags", {
      method: "PATCH",
      body: JSON.stringify({ raw }),
    }),
};
