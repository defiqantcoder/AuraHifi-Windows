//! OS Desktop Media Controls integration.
//!
//! - On **Windows**: Native System Media Transport Controls (SMTC) via WinRT
//!   `SystemMediaTransportControls` + `ISystemMediaTransportControlsInterop::GetForWindow(HWND)`
//!   for Windows 10/11 hardware media keys, taskbar/lock-screen media flyout, and now-playing metadata.
//! - On **Linux**: Ubuntu GNOME Shell MPRIS2 over session D-Bus via `mpris-server`.

use std::path::Path;
use std::sync::atomic::Ordering;

#[cfg(target_os = "linux")]
use mpris_server::{
    zbus, LoopStatus, Metadata, PlaybackRate, PlaybackStatus as MprisPlaybackStatus,
    PlayerInterface, Property, RootInterface, Server, Time, TrackId, Volume,
};

use crate::commands::{apply_track_to_playback_state, open_stream_for_track};
use crate::models::{HardwareEvent, PlaybackStatus, TrackSummary};
use crate::state::{now_ms, AppState, InnerState};

/// Computes a clamped seek position in milliseconds given a relative `delta_ms`.
pub fn compute_seek_position_ms(current_ms: u64, duration_ms: u64, delta_ms: i64) -> u64 {
    (current_ms as i64)
        .saturating_add(delta_ms)
        .clamp(0, duration_ms as i64) as u64
}

/// Computes the next or previous track index with wrap-around.
pub fn compute_step_track_index(current_idx: usize, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let idx = current_idx % len;
    if forward {
        Some((idx + 1) % len)
    } else {
        Some((idx + len - 1) % len)
    }
}

/// Resolves a media artwork URI (`file://`, `http://`, `https://`) for a track from
/// `track.cover_art_url` first, then an explicit URI in `artwork_theme`, or a sidecar cover
/// image (`cover.jpg`, `cover.png`, `folder.jpg`, `folder.png`) next to `track.path`.
pub fn resolve_track_art_url(track: &TrackSummary) -> Option<String> {
    if let Some(ref url) = track.cover_art_url {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with("file://")
                || trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
            {
                return Some(trimmed.to_string());
            }
            return Some(format!("file://{trimmed}"));
        }
    }

    let theme = track.artwork_theme.trim();
    if theme.starts_with("file://") || theme.starts_with("http://") || theme.starts_with("https://")
    {
        return Some(theme.to_string());
    }

    let parent = Path::new(&track.path).parent()?;
    for candidate in ["cover.jpg", "cover.png", "folder.jpg", "folder.png"] {
        let img = parent.join(candidate);
        if img.is_file() {
            return Some(format!("file://{}", img.display()));
        }
    }
    None
}

fn step_track_in_state(
    guard: &mut InnerState,
    audio_engine: &crate::audio::alsa_output::AlsaOutputEngine,
    forward: bool,
) {
    let target_id = if forward {
        guard.resolve_next_track_id(true, true)
    } else {
        guard.resolve_prev_track_id()
    };
    let Some(next_id) = target_id else {
        return;
    };
    let Some(next_track) = guard.tracks.iter().find(|t| t.id == next_id).cloned() else {
        return;
    };

    let was_playing = guard.playback.status == PlaybackStatus::Playing;
    apply_track_to_playback_state(guard, audio_engine, &next_track);

    if was_playing {
        if let Some(dev) = guard.active_device().cloned() {
            if open_stream_for_track(audio_engine, &next_track, &dev, guard.exclusive_mode, 0)
                .is_err()
            {
                guard.playback.status = PlaybackStatus::HaltedHardwareError;
                audio_engine.set_playing(false);
            } else {
                audio_engine.set_playing(true);
            }
        }
    }

    let sp = guard.build_signal_path();
    guard.emit_hardware_event(HardwareEvent::SignalPathChanged {
        timestamp_ms: now_ms(),
        integrity: sp.integrity,
        summary: sp.summary_label,
    });
}

// ============================================================================
// Windows System Media Transport Controls (SMTC)
// ============================================================================

#[cfg(target_os = "windows")]
pub fn spawn_mpris_server_with_hwnd(app_state: AppState, hwnd_raw: Option<isize>) {
    let Some(raw_hwnd) = hwnd_raw.filter(|&h| h != 0) else {
        eprintln!("[AuraHiFi][WARN] Windows SMTC skipped: no main window HWND available.");
        return;
    };

    tauri::async_runtime::spawn(async move {
        use windows::Foundation::TypedEventHandler;
        use windows::Media::{
            MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
            SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
        };
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::WinRT::{
            ISystemMediaTransportControlsInterop, RoInitialize, RO_INIT_MULTITHREADED,
        };
        use windows_core::{factory, HSTRING};

        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

        let smtc_res: windows_core::Result<SystemMediaTransportControls> = (|| {
            let interop =
                factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
            unsafe { interop.GetForWindow(HWND(raw_hwnd as *mut std::ffi::c_void)) }
        })();

        let smtc = match smtc_res {
            Ok(ctrl) => ctrl,
            Err(err) => {
                eprintln!("[AuraHiFi][WARN] Windows SMTC unavailable (non-fatal): {err}");
                return;
            }
        };

        let _ = smtc.SetIsEnabled(true);
        let _ = smtc.SetIsPlayEnabled(true);
        let _ = smtc.SetIsPauseEnabled(true);
        let _ = smtc.SetIsNextEnabled(true);
        let _ = smtc.SetIsPreviousEnabled(true);
        let _ = smtc.SetIsStopEnabled(true);

        {
            let handler_state = app_state.clone();
            let handler = TypedEventHandler::<
                SystemMediaTransportControls,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >::new(move |_sender, args| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let Ok(button) = args.Button() else {
                    return Ok(());
                };
                let st = handler_state.clone();
                tauri::async_runtime::spawn(async move {
                    let mut guard = st.inner.write().await;
                    if button == SystemMediaTransportControlsButton::Play {
                        if guard.active_error.is_some()
                            || st
                                .audio_engine
                                .control
                                .unplug_halted
                                .load(Ordering::Acquire)
                        {
                            guard.playback.status = PlaybackStatus::HaltedHardwareError;
                            st.audio_engine.set_playing(false);
                            return;
                        }
                        guard.playback.status = PlaybackStatus::Playing;
                        st.audio_engine.set_playing(true);
                    } else if button == SystemMediaTransportControlsButton::Pause {
                        guard.playback.status = PlaybackStatus::Paused;
                        st.audio_engine.set_playing(false);
                    } else if button == SystemMediaTransportControlsButton::Stop {
                        guard.playback.status = PlaybackStatus::Stopped;
                        guard.playback.position_ms = 0;
                        st.audio_engine.set_playing(false);
                    } else if button == SystemMediaTransportControlsButton::Next {
                        step_track_in_state(&mut guard, &st.audio_engine, true);
                    } else if button == SystemMediaTransportControlsButton::Previous {
                        step_track_in_state(&mut guard, &st.audio_engine, false);
                    }
                });
                Ok(())
            });

            let _ = smtc.ButtonPressed(&handler);
        }

        let mut last_status: Option<PlaybackStatus> = None;
        let mut last_track_id: Option<String> = None;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));

        loop {
            interval.tick().await;
            let (status, track_id, track_opt) = {
                let guard = app_state.inner.read().await;
                (
                    guard.playback.status,
                    guard.playback.current_track_id.clone(),
                    guard.current_track().cloned(),
                )
            };

            if last_status != Some(status) {
                last_status = Some(status);
                let win_status = match status {
                    PlaybackStatus::Playing => MediaPlaybackStatus::Playing,
                    PlaybackStatus::Paused | PlaybackStatus::Buffering => {
                        MediaPlaybackStatus::Paused
                    }
                    PlaybackStatus::Stopped | PlaybackStatus::HaltedHardwareError => {
                        MediaPlaybackStatus::Stopped
                    }
                };
                let _ = smtc.SetPlaybackStatus(win_status);
            }

            if last_track_id.as_deref() != Some(track_id.as_str()) {
                last_track_id = Some(track_id);
                if let (Some(track), Ok(updater)) = (track_opt, smtc.DisplayUpdater()) {
                    let _ = updater.SetType(MediaPlaybackType::Music);
                    if let Ok(props) = updater.MusicProperties() {
                        let _ = props.SetTitle(&HSTRING::from(&track.title));
                        let _ = props.SetArtist(&HSTRING::from(&track.artist));
                        let _ = props.SetAlbumTitle(&HSTRING::from(&track.album));
                        if !track.album_artist.is_empty() {
                            let _ = props.SetAlbumArtist(&HSTRING::from(&track.album_artist));
                        }
                    }
                    let _ = updater.Update();
                }
            }
        }
    });
}

#[cfg(target_os = "windows")]
pub fn spawn_mpris_server(app_state: AppState) {
    spawn_mpris_server_with_hwnd(app_state, None);
}

// ============================================================================
// Linux MPRIS2 D-Bus Server
// ============================================================================

#[cfg(target_os = "linux")]
pub fn map_playback_status(status: PlaybackStatus) -> MprisPlaybackStatus {
    match status {
        PlaybackStatus::Playing => MprisPlaybackStatus::Playing,
        PlaybackStatus::Paused | PlaybackStatus::Buffering => MprisPlaybackStatus::Paused,
        PlaybackStatus::Stopped | PlaybackStatus::HaltedHardwareError => {
            MprisPlaybackStatus::Stopped
        }
    }
}

#[cfg(target_os = "linux")]
pub fn map_loop_status(repeat_mode: &str) -> LoopStatus {
    match repeat_mode {
        "one" => LoopStatus::Track,
        "all" => LoopStatus::Playlist,
        _ => LoopStatus::None,
    }
}

#[cfg(target_os = "linux")]
pub fn loop_status_to_repeat_mode(loop_status: LoopStatus) -> &'static str {
    match loop_status {
        LoopStatus::Track => "one",
        LoopStatus::Playlist => "all",
        LoopStatus::None => "off",
    }
}

#[cfg(target_os = "linux")]
pub fn build_mpris_metadata(track: &TrackSummary) -> Metadata {
    let mut meta = Metadata::new();
    let sanitized_id: String = track
        .id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let track_path = if sanitized_id.is_empty() {
        "/io/aurahifi/track/current".to_string()
    } else {
        format!("/io/aurahifi/track/{sanitized_id}")
    };
    if let Ok(tid) = TrackId::try_from(track_path) {
        meta.set_trackid(Some(tid));
    }
    meta.set_title(Some(track.title.clone()));
    if !track.artist.is_empty() {
        meta.set_artist(Some(vec![track.artist.clone()]));
    }
    if !track.album.is_empty() {
        meta.set_album(Some(track.album.clone()));
    }
    if !track.album_artist.is_empty() {
        meta.set_album_artist(Some(vec![track.album_artist.clone()]));
    }
    if !track.genre.is_empty() {
        meta.set_genre(Some(vec![track.genre.clone()]));
    }
    meta.set_length(Some(Time::from_millis(track.duration_ms as i64)));
    if let Some(art_url) = resolve_track_art_url(track) {
        meta.set_art_url(Some(art_url));
    }
    meta
}

#[cfg(target_os = "linux")]
pub struct AuraMprisPlayer {
    state: AppState,
}

#[cfg(target_os = "linux")]
impl RootInterface for AuraMprisPlayer {
    async fn raise(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn quit(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn can_quit(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn fullscreen(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> zbus::Result<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn has_track_list(&self) -> zbus::fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> zbus::fdo::Result<String> {
        Ok("AuraHiFi".into())
    }

    async fn desktop_entry(&self) -> zbus::fdo::Result<String> {
        Ok("aurahifi".into())
    }

    async fn supported_uri_schemes(&self) -> zbus::fdo::Result<Vec<String>> {
        Ok(vec!["file".into()])
    }

    async fn supported_mime_types(&self) -> zbus::fdo::Result<Vec<String>> {
        Ok(vec![
            "audio/flac".into(),
            "audio/x-dsf".into(),
            "audio/wav".into(),
            "audio/mp4".into(),
        ])
    }
}

#[cfg(target_os = "linux")]
impl PlayerInterface for AuraMprisPlayer {
    async fn next(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        step_track_in_state(&mut guard, &self.state.audio_engine, true);
        Ok(())
    }

    async fn previous(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        step_track_in_state(&mut guard, &self.state.audio_engine, false);
        Ok(())
    }

    async fn pause(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        guard.playback.status = PlaybackStatus::Paused;
        self.state.audio_engine.set_playing(false);
        Ok(())
    }

    async fn play_pause(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        if guard.active_error.is_some()
            || self
                .state
                .audio_engine
                .control
                .unplug_halted
                .load(Ordering::Acquire)
        {
            guard.playback.status = PlaybackStatus::HaltedHardwareError;
            self.state.audio_engine.set_playing(false);
            return Ok(());
        }
        let now_playing = guard.playback.status != PlaybackStatus::Playing;
        guard.playback.status = if now_playing {
            PlaybackStatus::Playing
        } else {
            PlaybackStatus::Paused
        };
        self.state.audio_engine.set_playing(now_playing);
        Ok(())
    }

    async fn stop(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        guard.playback.status = PlaybackStatus::Stopped;
        guard.playback.position_ms = 0;
        self.state.audio_engine.set_playing(false);
        Ok(())
    }

    async fn play(&self) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        if guard.active_error.is_some()
            || self
                .state
                .audio_engine
                .control
                .unplug_halted
                .load(Ordering::Acquire)
        {
            guard.playback.status = PlaybackStatus::HaltedHardwareError;
            self.state.audio_engine.set_playing(false);
            return Ok(());
        }
        guard.playback.status = PlaybackStatus::Playing;
        self.state.audio_engine.set_playing(true);
        Ok(())
    }

    async fn seek(&self, offset: Time) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        let next_pos = compute_seek_position_ms(
            guard.playback.position_ms,
            guard.playback.duration_ms,
            offset.as_millis(),
        );
        guard.playback.position_ms = next_pos;
        guard.spatial_dsp.clear_on_seek();
        self.state.audio_engine.clear_dsp_on_seek();
        let cue_start = guard
            .current_track()
            .and_then(|t| t.cue_start_ms)
            .unwrap_or(0);
        self.state
            .audio_engine
            .seek(cue_start.saturating_add(next_pos));
        Ok(())
    }

    async fn set_position(&self, _track_id: TrackId, position: Time) -> zbus::fdo::Result<()> {
        let mut guard = self.state.inner.write().await;
        let pos_ms = (position.as_millis().max(0) as u64).min(guard.playback.duration_ms);
        guard.playback.position_ms = pos_ms;
        guard.spatial_dsp.clear_on_seek();
        self.state.audio_engine.clear_dsp_on_seek();
        let cue_start = guard
            .current_track()
            .and_then(|t| t.cue_start_ms)
            .unwrap_or(0);
        self.state
            .audio_engine
            .seek(cue_start.saturating_add(pos_ms));
        Ok(())
    }

    async fn open_uri(&self, _uri: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn playback_status(&self) -> zbus::fdo::Result<MprisPlaybackStatus> {
        let guard = self.state.inner.read().await;
        Ok(map_playback_status(guard.playback.status))
    }

    async fn loop_status(&self) -> zbus::fdo::Result<LoopStatus> {
        let guard = self.state.inner.read().await;
        Ok(map_loop_status(guard.playback.repeat_mode.as_str()))
    }

    async fn set_loop_status(&self, loop_status: LoopStatus) -> zbus::Result<()> {
        let mut guard = self.state.inner.write().await;
        guard.playback.repeat_mode = loop_status_to_repeat_mode(loop_status).into();
        Ok(())
    }

    async fn rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> zbus::Result<()> {
        Ok(())
    }

    async fn shuffle(&self) -> zbus::fdo::Result<bool> {
        let guard = self.state.inner.read().await;
        Ok(guard.playback.shuffle)
    }

    async fn set_shuffle(&self, shuffle: bool) -> zbus::Result<()> {
        let mut guard = self.state.inner.write().await;
        guard.playback.shuffle = shuffle;
        Ok(())
    }

    async fn metadata(&self) -> zbus::fdo::Result<Metadata> {
        let guard = self.state.inner.read().await;
        let meta = guard
            .current_track()
            .map(build_mpris_metadata)
            .unwrap_or_default();
        Ok(meta)
    }

    async fn volume(&self) -> zbus::fdo::Result<Volume> {
        let guard = self.state.inner.read().await;
        Ok(guard.playback.volume_normalized)
    }

    async fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        let mut guard = self.state.inner.write().await;
        if !guard.playback.is_volume_locked {
            let clamped = volume.clamp(0.0, 1.0);
            guard.playback.volume_normalized = clamped;
            guard.playback.volume_db = if clamped <= 0.001 {
                -60.0
            } else {
                20.0 * clamped.log10()
            };
        }
        Ok(())
    }

    async fn position(&self) -> zbus::fdo::Result<Time> {
        let guard = self.state.inner.read().await;
        Ok(Time::from_millis(guard.playback.position_ms as i64))
    }

    async fn minimum_rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> zbus::fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_go_previous(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_play(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_pause(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_seek(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }

    async fn can_control(&self) -> zbus::fdo::Result<bool> {
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
pub fn spawn_mpris_server(app_state: AppState) {
    tauri::async_runtime::spawn(async move {
        let player = AuraMprisPlayer {
            state: app_state.clone(),
        };
        match Server::new("io.aurahifi.player", player).await {
            Ok(server) => {
                let mut last_status: Option<PlaybackStatus> = None;
                let mut last_track_id: Option<String> = None;
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
                loop {
                    interval.tick().await;
                    let (status, track_id, meta) = {
                        let guard = app_state.inner.read().await;
                        (
                            guard.playback.status,
                            guard.playback.current_track_id.clone(),
                            guard
                                .current_track()
                                .map(build_mpris_metadata)
                                .unwrap_or_default(),
                        )
                    };

                    let mut changed: Vec<Property> = Vec::new();
                    if last_status != Some(status) {
                        last_status = Some(status);
                        changed.push(Property::PlaybackStatus(map_playback_status(status)));
                    }
                    if last_track_id.as_deref() != Some(track_id.as_str()) {
                        last_track_id = Some(track_id);
                        changed.push(Property::Metadata(meta));
                    }
                    if !changed.is_empty() {
                        let _ = server.properties_changed(changed).await;
                    }
                }
            }
            Err(err) => {
                eprintln!("[AuraHiFi][WARN] MPRIS2 D-Bus server unavailable (non-fatal): {err}");
            }
        }
    });
}

#[cfg(target_os = "linux")]
pub fn spawn_mpris_server_with_hwnd(app_state: AppState, _hwnd_raw: Option<isize>) {
    spawn_mpris_server(app_state);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(path: String, artwork_theme: String) -> TrackSummary {
        TrackSummary {
            id: "trk-01".into(),
            path,
            cue_parent_path: None,
            cue_start_ms: None,
            cue_end_ms: None,
            cue_index: None,
            title: "So What".into(),
            artist: "Miles Davis".into(),
            album: "Kind of Blue".into(),
            album_artist: "Miles Davis".into(),
            genre: "Jazz".into(),
            year: 1959,
            duration_ms: 562_000,
            codec: "FLAC".into(),
            sample_rate_hz: 192_000,
            bit_depth: 24,
            channels: 2,
            channel_layout: "Stereo".into(),
            is_dsd: false,
            dsd_rate_multiplier: None,
            is_atmos: false,
            bpm: 138,
            musical_key: "D Dorian".into(),
            dynamic_range_dr: 14,
            integrated_lufs: -15.2,
            true_peak_dbtp: -1.1,
            replay_gain_track_db: -2.0,
            mbid_recording: "mbid-1".into(),
            artwork_theme,
            cover_art_url: None,
            is_favorite: false,
            play_count: 0,
            last_played_at: None,
            waveform_peaks: vec![],
        }
    }

    #[test]
    fn seek_and_step_track_index_clamp_and_wrap_cleanly() {
        assert_eq!(compute_seek_position_ms(10_000, 100_000, -25_000), 0);
        assert_eq!(compute_seek_position_ms(90_000, 100_000, 25_000), 100_000);
        assert_eq!(compute_seek_position_ms(10_000, 100_000, 5_000), 15_000);

        assert_eq!(compute_step_track_index(0, 0, true), None);
        assert_eq!(compute_step_track_index(2, 3, true), Some(0));
        assert_eq!(compute_step_track_index(0, 3, false), Some(2));
    }

    #[test]
    fn resolves_sidecar_artwork_url_when_present() {
        let dir = std::env::temp_dir().join(format!("aurahifi_mpris_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cover = dir.join("cover.jpg");
        let _ = std::fs::write(&cover, b"jpeg");
        let audio = dir.join("track.flac");

        let trk = sample_track(audio.to_string_lossy().into_owned(), "midnight".into());
        let art = resolve_track_art_url(&trk).expect("resolve sidecar cover.jpg");
        assert!(art.starts_with("file://"));
        assert!(art.ends_with("cover.jpg"));

        let mut trk_with_cover = trk.clone();
        trk_with_cover.cover_art_url = Some("/var/cache/aurahifi/art/abc.jpg".into());
        assert_eq!(
            resolve_track_art_url(&trk_with_cover).as_deref(),
            Some("file:///var/cache/aurahifi/art/abc.jpg")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
