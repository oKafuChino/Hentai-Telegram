interface TelegramWebApp {
  initData?: string;
  colorScheme?: "light" | "dark";
  themeParams?: Record<string, string | undefined>;
  ready?: () => void;
  expand?: () => void;
  onEvent?: (eventType: string, callback: () => void) => void;
  offEvent?: (eventType: string, callback: () => void) => void;
  openLink?: (url: string) => void;
  openTelegramLink?: (url: string) => void;
  HapticFeedback?: {
    impactOccurred?: (style: "light" | "medium" | "heavy" | "rigid" | "soft") => void;
    notificationOccurred?: (type: "error" | "success" | "warning") => void;
  };
}

declare global {
  interface Window {
    Telegram?: {
      WebApp?: TelegramWebApp;
    };
  }
}

export function getWebApp(): TelegramWebApp | undefined {
  return window.Telegram?.WebApp;
}

export function getInitData(): string {
  return getWebApp()?.initData || "";
}

export function applyTelegramTheme(): void {
  const tg = getWebApp();
  const root = document.documentElement;
  const scheme =
    tg?.colorScheme ||
    (window.matchMedia?.("(prefers-color-scheme: dark)").matches ? "dark" : "light");
  root.dataset.theme = scheme;

  const p = tg?.themeParams || {};
  const setVar = (name: string, val?: string) => {
    if (val) root.style.setProperty(name, val);
  };
  setVar("--bg", p.bg_color);
  setVar("--bg-secondary", p.secondary_bg_color);
  setVar("--surface", p.section_bg_color || p.bg_color);
  setVar("--text", p.text_color);
  setVar("--hint", p.hint_color);
  setVar("--link", p.link_color);
  setVar("--accent", p.button_color);
  setVar("--accent-text", p.button_text_color);
  setVar("--danger", p.destructive_text_color);
  setVar("--sep", p.section_separator_color);
}

export function initTelegramApp(): () => void {
  const tg = getWebApp();
  tg?.ready?.();
  tg?.expand?.();
  applyTelegramTheme();
  const handleTheme = () => applyTelegramTheme();
  tg?.onEvent?.("themeChanged", handleTheme);
  return () => {
    tg?.offEvent?.("themeChanged", handleTheme);
  };
}

function isSafeHttpUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "https:" || parsed.protocol === "http:";
  } catch {
    return false;
  }
}

export function openExternalUrl(url: string): void {
  if (!isSafeHttpUrl(url)) return;
  const tg = getWebApp();
  if (url.startsWith("https://t.me/") && tg?.openTelegramLink) {
    tg.openTelegramLink(url);
    return;
  }
  if (tg?.openLink) {
    tg.openLink(url);
    return;
  }
  window.open(url, "_blank", "noopener,noreferrer");
}

export function hapticLight(): void {
  getWebApp()?.HapticFeedback?.impactOccurred?.("light");
}

export function hapticNotify(kind: "success" | "error" | "warning"): void {
  getWebApp()?.HapticFeedback?.notificationOccurred?.(kind);
}
