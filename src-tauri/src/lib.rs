pub mod automation;
pub mod checksum;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "gui")]
pub mod clipboard;
pub mod cloud;
#[cfg(feature = "gui")]
pub mod commands;
pub mod connections;
pub mod cryptomator;
#[cfg(feature = "gui")]
pub mod desktop;
#[cfg(feature = "gui")]
pub mod drag_out;
pub mod editor;
pub mod error;
pub mod events;
#[cfg(feature = "gui")]
pub mod external_editor;
pub mod file_ops;
pub mod file_preview;
#[cfg(feature = "gui")]
pub mod flight_overlay;
#[cfg(feature = "gui")]
pub mod fonts;
pub mod format;
pub mod ftp;
pub mod import;
pub mod local;
pub mod model;
pub mod mount;
pub mod protocol;
pub mod remote_path;
pub mod route;
pub mod rsync;
pub mod runtime;
pub mod search;
pub mod session;
pub mod settings;
pub mod sftp;
pub mod share;
pub mod ssh;
pub mod stall;
pub mod storage;
pub mod sync;
#[cfg(feature = "gui")]
pub mod system_icons;
pub mod terminal;
pub mod text;
pub mod themes;
pub mod timestamp;
pub mod tls;
pub mod transfer;
#[cfg(feature = "gui")]
pub mod update;
pub mod versions;
#[cfg(feature = "gui")]
pub mod workspace;

#[cfg(feature = "gui")]
use {
    std::sync::Arc,
    std::time::Duration,
    tauri::webview::PageLoadEvent,
    tauri::{DragDropEvent, Manager, RunEvent, WindowEvent},
};

#[cfg(feature = "gui")]
use {
    automation::remote_command::CommandRunner,
    automation::scheduler::Scheduler,
    clipboard::SystemClipboard,
    cloud::OAuthVault,
    connections::{ConnectionStore, Keychain, SecretScope},
    desktop::{DragPreview, DRAG_PREVIEW_WINDOW},
    drag_out::DragOut,
    editor::EditorManager,
    events::Events,
    external_editor::ExternalEditManager,
    file_ops::FileOperations,
    file_preview::FilePreviews,
    flight_overlay::{FlightOverlay, FLIGHT_OVERLAY_WINDOW},
    mount::manager::{MountManager, SPOOL_FOLDER},
    search::SearchManager,
    session::SessionManager,
    settings::SettingsStore,
    sync::SyncManager,
    terminal::TerminalManager,
    themes::ThemeStore,
    transfer::TransferManager,
    update::PendingUpdate,
    workspace::{FrameChange, FrameUpdate, PendingWindows, WorkspaceStore, MAIN_WINDOW},
};

/// Windows open hidden and their page shows them once its first frame is ready, so they never
/// flash white. A page that fails before then still gets its window shown after this long.
#[cfg(feature = "gui")]
const REVEAL_FALLBACK: Duration = Duration::from_secs(2);
/// A tab moving to another window is taken over there after its old window may have closed, so
/// editor files and terminals a closed window owned are kept this long before they go.
#[cfg(feature = "gui")]
const ADOPTION_GRACE: Duration = Duration::from_secs(5);

#[cfg(feature = "gui")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        // First, so a second copy of Poros hands over to the running one and exits before it
        // sets anything up, such as scheduled tasks that would then run twice.
        .plugin(tauri_plugin_single_instance::init(
            |app, _arguments, _directory| {
                if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            },
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let config_dir = app.path().app_config_dir()?;
            std::fs::create_dir_all(&config_dir)?;
            let events = Events::new(app.handle().clone());
            let settings = SettingsStore::load(config_dir.join("settings.json"), &events);
            let sessions = Arc::new(SessionManager::new(
                config_dir.join("known_hosts"),
                events.clone(),
            ));
            let connections = Arc::new(ConnectionStore::new(
                config_dir.join("connections.json"),
                Box::new(Keychain),
            ));
            let store = connections.clone();
            sessions.set_secret_sink(Arc::new(
                move |id: &str, scope: &SecretScope, secret: &str| {
                    let (store, id, scope, secret) = (
                        store.clone(),
                        id.to_string(),
                        scope.clone(),
                        secret.to_string(),
                    );
                    tauri::async_runtime::spawn_blocking(move || {
                        if let Err(error) = store.update_secret(&id, &scope, &secret) {
                            log::warn!("Could not keep the renewed sign-in: {}", error.message);
                        }
                    });
                },
            ));
            let store = connections.clone();
            sessions.set_secret_source(Arc::new(move |id: &str, scope: &SecretScope| {
                store.secret_for(id, scope).ok().flatten()
            }));
            let transfers =
                TransferManager::new(sessions.clone(), events.clone(), settings.get().transfers);
            let (handle, store) = (app.handle().clone(), connections.clone());
            transfers.resolve_routes_with(Arc::new(move |profile| {
                let settings = handle.state::<SettingsStore>().get().connection;
                route::resolve(profile, &settings, &store)
            }));
            let drag_out = DragOut::new(app.path().app_cache_dir()?.join("drag-out"));
            transfers.keep_out_of_saved_queue(drag_out.staging_root().to_path_buf());
            transfers.keep_queue_in(config_dir.join("transfers.json"));
            app.manage(ExternalEditManager::new(
                app.path().app_cache_dir()?.join("editing"),
                transfers.files(),
                events.clone(),
                settings.get().editing,
            ));
            app.manage(transfers);
            app.manage(drag_out);
            app.manage(SyncManager::new(sessions.clone(), events.clone()));
            app.manage(EditorManager::new(sessions.clone(), events.clone()));
            app.manage(TerminalManager::new(sessions.clone(), events.clone()));
            app.manage(CommandRunner::new(sessions.clone(), events.clone()));
            app.manage(FileOperations::new(sessions.clone(), events.clone()));
            app.manage(FilePreviews::new(sessions.clone()));
            app.manage(SearchManager::new(sessions.clone()));
            let handle = app.handle().clone();
            let mounts = MountManager::new(
                sessions.clone(),
                events.clone(),
                app.path().app_cache_dir()?.join(SPOOL_FOLDER),
                Arc::new(move || {
                    let transfers = handle.state::<SettingsStore>().get().transfers;
                    (transfers.verify_checksums, transfers.read_back)
                }),
            );
            mounts.tidy_up_in_background();
            app.manage(mounts);
            app.manage(sessions);
            app.manage(settings);
            app.manage(connections);
            app.manage(Arc::new(import::ImportScans::default()));
            app.manage(OAuthVault::default());
            app.manage(SystemClipboard::default());
            let handle = app.handle().clone();
            app.state::<Arc<SessionManager>>().set_grant_sink(Arc::new(
                move |grant_id: &str, refresh_token: &str| {
                    handle
                        .state::<OAuthVault>()
                        .replace(grant_id, refresh_token);
                },
            ));
            let saved_workspace = WorkspaceStore::load(config_dir.join("workspace.json"), &events);
            // Before the page shows the window, so it appears where it was.
            if let (Some(window), Some(frame)) = (
                app.get_webview_window(MAIN_WINDOW),
                saved_workspace.frame(MAIN_WINDOW),
            ) {
                if let Err(error) = workspace::place(app.handle(), &window, &frame) {
                    log::warn!("Could not put the window back where it was: {error}");
                }
            }
            app.manage(saved_workspace);
            app.manage(ThemeStore::new(config_dir.join("themes")));
            app.manage(PendingWindows::default());
            app.manage(PendingUpdate::default());
            app.manage(DragPreview::new(desktop::can_see_through_windows()));
            app.manage(FlightOverlay::new());
            // Last, since tasks take everything above from the app's state.
            let scheduler = Scheduler::load(config_dir.join("schedules.json"), events.clone());
            app.manage(events);
            scheduler.start(app.handle().clone());
            app.manage(scheduler);
            Ok(())
        })
        .on_page_load(|webview, payload| {
            if payload.event() != PageLoadEvent::Finished {
                return;
            }
            let window = webview.window();
            // The drag preview shows itself only while a tab is dragged over the desktop, and the
            // flight overlay only while files fly over it.
            if window.label() == DRAG_PREVIEW_WINDOW || window.label() == FLIGHT_OVERLAY_WINDOW {
                return;
            }
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(REVEAL_FALLBACK).await;
                if !window.is_visible().unwrap_or(true) {
                    let _ = window.show();
                }
            });
        })
        .on_window_event(|window, event| {
            if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                window.state::<DragOut>().dropped_on_poros(paths);
            }
            if window.label() == DRAG_PREVIEW_WINDOW || window.label() == FLIGHT_OVERLAY_WINDOW {
                return;
            }
            let workspace = window.state::<WorkspaceStore>();
            match event {
                WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                    let change = match event {
                        WindowEvent::Moved(corner) => FrameChange::Moved {
                            x: corner.x,
                            y: corner.y,
                        },
                        WindowEvent::Resized(size) => {
                            let scale = window.scale_factor().unwrap_or(1.0);
                            let size = size.to_logical::<f64>(scale);
                            FrameChange::Resized {
                                width: size.width,
                                height: size.height,
                            }
                        }
                        _ => return,
                    };
                    let webview = window.app_handle().get_webview_window(window.label());
                    if let Some(update) = webview.as_ref().and_then(FrameUpdate::of) {
                        workspace.note(window.label(), change, update);
                    }
                    return;
                }
                // Every window is still open, so which are maximized goes to disk with the rest.
                WindowEvent::CloseRequested { .. } if window.label() == MAIN_WINDOW => {
                    let updates = window
                        .app_handle()
                        .webview_windows()
                        .into_iter()
                        .filter(|(label, _)| {
                            label != DRAG_PREVIEW_WINDOW && label != FLIGHT_OVERLAY_WINDOW
                        })
                        .filter_map(|(label, webview)| {
                            FrameUpdate::of(&webview).map(|update| (label, update))
                        })
                        .collect();
                    if let Err(error) = workspace.keep(updates) {
                        log::warn!("Could not keep where the windows are: {}", error.message);
                    }
                    return;
                }
                WindowEvent::Destroyed => {}
                _ => return,
            }
            // Closing is confirmed by the page first, which may have unsaved files to ask about.
            if window.label() == MAIN_WINDOW {
                workspace.exiting();
                window.app_handle().exit(0);
                return;
            }
            workspace.forget(window.label());
            let app = window.app_handle().clone();
            let label = window.label().to_string();
            tauri::async_runtime::spawn(async move {
                let sessions = app.state::<Arc<SessionManager>>();
                let closed = sessions.disconnect_owned_by(&label).await;
                let mounts = app.state::<Arc<MountManager>>();
                for session_id in closed {
                    mounts.end_for_session(&session_id).await;
                }
                tokio::time::sleep(ADOPTION_GRACE).await;
                app.state::<EditorManager>().close_owned_by(&label).await;
                app.state::<TerminalManager>().close_owned_by(&label).await;
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::local_home,
            commands::local_roots,
            commands::local_list,
            commands::local_stat,
            commands::local_mkdir,
            commands::local_make_file,
            commands::local_rename,
            commands::local_delete,
            commands::connect,
            commands::reconnect,
            commands::adopt_session,
            commands::disconnect,
            commands::session_sudo,
            commands::session_sudo_revoke,
            commands::vault_unlock,
            commands::vault_create,
            commands::remote_list,
            commands::remote_mkdir,
            commands::remote_make_file,
            commands::remote_rename,
            commands::remote_delete,
            commands::files_conflicts,
            commands::files_move_or_copy,
            commands::files_delete,
            commands::files_rename,
            commands::files_cancel,
            commands::files_details,
            commands::files_measure,
            commands::files_set_permissions,
            commands::files_compare,
            commands::files_extract,
            commands::archive_tools,
            commands::versions_status,
            commands::versions_list,
            commands::versions_list_deleted,
            commands::versions_restore,
            commands::versions_delete,
            commands::versions_download,
            commands::versions_compare,
            commands::versions_open,
            commands::versions_deleted,
            commands::transfer_enqueue,
            commands::transfer_list,
            commands::transfer_set_paused,
            commands::transfer_pause,
            commands::transfer_resume,
            commands::transfer_remove,
            commands::transfer_clear,
            commands::transfer_move,
            commands::transfer_resolve,
            commands::transfer_session_jobs,
            commands::transfer_pause_session,
            commands::transfer_ignore_schedule,
            commands::sync_compare,
            commands::sync_compare_folders,
            commands::sync_check_options,
            commands::sync_cancel,
            commands::sync_discard,
            commands::sync_run,
            commands::settings_get,
            commands::settings_set,
            commands::proxy_password_set,
            commands::connections_list,
            commands::connections_save,
            commands::connections_delete,
            commands::connections_import_sources,
            commands::connections_import_scan,
            commands::connections_import,
            commands::connections_import_discard,
            commands::cloud_providers,
            commands::cloud_sign_in,
            commands::cloud_cancel_sign_in,
            commands::themes_list,
            commands::theme_save,
            commands::theme_delete,
            commands::theme_import,
            commands::themes_open_folder,
            commands::fonts_list,
            commands::system_icons,
            commands::editor_open,
            commands::editor_load,
            commands::editor_adopt,
            commands::editor_save,
            commands::editor_close,
            commands::external_edit_open,
            commands::external_open_local,
            commands::external_edit_list,
            commands::external_edit_upload,
            commands::external_edit_resolve,
            commands::external_edit_reopen,
            commands::external_edit_reveal,
            commands::external_edit_stop,
            commands::external_edit_unsaved,
            commands::external_edit_flush,
            commands::external_edit_leftovers,
            commands::external_edit_recover,
            commands::external_edit_reveal_leftover,
            commands::external_edit_discard_leftover,
            commands::file_preview_read,
            commands::file_preview_list,
            commands::file_preview_cancel,
            commands::search_start,
            commands::search_cancel,
            commands::search_recheck,
            commands::terminal_open,
            commands::terminal_attach,
            commands::terminal_write,
            commands::terminal_resize,
            commands::terminal_restart,
            commands::terminal_close,
            commands::clipboard_write_text,
            commands::share_links,
            commands::share_create,
            commands::share_remove,
            commands::share_open,
            commands::save_text_file,
            commands::remote_command_run,
            commands::remote_command_stop,
            commands::power_action,
            commands::local_command_run,
            commands::app_exit,
            commands::schedules_list,
            commands::schedule_save,
            commands::schedule_delete,
            commands::schedule_run_now,
            commands::window_open,
            commands::window_initial_layout,
            commands::window_set_corners,
            commands::workspace_save,
            commands::workspace_restore,
            commands::workspace_clear,
            commands::drag_preview_place,
            commands::drag_preview_available,
            commands::drag_preview_prepare,
            commands::drag_preview_picture,
            commands::drag_preview_hide,
            commands::drag_preview_taken_over,
            commands::drag_preview_ready,
            commands::drag_preview_reveal,
            commands::flight_overlay_available,
            commands::flight_overlay_prepare,
            commands::flight_overlay_update,
            commands::flight_overlay_ready,
            commands::flight_overlay_reveal,
            commands::drag_out,
            commands::update_download,
            commands::update_versions,
            commands::update_find_release,
            commands::update_restart,
            commands::log_startup,
            commands::mount_support,
            commands::mount_default_point,
            commands::mount_start,
            commands::mount_list,
            commands::mount_unmount,
            commands::mount_open,
            commands::mount_retry,
            commands::mount_unsent,
            commands::mount_unsent_save,
            commands::mount_unsent_discard,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Poros");

    app.run(|handle, event| match event {
        // Windows ending Poros as it shuts down skips this and goes straight to the exit, where
        // an installer started then would race the shutdown.
        RunEvent::ExitRequested { code, .. } if code != Some(tauri::RESTART_EXIT_CODE) => {
            handle.state::<PendingUpdate>().note_quit();
        }
        RunEvent::Exit => {
            shut_down(handle);
            handle.state::<PendingUpdate>().install_on_exit();
        }
        _ => {}
    });
}

/// What Poros does on its way out, however it goes: the queue is saved, files open in other
/// programs are kept for the next run or removed, and terminals and connections are closed.
/// Running it again finds nothing left to do.
#[cfg(feature = "gui")]
pub(crate) fn shut_down(handle: &tauri::AppHandle) {
    handle.state::<TransferManager>().save_queue();
    handle.state::<ExternalEditManager>().shutdown();
    let sessions = handle.state::<Arc<SessionManager>>();
    let terminals = handle.state::<TerminalManager>();
    let mounts = handle.state::<Arc<MountManager>>();
    tauri::async_runtime::block_on(async {
        // First, so what programs wrote to a drive is kept before its session goes.
        mounts.unmount_all().await;
        terminals.close_all().await;
        sessions.disconnect_all().await;
    });
}
