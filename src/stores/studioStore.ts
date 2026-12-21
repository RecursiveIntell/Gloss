import { create } from "zustand";
import * as api from "../lib/tauri";
import type { StudioExportReceipt, StudioOutput } from "../lib/types";

type StudioStatus = "idle" | "loading" | "generating" | "exporting" | "error";
type StudioGenerationPhase =
  | "idle"
  | "source_readiness"
  | "provider_start"
  | "first_token_wait"
  | "streaming"
  | "fallback"
  | "cancelling"
  | "cancelled"
  | "error";

interface ActiveStudioGeneration {
  notebookId: string;
  attemptId: string;
  outputType: string;
}

interface StudioStore {
  outputs: StudioOutput[];
  activeOutputType: string;
  activeOutputId: string | null;
  status: StudioStatus;
  generationPhase: StudioGenerationPhase;
  activeGeneration: ActiveStudioGeneration | null;
  loadedNotebookId: string | null;
  error: string | null;
  lastExportReceipt: StudioExportReceipt | null;
  setActiveOutputType: (type: string) => void;
  setActiveOutputId: (id: string | null) => void;
  loadOutputs: (notebookId: string) => Promise<void>;
  generateOutput: (
    notebookId: string,
    outputType: string,
    sourceIds: string[],
    maxItems: number
  ) => Promise<StudioOutput | null>;
  cancelGeneration: (notebookId: string) => Promise<boolean>;
  exportOutput: (notebookId: string, outputId: string) => Promise<StudioExportReceipt | null>;
}

type GenerationEntry = { notebookId: string; attemptId: string; promise: Promise<StudioOutput | null> };
const generationByNotebook = new Map<string, GenerationEntry>();
let viewEpoch = 0;
let exportEpoch = 0;

function newStudioAttemptId(): string {
  const random =
    globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(16).slice(2)}`;
  return `studio-attempt-${random}`;
}

export const useStudioStore = create<StudioStore>((set, get) => ({
  outputs: [],
  activeOutputType: "report",
  activeOutputId: null,
  status: "idle",
  generationPhase: "idle",
  activeGeneration: null,
  loadedNotebookId: null,
  error: null,
  lastExportReceipt: null,

  setActiveOutputType: (type) => set({ activeOutputType: type }),
  setActiveOutputId: (id) => set({ activeOutputId: id }),

  loadOutputs: async (notebookId) => {
    const epoch = ++viewEpoch;
    exportEpoch += 1;
    const existingGeneration = generationByNotebook.get(notebookId);
    set({
      loadedNotebookId: notebookId,
      outputs: [],
      activeOutputType: "report",
      activeOutputId: null,
      lastExportReceipt: null,
      activeGeneration: existingGeneration ? { notebookId, attemptId: existingGeneration.attemptId, outputType: "unknown" } : null,
      status: existingGeneration ? "generating" : "loading",
      error: null,
    });
    try {
      const outputs = await api.listStudioOutputs(notebookId);
      if (get().loadedNotebookId !== notebookId || epoch !== viewEpoch) return;
      set(() => ({
        outputs,
        activeOutputId: outputs[0]?.id ?? null,
        status: get().activeGeneration ? "generating" : "idle",
      }));
    } catch (error) {
      if (get().loadedNotebookId !== notebookId || epoch !== viewEpoch) return;
      set({
        status: "error",
        error: error instanceof Error ? error.message : String(error),
      });
    }
  },

  generateOutput: async (notebookId, outputType, sourceIds, maxItems) => {
    const existing = generationByNotebook.get(notebookId);
    if (existing) {
      return existing.promise;
    }
    if (get().loadedNotebookId == null) set({ loadedNotebookId: notebookId });
    viewEpoch += 1;
    exportEpoch += 1;
    const attemptId = newStudioAttemptId();
    set({
      status: "generating",
      generationPhase: "source_readiness",
      activeGeneration: { notebookId, attemptId, outputType },
      error: null,
    });
    const promise = (async () => {
      let firstTokenTimer: ReturnType<typeof setTimeout> | null = null;
      try {
        set({ generationPhase: "provider_start" });
        firstTokenTimer = globalThis.setTimeout(() => {
          set((state) =>
            state.activeGeneration?.attemptId === attemptId && state.generationPhase === "provider_start"
              ? { generationPhase: "first_token_wait" }
              : {}
          );
        }, 1200);
        const output = await api.generateStudioOutput(
          notebookId,
          outputType,
          sourceIds.length > 0 ? sourceIds : undefined,
          undefined,
          maxItems,
          attemptId
        );
        if (firstTokenTimer) {
          globalThis.clearTimeout(firstTokenTimer);
          firstTokenTimer = null;
        }
        if (get().loadedNotebookId !== notebookId || get().activeGeneration?.attemptId !== attemptId) return output;
        const fellBack = output.config?.fallback_receipt != null;
        set((state) => ({
          outputs: [output, ...state.outputs.filter((item) => item.id !== output.id)],
          activeOutputId: output.id,
          status: "idle",
          generationPhase: fellBack ? "fallback" : "idle",
          activeGeneration: null,
        }));
        return output;
      } catch (error) {
        if (firstTokenTimer) {
          globalThis.clearTimeout(firstTokenTimer);
        }
        const message = error instanceof Error ? error.message : String(error);
        // The native Studio error has two terminal forms, both bound to
        // this attempt. Other failures can mention cancellation in their text.
        const terminal = `Studio generation cancelled: attempt_id=${attemptId}`;
        const cancelled = message === `Studio error (runtime): ${terminal}`
          || message === `Studio error (${outputType}): ${terminal}`;
        if (get().loadedNotebookId === notebookId && get().activeGeneration?.attemptId === attemptId) set({
          status: cancelled ? "idle" : "error",
          generationPhase: cancelled ? "cancelled" : "error",
          activeGeneration: null,
          error: cancelled ? null : message,
        });
        return null;
      } finally {
        const current = generationByNotebook.get(notebookId);
        if (current?.attemptId === attemptId) generationByNotebook.delete(notebookId);
      }
    })();
    generationByNotebook.set(notebookId, { notebookId, attemptId, promise });
    return promise;
  },

  cancelGeneration: async (notebookId) => {
    const active = get().activeGeneration?.notebookId === notebookId ? get().activeGeneration : generationByNotebook.get(notebookId);
    if (!active || active.notebookId !== notebookId) {
      return false;
    }
    const owns = () => get().loadedNotebookId === notebookId && get().activeGeneration?.attemptId === active.attemptId;
    try {
      const accepted = await api.cancelStudioGeneration(notebookId, active.attemptId);
      if (accepted && owns()) set({ generationPhase: "cancelling" });
      return accepted;
    } catch (error) {
      if (owns()) set({ error: `Cancellation request failed: ${error instanceof Error ? error.message : String(error)}` });
      return false; // Keep the generation owner until its real terminal result.
    }
  },

  exportOutput: async (notebookId, outputId) => {
    if (get().loadedNotebookId !== notebookId) return null;
    const epoch = ++exportEpoch;
    const view = viewEpoch;
    const owns = () => get().loadedNotebookId === notebookId && epoch === exportEpoch && view === viewEpoch;
    set({ status: "exporting", error: null });
    try {
      const receipt = await api.exportStudioOutput(notebookId, outputId);
      if (!owns()) return receipt;
      let outputs: StudioOutput[];
      try {
        outputs = await api.listStudioOutputs(notebookId);
      } catch (error) {
        if (owns()) set((state) => ({
          outputs: state.outputs.map((output) =>
            output.id === outputId ? { ...output, file_path: receipt.file_path } : output
          ),
          status: "idle",
          lastExportReceipt: receipt,
          error: `Export saved, but the output list could not refresh: ${error instanceof Error ? error.message : String(error)}`,
        }));
        return receipt;
      }
      if (!owns()) return receipt;
      set({
        outputs,
        activeOutputId: outputId,
        status: "idle",
        lastExportReceipt: receipt,
      });
      return receipt;
    } catch (error) {
      if (!owns()) return null;
      set({
        status: "error",
        error: error instanceof Error ? error.message : String(error),
      });
      return null;
    }
  },
}));
