import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ConnectProfile, JobSnapshot, SessionInfo } from "../lib/types";
import { useSessionStore } from "./sessionStore";
import {
  askForSudo,
  markSudoUnavailable,
  retryWithSudo,
  stopSudo,
  sudoMayOpen,
  sudoMayRetry,
  useSudoPrompt,
} from "./sudoPrompt";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke, Channel: class {} }));

const profile: ConnectProfile = {
  protocol: "sftp",
  host: "files.example.com",
  port: 22,
  username: "deploy",
  auth: { type: "password", password: "" },
};

function server(id: string, details: Partial<SessionInfo> = {}): SessionInfo {
  return {
    id,
    label: "deploy@files.example.com",
    host: "files.example.com",
    port: 22,
    username: "deploy",
    home: "/home/deploy",
    initialPath: "/home/deploy",
    protocol: "sftp",
    ...details,
  };
}

function connected(...servers: SessionInfo[]): void {
  useSessionStore.setState({
    sessions: Object.fromEntries(
      servers.map((info) => [info.id, { info, profile, status: "connected" as const }]),
    ),
  });
}

function refusedJob(id: number, sessionId: string): JobSnapshot {
  return {
    id,
    rank: String(id),
    sessionId,
    direction: "upload",
    kind: "file",
    name: `file-${id}`,
    source: `/tmp/file-${id}`,
    target: `/srv/private/file-${id}`,
    targetDirectory: "/srv/private",
    size: 10,
    transferred: 0,
    speed: 0,
    connections: 0,
    state: "failed",
    error: "Permission denied",
    attempts: 1,
    sudoMayHelp: true,
  };
}

const shown = () => useSudoPrompt.getState().question;

function answerShown(granted: boolean): void {
  const question = shown();
  if (!question) throw new Error("no question is on show");
  question.answer(granted);
}

beforeEach(() => {
  invoke.mockReset();
  invoke.mockResolvedValue(undefined);
  useSudoPrompt.setState({ question: null, declined: new Set(), unavailable: {} });
});

afterEach(() => {
  // Each test settles what it asked, so the next starts with nothing on show.
  expect(shown()).toBeNull();
});

describe("asking for a server's sudo password", () => {
  it("joins asks about one server into one question that counts every refused transfer", async () => {
    connected(server("s1"));
    const first = askForSudo("s1", { kind: "transfers", count: 2 });
    const second = askForSudo("s1", { kind: "transfers", count: 3 });
    expect(shown()).toMatchObject({ sessionId: "s1", reason: { kind: "transfers", count: 5 } });
    answerShown(true);
    await expect(first).resolves.toBe(true);
    await expect(second).resolves.toBe(true);
  });

  it("shows questions about different servers one at a time, in the order asked", async () => {
    connected(server("s1"), server("s2"));
    const forFirst = askForSudo("s1", { kind: "folder", path: "/root" });
    const forSecond = askForSudo("s2", { kind: "folder", path: "/etc/ssl/private" });
    expect(shown()?.sessionId).toBe("s1");
    answerShown(false);
    await expect(forFirst).resolves.toBe(false);
    expect(shown()).toMatchObject({ sessionId: "s2", reason: { path: "/etc/ssl/private" } });
    answerShown(true);
    await expect(forSecond).resolves.toBe(true);
  });

  it("asks about a dismissed server again only for what the user chose just now", async () => {
    connected(server("s1"));
    const dismissed = askForSudo("s1", { kind: "folder", path: "/root" });
    answerShown(false);
    await dismissed;
    await expect(askForSudo("s1", { kind: "transfers", count: 1 })).resolves.toBe(false);
    expect(shown()).toBeNull();

    const chosen = askForSudo("s1", { kind: "folder", path: "/root" }, true);
    expect(shown()?.reason).toEqual({ kind: "folder", path: "/root" });
    answerShown(true);
    await expect(chosen).resolves.toBe(true);
    expect(useSudoPrompt.getState().declined.has("s1")).toBe(false);
  });

  it("does not ask where sudo is in use, cannot be used, or is not the server's own SFTP", async () => {
    connected(
      server("granted", { sudo: true }),
      server("ftp", { protocol: "ftp" }),
      server("vault", { vault: { parentSessionId: "granted", root: "/vault", name: "vault" } }),
      server("restricted"),
    );
    markSudoUnavailable("restricted", "the account may use SFTP only");
    for (const sessionId of ["granted", "ftp", "vault", "restricted", "gone"]) {
      const asked = askForSudo(sessionId, { kind: "folder", path: "/root" }, true);
      await expect(asked).resolves.toBe(false);
    }
    expect(shown()).toBeNull();
  });
});

describe("offering sudo", () => {
  it("offers it for a refusal it may help with, on a server not using it yet", () => {
    connected(server("s1"), server("s2", { sudo: true }));
    const refused = { kind: "permissionDenied", message: "denied", sudoMayHelp: true } as const;
    expect(sudoMayOpen("s1", refused)).toBe(true);
    expect(sudoMayOpen("s1", { ...refused, sudoMayHelp: false })).toBe(false);
    expect(sudoMayOpen("s2", refused)).toBe(false);
    markSudoUnavailable("s1", "no sudo");
    expect(sudoMayOpen("s1", refused)).toBe(false);
  });

  it("offers a retry for transfers refused to the account, but not for relays", () => {
    connected(server("s1"));
    expect(sudoMayRetry(refusedJob(1, "s1"))).toBe(true);
    expect(sudoMayRetry({ ...refusedJob(2, "s1"), direction: "relay" })).toBe(false);
    expect(sudoMayRetry({ ...refusedJob(3, "s1"), sudoMayHelp: false })).toBe(false);
    expect(sudoMayRetry({ ...refusedJob(4, "s1"), state: "done" })).toBe(false);
  });
});

describe("retrying refused transfers with sudo", () => {
  it("asks once per server and resumes what it refused once the password is accepted", async () => {
    connected(server("s1"), server("s2"));
    const retried = retryWithSudo([refusedJob(1, "s1"), refusedJob(2, "s1"), refusedJob(3, "s2")]);
    expect(shown()).toMatchObject({ sessionId: "s1", reason: { kind: "transfers", count: 2 } });
    answerShown(true);
    await vi.waitFor(() => expect(shown()?.sessionId).toBe("s2"));
    answerShown(false);
    await retried;
    expect(invoke).toHaveBeenCalledWith("transfer_resume", { ids: [1, 2] });
    expect(invoke).not.toHaveBeenCalledWith("transfer_resume", { ids: [3] });
  });

  it("resumes at once where sudo is in use already", async () => {
    connected(server("s1", { sudo: true }));
    await retryWithSudo([refusedJob(7, "s1")]);
    expect(invoke).toHaveBeenCalledWith("transfer_resume", { ids: [7] });
  });

  it("stops sudo on request and leaves the server unasked until the user chooses it", async () => {
    connected(server("s1", { sudo: true }));
    await stopSudo("s1");
    expect(invoke).toHaveBeenCalledWith("session_sudo_revoke", { sessionId: "s1" });
    expect(useSessionStore.getState().sessions.s1?.info.sudo).toBe(false);
    await expect(askForSudo("s1", { kind: "folder", path: "/root" })).resolves.toBe(false);
  });
});
