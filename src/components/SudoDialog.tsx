import { useEffect, useState, type FormEvent } from "react";
import { KeyRound, LoaderCircle } from "lucide-react";
import { toAppError } from "../lib/ipc";
import type { AppError } from "../lib/types";
import { useSessionStore } from "../state/sessionStore";
import { markSudoUnavailable, useSudoPrompt, type SudoQuestion } from "../state/sudoPrompt";
import { Dialog } from "./Dialog";
import { useT } from "../i18n";

/** Asks for a server's sudo password when the server refused the account something. */
export function SudoDialog() {
  const question = useSudoPrompt((state) => state.question);
  if (!question) return null;
  return <SudoQuestionDialog key={question.sessionId} question={question} />;
}

function SudoQuestionDialog({ question }: { question: SudoQuestion }) {
  const t = useT();
  const { sessionId, reason, answer } = question;
  const entry = useSessionStore((state) => state.sessions[sessionId]);
  const grantSudo = useSessionStore((state) => state.grantSudo);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);

  // A session closed while it is asked about has nothing left to open.
  useEffect(() => {
    if (!entry) answer(false);
  }, [entry, answer]);
  if (!entry) return null;

  const { username, label } = entry.info;
  const unavailable = error?.kind === "unsupported";
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!password || busy) return;
    setBusy(true);
    setError(null);
    try {
      await grantSudo(sessionId, password);
      answer(true);
    } catch (caught) {
      const failure = toAppError(caught);
      if (failure.kind === "unsupported") markSudoUnavailable(sessionId, failure.message);
      setError(failure);
      setPassword("");
      setBusy(false);
    }
  };

  const refused =
    reason.kind === "folder"
      ? t("dialogs.sudoFolderRefused", { username, path: reason.path })
      : t("dialogs.sudoTransfersRefused", { username, count: reason.count });

  return (
    <Dialog title={t("dialogs.useSudoOn", { label })} width={480} onClose={() => answer(false)}>
      <form className="form" onSubmit={submit}>
        <div className="sudo-question">
          <div className="host-key-icon">
            <KeyRound size={24} />
          </div>
          <div className="sudo-question-text">
            <p>{refused}</p>
            <p className="field-hint">{t("dialogs.sudoWhileInUse", { username })}</p>
          </div>
        </div>
        {!unavailable && (
          <label className="field">
            <span>{t("dialogs.sudoPasswordFor", { username })}</span>
            <input
              type="password"
              data-autofocus
              value={password}
              autoComplete="off"
              spellCheck={false}
              // Read only rather than disabled while checking, so it keeps the keyboard.
              readOnly={busy}
              onChange={(event) => setPassword(event.target.value)}
            />
          </label>
        )}
        {error && (
          <p className="form-error">
            {error.kind === "wrongPassword"
              ? t("dialogs.sudoWrongPassword")
              : unavailable
                ? t("dialogs.sudoUnavailable", { reason: error.message })
                : error.message}
          </p>
        )}
        <div className="dialog-actions">
          <button type="button" className="button" onClick={() => answer(false)}>
            {unavailable ? t("common.close") : t("common.cancel")}
          </button>
          {!unavailable && (
            <button type="submit" className="button button-primary" disabled={busy || !password}>
              {busy && <LoaderCircle size={14} className="spin" />}
              {t("dialogs.useSudo")}
            </button>
          )}
        </div>
      </form>
    </Dialog>
  );
}
