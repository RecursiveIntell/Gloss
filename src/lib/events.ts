import { listen } from "@tauri-apps/api/event";
import type {
  ChatTokenPayload,
  ChatStreamEventV1,
  ChatStatusPayload,
  ChatErrorPayload,
  ChatCancelledPayload,
  SourceStatusPayload,
  SourcesBatchCreatedPayload,
  BatchIngestionCompletePayload,
  EmbeddingModelPayload,
  JobCompletedPayload,
  ChatEvidenceEventPayload,
} from "./types";

export function onChatStreamEvent(callback: (payload: ChatStreamEventV1) => void): Promise<() => void> {
  return listen<ChatStreamEventV1>("chat:stream_event", (event) => callback(event.payload));
}

export function onChatToken(
  callback: (payload: ChatTokenPayload) => void
): Promise<() => void> {
  return listen<ChatTokenPayload>("chat:token", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onChatError(
  callback: (payload: ChatErrorPayload) => void
): Promise<() => void> {
  return listen<ChatErrorPayload>("chat:error", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onChatCancelled(
  callback: (payload: ChatCancelledPayload) => void
): Promise<() => void> {
  return listen<ChatCancelledPayload>("chat:cancelled", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onChatStatus(
  callback: (payload: ChatStatusPayload) => void
): Promise<() => void> {
  return listen<ChatStatusPayload>("chat:status", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onChatEvidence(
  callback: (payload: ChatEvidenceEventPayload) => void
): Promise<() => void> {
  return listen<ChatEvidenceEventPayload>("chat:evidence", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onSourceStatus(
  callback: (payload: SourceStatusPayload) => void
): Promise<() => void> {
  return listen<SourceStatusPayload>("source:status", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onSourcesBatchCreated(
  callback: (payload: SourcesBatchCreatedPayload) => void
): Promise<() => void> {
  return listen<SourcesBatchCreatedPayload>("sources:batch_created", (event) => {
    callback(event.payload);
  }).then((unlisten) => unlisten);
}

export function onEmbeddingModelStatus(
  callback: (payload: EmbeddingModelPayload) => void
): Promise<() => void> {
  return listen<EmbeddingModelPayload>(
    "status:embedding_model",
    (event) => {
      callback(event.payload);
    }
  ).then((unlisten) => unlisten);
}

export function onBatchIngestionComplete(
  callback: (payload: BatchIngestionCompletePayload) => void
): Promise<() => void> {
  return listen<BatchIngestionCompletePayload>(
    "sources:batch_ingestion_complete",
    (event) => {
      callback(event.payload);
    }
  ).then((unlisten) => unlisten);
}

export function onJobCompleted(
  callback: (payload: JobCompletedPayload) => void
): Promise<() => void> {
  return listen<JobCompletedPayload>(
    "queue:job_completed",
    (event) => {
      callback(event.payload);
    }
  ).then((unlisten) => unlisten);
}

export type FileDropEvent =
  | { type: "enter" }
  | { type: "over" }
  | { type: "drop"; paths: string[] }
  | { type: "leave" };

type NativeFilePaths = { paths: string[] };
type NativeDragPosition = { position: { x: number; y: number } };

/**
 * OS file drag-and-drop. Tauri v2 intercepts native file drops before the
 * webview (`dragDropEnabled` defaults to true), so HTML5 `drop` events never
 * carry file paths; the real paths arrive on these window-level events.
 * Uses the core event channel already granted by `core:event:allow-listen`.
 */
export async function onFileDrop(callback: (event: FileDropEvent) => void): Promise<() => void> {
  const results = await Promise.allSettled([
    listen<NativeFilePaths & NativeDragPosition>("tauri://drag-enter", () =>
      callback({ type: "enter" })),
    listen<NativeDragPosition>("tauri://drag-over", () =>
      callback({ type: "over" })),
    listen<NativeFilePaths & NativeDragPosition>("tauri://drag-drop", (event) =>
      callback({ type: "drop", paths: event.payload?.paths ?? [] })),
    listen<null>("tauri://drag-leave", () => callback({ type: "leave" })),
  ]);
  const cleanup = () => {
    for (const result of results) {
      if (result.status === "fulfilled") result.value();
    }
  };
  const failure = results.find((result) => result.status === "rejected");
  if (failure) {
    cleanup();
    throw failure.reason;
  }
  return cleanup;
}
