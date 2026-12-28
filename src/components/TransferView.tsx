import {
  memo,
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import {
  ArrowDown,
  ArrowDownToLine,
  ArrowLeftRight,
  ArrowUp,
  ArrowUpToLine,
  CalendarClock,
  ClipboardCopy,
  Folder,
  Pause,
  Play,
  RotateCw,
  ShieldUser,
  Trash2,
  type LucideIcon,
} from "lucide-react";
import { useMinute } from "../hooks/useMinute";
import { useSelectionBox, type RowRange } from "../hooks/useSelectionBox";
import { formatSize, formatSpeed } from "../lib/format";
import { transfers } from "../lib/ipc";
import { scheduleWait } from "../lib/limitSchedule";
import { progressLabel, type ProgressBarSettings } from "../lib/progressBars";
import { jobProgress, jobsIn, VIEW_STATES, type TransferViewKind } from "../lib/transfers";
import type { Direction, JobSnapshot } from "../lib/types";
import { scheduleJobs } from "../state/scheduleActions";
import { useSettingsStore } from "../state/settingsStore";
import { retryWithSudo, sudoMayRetry } from "../state/sudoPrompt";
import { useTransferStore } from "../state/transferStore";
import { ContextMenu, type MenuItem } from "./ContextMenu";
import { ProgressBar } from "./ProgressBar";
import { t, useT, type Translate } from "../i18n";

const ROW_HEIGHT = 28;

const DIRECTION_ICONS: Record<Direction, LucideIcon> = {
  upload: ArrowUp,
  download: ArrowDown,
  relay: ArrowLeftRight,
};

const EMPTY_MESSAGES: Record<TransferViewKind, string> = {
  get queue() {
    return t("transfers.dragFilesBetweenTabsOr");
  },
  get failed() {
    return t("transfers.transfersThatFailAfterTheir");
  },
  get completed() {
    return t("transfers.finishedTransfersAreListedHere");
  },
};

/** `scheduleWaitText` names what the speed limit schedule holds the job for, when it does. */
function statusText(t: Translate, job: JobSnapshot, scheduleWaitText: string | null): string {
  switch (job.state) {
    case "queued":
      if (job.reconnecting) return t("transfers.connectionLostWaitingForTheServer");
      if (scheduleWaitText) return scheduleWaitText;
      return job.attempts > 0
        ? t("transfers.waitingToRetry", { attempt: job.attempts + 1 })
        : t("transfers.queued");
    case "running":
      if (job.kind === "folder") return t("transfers.listingFolder");
      if (job.deltaBytes !== undefined) {
        return t("transfers.updatingWithRsyncSent", { size: formatSize(job.deltaBytes) });
      }
      if (job.direct) return t("transfers.copyingDirectlyBetweenTheServers");
      return job.connections > 1
        ? t("transfers.transferringOnConnections", { count: job.connections })
        : t("transfers.transferring");
    case "paused":
      return t("transfers.paused");
    case "conflict":
      return t("transfers.alreadyExistsWaitingForYourChoice");
    case "done":
      if (job.direct) return t("transfers.doneCopiedDirectlyBetweenTheServers");
      return job.deltaBytes === undefined
        ? t("transfers.done")
        : t("transfers.doneWithRsyncSent", {
            sent: formatSize(job.deltaBytes),
            size: formatSize(job.size),
          });
    case "skipped":
      return job.error
        ? t("transfers.skippedBecause", { error: job.error })
        : t("transfers.skipped");
    case "failed":
      return job.error
        ? t("transfers.failedBecause", { error: job.error })
        : t("transfers.failedUnknownError");
  }
}

function useViewJobs(view: TransferViewKind): JobSnapshot[] {
  const snapshot = useTransferStore((state) => state.snapshot);
  return useMemo(() => jobsIn(snapshot, VIEW_STATES[view]), [snapshot, view]);
}

interface TransferViewProps {
  view: TransferViewKind;
  selection: ReadonlySet<number>;
  onSelectionChange: (selection: Set<number>) => void;
  /** Keeps the transfer that joined the list last in view, so each one is seen as it finishes. */
  follow?: boolean;
}

export function TransferView({
  view,
  selection,
  onSelectionChange,
  follow = false,
}: TransferViewProps) {
  const t = useT();
  const jobs = useViewJobs(view);
  const bars = useSettingsStore((state) => state.settings.appearance.progressBars);
  const limits = useTransferStore((state) => state.snapshot.stats.limits);
  const queuePaused = useTransferStore((state) => state.snapshot.stats.queuePaused);
  const heldForStart = useTransferStore((state) => state.snapshot.stats.heldForStart);
  const now = new Date(useMinute());
  const jobsRef = useRef(jobs);
  useLayoutEffect(() => {
    jobsRef.current = jobs;
  });
  const scrollRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const [anchor, setAnchor] = useState<number | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number } | null>(null);
  const virtualizer = useVirtualizer({
    count: jobs.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 12,
  });
  const selectionBox = useSelectionBox(scrollRef, contentRef, {
    rowHeight: ROW_HEIGHT,
    rowCount: jobs.length,
    rowsInset: 0,
  });

  // The jobs listed when the list last followed, to tell the ones that have joined it since.
  const followedIds = useRef<ReadonlySet<number> | null>(null);
  useLayoutEffect(() => {
    if (!follow) {
      followedIds.current = null;
      return;
    }
    const before = followedIds.current;
    followedIds.current = new Set(jobs.map((job) => job.id));
    if (!before) {
      if (jobs.length > 0) virtualizer.scrollToIndex(jobs.length - 1, { align: "end" });
      return;
    }
    for (let index = jobs.length - 1; index >= 0; index--) {
      if (!before.has(jobs[index].id)) {
        virtualizer.scrollToIndex(index, { align: "auto" });
        return;
      }
    }
  }, [follow, jobs, virtualizer]);

  const select = (event: MouseEvent, job: JobSnapshot) => {
    if (event.ctrlKey || event.metaKey) {
      const next = new Set(selection);
      if (!next.delete(job.id)) next.add(job.id);
      onSelectionChange(next);
      setAnchor(job.id);
    } else if (event.shiftKey && anchor !== null) {
      const ids = jobs.map((entry) => entry.id);
      const [from, to] = [ids.indexOf(anchor), ids.indexOf(job.id)].sort((a, b) => a - b);
      onSelectionChange(new Set(from < 0 ? [job.id] : ids.slice(from, to + 1)));
    } else {
      onSelectionChange(new Set([job.id]));
      setAnchor(job.id);
    }
  };

  // Dragging from a row, or from below the rows, selects every row from the one pressed to the
  // one under the pointer, scrolling the list while the pointer is near or past its top or
  // bottom edge. With Ctrl or Shift held the rows join the selection.
  const startBox = (event: ReactPointerEvent<HTMLElement>) => {
    const before = selection;
    const kept = event.ctrlKey || event.metaKey || event.shiftKey ? [...before] : [];
    const idsIn = (rows: RowRange | null) =>
      rows ? jobsRef.current.slice(rows.first, rows.last + 1).map((job) => job.id) : [];
    selectionBox.begin(event, {
      onRows: (rows) => onSelectionChange(new Set([...kept, ...idsIn(rows)])),
      onFinish: (rows, downward) => {
        const ids = idsIn(rows);
        if (ids.length > 0) setAnchor(downward ? ids[0] : ids[ids.length - 1]);
      },
      onCancel: () => onSelectionChange(new Set(before)),
    });
  };

  const openMenu = (event: MouseEvent, job: JobSnapshot) => {
    event.preventDefault();
    if (!selection.has(job.id)) onSelectionChange(new Set([job.id]));
    setMenu({ x: event.clientX, y: event.clientY });
  };

  // Rows get stable handlers, so only rows whose job changed re-render on a progress tick.
  const latestHandlers = useRef({ select, openMenu });
  useLayoutEffect(() => {
    latestHandlers.current = { select, openMenu };
  });
  const handleRowClick = useCallback(
    (event: MouseEvent, job: JobSnapshot) => latestHandlers.current.select(event, job),
    [],
  );
  const handleRowMenu = useCallback(
    (event: MouseEvent, job: JobSnapshot) => latestHandlers.current.openMenu(event, job),
    [],
  );

  const selectedIds = jobs.filter((job) => selection.has(job.id)).map((job) => job.id);
  const menuItems = (): MenuItem[] => {
    const selectedJobs = jobs.filter((job) => selection.has(job.id));
    const paths = selectedJobs.map((job) => job.source).join("\n");
    const common: MenuItem[] = [
      {
        label:
          selectedJobs.length > 1 ? t("transfers.copySourcePaths") : t("transfers.copySourcePath"),
        icon: <ClipboardCopy size={14} />,
        onSelect: () => void navigator.clipboard.writeText(paths),
      },
      {
        label: selectedJobs.length > 1 ? t("transfers.scheduleThese") : t("transfers.scheduleThis"),
        icon: <CalendarClock size={14} />,
        onSelect: () => scheduleJobs(selectedJobs),
      },
      "separator",
      {
        label: t("common.remove"),
        icon: <Trash2 size={14} />,
        danger: true,
        onSelect: () => void transfers.remove(selectedIds),
      },
    ];
    if (view === "failed") {
      const refused = selectedJobs.filter(sudoMayRetry);
      return [
        {
          label: t("common.retry"),
          icon: <RotateCw size={14} />,
          onSelect: () => void transfers.resume(selectedIds),
        },
        ...(refused.length > 0
          ? [
              {
                label: t("transfers.retryWithSudo"),
                icon: <ShieldUser size={14} />,
                onSelect: () => void retryWithSudo(refused),
              },
            ]
          : []),
        ...common,
      ];
    }
    if (view === "completed") return common;
    const anyPaused = selectedJobs.some((job) => job.state === "paused");
    const anyActive = selectedJobs.some((job) => job.state !== "paused");
    return [
      {
        label: t("common.pause"),
        icon: <Pause size={14} />,
        disabled: !anyActive,
        onSelect: () => void transfers.pause(selectedIds),
      },
      {
        label: t("common.resume"),
        icon: <Play size={14} />,
        disabled: !anyPaused,
        onSelect: () => void transfers.resume(selectedIds),
      },
      "separator",
      {
        label: t("transfers.moveToTop"),
        icon: <ArrowUpToLine size={14} />,
        onSelect: () => void transfers.move(selectedIds, true),
      },
      {
        label: t("transfers.moveToBottom"),
        icon: <ArrowDownToLine size={14} />,
        onSelect: () => void transfers.move(selectedIds, false),
      },
      "separator",
      ...common,
    ];
  };

  return (
    <div className="transfer-view">
      {/* Each heading is its own tooltip, for languages whose words outgrow the column. */}
      <div className="transfer-header" role="row">
        <span title={t("common.name")}>{t("common.name")}</span>
        <span className="align-end" title={t("common.size")}>
          {t("common.size")}
        </span>
        <span title={t("transfers.progress")}>{t("transfers.progress")}</span>
        <span className="align-end" title={t("transfers.speed")}>
          {t("transfers.speed")}
        </span>
        <span title={t("transfers.status")}>{t("transfers.status")}</span>
      </div>
      <div
        ref={scrollRef}
        className="transfer-body"
        tabIndex={0}
        role="grid"
        aria-multiselectable
        onKeyDown={(event) => {
          if (event.key === "Delete" && selectedIds.length > 0) {
            void transfers.remove(selectedIds);
          } else if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a") {
            event.preventDefault();
            onSelectionChange(new Set(jobs.map((job) => job.id)));
          }
        }}
        onPointerDown={(event) => {
          // The scrollbar is right of the content.
          const body = event.currentTarget;
          if (event.clientX >= body.getBoundingClientRect().left + body.clientWidth) return;
          startBox(event);
        }}
        onClick={(event) => {
          if (event.target === event.currentTarget) onSelectionChange(new Set());
        }}
      >
        <div ref={contentRef} style={{ height: virtualizer.getTotalSize(), position: "relative" }}>
          {virtualizer.getVirtualItems().map((item) => {
            const job = jobs[item.index];
            return (
              <TransferRow
                key={job.id}
                job={job}
                bars={bars}
                scheduleWaitText={scheduleWait(job, { limits, queuePaused, heldForStart }, now)}
                top={item.start}
                selected={selection.has(job.id)}
                onClick={handleRowClick}
                onContextMenu={handleRowMenu}
              />
            );
          })}
          <div ref={selectionBox.boxRef} className="selection-box" aria-hidden />
        </div>
        {jobs.length === 0 && <p className="transfer-empty">{EMPTY_MESSAGES[view]}</p>}
      </div>
      {menu && selection.size > 0 && (
        <ContextMenu x={menu.x} y={menu.y} items={menuItems()} onClose={() => setMenu(null)} />
      )}
    </div>
  );
}

interface TransferRowProps {
  job: JobSnapshot;
  bars: ProgressBarSettings;
  scheduleWaitText: string | null;
  top: number;
  selected: boolean;
  onClick: (event: MouseEvent, job: JobSnapshot) => void;
  onContextMenu: (event: MouseEvent, job: JobSnapshot) => void;
}

const TransferRow = memo(function TransferRow({
  job,
  bars,
  scheduleWaitText,
  top,
  selected,
  onClick,
  onContextMenu,
}: TransferRowProps) {
  // A memoized row: reading the translator here re-renders it when the language changes, its
  // sizes and speeds included.
  const t = useT();
  const progress = jobProgress(job);
  const DirectionIcon = DIRECTION_ICONS[job.direction];
  const status = statusText(t, job, scheduleWaitText);
  return (
    <div
      className={`transfer-row state-${job.state} ${selected ? "is-selected" : ""}`}
      style={{ transform: `translateY(${top}px)`, height: ROW_HEIGHT }}
      data-direction={job.direction}
      role="row"
      aria-selected={selected}
      title={
        job.label
          ? t("transfers.rowTitleQueuedByTask", {
              source: job.source,
              target: job.target,
              task: job.label,
            })
          : t("transfers.rowTitle", { source: job.source, target: job.target })
      }
      onClick={(event) => onClick(event, job)}
      onContextMenu={(event) => onContextMenu(event, job)}
    >
      <span className="transfer-name">
        <DirectionIcon size={13} className={`transfer-direction direction-${job.direction}`} />
        {job.kind === "folder" && <Folder size={14} className="file-icon file-icon-folder" />}
        <span className="transfer-name-text">{job.name}</span>
        {job.label && <span className="transfer-tag">{job.label}</span>}
        <span className="transfer-target">{job.targetDirectory}</span>
      </span>
      <span className="align-end">{job.kind === "file" ? formatSize(job.size) : ""}</span>
      <span className="transfer-progress">
        {job.kind === "file" && (
          <ProgressBar
            fraction={progress}
            label={progressLabel(job, bars.label, progress)}
            labelKind={bars.label}
            labelInside={bars.labelInside}
            still={job.state !== "running"}
          />
        )}
      </span>
      <span className="align-end">
        {job.state === "running" && job.kind === "file" ? formatSpeed(job.speed) : ""}
      </span>
      <span className="transfer-status" title={status}>
        {status}
      </span>
    </div>
  );
});
