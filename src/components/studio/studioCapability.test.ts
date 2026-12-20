import { beforeEach, describe, expect, it, vi } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { StudioPanel } from "./StudioPanel";

const fixture = vi.hoisted(() => ({
  studio: {} as Record<string, unknown>,
  sources: {} as Record<string, unknown>,
  settings: {} as Record<string, unknown>,
}));

vi.mock("../../stores/studioStore", () => ({
  useStudioStore: (select?: (state: unknown) => unknown) => select ? select(fixture.studio) : fixture.studio,
}));
vi.mock("../../stores/sourceStore", () => ({
  useSourceStore: (select: (state: unknown) => unknown) => select(fixture.sources),
}));
vi.mock("../../stores/settingsStore", () => ({
  useSettingsStore: (select: (state: unknown) => unknown) => select(fixture.settings),
}));
vi.mock("../../stores/toastStore", () => ({
  useToastStore: (select: (state: unknown) => unknown) => select(() => undefined),
}));

describe("Studio output capability gate", () => {
  beforeEach(() => {
    fixture.studio = {
      outputs: [], activeOutputType: "report", activeOutputId: null, status: "idle",
      generationPhase: null, activeGeneration: null, error: null, lastExportReceipt: null,
      setActiveOutputType: vi.fn(), setActiveOutputId: vi.fn(), loadOutputs: vi.fn(),
      generateOutput: vi.fn(), cancelGeneration: vi.fn(), exportOutput: vi.fn(),
    };
    fixture.sources = {
      selectedSourceIds: new Set(), sources: [], sourceListStatus: "ready",
      sourceListError: null, stats: null,
    };
    fixture.settings = { featureFlags: [] };
  });

  it("does not advertise unsupported media kinds while retaining the supported generation workflow", () => {
    const html = renderToStaticMarkup(createElement(StudioPanel, { notebookId: "notebook" }));
    for (const label of ["Slides", "Infographic", "Audio"]) {
      expect(html).not.toContain(`>${label}</span>`);
    }
    for (const label of ["Report", "Summary", "Outline", "FAQ", "Cards", "Quiz", "Map", "Timeline", "Compare", "Actions"]) {
      expect(html).toContain(`>${label}</span>`);
    }
    expect(html).toContain(">Generate</button>");
  });

  it("keeps a supported generated output listable, inspectable, and exportable", () => {
    fixture.studio.outputs = [{
      id: "summary-output", output_type: "summary", title: "Source summary",
      prompt_used: "fixture", raw_content: JSON.stringify({ content: "Grounded summary text" }),
      prose_content: null, config: null, source_ids: ["source-1"], file_path: null,
      status: "ready", error_message: null, created_at: "now",
    }];
    fixture.studio.activeOutputId = "summary-output";
    const html = renderToStaticMarkup(createElement(StudioPanel, { notebookId: "notebook" }));
    expect(html).toContain(">Source summary</button>");
    expect(html).toContain("Grounded summary text");
    expect(html).toContain('title="Export Studio output"');
    expect(html).toContain(">Generate</button>");
  });
});