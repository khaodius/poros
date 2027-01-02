import { useEffect, useState } from "react";
import { CalendarClock, FolderSync, Plus, SlidersHorizontal } from "lucide-react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { CloseTabDialog } from "./components/CloseTabDialog";
import { CommandOutputDialog } from "./components/CommandOutputDialog";
import { ConflictDialog } from "./components/ConflictDialog";
import { ConnectDialog } from "./components/ConnectDialog";
import { DragGhost } from "./components/DragGhost";
import { ExternalEditsHost } from "./components/ExternalEditDialogs";
import { FileFlights } from "./components/FileFlights";
import { FileOperationsHost } from "./components/FileOperationsHost";
import { HostKeyDialog } from "./components/HostKeyDialog";
import { QuickConnectBar } from "./components/QuickConnectBar";
import { QuitDialog } from "./components/QuitDialog";
import { PorosLogo } from "./components/PorosLogo";
import { RunCommandDialog } from "./components/RunCommandDialog";
import { ImportConnectionsDialog } from "./components/ImportConnectionsDialog";
import { LockVaultDialog } from "./components/LockVaultDialog";
import { MountDialog } from "./components/MountDialog";
import { SaveConnectionDialog } from "./components/SaveConnectionDialog";
import { SchedulerDialog } from "./components/SchedulerDialog";
import { SettingsDialog } from "./components/SettingsDialog";
import { SudoDialog } from "./components/SudoDialog";
import { SplashScreen } from "./components/SplashScreen";
import { StatusBar } from "./components/StatusBar";
import { SyncDialog } from "./components/SyncDialog";
import { Toasts } from "./components/Toasts";
import { UnsavedChangesDialog } from "./components/UnsavedChangesDialog";
import { UpdateDialog } from "./components/UpdateDialog";
import { WhenDoneCountdown } from "./components/WhenDoneCountdown";
import { WindowControls } from "./components/WindowControls";
import { Workspace } from "./components/Workspace";
import { isSideButton } from "./hooks/useBackForwardButtons";
import { useDragPreviewOnDesktop } from "./hooks/useDragPreviewOnDesktop";
import { useSmoothScrolling } from "./hooks/useSmoothScrolling";
import { useTabDragsBetweenWindows } from "./hooks/useTabDragsBetweenWindows";
import { useWindowMaximized } from "./hooks/useWindowMaximized";
import { EMPTY_DRAFT } from "./lib/connectDraft";
import { isTextEntryTarget } from "./lib/focus";
import {
  RETURN_TAB_EVENT,
  application,
  dragPreview,
  onDragOut,
  onLog,
  onQueueFinished,
  onSessionClosed,
  onStoreChanged,
  onTransfers,
  toAppError,
  windows,
} from "./lib/ipc";
import { findGroup, group, welcomeTab } from "./lib/layout";
import { DEFAULT_SETTINGS, FONT_SIZE_LIMITS } from "./lib/settings";
import { trackVisibleArea } from "./lib/visibleArea";
import { dragWindowFrom } from "./lib/windowDrag";
import { matchWindowCorners } from "./lib/windowCorners";
import { matchWindowBackground, revealWindow } from "./lib/windowReveal";
import type { LogRecord, StoreName } from "./lib/types";
import { startClipboard } from "./state/clipboardStore";
import { hitTest, useDragStore, type DragPayload } from "./state/dragStore";
import { startFlightOverlay } from "./state/flightOverlay";
import { useLayoutStore } from "./state/layoutStore";
import { startSharingListings } from "./state/listings";
import { useLogStore } from "./state/logStore";
import { activePane } from "./state/paneRegistry";
import { quitWaits } from "./state/quitGuard";
import { askToSave, unsavedEditorTabs } from "./state/editorActions";
import { useSavedConnections } from "./state/savedConnectionsStore";
import { reloadSchedules, useScheduleStore } from "./state/scheduleStore";
import { useSessionStore } from "./state/sessionStore";
import { saveSettingsSection, useSettingsStore } from "./state/settingsStore";
import { adoptHandoff, isMainWindow, receiveTabs, requestCloseTab } from "./state/tabActions";
import { applyTheme, findTheme, rememberTheme, useThemeStore } from "./state/themeStore";
import { useToastStore } from "./state/toastStore";
import { uploadDroppedPaths } from "./state/transferActions";
import { useTransferStore } from "./state/transferStore";
import { useUiStore } from "./state/uiStore";
import { checkForUpdates } from "./state/updateStore";
import { handleQueueFinished } from "./state/whenDone";
import {
  restoreWorkspace,
  saveWorkspaceNow,
  savedLayout,
  startSavingWorkspace,
} from "./state/workspace";
import { useT } from "./i18n";

let starting: Promise<void> | null = null;

/** Loads stored state and this window's tabs, once per window. */
function startApp(): Promise<void> {
  starting ??= (async () => {
    await useSettingsStore.getState().load();
    startSharingListings();
    await Promise.all([
      useSavedConnections
        .getState()
        .load()
        .catch((caught) => reportError("Could not read saved connections", caught)),
      useThemeStore.getState().load(),
      useTransferStore.getState().load(),
      // What scheduled runs finish from now on is compared with this, to forget the listings
      // of folders they change. Every window looks, for the sessions of its own tabs.
      useScheduleStore
        .getState()
        .load()
        .catch((caught) => reportError("Could not read scheduled tasks", caught)),
    ]);
    if (isMainWindow()) {
      const restored = await restoreWorkspace();
      if (restored) useLayoutStore.getState().setRoot(restored);
    } else {
      const handoff = await windows.initialLayout().catch(() => null);
      // A window opened again as Poros starts gets the tabs it had; one a tab was torn out
      // into takes over that tab.
      const restored = savedLayout(handoff);
      const tabs = restored ? [] : await adoptHandoff(handoff);
      useLayoutStore.getState().setRoot(restored ?? group(tabs.length > 0 ? tabs : [welcomeTab()]));
    }
    startSavingWorkspace();
  })();
  return starting;
}

function reportError(context: string, caught: unknown): void {
  useLogStore.getState().write("error", `${context}: ${toAppError(caught).message}`);
}

function reloadStore(store: StoreName): Promise<void> {
  switch (store) {
    case "settings":
      return useSettingsStore.getState().load();
    case "connections":
      return useSavedConnections
        .getState()
        .load()
        .catch((caught) => reportError("Could not read saved connections", caught));
    case "themes":
      return useThemeStore.getState().load();
    case "schedules":
      return reloadSchedules().catch((caught) =>
        reportError("Could not read scheduled tasks", caught),
      );
  }
}

function activeTabId(): string | null {
  const { root, activeGroupId } = useLayoutStore.getState();
  return findGroup(root, activeGroupId)?.activeTabId ?? null;
}

/** Nobody was watching the log while Poros started, so problems from then also get a notice. */
function showStartupLog(records: LogRecord[]): void {
  for (const record of records) {
    useLogStore.getState().append(record);
    if (record.level === "warn" || record.level === "error") {
      useToastStore.getState().show("error", record.message);
    }
  }
}

function useBackendEvents() {
  useEffect(() => {
    const logged = onLog((record) => useLogStore.getState().append(record));
    const subscriptions = [
      logged,
      onSessionClosed(({ sessionId, reason }) =>
        useSessionStore.getState().markLost(sessionId, reason),
      ),
      onTransfers((update) => useTransferStore.getState().apply(update)),
      onStoreChanged((store) => void reloadStore(store)),
    ];
    if (isMainWindow()) {
      subscriptions.push(
        getCurrentWindow().listen<unknown>(RETURN_TAB_EVENT, (event) => {
          void receiveTabs(event.payload, null);
        }),
        // Only the main window acts, so the action happens once however many windows are open.
        onQueueFinished((finished) => void handleQueueFinished(finished)),
      );
      // Taken once the listener is in place, so no line falls between the two.
      void logged
        .then(() => application.startupLog())
        .then(showStartupLog)
        .catch((caught) => reportError("Could not read the start-up log", caught));
    }
    return () => {
      for (const subscription of subscriptions) void subscription.then((unlisten) => unlisten());
    };
  }, []);
}

/**
 * Applies the active theme and the appearance settings. A component of its own, so theme edits
 * and slider previews re-render only this instead of the whole app.
 */
function AppliedTheme(): null {
  const appearance = useSettingsStore((state) => state.settings.appearance);
  const theme = useThemeStore((state) => findTheme(state.files, appearance.theme).theme);
  useEffect(() => {
    const apply = () => {
      applyTheme(theme, appearance);
      void matchWindowBackground();
      matchWindowCorners();
    };
    apply();
    rememberTheme(theme, appearance);
    const scheme = window.matchMedia("(prefers-color-scheme: dark)");
    scheme.addEventListener("change", apply);
    return () => scheme.removeEventListener("change", apply);
  }, [theme, appearance]);

  // Theme files edited in another program apply when the user switches back.
  useEffect(() => {
    const reload = () => void useThemeStore.getState().load();
    window.addEventListener("focus", reload);
    return () => window.removeEventListener("focus", reload);
  }, []);
  return null;
}

/** Shows the system title bar only when asked to; windows open without one. */
function useSystemTitleBar(): boolean {
  const systemTitleBar = useSettingsStore((state) => state.settings.interface.systemTitleBar);
  useEffect(() => {
    void getCurrentWindow()
      .setDecorations(systemTitleBar)
      .catch(() => undefined);
  }, [systemTitleBar]);
  return systemTitleBar;
}

// Windows gives frameless windows a system shadow and border; Linux window managers do not.
const NEEDS_DRAWN_BORDER = navigator.userAgent.includes("Linux");

// Windows reports drop positions in physical pixels; WebKitGTK and WKWebView in CSS pixels.
const DROP_POSITION_SCALE = navigator.userAgent.includes("Windows")
  ? () => window.devicePixelRatio || 1
  : () => 1;

/**
 * Highlights where files dragged in from the system would land, and uploads them on drop. Files
 * this window dragged out of Poros drop back as they would have had they never left it; files
 * another Poros window drags out are not taken in.
 */
function useSystemFileDrops() {
  useEffect(() => {
    let dragged: DragPayload | null = null;
    const dragsOut = onDragOut(({ active }) => useDragStore.setState({ draggingOut: active }));
    const subscription = getCurrentWebview().onDragDropEvent(({ payload: event }) => {
      const { outgoing, draggingOut } = useDragStore.getState();
      if (event.type === "enter") {
        if (outgoing) dragged = outgoing.payload;
        else if (draggingOut || event.paths.length === 0) dragged = null;
        else dragged = { kind: "external", paths: event.paths };
      }
      if (event.type === "leave" || !dragged) {
        useDragStore.setState({ payload: null, target: null });
        return;
      }
      const scale = DROP_POSITION_SCALE();
      const clientX = event.position.x / scale;
      const clientY = event.position.y / scale;
      const target = hitTest({ clientX, clientY, screen: { x: 0, y: 0 } }, dragged);
      if (event.type === "drop") {
        const dropped = dragged;
        dragged = null;
        useDragStore.setState({ payload: null, target: null });
        if (!target) return;
        if (outgoing && dropped.kind === "files") outgoing.onDrop(target, dropped, false);
        else if (target.kind === "pane") {
          void uploadDroppedPaths(event.paths, target.tabId, target.folder);
        }
        return;
      }
      useDragStore.setState({ payload: dragged, target, pointer: { x: clientX, y: clientY } });
    });
    return () => {
      void dragsOut.then((unlisten) => unlisten());
      void subscription.then((unlisten) => unlisten());
    };
  }, []);
}

/** Keeps the tabs for the next start and asks about unsaved files before the window closes, and
 * when Poros quits first about files saved in other programs and drives in use. */
function useCloseGuard() {
  useEffect(() => {
    const subscription = getCurrentWindow().onCloseRequested(async (event) => {
      await saveWorkspaceNow();
      // Closing the main window quits, which ends editing in other programs and unmounts drives.
      if (isMainWindow() && (await quitWaits())) {
        event.preventDefault();
        return;
      }
      const unsaved = unsavedEditorTabs();
      if (unsaved.length === 0) return;
      event.preventDefault();
      askToSave(
        unsaved.map((tab) => tab.id),
        true,
      );
    });
    return () => void subscription.then((unlisten) => unlisten());
  }, []);
}

/** Moves to the next tab, or back to the previous one, in the group the user works in. */
function cycleTab(step: number): void {
  const { root, activeGroupId, activateTab } = useLayoutStore.getState();
  const current = findGroup(root, activeGroupId);
  if (!current || current.tabs.length < 2) return;
  const index = current.tabs.findIndex((tab) => tab.id === current.activeTabId);
  activateTab(current.tabs[(index + step + current.tabs.length) % current.tabs.length].id);
}

/** F5 and Ctrl+R, which the web view takes as reloading the window and every tab in it. */
function isReloadKey(event: KeyboardEvent): boolean {
  return (
    event.key === "F5" || ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "r")
  );
}

function useShortcuts() {
  useEffect(() => {
    const handleKey = (event: KeyboardEvent) => {
      // Nothing acts behind a dialog, and dialogs a pane opens are not in the ui store.
      const blocked = Boolean(
        useUiStore.getState().dialog || document.querySelector("dialog[open]"),
      );
      const target = event.target as HTMLElement;
      // Ctrl+W, Ctrl+T and the like edit the command line in a shell.
      const inTerminal = Boolean(target.closest?.(".terminal-host"));
      if (isReloadKey(event)) {
        // A file list with focus refreshes itself; from anywhere else these refresh the pane
        // last worked in instead of reloading the window.
        event.preventDefault();
        if (!blocked && !inTerminal && !target.closest?.(".cm-editor")) activePane()?.refresh();
        return;
      }
      if (!(event.ctrlKey || event.metaKey) || event.altKey || blocked || inTerminal) return;
      const key = event.key.toLowerCase();
      if (key === "tab" || key === "pageup" || key === "pagedown") {
        cycleTab(key === "pageup" || (key === "tab" && event.shiftKey) ? -1 : 1);
        event.preventDefault();
        return;
      }
      if (event.shiftKey) return;
      // Typing a name or a filter leaves the tabs as they are. The editor's tab closes like
      // any editor's, asking about unsaved changes, and Settings opens from anywhere.
      const typing = isTextEntryTarget(target) && !target.closest?.(".cm-editor");
      if ((key === "t" || key === "w") && typing) return;
      if (key === "t") {
        useLayoutStore.getState().addTab(welcomeTab());
      } else if (key === "w") {
        const tabId = activeTabId();
        if (tabId) void requestCloseTab(tabId);
      } else if (key === ",") {
        useUiStore.getState().open({ kind: "settings", section: "transfers" });
      } else {
        return;
      }
      event.preventDefault();
    };
    const suppressNativeMenu = (event: MouseEvent) => {
      const target = event.target as HTMLElement;
      if (!target.closest("input, textarea, .selectable, .cm-content")) event.preventDefault();
    };
    window.addEventListener("keydown", handleKey);
    window.addEventListener("contextmenu", suppressNativeMenu);
    return () => {
      window.removeEventListener("keydown", handleKey);
      window.removeEventListener("contextmenu", suppressNativeMenu);
    };
  }, []);
}

/** The mouse's side buttons go back and forward in file panes, never through the web view's own
 * page history. */
function useSideButtonsInPanes() {
  useEffect(() => {
    const keepFromWebView = (event: MouseEvent) => {
      if (isSideButton(event)) event.preventDefault();
    };
    window.addEventListener("mousedown", keepFromWebView);
    window.addEventListener("mouseup", keepFromWebView);
    return () => {
      window.removeEventListener("mousedown", keepFromWebView);
      window.removeEventListener("mouseup", keepFromWebView);
    };
  }, []);
}

/** Leaves the start-up screen and the first listings to finish before asking for updates. */
const UPDATE_CHECK_DELAY_MILLIS = 3000;

/** Looks for a newer release once the main window has loaded, unless turned off. */
function useUpdateCheckOnStart(ready: boolean) {
  useEffect(() => {
    // Development builds are not installed copies, so they only check when asked to.
    if (!ready || !isMainWindow() || import.meta.env.DEV) return;
    if (!useSettingsStore.getState().settings.updates.checkOnStart) return;
    const timer = window.setTimeout(() => void checkForUpdates("start"), UPDATE_CHECK_DELAY_MILLIS);
    return () => window.clearTimeout(timer);
  }, [ready]);
}

const FONT_SIZE_KEYS: Record<string, number> = { "=": 1, "+": 1, "-": -1, _: -1 };
/** Wheel distance, in pixels, that changes the font size by one step on a touchpad. */
const WHEEL_STEP = 50;
const WHEEL_IDLE_MILLIS = 300;

function changeFontSize(change: (size: number) => number): void {
  const current = useSettingsStore.getState().settings.appearance.fontSize;
  const next = Math.min(FONT_SIZE_LIMITS.max, Math.max(FONT_SIZE_LIMITS.min, change(current)));
  if (next !== current) void saveSettingsSection("appearance", { fontSize: next });
}

/** Ctrl with +, - or 0, or with the mouse wheel, changes the text size like a browser zoom. */
function useFontSizeShortcuts() {
  useEffect(() => {
    const handleKey = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
      if (event.key in FONT_SIZE_KEYS) {
        changeFontSize((size) => size + FONT_SIZE_KEYS[event.key]);
      } else if (event.key === "0" && !event.shiftKey) {
        changeFontSize(() => DEFAULT_SETTINGS.appearance.fontSize);
      } else {
        return;
      }
      event.preventDefault();
    };
    let wheelDistance = 0;
    let lastWheelAt = 0;
    const handleWheel = (event: WheelEvent) => {
      if (!event.ctrlKey) return;
      event.preventDefault();
      if (event.timeStamp - lastWheelAt > WHEEL_IDLE_MILLIS) wheelDistance = 0;
      lastWheelAt = event.timeStamp;
      wheelDistance +=
        event.deltaMode === WheelEvent.DOM_DELTA_PIXEL ? event.deltaY : event.deltaY * WHEEL_STEP;
      // One step per wheel notch, however far the system scrolls for one.
      if (Math.abs(wheelDistance) < WHEEL_STEP) return;
      changeFontSize((size) => size - Math.sign(wheelDistance));
      wheelDistance = 0;
    };
    window.addEventListener("keydown", handleKey);
    window.addEventListener("wheel", handleWheel, { passive: false });
    return () => {
      window.removeEventListener("keydown", handleKey);
      window.removeEventListener("wheel", handleWheel);
    };
  }, []);
}

export function App() {
  const t = useT();
  const [ready, setReady] = useState(false);
  const openDialog = useUiStore((state) => state.open);

  useEffect(() => {
    void revealWindow();
    void startApp()
      .catch((caught) => reportError("Could not start", caught))
      .finally(() => setReady(true));
  }, []);
  useEffect(() => startClipboard(), []);
  // A window a tab was dropped onto the desktop in opens under the preview that showed it, which
  // leaves once this window has drawn its tabs.
  useEffect(() => {
    if (!ready || isMainWindow()) return;
    let frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => void dragPreview.takenOver().catch(() => undefined));
    });
    return () => cancelAnimationFrame(frame);
  }, [ready]);
  useBackendEvents();
  useCloseGuard();
  useTabDragsBetweenWindows();
  useDragPreviewOnDesktop();
  useEffect(() => startFlightOverlay(), []);
  useEffect(() => trackVisibleArea(), []);
  useSystemFileDrops();
  useShortcuts();
  useSideButtonsInPanes();
  useFontSizeShortcuts();
  useSmoothScrolling(useSettingsStore((state) => state.settings.appearance.smoothScrolling));
  useUpdateCheckOnStart(ready);
  const systemTitleBar = useSystemTitleBar();
  const maximized = useWindowMaximized();
  const drawnBorder = NEEDS_DRAWN_BORDER && !systemTitleBar && !maximized;

  return (
    <div className={`app ${drawnBorder ? "has-drawn-border" : ""}`}>
      <header
        className="topbar"
        data-window-drag={systemTitleBar ? undefined : ""}
        onMouseDown={systemTitleBar ? undefined : dragWindowFrom}
      >
        <div className="brand">
          <PorosLogo size={20} />
          <span>Poros</span>
        </div>
        <QuickConnectBar />
        <div className="topbar-actions">
          <button
            type="button"
            className="icon-button topbar-button"
            title={t("workspace.connectToServer")}
            aria-label={t("workspace.connectToServer")}
            onClick={() => openDialog({ kind: "connect", draft: EMPTY_DRAFT })}
          >
            <Plus size={17} />
          </button>
          <button
            type="button"
            className="icon-button topbar-button"
            title={t("workspace.synchronizeFolders")}
            aria-label={t("workspace.synchronizeFolders")}
            onClick={() => openDialog({ kind: "sync" })}
          >
            <FolderSync size={15} />
          </button>
          <button
            type="button"
            className="icon-button topbar-button"
            title={t("workspace.scheduledTasks")}
            aria-label={t("workspace.scheduledTasks")}
            onClick={() => openDialog({ kind: "schedules" })}
          >
            <CalendarClock size={15} />
          </button>
          <button
            type="button"
            className="icon-button topbar-button"
            title={t("workspace.settingsCtrl")}
            aria-label={t("common.settings")}
            onClick={() => openDialog({ kind: "settings", section: "transfers" })}
          >
            <SlidersHorizontal size={15} />
          </button>
        </div>
        {!systemTitleBar && <WindowControls maximized={maximized} />}
      </header>

      {ready ? <Workspace /> : <main className="workspace" />}

      <StatusBar />
      {ready && <AppliedTheme />}
      <AppDialog />
      <ConflictDialog />
      <ExternalEditsHost />
      <FileOperationsHost />
      <HostKeyDialog />
      <SudoDialog />
      <CommandOutputDialog />
      {isMainWindow() && <WhenDoneCountdown />}
      <Toasts />
      <FileFlights />
      <DragGhost />
      {isMainWindow() && <SplashScreen ready={ready} />}
    </div>
  );
}

export function AppDialog() {
  const dialog = useUiStore((state) => state.dialog);
  const closeIfShown = useUiStore((state) => state.closeIfShown);
  // Each dialog closes only itself, so one that finishes its work after it was dismissed leaves
  // alone the dialog opened since.
  const close = () => {
    if (dialog) closeIfShown(dialog);
  };
  switch (dialog?.kind) {
    case "connect":
      return (
        <ConnectDialog
          initialDraft={dialog.draft}
          targetTabId={dialog.targetTabId}
          initialError={dialog.error}
          onClose={close}
        />
      );
    case "settings":
      return <SettingsDialog section={dialog.section} />;
    case "saveConnection":
      return <SaveConnectionDialog sessionId={dialog.sessionId} onClose={close} />;
    case "importConnections":
      return <ImportConnectionsDialog onClose={() => closeIfShown(dialog, dialog.returnTo)} />;
    case "sync":
      return (
        <SyncDialog
          localPath={dialog.localPath}
          sessionId={dialog.sessionId}
          remotePath={dialog.remotePath}
          onClose={close}
        />
      );
    case "update":
      return <UpdateDialog onClose={() => closeIfShown(dialog, dialog.returnTo)} />;
    case "closeTab":
      return (
        <CloseTabDialog
          tabId={dialog.tabId}
          sessionId={dialog.sessionId}
          label={dialog.label}
          pendingTransfers={dialog.pendingTransfers}
          vaultTransfers={dialog.vaultTransfers}
          drives={dialog.drives ?? []}
          onClose={close}
        />
      );
    case "lockVault":
      return (
        <LockVaultDialog
          sessionId={dialog.sessionId}
          name={dialog.name}
          pendingTransfers={dialog.pendingTransfers}
          drives={dialog.drives ?? []}
          onClose={close}
        />
      );
    case "mount":
      return <MountDialog sessionId={dialog.sessionId} path={dialog.path} onClose={close} />;
    case "quit":
      return <QuitDialog drives={dialog.drives} onClose={close} />;
    case "unsavedChanges":
      return (
        <UnsavedChangesDialog
          tabIds={dialog.tabIds}
          closeWindow={dialog.closeWindow}
          onClose={close}
        />
      );
    case "runCommand":
      return (
        <RunCommandDialog sessionId={dialog.sessionId} target={dialog.target} onClose={close} />
      );
    case "schedules":
      return <SchedulerDialog initialDraft={dialog.draft} onClose={close} />;
    default:
      return null;
  }
}
