import { isValidElement } from "react";
import { beforeEach, expect, it, vi } from "vitest";
import { NotebookSidebar } from "./NotebookSidebar";

const fixture = vi.hoisted(() => ({
  toast: vi.fn(), activate: vi.fn(), commit: vi.fn(), validate: vi.fn(), refresh: vi.fn(),
}));
vi.mock("react", async (original) => ({
  ...await original<typeof import("react")>(),
  useState: (initial: unknown) => [initial, () => {}],
  useMemo: (read: () => unknown) => read(),
  useRef: (initial: unknown) => ({ current: initial }),
}));
vi.mock("../../stores/notebookStore", () => ({
  useNotebookStore: (select: (state: Record<string, unknown>) => unknown) => select({
    notebooks: [], activationStatus: "idle", setActive: fixture.activate, loadNotebooks: fixture.refresh,
  }),
}));
vi.mock("../../stores/toastStore", () => ({
  useToastStore: (select: (state: Record<string, unknown>) => unknown) => select({ addToast: fixture.toast }),
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: async () => "/fixture/notebook.tar.gz", save: vi.fn() }));
vi.mock("../../lib/tauri", () => ({
  validateNotebookImportArchive: fixture.validate, importNotebookArchive: fixture.commit,
}));

function importButton(node: unknown): { onClick: () => void } | undefined {
  if (Array.isArray(node)) return node.map(importButton).find(Boolean);
  if (!isValidElement(node)) return;
  const props = node.props as { title?: string; children?: unknown; onClick: () => void };
  return props.title === "Import notebook package" ? props : importButton(props.children);
}
async function clickImport() {
  importButton(NotebookSidebar({}))!.onClick();
  await vi.waitFor(() => expect(fixture.toast).toHaveBeenCalledOnce());
}
beforeEach(() => {
  vi.resetAllMocks();
  fixture.validate.mockResolvedValue({ notebook_name: "Fixture" });
  fixture.commit.mockResolvedValue({ imported_notebook_id: "saved" });
});

it("distinguishes committed import from failed automatic opening", async () => {
  fixture.activate.mockRejectedValue(new Error("Notebook is busy"));
  await clickImport();
  expect(fixture.commit).toHaveBeenCalledOnce();
  expect(fixture.activate).toHaveBeenCalledWith("saved");
  expect(fixture.toast.mock.calls[0][0]).toMatchObject({
    type: "warning", title: "Notebook imported, but could not open",
  });
});
it("still announces a true import failure without attempting activation", async () => {
  fixture.commit.mockRejectedValue(new Error("Import could not be saved"));
  await clickImport();
  expect(fixture.activate).not.toHaveBeenCalled();
  expect(fixture.toast.mock.calls[0][0]).toMatchObject({ type: "error", title: "Notebook import failed" });
});
it("confirms an import that opens successfully", async () => {
  await clickImport();
  expect(fixture.activate).toHaveBeenCalledWith("saved");
  expect(fixture.toast.mock.calls[0][0]).toMatchObject({ type: "success", title: "Notebook imported" });
});
