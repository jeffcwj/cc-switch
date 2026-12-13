import { describe, expect, it } from "vitest";
import { syncTargetsFor } from "@/lib/syncTargets";

const MESH = [
  "opencode",
  "codex",
  "dsh",
  "claude",
  "claude-desktop",
  "agy",
] as const;

describe("syncTargetsFor", () => {
  it("lets every app in the mesh feed the other five", () => {
    for (const app of MESH) {
      const targets = syncTargetsFor(app).map((option) => option.target);
      expect(targets).toHaveLength(MESH.length - 1);
      expect(targets).not.toContain(app);
      for (const target of MESH) {
        if (target !== app) {
          expect(targets).toContain(target);
        }
      }
    }
  });

  it("keeps apps outside the mesh free of sync entries", () => {
    expect(syncTargetsFor("gemini")).toEqual([]);
    expect(syncTargetsFor("openclaw")).toEqual([]);
  });

  it("labels every target with a menu key", () => {
    const labels: Record<string, string> = {
      opencode: "provider.syncToOpenCode",
      codex: "provider.syncToCodex",
      dsh: "provider.syncToDsh",
      claude: "provider.syncToClaude",
      "claude-desktop": "provider.syncToClaudeDesktop",
      agy: "provider.syncToAgy",
    };
    for (const app of MESH) {
      for (const option of syncTargetsFor(app)) {
        expect(option.labelKey).toBe(labels[option.target]);
      }
    }
  });
});
