/**
 * Tauri v2 Native IPC AudioBridge Implementation (Ubuntu 24.04 / 26.04 LTS)
 *
 * ARCHITECTURAL GUARANTEES:
 * - Zero static imports of `@tauri-apps/api/*` so Vite browser preview builds
 *   never require `@tauri-apps/api` to be bundled or installed in browser mode.
 * - Uses lazy dynamic imports of `@tauri-apps/api/core` (`invoke`, `Channel`)
 *   exclusively when running inside a Tauri v2 WebView (`'__TAURI_INTERNALS__' in window`).
 * - Implements the exact `AudioBridge` TypeScript contract matching `src-tauri/src/commands.rs`.
 */

import type {
  AddonCatalogItem,
  AddonPermissions,
  AudioBridge,
  AudioDeviceInfo,
  AudioMode,
  CredentialCheckResult,
  CredentialStatus,
  DacProbeReport,
  DsdCapability,
  EngineSettings,
  GeminiApiKeyStatus,
  HardwareEvent,
  InstalledAddon,
  LibraryFolder,
  LyricsPayload,
  MetadataEnrichRequest,
  MetadataEnrichResult,
  OnboardingStatus,
  PlaybackState,
  ScanJobId,
  ScanProgressEvent,
  SignalPathState,
  SmartPlaylistQuery,
  SpatialConfig,
  TelemetryFrame,
  TooltipExplanation,
  TrackSummary,
  TransportCommand,
  UserPlaylist,
} from './audioBridge';

interface TauriChannelLike<T> {
  onmessage: ((message: T) => void) | null;
}

interface TauriCoreModule {
  invoke: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
  Channel: new <T>() => TauriChannelLike<T>;
  convertFileSrc: (filePath: string, protocol?: string) => string;
}

let cachedTauriCorePromise: Promise<TauriCoreModule> | null = null;

async function loadTauriCore(): Promise<TauriCoreModule> {
  if (!cachedTauriCorePromise) {
    cachedTauriCorePromise = import('@tauri-apps/api/core') as Promise<TauriCoreModule>;
  }
  return cachedTauriCorePromise;
}

export class TauriAudioBridge implements AudioBridge {
  private async invokeCmd<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
    const { invoke } = await loadTauriCore();
    return invoke<T>(cmd, args);
  }

  listAudioDevices(): Promise<AudioDeviceInfo[]> {
    return this.invokeCmd<AudioDeviceInfo[]>('list_audio_devices');
  }

  selectAudioDevice(
    alsaId: string,
    exclusive: boolean,
    bypassLaptop: boolean
  ): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('select_audio_device', {
      alsaId,
      exclusive,
      bypassLaptop,
    });
  }

  testDacCapabilities(alsaId: string): Promise<DacProbeReport> {
    return this.invokeCmd<DacProbeReport>('test_dac_capabilities', { alsaId });
  }

  setAudioMode(mode: AudioMode): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('set_audio_mode', { mode });
  }

  updateSpatialConfig(cfg: SpatialConfig): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('update_spatial_config', { cfg });
  }

  transportCommand(cmd: TransportCommand): Promise<PlaybackState> {
    return this.invokeCmd<PlaybackState>('transport_command', { cmd });
  }

  scanLibrary(paths: string[]): Promise<ScanJobId> {
    return this.invokeCmd<ScanJobId>('scan_library', { paths });
  }

  async pickMusicFolder(): Promise<string[] | null> {
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const selected = await open({
        directory: true,
        multiple: true,
        title: 'Select Music Folders',
      });
      if (!selected) return null;
      return Array.isArray(selected) ? selected : [selected];
    } catch (err) {
      console.warn('Native folder picker error or fallback:', err);
      return null;
    }
  }

  async pickSofaFile(): Promise<string | null> {
    try {
      const { open } = await import('@tauri-apps/plugin-dialog');
      const selected = await open({
        directory: false,
        multiple: false,
        title: 'Select Custom .sofa HRIR File',
        filters: [{ name: 'SOFA HRTF', extensions: ['sofa'] }],
      });
      if (!selected) return null;
      return Array.isArray(selected) ? selected[0] ?? null : selected;
    } catch (err) {
      console.warn('Native SOFA file picker error:', err);
      return null;
    }
  }

  getEngineSettings(): Promise<EngineSettings> {
    return this.invokeCmd<EngineSettings>('get_engine_settings');
  }

  saveEngineSettings(settings: EngineSettings): Promise<void> {
    return this.invokeCmd<void>('save_engine_settings', { settings });
  }

  listPlaylists(): Promise<UserPlaylist[]> {
    return this.invokeCmd<UserPlaylist[]>('list_playlists');
  }

  createPlaylist(name: string): Promise<UserPlaylist> {
    return this.invokeCmd<UserPlaylist>('create_playlist', { name });
  }

  renamePlaylist(id: string, name: string): Promise<void> {
    return this.invokeCmd<void>('rename_playlist', { id, name });
  }

  deletePlaylist(id: string): Promise<void> {
    return this.invokeCmd<void>('delete_playlist', { id });
  }

  addTracksToPlaylist(playlistId: string, trackIds: string[]): Promise<void> {
    return this.invokeCmd<void>('add_tracks_to_playlist', { playlistId, trackIds });
  }

  removeTrackFromPlaylist(playlistId: string, trackId: string): Promise<void> {
    return this.invokeCmd<void>('remove_track_from_playlist', { playlistId, trackId });
  }

  toggleTrackFavorite(trackId: string): Promise<boolean> {
    return this.invokeCmd<boolean>('toggle_track_favorite', { trackId });
  }

  recordTrackPlay(trackId: string): Promise<void> {
    return this.invokeCmd<void>('record_track_play', { trackId });
  }

  getOnboardingStatus(): Promise<OnboardingStatus> {
    return this.invokeCmd<OnboardingStatus>('get_onboarding_status');
  }

  completeOnboarding(audioMode?: AudioMode): Promise<void> {
    return this.invokeCmd<void>('complete_onboarding', { audioMode });
  }

  listLibraryFolders(): Promise<LibraryFolder[]> {
    return this.invokeCmd<LibraryFolder[]>('list_library_folders');
  }

  addLibraryFolder(path: string, autoWatch?: boolean): Promise<LibraryFolder> {
    return this.invokeCmd<LibraryFolder>('add_library_folder', { path, autoWatch });
  }

  removeLibraryFolder(id: string): Promise<void> {
    return this.invokeCmd<void>('remove_library_folder', { id });
  }

  setLibraryFolderWatch(id: string, autoWatch: boolean): Promise<void> {
    return this.invokeCmd<void>('set_library_folder_watch', { id, autoWatch });
  }

  subscribeScanProgress(cb: (event: ScanProgressEvent) => void): () => void {
    return this.createChannelSubscription<ScanProgressEvent>(
      'subscribe_scan_progress',
      'unsubscribe_scan_progress',
      'onProgress',
      cb
    );
  }

  setApiCredential(service: string, secret: string, model?: string): Promise<void> {
    return this.invokeCmd<void>('set_api_credential', { service, secret, model });
  }

  getApiCredentialStatus(service: string): Promise<CredentialStatus> {
    return this.invokeCmd<CredentialStatus>('get_api_credential_status', { service });
  }

  deleteApiCredential(service: string): Promise<void> {
    return this.invokeCmd<void>('delete_api_credential', { service });
  }

  testApiCredential(service: string, secret?: string): Promise<CredentialCheckResult> {
    return this.invokeCmd<CredentialCheckResult>('test_api_credential', { service, secret });
  }

  listStoreAddons(): Promise<AddonCatalogItem[]> {
    return this.invokeCmd<AddonCatalogItem[]>('list_store_addons');
  }

  installAddon(id: string, approvedPermissions: AddonPermissions): Promise<InstalledAddon> {
    return this.invokeCmd<InstalledAddon>('install_addon', {
      id,
      approvedPermissions,
    });
  }

  toggleAddonEnabled(id: string, enabled: boolean): Promise<AddonCatalogItem> {
    return this.invokeCmd<AddonCatalogItem>('toggle_addon_enabled', { id, enabled });
  }

  runAddonAction(addonId: string, action: string, payloadJson: string): Promise<string> {
    return this.invokeCmd<string>('run_addon_action', {
      addonId,
      action,
      payloadJson,
    });
  }

  private mapTrackCoverArt(
    tracks: TrackSummary[],
    convertFileSrc: (filePath: string, protocol?: string) => string
  ): TrackSummary[] {
    return tracks.map((track) => {
      const url = track.coverArtUrl;
      if (!url) return track;
      if (
        url.startsWith('http://') ||
        url.startsWith('https://') ||
        url.startsWith('asset:') ||
        url.startsWith('data:') ||
        url.startsWith('blob:')
      ) {
        return track;
      }
      return {
        ...track,
        coverArtUrl: convertFileSrc(url),
      };
    });
  }

  async generateSmartPlaylist(query: SmartPlaylistQuery): Promise<TrackSummary[]> {
    const { invoke, convertFileSrc } = await loadTauriCore();
    const tracks = await invoke<TrackSummary[]>('generate_smart_playlist', { query });
    return this.mapTrackCoverArt(tracks, convertFileSrc);
  }

  async listTracks(): Promise<TrackSummary[]> {
    const { invoke, convertFileSrc } = await loadTauriCore();
    const tracks = await invoke<TrackSummary[]>('list_tracks');
    return this.mapTrackCoverArt(tracks, convertFileSrc);
  }

  getLyrics(trackId: string): Promise<LyricsPayload> {
    return this.invokeCmd<LyricsPayload>('get_lyrics', { trackId });
  }

  getSignalPath(): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('get_signal_path');
  }

  getSpatialConfig(): Promise<SpatialConfig> {
    return this.invokeCmd<SpatialConfig>('get_spatial_config');
  }

  getPlaybackState(): Promise<PlaybackState> {
    return this.invokeCmd<PlaybackState>('get_playback_state');
  }

  private createChannelSubscription<T>(
    subscribeCmd: string,
    unsubscribeCmd: string,
    channelArgKey: string,
    cb: (payload: T) => void
  ): () => void {
    let active = true;
    let subscriptionId: string | null = null;

    void loadTauriCore()
      .then(async ({ invoke, Channel }) => {
        const channel = new Channel<T>();
        channel.onmessage = (payload) => {
          if (active) {
            cb(payload);
          }
        };
        const acquiredId = await invoke<string>(subscribeCmd, {
          [channelArgKey]: channel,
        });
        if (!active) {
          if (acquiredId) {
            await invoke<void>(unsubscribeCmd, { subscriptionId: acquiredId }).catch(() => {});
          }
          return;
        }
        subscriptionId = acquiredId;
      })
      .catch((err) => {
        if (active) {
          console.error(`[TauriAudioBridge] ${subscribeCmd} failed:`, err);
        }
      });

    return () => {
      active = false;
      if (subscriptionId) {
        const idToRelease = subscriptionId;
        subscriptionId = null;
        void this.invokeCmd<void>(unsubscribeCmd, {
          subscriptionId: idToRelease,
        }).catch(() => {});
      }
    };
  }

  subscribeTelemetry(cb: (frame: TelemetryFrame) => void): () => void {
    return this.createChannelSubscription<TelemetryFrame>(
      'subscribe_telemetry',
      'unsubscribe_telemetry',
      'onFrame',
      cb
    );
  }

  subscribeHardwareEvents(cb: (event: HardwareEvent) => void): () => void {
    return this.createChannelSubscription<HardwareEvent>(
      'subscribe_hardware_events',
      'unsubscribe_hardware_events',
      'onEvent',
      cb
    );
  }

  setDeviceDsdMode(alsaId: string, dsdMode: DsdCapability): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('set_device_dsd_mode', { alsaId, dsdMode });
  }

  simulateUsbDacPlugIn(
    autoSwitch: boolean
  ): Promise<{ device: AudioDeviceInfo; signalPath: SignalPathState }> {
    return this.invokeCmd<{ device: AudioDeviceInfo; signalPath: SignalPathState }>(
      'simulate_usb_dac_plug_in',
      { autoSwitch }
    );
  }

  simulateAlsaEbusy(holdingProcess?: string, holdingPid?: number): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('simulate_alsa_ebusy', {
      holdingProcess,
      holdingPid,
    });
  }

  forceClaimDbusReservation(): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('force_claim_dbus_reservation');
  }

  simulateUsbDacHotUnplug(): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('simulate_usb_dac_hot_unplug');
  }

  simulateUsbDacReconnect(): Promise<SignalPathState> {
    return this.invokeCmd<SignalPathState>('simulate_usb_dac_reconnect');
  }

  getGeminiApiKeyStatus(): Promise<GeminiApiKeyStatus> {
    return this.invokeCmd<GeminiApiKeyStatus>('get_gemini_api_key_status');
  }

  setGeminiApiKey(apiKey: string): Promise<GeminiApiKeyStatus> {
    return this.invokeCmd<GeminiApiKeyStatus>('set_gemini_api_key', { apiKey });
  }

  clearGeminiApiKey(): Promise<GeminiApiKeyStatus> {
    return this.invokeCmd<GeminiApiKeyStatus>('clear_gemini_api_key');
  }

  explainAudioTerm(term: string, contextJson?: string): Promise<TooltipExplanation> {
    return this.invokeCmd<TooltipExplanation>('explain_audio_term', { term, contextJson });
  }

  enrichTrackMetadata(
    trackId: string,
    options: MetadataEnrichRequest
  ): Promise<MetadataEnrichResult> {
    return this.invokeCmd<MetadataEnrichResult>('enrich_track_metadata', { trackId, options });
  }

  async applyApprovedTagDiff(
    trackId: string,
    approvedFields: Record<string, string>
  ): Promise<TrackSummary> {
    const { invoke, convertFileSrc } = await loadTauriCore();
    const updated = await invoke<TrackSummary>('apply_approved_tag_diff', {
      trackId,
      approvedFields,
    });
    return this.mapTrackCoverArt([updated], convertFileSrc)[0];
  }

  generatePipeWireConfig(
    alsaId?: string,
    ringBufferMb?: number
  ): Promise<{
    pipewireFilePath: string;
    pipewireContent: string;
    wireplumberFilePath: string;
    wireplumberContent: string;
  }> {
    return this.invokeCmd('generate_pipewire_config', { alsaId, ringBufferMb });
  }

  simulateMusicBrainz503Backoff(): Promise<{
    retryAfterMs: number;
    attempt: number;
    message: string;
  }> {
    return this.invokeCmd<{ retryAfterMs: number; attempt: number; message: string }>(
      'simulate_musicbrainz_503_backoff'
    );
  }
}
