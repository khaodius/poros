import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { ChevronRight, LockKeyhole } from "lucide-react";
import { useSidewaysWheel } from "../hooks/useSidewaysWheel";
import type { PathStyle } from "../lib/fileSource";
import { breadcrumbs, samePath } from "../lib/path";
import { useSettingsStore } from "../state/settingsStore";
import { useT } from "../i18n";

interface PathBarProps {
  path: string | null;
  pathStyle: PathStyle;
  /** The folder of the unlocked vault the path is in, whose crumb is marked. */
  vaultRoot?: string;
  editRequest: number;
  onNavigate: (path: string) => Promise<boolean>;
  /** After Enter or Escape ends an edit. */
  onDone: () => void;
}

/** Marks each end of a path too long to show whole that is scrolled out of sight. */
function clippingClasses(crumbs: HTMLElement): string {
  const limit = crumbs.scrollWidth - crumbs.clientWidth;
  return [
    crumbs.scrollLeft > 0.5 ? "is-clipped-start" : "",
    crumbs.scrollLeft < limit - 0.5 ? "is-clipped-end" : "",
  ]
    .filter(Boolean)
    .join(" ");
}

export function PathBar({
  path,
  pathStyle,
  vaultRoot,
  editRequest,
  onNavigate,
  onDone,
}: PathBarProps) {
  const t = useT();
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [handledEditRequest, setHandledEditRequest] = useState(editRequest);
  const inputRef = useRef<HTMLInputElement>(null);
  const barRef = useRef<HTMLDivElement>(null);
  const crumbsRef = useRef<HTMLDivElement>(null);
  const [clipping, setClipping] = useState("");
  // The crumbs keep to their end, the folder on show, until the wheel moves them off it.
  const keepsEnd = useRef(true);
  const smoothScrolling = useSettingsStore((state) => state.settings.appearance.smoothScrolling);
  useSidewaysWheel(barRef, crumbsRef, { enabled: !editing, smooth: smoothScrolling });

  const startEditing = () => {
    setDraft(path ?? "");
    setEditing(true);
  };

  if (editRequest !== handledEditRequest) {
    setHandledEditRequest(editRequest);
    startEditing();
  }

  useEffect(() => {
    if (editing) inputRef.current?.select();
  }, [editing]);

  // A long path shows its end, the folder on show, and fades out on each side where it is cut
  // off. The wheel scrolls it to bring back the folders it starts with.
  useLayoutEffect(() => {
    const crumbs = crumbsRef.current;
    if (!crumbs) return;
    keepsEnd.current = true;
    const fit = () => {
      if (keepsEnd.current) crumbs.scrollLeft = crumbs.scrollWidth;
      setClipping(clippingClasses(crumbs));
    };
    fit();
    const observer = new ResizeObserver(fit);
    observer.observe(crumbs);
    return () => observer.disconnect();
  }, [editing, path]);

  if (editing) {
    return (
      <form
        className="path-bar"
        onSubmit={async (event) => {
          event.preventDefault();
          if (!(await onNavigate(draft.trim()))) return;
          setEditing(false);
          onDone();
        }}
      >
        <input
          ref={inputRef}
          className="path-input"
          value={draft}
          spellCheck={false}
          onChange={(event) => setDraft(event.target.value)}
          onBlur={() => setEditing(false)}
          onKeyDown={(event) => {
            if (event.key !== "Escape") return;
            setEditing(false);
            onDone();
          }}
        />
      </form>
    );
  }

  const crumbs = path ? breadcrumbs(path, pathStyle) : [];
  // The space after the crumbs is always there, so the whole path can be picked up to copy.
  return (
    <div
      ref={barRef}
      className="path-bar"
      onClick={startEditing}
      title={t("pane.clickToTypeOrCopy")}
    >
      <div
        ref={crumbsRef}
        className={`crumbs ${clipping}`}
        onScroll={(event) => {
          const crumbs = event.currentTarget;
          keepsEnd.current = crumbs.scrollLeft >= crumbs.scrollWidth - crumbs.clientWidth - 1;
          setClipping(clippingClasses(crumbs));
        }}
      >
        {crumbs.map((crumb, index) => {
          const opensVault = vaultRoot !== undefined && samePath(crumb.path, vaultRoot, pathStyle);
          return (
            <span key={crumb.path} className="crumb-group">
              {index > 0 && <ChevronRight size={12} className="crumb-separator" />}
              <button
                type="button"
                className={`crumb ${opensVault ? "crumb-vault" : ""}`}
                title={opensVault ? t("pane.unlockedVault") : undefined}
                onClick={(event) => {
                  event.stopPropagation();
                  void onNavigate(crumb.path);
                }}
              >
                {opensVault && <LockKeyhole size={11} />}
                <span>{crumb.label}</span>
              </button>
            </span>
          );
        })}
      </div>
    </div>
  );
}
