import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Update } from "@tauri-apps/plugin-updater";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { OverlayDrawing, OverlayStart, ScreenRegion } from "./fileFlight";
import type { PanePicture } from "./panePicture";
import { parsePreviewFrame } from "./previewFrame";
import type {
  AppError,
  CloudProvider,
  CloudProviderStatus,
  CommandRequest,
  CommandResult,
  CompareRequest,
  Comparison,
  ConnectProfile,
  DeleteRequest,
  DeletedRequest,
  DeletedSummary,
  ExtractRequest,
  ExtractSummary,
  DeleteSummary,
  DirListing,
  DocumentInfo,
  DocumentLocation,
  DragOutHover,
  DragOutOutcome,
  DragOutRequest,
  DriveChanges,
  DriveView,
  EnqueueRequest,
  ExistsAction,
  ExternalEdit,
  ExternalEditsUpdate,
  ExternalLeftover,
  ExternalOpenOutcome,
  ExternalOpenRequest,
  ExternalResolution,
  FileDetails,
  FileEntry,
  FileLocation,
  FolderCompareRequest,
  FolderComparison,
  InstalledArchiveTool,
  FolderUsage,
  FontFamily,
  ImportOutcome,
  ImportRequest,
  ImportScan,
  ImportSource,
  ImportSourceInfo,
  HostKeyApproval,
  ListingWithDeleted,
  ObjectVersion,
  JobState,
  LogRecord,
  MountRequest,
  MountSupport,
  MoveCopyRequest,
  OperationProgress,
  OperationSummary,
  OpenWith,
  OptionCheck,
  OutputChunk,
  PermissionRequest,
  PermissionSummary,
  PowerAction,
  PreviewContent,
  PreviewPlacement,
  PreviewRead,
  PreviewReadRequest,
  PreviewSupport,
  QueueFinished,
  RenameRequest,
  RenameSummary,
  SaveOutcome,
  SaveRequest,
  SavedConnection,
  ScheduledTask,
  SearchRecheck,
  SearchReport,
  SearchRequest,
  SearchSummary,
  SessionClosed,
  SessionInfo,
  ShareLink,
  ShareOptions,
  SignedIn,
  SignInPage,
  StoreName,
  SyncDirection,
  SyncOptions,
  SyncPlanView,
  SyncProgress,
  SyncRequest,
  SyncRunRequest,
  SyncRunSummary,
  TaskView,
  TerminalEvent,
  TerminalInfo,
  TextDocument,
  ThemeFile,
  TransferList,
  TransferUpdate,
  UnsentFile,
  UpdateProgress,
  VersionCompareRequest,
  VersionDownload,
  Versioning,
  WindowCorners,
} from "./types";

// Mirrored in src-tauri/src/events.rs.
export const LOG_EVENT = "poros://log";
export const SESSION_CLOSED_EVENT = "poros://session-closed";
export const TRANSFERS_EVENT = "poros://transfers";
export const STORE_CHANGED_EVENT = "poros://store-changed";
export const SYNC_PROGRESS_EVENT = "poros://sync-progress";
export const QUEUE_FINISHED_EVENT = "poros://queue-finished";
export const COMMAND_OUTPUT_EVENT = "poros://command-output";
export const FILE_OPERATION_EVENT = "poros://file-operation";
/** Drives were mounted or unmounted, or an upload of one failed. */
export const MOUNTS_EVENT = "poros://mounts";
/** Folders a mounted drive changed on a server, whose remembered listings are out of date. */
export const DRIVE_CHANGES_EVENT = "poros://drive-changes";
export const EXTERNAL_EDIT_EVENT = "poros://external-edit";
/** Sent by a torn-out window to hand a tab back to the main window. */
export const RETURN_TAB_EVENT = "poros://return-tab";
/** Sent by the window a tab is dragged out of to the window under the pointer. */
export const TAB_DRAG_EVENT = "poros://tab-drag";
/** Mirrored in src-tauri/src/desktop.rs. Tells the drag preview what to show. */
export const DRAG_PREVIEW_EVENT = "poros://drag-preview";
/** Mirrored in src-tauri/src/desktop.rs. Gives the drag preview the picture of the pane. */
export const DRAG_PREVIEW_PICTURE_EVENT = "poros://drag-preview-picture";
/** Mirrored in src-tauri/src/desktop.rs. Says the drag preview shows a drag's tab. */
export const DRAG_PREVIEW_SHOWN_EVENT = "poros://drag-preview-shown";
/** Sent by the drag preview when the mouse button comes up over it. */
export const DRAG_PREVIEW_RELEASED_EVENT = "poros://drag-preview-released";
/** Mirrored in src-tauri/src/flight_overlay.rs. Gives the flight overlay a window's flights. */
export const FLIGHT_OVERLAY_EVENT = "poros://flight-overlay";
/** Sent by a window to the flight overlay as its flights' ends move. */
export const FLIGHT_OVERLAY_FOLLOW_EVENT = "poros://flight-overlay-follow";
/**
 * Mirrored in src-tauri/src/flight_overlay.rs. Tells a window the overlay shows its drawing up
 * to the generation sent with it.
 */
export const FLIGHT_OVERLAY_SHOWN_EVENT = "poros://flight-overlay-shown";
/** Sent to every window by the window the user turns to, with its label. */
export const WINDOW_USED_EVENT = "poros://window-used";
/** Sent between windows whose panes are compared with each other (Compare folders). */
export const FOLDER_COMPARE_EVENT = "poros://folder-compare";
/** Sent between windows to share the folder listings they remember; see lib/listingShare.ts. */
export const LISTING_CACHE_EVENT = "poros://listing-cache";
/** Mirrored in src-tauri/src/drag_out/mod.rs. Says whether files are dragged out of Poros. */
export const DRAG_OUT_EVENT = "poros://drag-out";
/**
 * Mirrored in src-tauri/src/drag_out/mod.rs. Says where the pointer is while files this window
 * dragged out of Poros are back over it.
 */
export const DRAG_OUT_HOVER_EVENT = "poros://drag-out-hover";

/** The label of the window Poros starts with; windows torn out of it get others. */
export const MAIN_WINDOW = "main";
/** The window that previews a tab dragged out onto the desktop. */
export const DRAG_PREVIEW_WINDOW = "drag-preview";
/** The see-through window that flying files cross the desktop in; see state/flightOverlay.ts. */
export const FLIGHT_OVERLAY_WINDOW = "flight-overlay";

export function toAppError(rejection: unknown): AppError {
  if (rejection && typeof rejection === "object" && "kind" in rejection && "message" in rejection) {
    return rejection as AppError;
  }
  const message = rejection instanceof Error ? rejection.message : String(rejection);
  return { kind: "io", message };
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (rejection) {
    throw toAppError(rejection);
  }
}

export const local = {
  home: () => call<string>("local_home"),
  roots: () => call<string[]>("local_roots"),
  list: (path: string) => call<DirListing>("local_list", { path }),
  stat: (paths: string[]) => call<FileEntry[]>("local_stat", { paths }),
  mkdir: (parent: string, name: string) => call<string>("local_mkdir", { parent, name }),
  makeFile: (parent: string, name: string) => call<string>("local_make_file", { parent, name }),
  rename: (path: string, newName: string) => call<string>("local_rename", { path, newName }),
  remove: (paths: string[]) => call<void>("local_delete", { paths }),
};

export const remote = {
  connect: (profile: ConnectProfile, hostKeyApproval?: HostKeyApproval) =>
    call<SessionInfo>("connect", { profile, hostKeyApproval: hostKeyApproval ?? null }),
  reconnect: (sessionId: string, hostKeyApproval?: HostKeyApproval) =>
    call<SessionInfo>("reconnect", { sessionId, hostKeyApproval: hostKeyApproval ?? null }),
  adopt: (sessionId: string) => call<SessionInfo>("adopt_session", { sessionId }),
  disconnect: (sessionId: string) => call<void>("disconnect", { sessionId }),
  /**
   * Checks the sudo password for the session's server. From then on, what the account is refused
   * there is asked again as root.
   */
  sudo: (sessionId: string, password: string) =>
    call<void>("session_sudo", { sessionId, password }),
  /** Stops asking anything as root on the session's server. */
  revokeSudo: (sessionId: string) => call<void>("session_sudo_revoke", { sessionId }),
  list: (sessionId: string, path: string) => call<DirListing>("remote_list", { sessionId, path }),
  mkdir: (sessionId: string, parent: string, name: string) =>
    call<string>("remote_mkdir", { sessionId, parent, name }),
  makeFile: (sessionId: string, parent: string, name: string) =>
    call<string>("remote_make_file", { sessionId, parent, name }),
  rename: (sessionId: string, path: string, newName: string) =>
    call<string>("remote_rename", { sessionId, path, newName }),
  /** `withVersions`: buckets among `paths` to delete with their older versions and deleted files. */
  remove: (sessionId: string, paths: string[], withVersions: readonly string[] = []) =>
    call<void>("remote_delete", { sessionId, paths, withVersions }),
};

/** Cryptomator vaults kept in a folder of a session's server. */
export const vaults = {
  /**
   * Opens the vault in the folder `path`. The vault gets a session of its own, which a vault that
   * is open already answers with.
   */
  unlock: (sessionId: string, path: string, password: string) =>
    call<SessionInfo>("vault_unlock", { sessionId, path, password }),
  /** Makes the new folder `name` in `parent` a vault, and opens it. */
  create: (sessionId: string, parent: string, name: string, password: string) =>
    call<SessionInfo>("vault_create", { sessionId, parent, name, password }),
};

export const fileOperations = {
  /** The names among `names` already taken in `directory`. */
  conflicts: (location: FileLocation, names: string[], directory: string) =>
    call<string[]>("files_conflicts", { location, names, directory }),
  moveOrCopy: (request: MoveCopyRequest) =>
    call<OperationSummary>("files_move_or_copy", { request }),
  /** Deletes on an SFTP server, reporting progress like the other operations. */
  delete: (request: DeleteRequest) => call<DeleteSummary>("files_delete", { request }),
  /** Renames items of one folder in the order given, wherever the folder is. */
  rename: (request: RenameRequest) => call<RenameSummary>("files_rename", { request }),
  cancel: (operationId: string) => call<void>("files_cancel", { operationId }),
  details: (sessionId: string, path: string) =>
    call<FileDetails>("files_details", { sessionId, path }),
  measure: (operationId: string, sessionId: string, paths: string[]) =>
    call<FolderUsage>("files_measure", { operationId, sessionId, paths }),
  setPermissions: (request: PermissionRequest) =>
    call<PermissionSummary>("files_set_permissions", { request }),
  compare: (request: CompareRequest) => call<Comparison>("files_compare", { request }),
  /** Extracts an archive where it is, reporting progress like the other operations. */
  extract: (request: ExtractRequest) => call<ExtractSummary>("files_extract", { request }),
};

export const archives = {
  /** The extracting programs installed on this computer. */
  installed: () => call<InstalledArchiveTool[]>("archive_tools"),
};

export const transfers = {
  enqueue: (request: EnqueueRequest) => call<number>("transfer_enqueue", { request }),
  list: () => call<TransferList>("transfer_list"),
  setPaused: (paused: boolean) => call<void>("transfer_set_paused", { paused }),
  pause: (ids: number[]) => call<void>("transfer_pause", { ids }),
  resume: (ids: number[]) => call<void>("transfer_resume", { ids }),
  remove: (ids: number[]) => call<void>("transfer_remove", { ids }),
  clear: (states: JobState[]) => call<void>("transfer_clear", { states }),
  move: (ids: number[], toTop: boolean) => call<void>("transfer_move", { ids, toTop }),
  resolve: (id: number, action: ExistsAction, applyToAll: boolean) =>
    call<void>("transfer_resolve", { id, action, applyToAll }),
  sessionJobs: (sessionId: string) => call<number>("transfer_session_jobs", { sessionId }),
  pauseSession: (sessionId: string) => call<number>("transfer_pause_session", { sessionId }),
  /** Sets the speed limit schedule aside until its next change, or follows it again. */
  ignoreSchedule: (ignored: boolean) => call<void>("transfer_ignore_schedule", { ignored }),
};

export const sync = {
  compare: (request: SyncRequest) => call<SyncPlanView>("sync_compare", { request }),
  /**
   * Compares what two folders hold below them, each on this computer or any server. Progress
   * comes as `SyncProgress`, with the left side counted as the local one; `cancel` stops it.
   */
  compareFolders: (request: FolderCompareRequest) =>
    call<FolderComparison>("sync_compare_folders", { request }),
  cancel: (requestId: string) => call<void>("sync_cancel", { requestId }),
  /** Forgets a comparison that will not be run. */
  discard: (planId: string) => call<void>("sync_discard", { planId }),
  run: (request: SyncRunRequest) => call<SyncRunSummary>("sync_run", { request }),
  /** Applies each layer of rsync arguments over `options` in turn and checks the result. */
  checkOptions: (options: SyncOptions, layers: string[], direction: SyncDirection) =>
    call<OptionCheck>("sync_check_options", { options, arguments: layers, direction }),
};

/** Searching below a folder; what is found arrives on `onReport` as the search runs. */
export const search = {
  start: (request: SearchRequest, onReport: (report: SearchReport) => void) => {
    const reports = new Channel<SearchReport>();
    reports.onmessage = onReport;
    return call<SearchSummary>("search_start", { request, reports });
  },
  cancel: (searchId: string) => call<void>("search_cancel", { searchId }),
  /** Looks at the folders of results again, after they were renamed, moved or deleted. */
  recheck: (location: FileLocation, paths: string[]) =>
    call<SearchRecheck>("search_recheck", { location, paths }),
};

export const settingsStore = {
  get: () => call<unknown>("settings_get"),
  set: (value: unknown) => call<unknown>("settings_set", { value }),
  /** Keeps the proxy password in the system keychain; an empty one forgets it. */
  setProxyPassword: (password: string) => call<unknown>("proxy_password_set", { password }),
};

export const savedConnections = {
  list: () => call<SavedConnection[]>("connections_list"),
  /**
   * `secret` replaces the stored password or passphrase, and `oauthGrant` the stored cloud
   * account; omitted keeps what is stored.
   */
  save: (connection: SavedConnection, secret?: string | null, oauthGrant?: string | null) =>
    call<SavedConnection>("connections_save", {
      connection,
      secret: secret ?? null,
      oauthGrant: oauthGrant ?? null,
    }),
  remove: (id: string) => call<void>("connections_delete", { id }),
};

export const connectionImport = {
  sources: () => call<ImportSourceInfo[]>("connections_import_sources"),
  /** Reads where the client keeps its sites, or `paths` (files or folders). */
  scan: (source: ImportSource | null, paths: string[] = []) =>
    call<ImportScan>("connections_import_scan", { source, paths }),
  run: (request: ImportRequest) => call<ImportOutcome>("connections_import", { request }),
  /** Forgets a scan that will not be imported, with the passwords it read. */
  discard: (scanId: string) => call<void>("connections_import_discard", { scanId }),
};

export const cloud = {
  providers: () => call<CloudProviderStatus[]>("cloud_providers"),
  /**
   * Opens the provider's sign-in page in the browser; resolves once the account is back. The
   * tab then shows `page`.
   */
  signIn: (requestId: string, provider: CloudProvider, page: SignInPage) =>
    call<SignedIn>("cloud_sign_in", { requestId, provider, page }),
  cancelSignIn: (requestId: string) => call<void>("cloud_cancel_sign_in", { requestId }),
};

export const themeFiles = {
  list: () => call<ThemeFile[]>("themes_list"),
  /** Without an id, the backend picks one from the theme's name. Returns the id. */
  save: (id: string | null, theme: unknown) => call<string>("theme_save", { id, theme }),
  remove: (id: string) => call<void>("theme_delete", { id }),
  importFile: (path: string) => call<string>("theme_import", { path }),
  openFolder: () => call<void>("themes_open_folder"),
};

/** Commands run through the server's shell, with their output sent as events. */
export const serverCommands = {
  run: (request: CommandRequest) => call<CommandResult>("remote_command_run", { request }),
  stop: (runId: string) => call<void>("remote_command_stop", { runId }),
};

export const system = {
  powerAction: (action: PowerAction) => call<void>("power_action", { action }),
  /** Runs a command through this computer's shell, with `environment` added. */
  runCommand: (command: string, environment: Record<string, string>) =>
    call<void>("local_command_run", { command, environment }),
  exit: () => call<void>("app_exit"),
};

/** Servers and unlocked vaults shown as drives on this computer. */
export const mounts = {
  support: () => call<MountSupport>("mount_support"),
  /** A free folder under ~/Poros named after `name`. */
  defaultPoint: (name: string) => call<string>("mount_default_point", { name }),
  start: (request: MountRequest) => call<DriveView>("mount_start", { request }),
  list: () => call<DriveView[]>("mount_list"),
  /** Refused while files are open or uploads pending, unless `force`. */
  unmount: (driveId: string, force: boolean) => call<void>("mount_unmount", { driveId, force }),
  /** Opens the drive in the file manager. */
  open: (driveId: string) => call<void>("mount_open", { driveId }),
  /** Sends again the uploads of a drive that failed. */
  retry: (driveId: string) => call<void>("mount_retry", { driveId }),
  /** Files kept from drives that are gone, newest first. */
  unsent: () => call<UnsentFile[]>("mount_unsent"),
  saveUnsent: (path: string, destination: string) =>
    call<void>("mount_unsent_save", { path, destination }),
  discardUnsent: (path: string) => call<void>("mount_unsent_discard", { path }),
};

export const schedules = {
  list: () => call<TaskView[]>("schedules_list"),
  save: (task: ScheduledTask) => call<TaskView>("schedule_save", { task }),
  remove: (id: string) => call<void>("schedule_delete", { id }),
  runNow: (id: string) => call<void>("schedule_run_now", { id }),
};

export const fonts = {
  list: () => call<FontFamily[]>("fonts_list"),
};

/** A file to show the system's icon for; mirrors `IconRequest` in system_icons.rs. */
export interface SystemIconRequest {
  name: string;
  folder: boolean;
  link: boolean;
}

export const systemIcons = {
  /** Each icon as a PNG data URL, `size` pixels square, or null where the system has none. */
  get: (requests: SystemIconRequest[], size: number) =>
    call<(string | null)[]>("system_icons", { requests, size }),
};

export const editor = {
  open: (location: DocumentLocation) => call<DocumentInfo>("editor_open", { location }),
  /** Reads the file; this window becomes the document's owner. */
  load: (documentId: string) => call<TextDocument>("editor_load", { documentId }),
  /** Takes over a document another window opened, without reading it again. */
  adopt: (documentId: string) => call<void>("editor_adopt", { documentId }),
  save: (request: SaveRequest) => call<SaveOutcome>("editor_save", { request }),
  close: (documentId: string) => call<void>("editor_close", { documentId }),
};

/** The history versioned S3 buckets and Backblaze B2 keep of each file. */
export const versions = {
  status: (sessionId: string, path: string) =>
    call<Versioning>("versions_status", { sessionId, path }),
  list: (sessionId: string, path: string) =>
    call<ObjectVersion[]>("versions_list", { sessionId, path }),
  listWithDeleted: (sessionId: string, path: string) =>
    call<ListingWithDeleted>("versions_list_deleted", { sessionId, path }),
  /** Copies the version over the file, which keeps what it replaces in the history. */
  restore: (sessionId: string, path: string, versionId: string) =>
    call<void>("versions_restore", { sessionId, path, versionId }),
  /** Removes one version or delete marker for good. */
  remove: (sessionId: string, path: string, versionId: string) =>
    call<void>("versions_delete", { sessionId, path, versionId }),
  /** Queues the download of one version. */
  download: (request: VersionDownload) => call<void>("versions_download", { request }),
  compare: (request: VersionCompareRequest) => call<Comparison>("versions_compare", { request }),
  /** Opens one version in the editor, to read only. */
  open: (sessionId: string, path: string, versionId: string) =>
    call<DocumentInfo>("versions_open", { sessionId, path, versionId }),
  /** Restores or removes deleted files and folders, reporting progress as file operations do. */
  deleted: (request: DeletedRequest) => call<DeletedSummary>("versions_deleted", { request }),
};

/** Files opened in the user's own programs: server files through a working copy. */
export const external = {
  /** Downloads a server file to a working copy and opens it; saves are uploaded. */
  open: (request: ExternalOpenRequest) =>
    call<ExternalOpenOutcome>("external_edit_open", { request }),
  /** Opens a file on this computer where it is. */
  openLocal: (path: string, openWith: OpenWith) =>
    call<ExternalOpenOutcome>("external_open_local", { path, with: openWith }),
  list: () => call<ExternalEdit[]>("external_edit_list"),
  upload: (id: string) => call<void>("external_edit_upload", { id }),
  resolve: (id: string, resolution: ExternalResolution) =>
    call<void>("external_edit_resolve", { id, resolution }),
  /** Opens the working copy again, with `openWith` or what it was opened with before. */
  reopen: (id: string, openWith: OpenWith | null) =>
    call<void>("external_edit_reopen", { id, with: openWith }),
  reveal: (id: string) => call<void>("external_edit_reveal", { id }),
  /** Stops following the file and deletes its working copy. */
  stop: (id: string) => call<void>("external_edit_stop", { id }),
  /** The edits holding something the server does not. */
  unsaved: () => call<ExternalEdit[]>("external_edit_unsaved"),
  /** Uploads what the edits hold and waits; returns the ones that still could not be. */
  flush: (ids: string[]) => call<ExternalEdit[]>("external_edit_flush", { ids }),
  leftovers: () => call<ExternalLeftover[]>("external_edit_leftovers"),
  recover: (id: string, sessionId: string) =>
    call<ExternalEdit>("external_edit_recover", { id, sessionId }),
  revealLeftover: (id: string) => call<void>("external_edit_reveal_leftover", { id }),
  discardLeftover: (id: string) => call<void>("external_edit_discard_leftover", { id }),
};

export const filePreview = {
  /** Part of a file, as raw bytes, with the file's size and time as they are now. */
  read: async (request: PreviewReadRequest): Promise<PreviewRead> => {
    const reply = await call<ArrayBuffer>("file_preview_read", { request });
    try {
      return parsePreviewFrame(reply);
    } catch (rejection) {
      throw toAppError(rejection);
    }
  },
  /** Stops a read by the name its request gave it, also one that has not started yet. */
  cancel: (requestId: string) => call<void>("file_preview_cancel", { requestId }),
  /** A server's folder, unless transfers are using the connection it would be listed over. */
  list: (sessionId: string, path: string) =>
    call<DirListing>("file_preview_list", { sessionId, path }),
};

function outputChannel(onEvent: (event: TerminalEvent) => void): Channel<TerminalEvent> {
  const channel = new Channel<TerminalEvent>();
  channel.onmessage = onEvent;
  return channel;
}

export const terminal = {
  open: (
    sessionId: string,
    columns: number,
    rows: number,
    onEvent: (event: TerminalEvent) => void,
  ) =>
    call<TerminalInfo>("terminal_open", {
      sessionId,
      columns,
      rows,
      output: outputChannel(onEvent),
    }),
  /** Shows the terminal's output here from now on, starting with what it showed before. */
  attach: (terminalId: string, onEvent: (event: TerminalEvent) => void) =>
    call<void>("terminal_attach", { terminalId, output: outputChannel(onEvent) }),
  write: (terminalId: string, data: string) => call<void>("terminal_write", { terminalId, data }),
  resize: (terminalId: string, columns: number, rows: number) =>
    call<void>("terminal_resize", { terminalId, columns, rows }),
  restart: (terminalId: string) => call<void>("terminal_restart", { terminalId }),
  close: (terminalId: string) => call<void>("terminal_close", { terminalId }),
};

export const files = {
  saveText: (path: string, contents: string) => call<void>("save_text_file", { path, contents }),
};

export const clipboard = {
  /** Copies text with no click or key press behind it, which the web view's clipboard refuses. */
  writeText: (text: string) => call<void>("clipboard_write_text", { text }),
};

export const share = {
  /** The links `path` has now, on the services that keep them. */
  links: (sessionId: string, path: string) => call<ShareLink[]>("share_links", { sessionId, path }),
  create: (sessionId: string, path: string, options: ShareOptions) =>
    call<ShareLink>("share_create", { sessionId, path, options }),
  /** Stops the link working for everyone. */
  remove: (sessionId: string, path: string, linkId: string) =>
    call<void>("share_remove", { sessionId, path, linkId }),
  /** Opens a link in the system's browser; only web addresses are taken. */
  openInBrowser: (url: string) => call<void>("share_open", { url }),
};

export const windows = {
  /**
   * Opens a window showing `layout`, `width` by `height` logical pixels, its top left corner at
   * `corner` in physical pixels or else centered; returns its label.
   */
  open: (layout: unknown, width: number, height: number, corner?: { x: number; y: number }) =>
    call<string>("window_open", {
      layout,
      width,
      height,
      x: corner?.x ?? null,
      y: corner?.y ?? null,
    }),
  initialLayout: () => call<unknown>("window_initial_layout"),
  /** Keeps this window's tabs for the next start; null forgets them. */
  saveWorkspace: (layout: unknown) => call<void>("workspace_save", { layout }),
  /**
   * The main window's tabs from the last time Poros ran; the other windows open again on their
   * own.
   */
  restoreWorkspace: () => call<unknown>("workspace_restore"),
  clearWorkspace: () => call<void>("workspace_clear"),
  setCorners: (corners: WindowCorners) => call<void>("window_set_corners", { corners }),
};

/**
 * Hands files dragged to the window's edge to the system's drag and drop. Answers once they are
 * dropped somewhere or the drag is cancelled.
 */
export const dragOut = (request: DragOutRequest) => call<DragOutOutcome>("drag_out", { request });

export const dragPreview = {
  /** Moves the preview of a tab dragged onto the desktop, opening it if needed. */
  place: (placement: PreviewPlacement) => call<void>("drag_preview_place", { placement }),
  /** Whether the system lets the preview follow the pointer, and see through it. */
  available: () => call<PreviewSupport>("drag_preview_available"),
  /** Opens the preview hidden, so it shows at once when first placed. */
  prepare: () => call<void>("drag_preview_prepare"),
  /** Gives the preview the picture of the dragged pane to draw. */
  picture: (picture: PanePicture) => call<void>("drag_preview_picture", { picture }),
  hide: () => call<void>("drag_preview_hide"),
  /**
   * Called by a new window once it has drawn: if a tab dropped on the desktop opened in it, the
   * preview that stood in its place leaves.
   */
  takenOver: () => call<void>("drag_preview_taken_over"),
  /** Called by the preview once it listens; returns what to show, if anything. */
  ready: () =>
    call<{ content: PreviewContent | null; picture: PanePicture | null }>("drag_preview_ready"),
  /** Shows the preview once it has drawn its content. */
  reveal: () => call<void>("drag_preview_reveal"),
};

/**
 * The see-through window above every other that flights a window hands over cross the desktop
 * in, while a pane is dragged out past that window's edge.
 */
export const flightOverlay = {
  /** Whether the system can show it: windows must be see-through and placeable. */
  available: () => call<boolean>("flight_overlay_available"),
  /** Opens it hidden, so its page has loaded by the time flights are handed over. */
  prepare: () => call<void>("flight_overlay_prepare"),
  /**
   * Hands over the calling window's flights, to be drawn over `region`; null takes them back.
   * It hides once no window has flights in it.
   */
  update: (drawing: OverlayDrawing | null, region: ScreenRegion | null) =>
    call<void>("flight_overlay_update", { drawing, region }),
  /** Called by the overlay once it listens; returns what to draw, if anything. */
  ready: () => call<OverlayStart>("flight_overlay_ready"),
  /** Shows the overlay once it has drawn, and tells each window up to which drawing it has. */
  reveal: (drawn: Record<string, number>) => call<void>("flight_overlay_reveal", { drawn }),
};

export const updates = {
  /**
   * Downloads the update `check()` found and verifies its signature. It then installs, or on
   * Windows waits to install as Poros restarts or quits.
   */
  download: (updateId: number, onProgress: (progress: UpdateProgress) => void) => {
    const progress = new Channel<UpdateProgress>();
    progress.onmessage = onProgress;
    return call<void>("update_download", { updateId, progress });
  },
  /** Starts the new version; on Windows the installer closes Poros and starts it once done. */
  restart: () => call<void>("update_restart"),
  /** The releases this install can switch to, newest first, older ones included. */
  versions: () => call<string[]>("update_versions"),
  /** One release from that list, to download and install like an update. */
  findRelease: async (version: string) =>
    new Update(await call<UpdateMetadata>("update_find_release", { version })),
};

type UpdateMetadata = ConstructorParameters<typeof Update>[0];

export const application = {
  /**
   * What the backend logged before the main window listened, such as a settings file it could
   * not read. Taken once; later lines arrive as log events.
   */
  startupLog: () => call<LogRecord[]>("log_startup"),
};

function subscribe<T>(event: string, handler: (payload: T) => void): Promise<UnlistenFn> {
  return listen<T>(event, (received) => handler(received.payload));
}

export const onLog = (handler: (record: LogRecord) => void) => subscribe(LOG_EVENT, handler);
/** The drag preview has come up showing the tab of the drag `drag`. */
export const onDragPreviewShown = (handler: (drag: number) => void) =>
  subscribe(DRAG_PREVIEW_SHOWN_EVENT, handler);
/** The mouse button came up over the drag preview, out of sight of the window dragging. */
export const onDragPreviewReleased = (handler: () => void) =>
  subscribe(DRAG_PREVIEW_RELEASED_EVENT, handler);
/** The flight overlay shows this window's flights, up to the drawing `generation`. */
export const onFlightOverlayShown = (handler: (generation: number) => void) =>
  getCurrentWindow().listen<number>(FLIGHT_OVERLAY_SHOWN_EVENT, (event) => handler(event.payload));
export const onDragOut = (handler: (state: { active: boolean }) => void) =>
  subscribe(DRAG_OUT_EVENT, handler);
export const onDragOutHover = (handler: (hover: DragOutHover) => void) =>
  subscribe(DRAG_OUT_HOVER_EVENT, handler);
export const onSessionClosed = (handler: (closed: SessionClosed) => void) =>
  subscribe(SESSION_CLOSED_EVENT, handler);
export const onTransfers = (handler: (update: TransferUpdate) => void) =>
  subscribe(TRANSFERS_EVENT, handler);
export const onStoreChanged = (handler: (store: StoreName) => void) =>
  subscribe(STORE_CHANGED_EVENT, handler);
export const onSyncProgress = (handler: (progress: SyncProgress) => void) =>
  subscribe(SYNC_PROGRESS_EVENT, handler);
export const onQueueFinished = (handler: (finished: QueueFinished) => void) =>
  subscribe(QUEUE_FINISHED_EVENT, handler);
export const onCommandOutput = (handler: (chunk: OutputChunk) => void) =>
  subscribe(COMMAND_OUTPUT_EVENT, handler);
export const onFileOperation = (handler: (progress: OperationProgress) => void) =>
  subscribe(FILE_OPERATION_EVENT, handler);
export const onMounts = (handler: () => void) => subscribe<null>(MOUNTS_EVENT, handler);
export const onDriveChanges = (handler: (changes: DriveChanges) => void) =>
  subscribe(DRIVE_CHANGES_EVENT, handler);
export const onExternalEdits = (handler: (update: ExternalEditsUpdate) => void) =>
  subscribe(EXTERNAL_EDIT_EVENT, handler);
