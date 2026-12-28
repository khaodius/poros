import { create } from "zustand";
import { transfers as transferIpc } from "../lib/ipc";
import {
  EMPTY_SNAPSHOT,
  applyUpdate,
  isSettled,
  missesUpdates,
  replayOnList,
  type TransferSnapshot,
} from "../lib/transfers";
import type { ChangedDirectory, JobSnapshot, TransferUpdate } from "../lib/types";
import { noteTransferUpdate } from "./fileFlight";
import { forgetListing } from "./listings";
import { panesShowing } from "./paneRegistry";
import { currentSessionId, useSessionStore } from "./sessionStore";
import { askForSudo, refusedToAccount, sudoPossible } from "./sudoPrompt";

const REFRESH_DELAY_MILLIS = 400;
/** Reads of the list in a row while updates keep going missing, before waiting for the next. */
const MAX_LIST_READS = 3;

interface TransferState {
  snapshot: TransferSnapshot;
  /** Reads the whole queue; a read already under way serves every caller. */
  load: () => Promise<void>;
  apply: (update: TransferUpdate) => void;
}

let reading: Promise<void> | null = null;
/** Updates that arrived while the list was being read, to merge into it. */
let arrivedWhileReading: TransferUpdate[] | null = null;

export const useTransferStore = create<TransferState>((set, get) => ({
  snapshot: EMPTY_SNAPSHOT,
  load: () => {
    reading ??= (async () => {
      try {
        for (let read = 0; read < MAX_LIST_READS; read++) {
          arrivedWhileReading = [];
          const list = await transferIpc.list().catch(() => null);
          const arrived = arrivedWhileReading;
          arrivedWhileReading = null;
          if (!list) return;
          const { snapshot, complete } = replayOnList(list, arrived);
          set({ snapshot });
          if (complete) return;
        }
      } finally {
        arrivedWhileReading = null;
        reading = null;
      }
    })();
    return reading;
  },
  apply: (update) => {
    arrivedWhileReading?.push(update);
    refreshChangedPanes(update.changedDirectories);
    const current = get().snapshot;
    if (update.sequence <= current.sequence) return;
    noteTransferUpdate(current, update);
    set({ snapshot: applyUpdate(current, update) });
    noteRefusedTransfers(update.jobs);
    // A missed update can leave a row in a state its job has left for good, such as a finished
    // transfer still shown running, so the whole queue is read again. It is also read once each
    // time the queue settles, so what it shows then is what the queue holds.
    if (missesUpdates(current, update) || (isSettled(update.stats) && !isSettled(current.stats))) {
      void get().load();
    }
  },
}));

/** Jobs retried once already because sudo came into use, so a second refusal is left alone. */
const retriedWithSudo = new Set<number>();

/**
 * Asks for the sudo password of a server that refused transfers to the account, as `sudo` asks
 * in a terminal, and retries every transfer it refused once sudo is in use. One refused just as
 * sudo came into use is retried at once.
 */
function noteRefusedTransfers(changed: readonly JobSnapshot[]): void {
  const refused = new Map<string, number>();
  for (const job of changed) {
    if (!refusedToAccount(job)) continue;
    const sessionId = currentSessionId(job.sessionId);
    if (sudoPossible(sessionId)) refused.set(sessionId, (refused.get(sessionId) ?? 0) + 1);
  }
  for (const [sessionId, count] of refused) {
    if (useSessionStore.getState().sessions[sessionId]?.info.sudo) {
      retryRefused(sessionId);
      continue;
    }
    void askForSudo(sessionId, { kind: "transfers", count }).then((granted) => {
      if (granted) retryRefused(sessionId);
    });
  }
}

/** Retries, once each, the transfers a server refused to the account. */
function retryRefused(sessionId: string): void {
  const ids: number[] = [];
  for (const job of useTransferStore.getState().snapshot.jobs.values()) {
    if (!refusedToAccount(job) || currentSessionId(job.sessionId) !== sessionId) continue;
    if (retriedWithSudo.has(job.id)) continue;
    retriedWithSudo.add(job.id);
    ids.push(job.id);
  }
  if (ids.length > 0) void transferIpc.resume(ids);
}

const pendingRefreshes = new Map<string, number>();
/** Server folders whose listing was just forgotten, and whether they changed again since. */
const justForgotten = new Map<string, boolean>();

/**
 * Forgets the remembered listing of a server folder a transfer wrote to: at once, then once
 * more after a burst of changes rather than for every file of it.
 */
function forgetChangedListing(sessionId: string, path: string): void {
  const key = `${sessionId}\n${path}`;
  if (justForgotten.has(key)) {
    justForgotten.set(key, true);
    return;
  }
  justForgotten.set(key, false);
  forgetListing(sessionId, path);
  window.setTimeout(() => {
    const changedSince = justForgotten.get(key);
    justForgotten.delete(key);
    if (changedSince) forgetChangedListing(sessionId, path);
  }, REFRESH_DELAY_MILLIS);
}

/** Panes showing a folder a transfer or a drive wrote to reload, once per burst of changes. */
export function refreshChangedPanes(changed: ChangedDirectory[]): void {
  for (const directory of changed) {
    // A transfer queued before its server reconnected still names the session it was queued on.
    const sessionId = directory.sessionId && currentSessionId(directory.sessionId);
    if (directory.side === "remote" && sessionId) forgetChangedListing(sessionId, directory.path);
    for (const pane of panesShowing(directory.side, directory.path, sessionId)) {
      if (pendingRefreshes.has(pane.tabId)) continue;
      pendingRefreshes.set(
        pane.tabId,
        window.setTimeout(() => {
          pendingRefreshes.delete(pane.tabId);
          pane.refresh();
        }, REFRESH_DELAY_MILLIS),
      );
    }
  }
}
