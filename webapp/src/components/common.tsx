import { useState } from "preact/hooks";
import type { TabKey } from "../types";

export const SOURCE_META: Record<string, { label: string; short: string; color: string }> = {
  jmcomic: { label: "JMComic", short: "JM", color: "#f97316" },
  jm: { label: "JMComic", short: "JM", color: "#f97316" },
  exhentai: { label: "ExHentai", short: "EX", color: "#8b5cf6" },
  ehentai: { label: "E-Hentai", short: "EH", color: "#10b981" },
  nhentai: { label: "nHentai", short: "NH", color: "#ec4899" },
};

export function sourceLabel(source: string): string {
  return SOURCE_META[(source || "").toLowerCase()]?.label || source || "未知";
}

export function sourceShort(source: string): string {
  const safe = (source || "").toLowerCase();
  return SOURCE_META[safe]?.short || safe.toUpperCase() || "?";
}

const STATUS_MAP: Record<string, { text: string; tone: string }> = {
  QUEUED: { text: "排队中", tone: "badge-muted" },
  DOWNLOADING: { text: "下载中", tone: "badge-info" },
  UPLOADING: { text: "上传中", tone: "badge-info" },
  READY_TO_PUBLISH: { text: "待发布", tone: "badge-info" },
  PUBLISHING: { text: "发布中", tone: "badge-info" },
  COMPLETED: { text: "已完成", tone: "badge-ok" },
  RETRY_WAIT: { text: "等待重试", tone: "badge-warn" },
  PAUSED_DISK: { text: "磁盘暂停", tone: "badge-warn" },
  CANCEL_REQUESTED: { text: "取消中", tone: "badge-warn" },
  CANCELLED: { text: "已取消", tone: "badge-muted" },
  FAILED: { text: "失败", tone: "badge-danger" },
  ONLINE: { text: "在线", tone: "badge-ok" },
  DEGRADED: { text: "延迟", tone: "badge-warn" },
  OFFLINE: { text: "离线", tone: "badge-danger" },
  DRAINING: { text: "排空中", tone: "badge-warn" },
  DISABLED: { text: "已禁用", tone: "badge-muted" },
};

export function StatusBadge({ status }: { status?: string | null }) {
  const key = (status || "").toUpperCase();
  const item = STATUS_MAP[key] || { text: key || "未知", tone: "badge-muted" };
  return <span class={`badge ${item.tone}`}>{item.text}</span>;
}

export function formatDuration(seconds?: number | null): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return "--";
  const s = Math.floor(seconds);
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d}天 ${h}小时`;
  if (h > 0) return `${h}小时 ${m}分`;
  if (m > 0) return `${m}分 ${s % 60}秒`;
  return `${s}秒`;
}

export function formatTimestamp(epoch?: number | null): string {
  if (!epoch) return "--";
  const d = new Date(epoch * 1000);
  if (Number.isNaN(d.getTime())) return "--";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function isTerminalStatus(status?: string | null): boolean {
  return status === "COMPLETED" || status === "FAILED" || status === "CANCELLED";
}

export interface DistSegment {
  key: string;
  label: string;
  value: number;
  color: string;
}

export function SvgDistributionBar({ segments }: { segments: DistSegment[] }) {
  const total = segments.reduce((acc, s) => acc + s.value, 0);
  if (total <= 0) {
    return <div class="top-sub">暂无统计数据</div>;
  }

  let offset = 0;
  return (
    <div>
      <svg
        viewBox="0 0 100 6"
        preserveAspectRatio="none"
        style={{ width: "100%", height: "10px", borderRadius: "999px", overflow: "hidden", display: "block" }}
      >
        {segments
          .filter((s) => s.value > 0)
          .map((seg) => {
            const width = (seg.value / total) * 100;
            const x = offset;
            offset += width;
            return <rect key={seg.key} x={x} y={0} width={width} height={6} fill={seg.color} />;
          })}
      </svg>
      <div class="row wrap" style={{ marginTop: "8px", gap: "10px" }}>
        {segments.map((seg) => (
          <div key={seg.key} class="row" style={{ gap: "5px", fontSize: "12px" }}>
            <span
              style={{
                width: "8px",
                height: "8px",
                borderRadius: "99px",
                background: seg.color,
                display: "inline-block",
              }}
            />
            <span style={{ color: "var(--hint)" }}>{seg.label}</span>
            <strong class="mono">{seg.value}</strong>
          </div>
        ))}
      </div>
    </div>
  );
}

export function ConfirmModal({
  title,
  message,
  confirmText = "确认",
  danger = false,
  requiredPhrase,
  busy = false,
  onConfirm,
  onCancel,
}: {
  title: string;
  message: string;
  confirmText?: string;
  danger?: boolean;
  requiredPhrase?: string;
  busy?: boolean;
  onConfirm: (phrase: string) => void;
  onCancel: () => void;
}) {
  const [phrase, setPhrase] = useState("");
  const canSubmit = !busy && (!requiredPhrase || phrase.trim() === requiredPhrase);

  return (
    <div class="modal-backdrop" onClick={() => !busy && onCancel()}>
      <div class="sheet" style={{ maxWidth: "460px" }} onClick={(e) => e.stopPropagation()}>
        <h3 style={{ margin: "0 0 8px", fontSize: "16px" }}>{title}</h3>
        <p style={{ margin: "0 0 12px", color: "var(--hint)", whiteSpace: "pre-line" }}>{message}</p>
        {requiredPhrase && (
          <div style={{ marginBottom: "12px" }}>
            <div class="top-sub" style={{ marginBottom: "6px" }}>
              请输入 <code class="mono">{requiredPhrase}</code> 以确认操作：
            </div>
            <input
              class="input mono"
              value={phrase}
              onInput={(e) => setPhrase((e.target as HTMLInputElement).value)}
              placeholder={requiredPhrase}
              autoFocus
            />
          </div>
        )}
        <div class="row" style={{ justifyContent: "flex-end" }}>
          <button class="btn" disabled={busy} onClick={onCancel}>
            取消
          </button>
          <button
            class={`btn ${danger ? "btn-danger" : "btn-primary"}`}
            disabled={!canSubmit}
            onClick={() => onConfirm(phrase.trim())}
          >
            {busy ? "处理中..." : confirmText}
          </button>
        </div>
      </div>
    </div>
  );
}

export function BottomNav({
  activeTab,
  activeCount,
  onSelect,
}: {
  activeTab: TabKey;
  activeCount: number;
  onSelect: (tab: TabKey) => void;
}) {
  const items: Array<{ key: TabKey; label: string; icon: preact.JSX.Element }> = [
    {
      key: "overview",
      label: "总览",
      icon: (
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <rect x="3" y="3" width="7" height="7" rx="1.5" />
          <rect x="14" y="3" width="7" height="7" rx="1.5" />
          <rect x="14" y="14" width="7" height="7" rx="1.5" />
          <rect x="3" y="14" width="7" height="7" rx="1.5" />
        </svg>
      ),
    },
    {
      key: "batch",
      label: activeCount > 0 ? `批量(${activeCount})` : "批量",
      icon: (
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M12 3v12m0 0l-4-4m4 4l4-4" />
          <path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" />
        </svg>
      ),
    },
    {
      key: "nodes",
      label: "节点",
      icon: (
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <rect x="3" y="4" width="18" height="6" rx="1.5" />
          <rect x="3" y="14" width="18" height="6" rx="1.5" />
          <circle cx="7" cy="7" r="1" fill="currentColor" />
          <circle cx="7" cy="17" r="1" fill="currentColor" />
        </svg>
      ),
    },
    {
      key: "storage",
      label: "存储",
      icon: (
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <ellipse cx="12" cy="5" rx="8" ry="3" />
          <path d="M4 5v6c0 1.66 3.58 3 8 3s8-1.34 8-3V5" />
          <path d="M4 11v6c0 1.66 3.58 3 8 3s8-1.34 8-3v-6" />
        </svg>
      ),
    },
    {
      key: "library",
      label: "漫画",
      icon: (
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20" />
          <path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z" />
        </svg>
      ),
    },
  ];

  return (
    <nav class="bottom-nav" aria-label="主导航">
      {items.map((item) => (
        <button
          key={item.key}
          class={`nav-btn ${activeTab === item.key ? "active" : ""}`}
          onClick={() => onSelect(item.key)}
        >
          {item.icon}
          <span>{item.label}</span>
        </button>
      ))}
    </nav>
  );
}
