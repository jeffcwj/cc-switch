import type { AppId } from "@/lib/api/types";
import type { SyncTargetApp } from "@/types";

export interface SyncTargetOption {
  target: SyncTargetApp;
  /** i18n key of the menu label. */
  labelKey: string;
}

/**
 * 参与「同步到」的应用。卡片菜单就是照这张表生成的，所以这六个应用两两互通，
 * 谁都给另外五个当目标。协议对不上时（比如把 Anthropic 中转塞进 Codex）转换会失败，
 * 进「跳过」提示，而不是悄悄丢掉。
 */
const SYNC_APPS: SyncTargetApp[] = [
  "opencode",
  "codex",
  "dsh",
  "claude",
  "claude-desktop",
  "agy",
];

const LABEL_KEYS: Record<SyncTargetApp, string> = {
  opencode: "provider.syncToOpenCode",
  codex: "provider.syncToCodex",
  dsh: "provider.syncToDsh",
  claude: "provider.syncToClaude",
  "claude-desktop": "provider.syncToClaudeDesktop",
  agy: "provider.syncToAgy",
};

export function syncTargetsFor(appId: AppId): SyncTargetOption[] {
  if (!SYNC_APPS.includes(appId as SyncTargetApp)) {
    return [];
  }
  return SYNC_APPS.filter((target) => target !== appId).map((target) => ({
    target,
    labelKey: LABEL_KEYS[target],
  }));
}
