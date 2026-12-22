/**
 * AuraHiFi Hardened Typed IPC Contract & Runtime Bridge Selector
 * Target Platform: Ubuntu 24.04 LTS (Noble, PipeWire 1.0.5) & Ubuntu 26.04 LTS (Resolute, PipeWire 1.6.2)
 *
 * STRICT ARCHITECTURAL INVARIANT:
 * - Zero `@tauri-apps/api` imports in any React component or browser bundle.
 * - All UI components communicate exclusively through `audioBridge` via `useAudioStore`.
 * - In Tauri v2 runtime, `createAudioBridge()` instantiates `TauriAudioBridge`.
 * - In non-production browser previews/unit tests, `createAudioBridge()` falls back to `MockAudioBridge`.
 */

import { TauriAudioBridge } from './tauriAudioBridge';
import { MockAudioBridge } from './mockAudioBridge';

export { MockAudioBridge } from './mockAudioBridge';

// ============================================================================
// 1. Hardened IPC Interfaces (Mirrors src-tauri/src/commands.rs)
// ============================================================================

export type AudioMode = 'bit_perfect' | 'spatial';
export type TransportType = 'usb' | 'hdmi' | 'internal';
export type DsdCapability = 'native' | 'dop' | 'pcm_fallback' | 'none';
export type ReservationStatus =
  | 'available'
  | 'reserved_by_aurahifi'
  | 'busy_other_app'
  | 'disconnected';

export interface AudioDeviceInfo {
  alsaId: string;
  shortId: string;
  cardIndex: number;
  vendor: string;
  displayName: string;
  usbVidPid?: string;
  transportType: TransportType;
  supportedSampleRates: number[];
  supportedBitDepths: number[];
  dsdCapability: DsdCapability;
  maxDsdMultiplier?: 64 | 128 | 256 | 512;
  reservationStatus: ReservationStatus;
  holdingProcess?: string;
  holdingPid?: number;
  isIsolatedInternal: boolean;
  supportsHardwareVolume: boolean;
  iec958Passthrough: boolean;
  stream0Path?: string;
  dacChipset: string;
}

export type SignalPathIntegrity =
  | 'bit_perfect'
  | 'spatial_dsp'
  | 'warning_fallback'
  | 'error_halted';

export type SignalStageStatus = 'lossless' | 'spatial' | 'warning' | 'error' | 'bypassed';

export interface SignalPathStage {
  id: string;
  order: number;
  name: string;
  kind: 'source' | 'decoder' | 'dsp' | 'resampler' | 'mixer' | 'output';
  detail: string;
  status: SignalStageStatus;
  telemetryText: string;
}

export type SignalPathErrorCode =
  | 'ALSA_EBUSY'
  | 'ALSA_STREAM_ERROR'
  | 'DAC_HOT_UNPLUGGED'
  | 'UAC2_DSD_UNSUPPORTED'
  | 'RATE_LOCK_TIMEOUT'
  | 'MUSICBRAINZ_503_BACKOFF'
  | 'RTKIT_DENIED'
  | 'SPATIAL_DSP_ERROR';

export interface SignalPathError {
  code: SignalPathErrorCode;
  title: string;
  message: string;
  technicalDetail: string;
  recoveryActionLabel: string;
  retryAfterMs?: number;
  holdingPid?: number;
  holdingProcessName?: string;
}

export interface SignalPathState {
  mode: AudioMode;
  integrity: SignalPathIntegrity;
  summaryLabel: string;
  pillShortLabel: string;
  isVolumeLocked: boolean;
  volumeLockReason: string;
  lockedVolumeDb: number;
  activeDeviceId: string | null;
  inputFormat: string;
  outputFormat: string;
  stages: SignalPathStage[];
  warnings: string[];
  error: SignalPathError | null;
  isTransitioning: boolean;
  transitionProgress: number;
  sampleRateSwitchLock: {
    locked: boolean;
    fromRateHz?: number;
    toRateHz?: number;
  };
  pipewireBypassed: boolean;
  laptopSpeakersIsolated: boolean;
}

export type PeqFilterType = 'peaking' | 'low_shelf' | 'high_shelf';

export interface PeqBand {
  id: string;
  frequencyHz: number;
  gainDb: number;
  qFactor: number;
  filterType: PeqFilterType;
  enabled: boolean;
}

export interface SpatialConfig {
  atmosMode: 'binaural_sofa' | 'hdmi_iec958_passthrough' | 'stereo_downmix';
  sofaProfileName: string;
  sofaFilePath: string;
  azimuthDeg: number;
  elevationDeg: number;
  radiusMeters: number;
  bs2bEnabled: boolean;
  bs2bPreset: 'default' | 'cmoy' | 'jmeier';
  peqEnabled: boolean;
  preampGainDb: number;
  autoEqProfileName: string;
  peqBands: PeqBand[];
  replayGainMode: 'off' | 'track' | 'album';
  truePeakLimiterEnabled: boolean;
}

export type PlaybackStatus =
  | 'playing'
  | 'paused'
  | 'stopped'
  | 'buffering'
  | 'halted_hardware_error';

export interface PlaybackState {
  status: PlaybackStatus;
  currentTrackId: string;
  positionMs: number;
  durationMs: number;
  volumeDb: number;
  volumeNormalized: number; // 0.0 to 1.0
  isVolumeLocked: boolean;
  isMuted: boolean;
  repeatMode: 'off' | 'all' | 'one';
  shuffle: boolean;
  gaplessNextTrackId: string | null;
  queueTrackIds: string[];
}

export interface TelemetryFrame {
  timestampMs: number;
  fftBands: number[]; // 48 log-spaced magnitude bins (0.0 .. 1.0)
  leftRmsDb: number;
  rightRmsDb: number;
  leftPeakDb: number;
  rightPeakDb: number;
  truePeakDbtp: number;
  integratedLufs: number;
  momentaryLufs: number;
  positionMs: number;
  sampleRateHz: number;
  bitDepth: number;
  bufferFillPct: number;
  xruns: number;
}

export type HardwareEvent =
  | {
      type: 'DacConnected';
      timestampMs: number;
      alsaId: string;
      displayName: string;
      message: string;
    }
  | {
      type: 'DacDisconnectedPaused';
      timestampMs: number;
      alsaId: string;
      displayName: string;
      fallbackToInternalSpeakers: false;
      message: string;
    }
  | {
      type: 'AlsaDeviceBusy';
      timestampMs: number;
      alsaId: string;
      holdingProcess: string;
      holdingPid: number;
      message: string;
    }
  | {
      type: 'DsdFallbackNotice';
      timestampMs: number;
      alsaId: string;
      fromFormat: string;
      toFormat: string;
      message: string;
    }
  | {
      type: 'RateChanged';
      timestampMs: number;
      alsaId: string;
      fromRateHz: number;
      toRateHz: number;
      lockDurationMs: number;
      message: string;
    }
  | {
      type: 'ModeTransition';
      timestampMs: number;
      fromMode: AudioMode;
      toMode: AudioMode;
      rampMs: number;
      message: string;
    }
  | {
      type: 'MusicBrainzBackoff';
      timestampMs: number;
      httpStatus: 503;
      attempt: number;
      retryAfterMs: number;
      message: string;
    }
  | {
      type: 'SignalPathChanged';
      timestampMs: number;
      integrity: SignalPathIntegrity;
      summary: string;
    };

export interface AddonPermissions {
  allowedHosts: string[];
  libraryRead: boolean;
  libraryWriteTags: boolean;
  audioBufferReadOnly: boolean;
  wasiEnabled: boolean;
  hostFunctions: string[];
  maxMemoryMb: number;
  maxCpuMsPerCall: number;
}

export interface AddonCatalogItem {
  id: string;
  name: string;
  version: string;
  latestVersion: string;
  hasUpdate: boolean;
  author: string;
  category: 'metadata' | 'lyrics' | 'intelligence' | 'decoder' | 'network';
  licenseTag?: string;
  description: string;
  sha256: string;
  signatureVerified: boolean;
  signerKeyId: string;
  wasmSizeKb: number;
  installed: boolean;
  enabled: boolean;
  permissions: AddonPermissions;
}

export interface InstalledAddon {
  id: string;
  version: string;
  sha256: string;
  signatureVerified: boolean;
  enabled: boolean;
  installedAtMs: number;
}

export interface SmartPlaylistQuery {
  mode: 'bliss_acoustic' | 'clap_vibe' | 'hybrid';
  prompt: string;
  seedTrackId?: string;
  minDrScore?: number;
  formatFilter?: 'all' | 'hires_pcm' | 'dsd' | 'atmos';
  maxTracks: number;
}

export interface TrackSummary {
  id: string;
  path: string;
  cueStartMs?: number;
  cueEndMs?: number;
  cueIndex?: string;
  title: string;
  artist: string;
  album: string;
  albumArtist: string;
  genre: string;
  year: number;
  durationMs: number;
  codec: 'FLAC' | 'DSF' | 'DFF' | 'TrueHD Atmos' | 'WAV';
  sampleRateHz: number;
  bitDepth: number;
  channels: number;
  channelLayout: '2.0' | '5.1' | '7.1.4';
  isDsd: boolean;
  dsdRateMultiplier?: 64 | 128 | 256 | 512;
  isAtmos: boolean;
  bpm: number;
  musicalKey: string;
  dynamicRangeDr: number;
  integratedLufs: number;
  truePeakDbtp: number;
  replayGainTrackDb: number;
  mbidRecording: string;
  artworkTheme: 'cobalt' | 'obsidian-gold' | 'emerald-prism' | 'crimson-vinyl' | 'amber-tape' | 'slate-mono';
  coverArtUrl?: string;
  isFavorite?: boolean;
  playCount?: number;
  lastPlayedAt?: number;
  waveformPeaks: number[];
}

export interface UserPlaylist {
  id: string;
  name: string;
  trackIds: string[];
  createdAtMs: number;
  updatedAtMs: number;
}

export interface DacProbeReport {
  alsaId: string;
  probedAtMs: number;
  procAsoundStream0: string;
  dbusReservationOk: boolean;
  rtkitPriorityOk: boolean;
  nativeDsdSupported: boolean;
  dopSupported: boolean;
  verifiedRatesHz: number[];
  latencyFloorMs: number;
  notes: string[];
}

export interface ScanJobId {
  jobId: string;
  paths: string[];
  discoveredFiles: number;
  cueSheetsSplit: number;
  startedAtMs: number;
}

export interface SyncedLyricLine {
  timeMs: number;
  text: string;
}

export interface LyricsPayload {
  trackId: string;
  source: string;
  cachedInSqlite: boolean;
  lines: SyncedLyricLine[];
}

export interface GeminiApiKeyStatus {
  configured: boolean;
  maskedKey: string | null;
  storageBackend: 'ubuntu_secret_service' | 'stub_memory';
  updatedAtMs: number | null;
}

export interface TooltipExplanation {
  term: string;
  title: string;
  summary: string;
  technicalNote: string;
  source: 'builtin_reference' | 'gemini_assisted';
}

export interface MetadataEnrichRequest {
  useAcoustId: boolean;
  fetchCoverArt: boolean;
  fetchSyncedLyrics: boolean;
  respectRateLimits: boolean;
}

export interface MetadataEnrichResult {
  trackId: string;
  addonId: string;
  status: 'matched' | 'rate_limited_backoff' | 'not_found';
  acoustIdConfidencePct: number;
  mbidRecording: string | null;
  mbidRelease: string | null;
  proposedFields: Record<string, string>;
  rateLimitNote: string;
  executedAtMs: number;
}

export interface LibraryFolder {
  id: string;
  path: string;
  trackCount: number;
  watchEnabled: boolean;
  lastScannedAt?: number;
}

export interface OnboardingStatus {
  completed: boolean;
  folderCount: number;
  trackCount: number;
  defaultMusicDirExists: boolean;
  defaultMusicDirPath?: string;
}

export interface ScanProgressEvent {
  jobId: string;
  currentDirectory: string;
  filesScanned: number;
  tracksAdded: number;
  isComplete: boolean;
  errorMessage?: string;
}

export interface CredentialStatus {
  provider: string;
  configured: boolean;
  maskedHint?: string;
  storageBackend: string;
  updatedAtMs?: number;
}

export interface CredentialCheckResult {
  provider: string;
  valid: boolean;
  message: string;
  checkedAtMs: number;
}

export type TransportCommand =
  | { type: 'Play'; trackId?: string }
  | { type: 'Pause' }
  | { type: 'Seek'; positionMs: number }
  | { type: 'Next' }
  | { type: 'Prev' }
  | { type: 'SetVolume'; volumeNormalized: number }
  | { type: 'ToggleMute' }
  | { type: 'ToggleShuffle' }
  | { type: 'CycleRepeat' }
  | { type: 'PlayNext'; trackId: string }
  | { type: 'AddToQueue'; trackIds: string[] }
  | { type: 'RemoveFromQueue'; index: number }
  | { type: 'ReorderQueue'; fromIndex: number; toIndex: number }
  | { type: 'ClearQueue' };

// ============================================================================
// 2. AudioBridge Interface (Implemented by MockAudioBridge & future TauriAudioBridge)
// ============================================================================

export interface EngineSettings {
  ringBufferMb: number;
  gaplessEnabled: boolean;
  mpris2Enabled: boolean;
  minimizeToTray: boolean;
  preventSleep: boolean;
}

export interface AudioBridge {
  listAudioDevices(): Promise<AudioDeviceInfo[]>;
  selectAudioDevice(
    alsaId: string,
    exclusive: boolean,
    bypassLaptop: boolean
  ): Promise<SignalPathState>;
  testDacCapabilities(alsaId: string): Promise<DacProbeReport>;
  setAudioMode(mode: AudioMode): Promise<SignalPathState>;
  updateSpatialConfig(cfg: SpatialConfig): Promise<SignalPathState>;
  transportCommand(cmd: TransportCommand): Promise<PlaybackState>;
  scanLibrary(paths: string[]): Promise<ScanJobId>;
  listStoreAddons(): Promise<AddonCatalogItem[]>;
  installAddon(id: string, approvedPermissions: AddonPermissions): Promise<InstalledAddon>;
  toggleAddonEnabled(id: string, enabled: boolean): Promise<AddonCatalogItem>;
  runAddonAction(addonId: string, action: string, payloadJson: string): Promise<string>;
  generateSmartPlaylist(query: SmartPlaylistQuery): Promise<TrackSummary[]>;
  listTracks(): Promise<TrackSummary[]>;
  getLyrics(trackId: string): Promise<LyricsPayload>;
  getSignalPath(): Promise<SignalPathState>;
  getSpatialConfig(): Promise<SpatialConfig>;
  getPlaybackState(): Promise<PlaybackState>;
  subscribeTelemetry(cb: (frame: TelemetryFrame) => void): () => void;
  subscribeHardwareEvents(cb: (event: HardwareEvent) => void): () => void;

  // Onboarding, Native Folder/File Picker & Library Folder Management
  pickMusicFolder(): Promise<string[] | null>;
  pickSofaFile(): Promise<string | null>;
  getEngineSettings(): Promise<EngineSettings>;
  saveEngineSettings(settings: EngineSettings): Promise<void>;

  // User Playlists & Favorites
  listPlaylists(): Promise<UserPlaylist[]>;
  createPlaylist(name: string): Promise<UserPlaylist>;
  renamePlaylist(id: string, name: string): Promise<void>;
  deletePlaylist(id: string): Promise<void>;
  addTracksToPlaylist(playlistId: string, trackIds: string[]): Promise<void>;
  removeTrackFromPlaylist(playlistId: string, trackId: string): Promise<void>;
  toggleTrackFavorite(trackId: string): Promise<boolean>;
  recordTrackPlay(trackId: string): Promise<void>;
  getOnboardingStatus(): Promise<OnboardingStatus>;
  completeOnboarding(audioMode?: AudioMode): Promise<void>;
  listLibraryFolders(): Promise<LibraryFolder[]>;
  addLibraryFolder(path: string, autoWatch?: boolean): Promise<LibraryFolder>;
  removeLibraryFolder(id: string): Promise<void>;
  setLibraryFolderWatch(id: string, autoWatch: boolean): Promise<void>;
  subscribeScanProgress(cb: (event: ScanProgressEvent) => void): () => void;

  // OS Keyring Secret Storage
  setApiCredential(service: string, secret: string, model?: string): Promise<void>;
  getApiCredentialStatus(service: string): Promise<CredentialStatus>;
  deleteApiCredential(service: string): Promise<void>;
  testApiCredential(service: string, secret?: string): Promise<CredentialCheckResult>;

  // Gemini API Key, Hover Tooltips Explainer, Metadata Enricher, and PipeWire Helper
  getGeminiApiKeyStatus(): Promise<GeminiApiKeyStatus>;
  setGeminiApiKey(apiKey: string): Promise<GeminiApiKeyStatus>;
  clearGeminiApiKey(): Promise<GeminiApiKeyStatus>;
  explainAudioTerm(term: string, contextJson?: string): Promise<TooltipExplanation>;
  enrichTrackMetadata(
    trackId: string,
    options: MetadataEnrichRequest
  ): Promise<MetadataEnrichResult>;
  applyApprovedTagDiff(
    trackId: string,
    approvedFields: Record<string, string>
  ): Promise<TrackSummary>;
  generatePipeWireConfig(
    alsaId?: string,
    ringBufferMb?: number
  ): Promise<{
    pipewireFilePath: string;
    pipewireContent: string;
    wireplumberFilePath: string;
    wireplumberContent: string;
  }>;

  // Hardware & Linux IPC Diagnostic Edge-Case Triggers (available in MockAudioBridge)
  setDeviceDsdMode(alsaId: string, dsdMode: DsdCapability): Promise<SignalPathState>;
  simulateUsbDacPlugIn(autoSwitch: boolean): Promise<{ device: AudioDeviceInfo; signalPath: SignalPathState }>;
  simulateAlsaEbusy(holdingProcess?: string, holdingPid?: number): Promise<SignalPathState>;
  forceClaimDbusReservation(): Promise<SignalPathState>;
  simulateUsbDacHotUnplug(): Promise<SignalPathState>;
  simulateUsbDacReconnect(): Promise<SignalPathState>;
  simulateMusicBrainz503Backoff(): Promise<{ retryAfterMs: number; attempt: number; message: string }>;
}

/**
 * Runtime environment guard for Tauri v2 on Ubuntu (WebKitGTK 4.1).
 * Accepts an optional global object for deterministic unit testing.
 */
export function isTauriRuntime(
  globalObj: Record<string, unknown> | undefined = typeof window !== 'undefined'
    ? (window as unknown as Record<string, unknown>)
    : undefined
): boolean {
  return Boolean(globalObj && '__TAURI_INTERNALS__' in globalObj);
}

/**
 * Factory returning TauriAudioBridge inside Tauri v2 on Ubuntu and MockAudioBridge in non-production
 * browser previews/tests. In production builds (`import.meta.env?.PROD`), missing Tauri IPC throws
 * instead of silently falling back to simulated data.
 */
export function createAudioBridge(
  globalObj?: Record<string, unknown>
): AudioBridge {
  if (isTauriRuntime(globalObj)) {
    return new TauriAudioBridge();
  }
  if (import.meta.env?.PROD) {
    throw new Error(
      'Tauri IPC runtime (__TAURI_INTERNALS__) is unavailable in production; refusing to fall back to MockAudioBridge.'
    );
  }
  return new MockAudioBridge();
}

export const audioBridge: AudioBridge = createAudioBridge();
