import { useEffect, useRef, useState } from "preact/hooks";
import { api } from "./api/client";
import { BottomNav } from "./components/common";
import { BatchPage } from "./pages/BatchPage";
import { LibraryPage } from "./pages/LibraryPage";
import { NodesPage } from "./pages/NodesPage";
import { OverviewPage } from "./pages/OverviewPage";
import { StoragePage } from "./pages/StoragePage";
import { hapticLight, initTelegramApp } from "./telegram";
import type { MePayload, TabKey } from "./types";

const TAB_TITLES: Record<TabKey, string> = {
  overview: "总览",
  batch: "批量下载",
  nodes: "节点状态",
  storage: "存储管理",
  library: "漫画管理",
};

function initialTab(): TabKey {
  const param = new URLSearchParams(window.location.search).get("tab");
  if (
    param === "overview" ||
    param === "batch" ||
    param === "nodes" ||
    param === "storage" ||
    param === "library"
  ) {
    return param;
  }
  return "overview";
}

export function App() {
  const [tab, setTab] = useState<TabKey>(initialTab);
  const [me, setMe] = useState<MePayload | null>(null);
  const [authError, setAuthError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [activeCount, setActiveCount] = useState(0);
  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<number | null>(null);
  const mountedRef = useRef(true);

  const showToast = (msg: string) => {
    setToast(msg);
    if (toastTimer.current !== null) {
      window.clearTimeout(toastTimer.current);
    }
    toastTimer.current = window.setTimeout(() => {
      setToast(null);
      toastTimer.current = null;
    }, 3200);
  };

  const bootstrap = async () => {
    setLoading(true);
    setAuthError(null);
    try {
      const profile = await api.getMe();
      if (!mountedRef.current) return;
      setMe(profile);
    } catch (err) {
      if (!mountedRef.current) return;
      setAuthError(err instanceof Error ? err.message : "身份认证失败");
    } finally {
      if (mountedRef.current) setLoading(false);
    }
  };

  useEffect(() => {
    mountedRef.current = true;
    const cleanup = initTelegramApp();
    bootstrap();
    return () => {
      mountedRef.current = false;
      cleanup();
      if (toastTimer.current !== null) {
        window.clearTimeout(toastTimer.current);
        toastTimer.current = null;
      }
    };
  }, []);

  useEffect(() => {
    if (!me || tab === "overview") return;
    let cancelled = false;
    let inFlight = false;
    const pollActive = async () => {
      if (inFlight || document.visibilityState !== "visible") return;
      inFlight = true;
      try {
        const res = await api.getOverview();
        if (!cancelled) {
          setActiveCount(res.stats.active_tasks);
        }
      } catch {
        // Ignore background badge refresh errors
      } finally {
        inFlight = false;
      }
    };
    pollActive();
    const timer = window.setInterval(pollActive, 6000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [me, tab]);

  const handleSelectTab = (next: TabKey) => {
    if (next !== tab) {
      hapticLight();
      setTab(next);
      window.scrollTo({ top: 0 });
    }
  };

  if (loading) {
    return (
      <div class="app-shell">
        <div class="card empty-state" style={{ marginTop: "32px" }}>
          正在验证 Telegram 管理员身份...
        </div>
      </div>
    );
  }

  if (authError || !me) {
    return (
      <div class="app-shell">
        <div class="card" style={{ marginTop: "24px", textAlign: "center", padding: "24px 16px" }}>
          <h2 style={{ margin: "0 0 8px", fontSize: "17px" }}>无法进入管理面板</h2>
          <p style={{ margin: "0 0 14px", color: "var(--hint)" }}>
            {authError || "请在 Telegram 客户端内通过管理员账号私聊打开此 Mini App。"}
          </p>
          <button class="btn btn-primary" onClick={bootstrap}>
            重新验证
          </button>
        </div>
      </div>
    );
  }

  const adminName = [me.user.first_name, me.user.last_name].filter(Boolean).join(" ") || `ID ${me.user.id}`;

  return (
    <div class="app-shell">
      <header class="top-bar">
        <div>
          <h1 class="top-title">{TAB_TITLES[tab]}</h1>
          <div class="top-sub">Hentai-Telegram · {adminName}</div>
        </div>
        {me.channel_id && (
          <span class="badge badge-muted mono" style={{ maxWidth: "160px", overflow: "hidden", textOverflow: "ellipsis" }}>
            {me.channel_id}
          </span>
        )}
      </header>

      <main>
        {tab === "overview" && <OverviewPage me={me} onNavigate={handleSelectTab} onToast={showToast} />}
        {tab === "batch" && <BatchPage me={me} onToast={showToast} />}
        {tab === "nodes" && <NodesPage onNavigate={handleSelectTab} onToast={showToast} />}
        {tab === "storage" && (
          <StoragePage
            onToast={showToast}
            onRefreshMe={() => {
              api.getMe()
                .then((p) => {
                  if (mountedRef.current) setMe(p);
                })
                .catch(() => {});
            }}
          />
        )}
        {tab === "library" && <LibraryPage onToast={showToast} />}
      </main>

      <BottomNav activeTab={tab} activeCount={activeCount} onSelect={handleSelectTab} />

      {toast && <div class="toast">{toast}</div>}
    </div>
  );
}
