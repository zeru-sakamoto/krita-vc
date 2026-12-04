pub mod branch;
pub mod check;
pub mod commands;
pub mod commit;
pub mod cpu;
pub mod delta;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod discord;
pub mod diskspace;
pub mod error;
pub mod gc;
pub mod kra;
pub mod merge;
pub mod ops_log;
pub mod palette;
pub mod raster;
pub mod repo;
pub mod scan;
pub mod stage;
pub mod stash;
pub mod tiles;
pub mod timings;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Cached diff rasters are served straight from `.kvc/cache/` over this scheme — no base64,
    // no multi-MB IPC strings, browser-cacheable (see raster::raster_url / commands::serve_raster).
    raster::enable_img_protocol();
    let builder = tauri::Builder::default();
    // Must be the first plugin registered. A second launch exits immediately and this callback
    // runs in the already-running instance, which brings its window forward instead.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        use tauri::Manager;
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.unminimize();
            let _ = win.show();
            let _ = win.set_focus();
        }
    }));
    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol("kvcimg", |_ctx, request, responder| {
            let uri = request.uri().clone();
            // File reads happen off the webview thread; each response is one cached PNG.
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(commands::serve_raster(&uri));
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::init_repository,
            commands::is_repository,
            commands::open_repository,
            commands::delete_repository,
            commands::export_repositories_zip,
            commands::read_backup_manifest,
            commands::plan_restore,
            commands::compare_restore_versions,
            commands::import_repository_zip,
            commands::scan_repository,
            commands::commit_snapshot,
            commands::list_commits,
            commands::read_timings,
            commands::record_timings,
            commands::list_branches,
            commands::create_branch,
            commands::switch_branch,
            commands::merge_branch,
            commands::delete_branch,
            commands::layer_diff,
            commands::restore_file,
            commands::rollback_to_commit,
            commands::undo_last_commit,
            commands::discard_changes,
            commands::list_stashes,
            commands::create_stash,
            commands::pop_stash,
            commands::drop_stash,
            commands::drop_all_stashes,
            commands::commit_diff,
            commands::commit_layers,
            commands::working_diff,
            commands::working_layers,
            commands::cleanup_repository,
            commands::check_repository,
            commands::get_repo_config,
            commands::set_repo_config,
            commands::repo_storage_stats,
            commands::set_cpu_budget,
            commands::set_discord_presence,
            commands::get_store_root,
            commands::set_store_root,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
