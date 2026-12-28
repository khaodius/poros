// Asking for a server's sudo password when the server refuses the account something, as `sudo`
// asks in a terminal. One question shows at a time; asks about a server already asked about
// wait for the same answer.

import { create } from "zustand";
import type { AppError, JobSnapshot } from "../lib/types";
import { transfers } from "../lib/ipc";
import { currentSessionId, useSessionStore } from "./sessionStore";

/** What the server refused, which the question names. */
export type SudoReason = { kind: "folder"; path: string } | { kind: "transfers"; count: number };

export interface SudoQuestion {
  sessionId: string;
  reason: SudoReason;
  /** Settles the question: true once sudo is in use on the server. */
  answer: (granted: boolean) => void;
}

interface SudoPromptState {
  question: SudoQuestion | null;
  /** Servers whose question the user dismissed, not asked about again unless they ask. */
  declined: ReadonlySet<string>;
  /** Servers sudo cannot be used on, each with why. */
  unavailable: Readonly<Record<string, string>>;
}

export const useSudoPrompt = create<SudoPromptState>(() => ({
  question: null,
  declined: new Set(),
  unavailable: {},
}));

interface Waiting {
  sessionId: string;
  reason: SudoReason;
  settle: ((granted: boolean) => void)[];
}

/** Questions in the order asked; the first is on show. */
const waiting: Waiting[] = [];

/** Whether sudo can be asked for on a session: a server's own, over SFTP, in this window. */
export function sudoPossible(sessionId: string): boolean {
  const entry = useSessionStore.getState().sessions[sessionId];
  return entry?.info.protocol === "sftp" && !entry.info.vault;
}

/** Whether the session's server refused `error` to the account and sudo could be asked for. */
export function sudoMayOpen(sessionId: string, error: AppError | null): boolean {
  if (!error?.sudoMayHelp || !sudoPossible(sessionId)) return false;
  const entry = useSessionStore.getState().sessions[sessionId];
  return !entry?.info.sudo && !(sessionId in useSudoPrompt.getState().unavailable);
}

/**
 * Asks for the sudo password of a session's server, which refused the account something. Not
 * asked where sudo is in use already, since root was refused then too, or cannot be used, nor,
 * unless the user `chose` what was refused just now, where they dismissed the question before.
 * True once sudo is in use, so what was refused can be tried again.
 */
export function askForSudo(sessionId: string, reason: SudoReason, chose = false): Promise<boolean> {
  if (!sudoPossible(sessionId) || useSessionStore.getState().sessions[sessionId]?.info.sudo) {
    return Promise.resolve(false);
  }
  const { declined, unavailable } = useSudoPrompt.getState();
  if (sessionId in unavailable || (!chose && declined.has(sessionId))) {
    return Promise.resolve(false);
  }
  return new Promise((resolve) => {
    const asked = waiting.find((question) => question.sessionId === sessionId);
    if (asked) {
      asked.settle.push(resolve);
      // More transfers refused while the question waits are counted in it.
      if (asked.reason.kind === "transfers" && reason.kind === "transfers") {
        asked.reason = { kind: "transfers", count: asked.reason.count + reason.count };
        const shown = useSudoPrompt.getState().question;
        if (waiting[0] === asked && shown) {
          useSudoPrompt.setState({ question: { ...shown, reason: asked.reason } });
        }
      }
      return;
    }
    waiting.push({ sessionId, reason, settle: [resolve] });
    if (waiting.length === 1) showNext();
  });
}

function showNext(): void {
  const next = waiting[0] as Waiting | undefined;
  if (!next) {
    useSudoPrompt.setState({ question: null });
    return;
  }
  useSudoPrompt.setState({
    question: {
      sessionId: next.sessionId,
      reason: next.reason,
      answer: (granted) => {
        if (waiting[0] !== next) return;
        waiting.shift();
        useSudoPrompt.setState((state) => {
          const declined = new Set(state.declined);
          if (granted) declined.delete(next.sessionId);
          else declined.add(next.sessionId);
          return { declined };
        });
        for (const settle of next.settle) settle(granted);
        showNext();
      },
    },
  });
}

/** Remembers that sudo cannot be used on a session's server, and why. */
export function markSudoUnavailable(sessionId: string, reason: string): void {
  useSudoPrompt.setState((state) => ({
    unavailable: { ...state.unavailable, [sessionId]: reason },
  }));
}

/** Stops using sudo on a session's server, and asks about it again only when the user does. */
export async function stopSudo(sessionId: string): Promise<void> {
  await useSessionStore.getState().revokeSudo(sessionId);
  useSudoPrompt.setState((state) => ({ declined: new Set(state.declined).add(sessionId) }));
}

/** Whether a job failed because its server refused it to the account. */
export function refusedToAccount(job: JobSnapshot): boolean {
  return job.state === "failed" && Boolean(job.sudoMayHelp) && job.direction !== "relay";
}

/** Asks for the sudo password of the servers that refused `jobs`, then retries them. */
export async function retryWithSudo(jobs: readonly JobSnapshot[]): Promise<void> {
  const bySession = new Map<string, JobSnapshot[]>();
  for (const job of jobs) {
    const sessionId = currentSessionId(job.sessionId);
    bySession.set(sessionId, [...(bySession.get(sessionId) ?? []), job]);
  }
  for (const [sessionId, refused] of bySession) {
    const granted =
      useSessionStore.getState().sessions[sessionId]?.info.sudo ||
      (await askForSudo(sessionId, { kind: "transfers", count: refused.length }, true));
    if (granted) await transfers.resume(refused.map((job) => job.id));
  }
}

/** Whether sudo could get `job` through: refused to the account on a server sudo may open. */
export function sudoMayRetry(job: JobSnapshot): boolean {
  if (!refusedToAccount(job)) return false;
  const sessionId = currentSessionId(job.sessionId);
  return sudoPossible(sessionId) && !(sessionId in useSudoPrompt.getState().unavailable);
}
