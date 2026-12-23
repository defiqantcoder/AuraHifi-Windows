pub mod addons;
pub mod audio;
pub mod commands;
pub mod library;
pub mod models;
pub mod spatial;
pub mod state;

use tauri::Manager;

use audio::{device_monitor, mpris};
use state::AppState;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_keyring_store::init())
        .manage(AppState::new())
        .setup(|app| {
            let app_state = app.state::<AppState>().inner().clone();

            // Initialize local art cache directory in Tauri app cache directory
            if let Ok(cache_dir) = app.path().app_cache_dir() {
                let art_dir = cache_dir.join("art");
                let _ = std::fs::create_dir_all(&art_dir);
                *app_state.art_cache_dir.lock().unwrap() = Some(art_dir);
            }

            // Initialize local SQLite library database in Tauri app data directory
            if let Ok(data_dir) = app.path().app_data_dir() {
                let db_path = data_dir.join("library.db");
                if let Ok(db) = crate::library::LibraryDb::open_or_create(&db_path) {
                    let folders = db.list_library_folders().unwrap_or_default();
                    let tracks = db.list_tracks().unwrap_or_default();
                    let session_raw = db.get_app_state("playback_session").ok().flatten();
                    let inner = app_state.inner.clone();
                    let watched_folders = folders.clone();
                    tauri::async_runtime::spawn(async move {
                        let mut guard = inner.write().await;
                        guard.library_folders = folders;
                        guard.tracks = tracks;
                        if let Some(raw) = session_raw {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                                if let Some(tid) =
                                    val.get("currentTrackId").and_then(|v| v.as_str())
                                {
                                    if guard.tracks.iter().any(|t| t.id == tid) {
                                        guard.playback.current_track_id = tid.to_string();
                                        if let Some(trk) = guard.tracks.iter().find(|t| t.id == tid)
                                        {
                                            guard.playback.duration_ms = trk.duration_ms;
                                        }
                                    }
                                }
                                if let Some(q) = val.get("queueTrackIds").and_then(|v| v.as_array())
                                {
                                    let ids: Vec<String> = q
                                        .iter()
                                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                        .filter(|id| guard.tracks.iter().any(|t| &t.id == id))
                                        .collect();
                                    if !ids.is_empty() {
                                        guard.playback.queue_track_ids = ids;
                                    }
                                }
                                if let Some(sh) = val.get("shuffle").and_then(|v| v.as_bool()) {
                                    guard.playback.shuffle = sh;
                                }
                                if let Some(rm) = val.get("repeatMode").and_then(|v| v.as_str()) {
                                    guard.playback.repeat_mode = rm.to_string();
                                }
                            }
                        }
                    });
                    *app_state.db.lock().unwrap() = Some(db.clone());

                    // Instantiate and start LibraryWatcher for all watch_enabled folders
                    if let Ok(lib_watcher) = crate::library::LibraryWatcher::new() {
                        let (mut raw_watcher, rx) = lib_watcher.split();
                        {
                            use notify::{RecursiveMode, Watcher};
                            for folder in &watched_folders {
                                if folder.watch_enabled {
                                    let p = std::path::Path::new(&folder.path);
                                    if p.exists() {
                                        let _ = raw_watcher.watch(p, RecursiveMode::Recursive);
                                    }
                                }
                            }
                        }
                        *app_state.library_watcher.lock().unwrap() = Some(raw_watcher);

                        let watcher_inner = app_state.inner.clone();
                        let watcher_db = app_state.db.clone();
                        let watcher_art = app_state.art_cache_dir.lock().unwrap().clone();
                        let _ = std::thread::Builder::new()
                            .name("aurahifi-lib-watcher".into())
                            .spawn(move || {
                                while let Ok(first_res) = rx.recv() {
                                    let mut changed_paths = Vec::new();
                                    if let Ok(ev) = first_res {
                                        if crate::library::watcher::is_audio_or_cue_event(&ev) {
                                            changed_paths.extend(ev.paths);
                                        }
                                    }
                                    // Debounce burst filesystem events for 500ms
                                    while let Ok(more_res) =
                                        rx.recv_timeout(std::time::Duration::from_millis(500))
                                    {
                                        if let Ok(ev) = more_res {
                                            if crate::library::watcher::is_audio_or_cue_event(&ev) {
                                                changed_paths.extend(ev.paths);
                                            }
                                        }
                                    }
                                    if changed_paths.is_empty() {
                                        continue;
                                    }

                                    let db_opt = watcher_db.lock().unwrap().clone();
                                    if let Some(ref db_inst) = db_opt {
                                        let current_folders =
                                            db_inst.list_library_folders().unwrap_or_default();
                                        let mut rescanned_any = false;
                                        for folder in
                                            current_folders.into_iter().filter(|f| f.watch_enabled)
                                        {
                                            let fpath = std::path::Path::new(&folder.path);
                                            if changed_paths.iter().any(|p| p.starts_with(fpath)) {
                                                rescanned_any = true;
                                                let job_id =
                                                    format!("watch-{}", crate::state::now_ms());
                                                let state_prog = watcher_inner.clone();
                                                let (scanned_tracks, stats) =
                                                    crate::library::scanner::scan_folder(
                                                        fpath,
                                                        &folder.id,
                                                        &job_id,
                                                        watcher_art.as_deref(),
                                                        move |event| {
                                                            let sp = state_prog.clone();
                                                            tauri::async_runtime::spawn(
                                                                async move {
                                                                    let mut guard =
                                                                        sp.write().await;
                                                                    guard.scan_channels.retain(
                                                                        |_, ch| {
                                                                            ch.send(event.clone())
                                                                                .is_ok()
                                                                        },
                                                                    );
                                                                },
                                                            );
                                                        },
                                                    );
                                                for trk in &scanned_tracks {
                                                    let _ = db_inst.insert_or_update_track(
                                                        trk,
                                                        Some(&folder.id),
                                                    );
                                                }
                                                let existing_paths: Vec<String> = scanned_tracks
                                                    .iter()
                                                    .map(|t| t.path.clone())
                                                    .collect();
                                                if !existing_paths.is_empty() {
                                                    let _ = db_inst
                                                        .delete_missing_tracks(&existing_paths);
                                                }
                                                let _ = db_inst.update_folder_stats(
                                                    &folder.id,
                                                    stats.tracks_added as u32,
                                                );
                                            }
                                        }
                                        if rescanned_any {
                                            if let Ok(all_tracks) = db_inst.list_tracks() {
                                                let inner_upd = watcher_inner.clone();
                                                tauri::async_runtime::spawn(async move {
                                                    let mut guard = inner_upd.write().await;
                                                    guard.tracks = all_tracks;
                                                });
                                            }
                                        }
                                    }
                                }
                            });
                    }
                }
            }

            // Discover and verify first-party signed Wasm add-ons from bundle.resources and local dev paths
            let mut search_paths = Vec::new();
            if let Ok(resource_dir) = app.path().resource_dir() {
                search_paths.push(resource_dir.join("addons/dist"));
                search_paths.push(resource_dir);
            }
            search_paths.push(std::path::PathBuf::from("src-tauri/addons/dist"));
            search_paths.push(std::path::PathBuf::from("addons/dist"));

            let addon_mgr = app_state.addon_manager.clone();
            let inner_state = app_state.inner.clone();
            tauri::async_runtime::spawn(async move {
                addon_mgr.discover_bundled_addons(&search_paths).await;
                let catalog_items = addon_mgr.list_catalog_items().await;
                if !catalog_items.is_empty() {
                    let mut guard = inner_state.write().await;
                    guard.addons = catalog_items;
                }
            });

            device_monitor::spawn_udev_monitor(app_state.clone());

            #[cfg(target_os = "windows")]
            let main_hwnd = app
                .get_webview_window("main")
                .and_then(|w| w.hwnd().ok())
                .map(|h| h.0 as isize);
            #[cfg(not(target_os = "windows"))]
            let main_hwnd: Option<isize> = None;

            mpris::spawn_mpris_server_with_hwnd(app_state.clone(), main_hwnd);

            // Build System Tray icon & menu
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::TrayIconBuilder;
                let play_pause_i =
                    MenuItem::with_id(app, "tray_play_pause", "Play / Pause", true, None::<&str>)?;
                let next_i = MenuItem::with_id(app, "tray_next", "Next Track", true, None::<&str>)?;
                let prev_i =
                    MenuItem::with_id(app, "tray_prev", "Previous Track", true, None::<&str>)?;
                let show_i = MenuItem::with_id(
                    app,
                    "tray_show_hide",
                    "Show / Hide AuraHiFi",
                    true,
                    None::<&str>,
                )?;
                let quit_i = MenuItem::with_id(app, "tray_quit", "Quit", true, None::<&str>)?;
                let menu =
                    Menu::with_items(app, &[&play_pause_i, &next_i, &prev_i, &show_i, &quit_i])?;
                let tray_state = app_state.clone();
                let mut builder = TrayIconBuilder::new()
                    .menu(&menu)
                    .tooltip("AuraHiFi Bit-Perfect Audio Player")
                    .on_menu_event(move |app_handle, event| match event.id.as_ref() {
                        "tray_play_pause" => {
                            let st = tray_state.clone();
                            tauri::async_runtime::spawn(async move {
                                let mut guard = st.inner.write().await;
                                let next_playing =
                                    guard.playback.status != crate::models::PlaybackStatus::Playing;
                                guard.playback.status = if next_playing {
                                    crate::models::PlaybackStatus::Playing
                                } else {
                                    crate::models::PlaybackStatus::Paused
                                };
                                st.audio_engine.set_playing(next_playing);
                            });
                        }
                        "tray_next" => {
                            let st = tray_state.clone();
                            tauri::async_runtime::spawn(async move {
                                let mut guard = st.inner.write().await;
                                if let Some(next_id) = guard.resolve_next_track_id(true, true) {
                                    if let Some(trk) =
                                        guard.tracks.iter().find(|t| t.id == next_id).cloned()
                                    {
                                        let was_playing = guard.playback.status
                                            == crate::models::PlaybackStatus::Playing;
                                        commands::apply_track_to_playback_state(
                                            &mut guard,
                                            &st.audio_engine,
                                            &trk,
                                        );
                                        if was_playing {
                                            if let Some(dev) = guard.active_device().cloned() {
                                                let _ = commands::open_stream_for_track(
                                                    &st.audio_engine,
                                                    &trk,
                                                    &dev,
                                                    guard.exclusive_mode,
                                                    0,
                                                );
                                                st.audio_engine.set_playing(true);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        "tray_prev" => {
                            let st = tray_state.clone();
                            tauri::async_runtime::spawn(async move {
                                let mut guard = st.inner.write().await;
                                if let Some(prev_id) = guard.resolve_prev_track_id() {
                                    if let Some(trk) =
                                        guard.tracks.iter().find(|t| t.id == prev_id).cloned()
                                    {
                                        let was_playing = guard.playback.status
                                            == crate::models::PlaybackStatus::Playing;
                                        commands::apply_track_to_playback_state(
                                            &mut guard,
                                            &st.audio_engine,
                                            &trk,
                                        );
                                        if was_playing {
                                            if let Some(dev) = guard.active_device().cloned() {
                                                let _ = commands::open_stream_for_track(
                                                    &st.audio_engine,
                                                    &trk,
                                                    &dev,
                                                    guard.exclusive_mode,
                                                    0,
                                                );
                                                st.audio_engine.set_playing(true);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        "tray_show_hide" => {
                            if let Some(win) = app_handle.get_webview_window("main") {
                                if win.is_visible().unwrap_or(false) {
                                    let _ = win.hide();
                                } else {
                                    let _ = win.show();
                                    let _ = win.set_focus();
                                }
                            }
                        }
                        "tray_quit" => {
                            device_monitor::shutdown_device_monitor();
                            app_handle.exit(0);
                        }
                        _ => {}
                    });
                if let Some(icon) = app.default_window_icon().cloned() {
                    builder = builder.icon(icon);
                }
                let _ = builder.build(app);
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app_state = window.app_handle().state::<AppState>();
                let db_opt = app_state.db.lock().unwrap().clone();
                let minimize_to_tray = db_opt
                    .as_ref()
                    .and_then(|db| db.get_app_state("engine_settings").ok().flatten())
                    .and_then(|raw| serde_json::from_str::<commands::EngineSettings>(&raw).ok())
                    .map(|s| s.minimize_to_tray)
                    .unwrap_or(true);
                if minimize_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_audio_devices,
            commands::select_audio_device,
            commands::test_dac_capabilities,
            commands::generate_pipewire_config,
            commands::set_audio_mode,
            commands::update_spatial_config,
            commands::transport_command,
            commands::scan_library,
            commands::get_onboarding_status,
            commands::complete_onboarding,
            commands::list_library_folders,
            commands::add_library_folder,
            commands::remove_library_folder,
            commands::set_library_folder_watch,
            commands::subscribe_scan_progress,
            commands::unsubscribe_scan_progress,
            commands::list_store_addons,
            commands::install_addon,
            commands::toggle_addon_enabled,
            commands::run_addon_action,
            commands::generate_smart_playlist,
            commands::list_tracks,
            commands::get_lyrics,
            commands::get_signal_path,
            commands::get_spatial_config,
            commands::get_playback_state,
            commands::subscribe_telemetry,
            commands::unsubscribe_telemetry,
            commands::subscribe_hardware_events,
            commands::unsubscribe_hardware_events,
            commands::set_device_dsd_mode,
            commands::simulate_usb_dac_plug_in,
            commands::simulate_alsa_ebusy,
            commands::force_claim_dbus_reservation,
            commands::simulate_usb_dac_hot_unplug,
            commands::simulate_usb_dac_reconnect,
            commands::simulate_musicbrainz_503_backoff,
            commands::get_gemini_api_key_status,
            commands::set_gemini_api_key,
            commands::clear_gemini_api_key,
            commands::set_api_credential,
            commands::get_api_credential_status,
            commands::delete_api_credential,
            commands::test_api_credential,
            commands::explain_audio_term,
            commands::enrich_track_metadata,
            commands::apply_approved_tag_diff,
            commands::get_engine_settings,
            commands::save_engine_settings,
            commands::list_playlists,
            commands::create_playlist,
            commands::rename_playlist,
            commands::delete_playlist,
            commands::add_tracks_to_playlist,
            commands::remove_track_from_playlist,
            commands::toggle_track_favorite,
            commands::record_track_play,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AuraHiFi Tauri application");
}
