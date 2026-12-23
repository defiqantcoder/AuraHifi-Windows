//! Hardware audio device capability enumeration and hotplug monitoring.
//!
//! - On **Windows**: Uses Windows Core Audio (`IMMDeviceEnumerator`, `IPropertyStore`,
//!   `IAudioClient::IsFormatSupported`) to discover active audio render endpoints, probe exact
//!   WASAPI Exclusive sample rates and bit depths, classify USB DACs vs HDMI/DisplayPort vs
//!   built-in speakers, and monitor live device connect/disconnect events via COM
//!   `IMMNotificationClient` with zero fallback to internal laptop speakers.
//! - On **Linux**: Parses `/proc/asound/cards` + `/proc/asound/card<N>/stream0` and monitors
//!   `udev` subsystem `sound`.

use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::models::{
    AudioDeviceInfo, DsdCapability, HardwareEvent, PlaybackStatus, ReservationStatus,
    SignalPathError, SignalPathErrorCode, TransportType,
};
use crate::state::{now_ms, AppState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlsaCardEntry {
    pub card_index: u32,
    pub alsa_short_name: String,
    pub driver: String,
    pub short_desc: String,
    pub long_desc: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stream0Capabilities {
    pub usb_vid_pid: Option<String>,
    pub supported_sample_rates: Vec<u32>,
    pub supported_bit_depths: Vec<u16>,
    pub pcm_formats: Vec<String>,
    pub native_dsd_formats: Vec<String>,
    pub dsd_capability: Option<DsdCapability>,
    pub max_dsd_multiplier: Option<u16>,
}

/// Parses `/proc/asound/cards` into structured card entries.
pub fn parse_proc_asound_cards(contents: &str) -> Vec<AlsaCardEntry> {
    let mut entries = Vec::new();
    let lines: Vec<&str> = contents.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim_start();
        if let Some(bracket_start) = line.find('[') {
            let idx_str = line[..bracket_start].trim();
            if let Ok(card_index) = idx_str.parse::<u32>() {
                if let Some(bracket_end) = line[bracket_start..].find(']') {
                    let alsa_short_name = line[bracket_start + 1..bracket_start + bracket_end]
                        .trim()
                        .to_string();
                    let rest = line[bracket_start + bracket_end + 1..].trim();
                    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
                    let (driver, short_desc) = match rest.split_once(" - ") {
                        Some((d, s)) => (d.trim().to_string(), s.trim().to_string()),
                        None => (rest.to_string(), alsa_short_name.clone()),
                    };

                    let long_desc = if i + 1 < lines.len()
                        && (lines[i + 1].starts_with("  ") || lines[i + 1].starts_with('\t'))
                    {
                        i += 1;
                        lines[i].trim().to_string()
                    } else {
                        short_desc.clone()
                    };

                    entries.push(AlsaCardEntry {
                        card_index,
                        alsa_short_name,
                        driver,
                        short_desc,
                        long_desc,
                    });
                }
            }
        }
        i += 1;
    }

    entries
}

/// Parses `/proc/asound/card<N>/stream0` for playback sample rates, PCM formats, and native DSD.
pub fn parse_stream0(contents: &str) -> Stream0Capabilities {
    let mut rates = BTreeSet::<u32>::new();
    let mut bit_depths = BTreeSet::<u16>::new();
    let mut pcm_formats = BTreeSet::<String>::new();
    let mut native_dsd_formats = BTreeSet::<String>::new();
    let mut usb_vid_pid = None;
    let mut in_playback = false;
    let mut saw_playback_header = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();

        if usb_vid_pid.is_none() && line.contains("usb-") {
            if let Some(at_idx) = line.find("at usb-") {
                let tail = &line[at_idx + 3..];
                let token = tail.split(',').next().unwrap_or(tail).trim();
                usb_vid_pid = Some(token.to_string());
            }
        }

        if line.eq_ignore_ascii_case("Playback:") {
            in_playback = true;
            saw_playback_header = true;
            continue;
        }
        if line.eq_ignore_ascii_case("Capture:") {
            in_playback = false;
            continue;
        }

        if saw_playback_header && !in_playback {
            continue;
        }

        if let Some(fmt_rest) = line.strip_prefix("Format:") {
            let fmt = fmt_rest.trim();
            if fmt.contains("SPECIAL") || fmt.contains("DSD_U32") || fmt.contains("DSD_U16") {
                native_dsd_formats.insert(fmt.to_string());
            } else {
                pcm_formats.insert(fmt.to_string());
                if fmt.contains("S16") {
                    bit_depths.insert(16);
                }
                if fmt.contains("S24") {
                    bit_depths.insert(24);
                }
                if fmt.contains("S32") || fmt.contains("FLOAT") {
                    bit_depths.insert(32);
                }
            }
        }

        if let Some(bits_rest) = line.strip_prefix("Bits:") {
            if let Ok(bits) = bits_rest.trim().parse::<u16>() {
                if matches!(bits, 16 | 24 | 32) {
                    bit_depths.insert(bits);
                }
            }
        }

        if let Some(rates_rest) = line.strip_prefix("Rates:") {
            let cleaned = rates_rest.replace("continuous", "");
            if cleaned.contains('-') {
                let parts: Vec<u32> = cleaned
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| s.parse::<u32>().ok())
                    .collect();
                if parts.len() >= 2 {
                    let (min_r, max_r) = (parts[0], parts[1]);
                    for &std_r in &[
                        44100_u32, 48000, 88200, 96000, 176400, 192000, 352800, 384000, 705600,
                        768000,
                    ] {
                        if std_r >= min_r && std_r <= max_r {
                            rates.insert(std_r);
                        }
                    }
                }
            } else {
                for tok in cleaned.split(|c: char| c == ',' || c.is_whitespace()) {
                    if let Ok(r) = tok.trim().parse::<u32>() {
                        if r >= 8000 {
                            rates.insert(r);
                        }
                    }
                }
            }
        }
    }

    let max_rate = rates.iter().copied().max().unwrap_or(0);
    let (dsd_capability, max_dsd_multiplier) = if !native_dsd_formats.is_empty() {
        let mult = if max_rate >= 705600 {
            Some(512)
        } else if max_rate >= 352800 {
            Some(256)
        } else if max_rate >= 176400 {
            Some(128)
        } else {
            Some(64)
        };
        (Some(DsdCapability::Native), mult)
    } else if max_rate >= 176400 && bit_depths.contains(&24) {
        let mult = if max_rate >= 705600 {
            Some(256)
        } else if max_rate >= 352800 {
            Some(128)
        } else {
            Some(64)
        };
        (Some(DsdCapability::Dop), mult)
    } else if !rates.is_empty() {
        (Some(DsdCapability::PcmFallback), None)
    } else {
        (None, None)
    };

    Stream0Capabilities {
        usb_vid_pid,
        supported_sample_rates: rates.into_iter().collect(),
        supported_bit_depths: bit_depths.into_iter().collect(),
        pcm_formats: pcm_formats.into_iter().collect(),
        native_dsd_formats: native_dsd_formats.into_iter().collect(),
        dsd_capability,
        max_dsd_multiplier,
    }
}

/// Applies live device diff to `AppState`, enforcing safe-pause-on-unplug with zero fallback
/// to internal laptop speakers.
async fn reconcile_hotplug_devices(
    app_state: &AppState,
    live_devices: Vec<AudioDeviceInfo>,
    has_add: bool,
    has_remove: bool,
    subsystem_label: &str,
) {
    let mut guard = app_state.inner.write().await;

    if has_remove {
        if let Some(active_id) = guard.active_device_id.clone() {
            let still_present = live_devices.iter().any(|d| d.alsa_id == active_id);
            if !still_present {
                app_state.audio_engine.signal_unplug_halt();
                guard.playback.status = PlaybackStatus::Paused;
                if let Some(prev_res) = guard.dbus_reservation.take() {
                    tokio::spawn(async move {
                        let _ = prev_res.release().await;
                    });
                }
                let display_name = guard
                    .devices
                    .iter()
                    .find(|d| d.alsa_id == active_id)
                    .map(|d| d.display_name.clone())
                    .unwrap_or_else(|| active_id.clone());

                guard.active_error = Some(SignalPathError {
                    code: SignalPathErrorCode::DacHotUnplugged,
                    title: "USB DAC Disconnected — Safely Paused".into(),
                    message: format!(
                        "{display_name} unplugged. Zero audio leaked to laptop speakers."
                    ),
                    technical_detail: format!("{subsystem_label} remove on {active_id}"),
                    recovery_action_label: "Reconnect DAC".into(),
                    retry_after_ms: None,
                    holding_pid: None,
                    holding_process_name: None,
                });

                guard.emit_hardware_event(HardwareEvent::DacDisconnectedPaused {
                    timestamp_ms: now_ms(),
                    alsa_id: active_id,
                    display_name: display_name.clone(),
                    fallback_to_internal_speakers: false,
                    message: format!("{display_name} disconnected — playback paused cleanly."),
                });
                let sp = guard.build_signal_path();
                guard.emit_hardware_event(HardwareEvent::SignalPathChanged {
                    timestamp_ms: now_ms(),
                    integrity: sp.integrity,
                    summary: sp.summary_label,
                });
            }
        }
    }

    if has_add {
        for dev in &live_devices {
            let is_new = !guard.devices.iter().any(|d| d.alsa_id == dev.alsa_id);
            if dev.transport_type == TransportType::Usb && is_new {
                guard.emit_hardware_event(HardwareEvent::DacConnected {
                    timestamp_ms: now_ms(),
                    alsa_id: dev.alsa_id.clone(),
                    display_name: dev.display_name.clone(),
                    message: format!(
                        "USB DAC detected via {subsystem_label}: {} ({})",
                        dev.display_name, dev.alsa_id
                    ),
                });

                let current_is_internal = guard
                    .active_device()
                    .map(|d| d.is_isolated_internal)
                    .unwrap_or(true);
                let is_halted = guard.active_error.as_ref().map(|e| e.code)
                    == Some(SignalPathErrorCode::DacHotUnplugged);

                if guard.active_device_id.is_none() || current_is_internal || is_halted {
                    guard.active_device_id = Some(dev.alsa_id.clone());
                    guard.active_error = None;
                    app_state.audio_engine.clear_unplug_halt();
                    let sp = guard.build_signal_path();
                    guard.emit_hardware_event(HardwareEvent::SignalPathChanged {
                        timestamp_ms: now_ms(),
                        integrity: sp.integrity,
                        summary: sp.summary_label.clone(),
                    });
                }
            }
        }

        if let Some(active_id) = guard.active_device_id.clone() {
            let now_present = live_devices.iter().any(|d| d.alsa_id == active_id);
            if now_present
                && guard.active_error.as_ref().map(|e| e.code)
                    == Some(SignalPathErrorCode::DacHotUnplugged)
            {
                guard.active_error = None;
                app_state.audio_engine.clear_unplug_halt();
                let sp = guard.build_signal_path();
                guard.emit_hardware_event(HardwareEvent::SignalPathChanged {
                    timestamp_ms: now_ms(),
                    integrity: sp.integrity,
                    summary: sp.summary_label.clone(),
                });
            }
        }
    }

    if has_remove || !live_devices.is_empty() {
        guard.devices = live_devices;
    }
}

// ============================================================================
// Windows WASAPI / Core Audio Device Enumeration & IMMNotificationClient
// ============================================================================

#[cfg(target_os = "windows")]
mod windows_audio_monitor {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use windows::Win32::Devices::FunctionDiscovery::{
        PKEY_DeviceInterface_FriendlyName, PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName,
    };
    use windows::Win32::Media::Audio::{
        eRender, DigitalAudioDisplayDevice, EDataFlow, ERole, IAudioClient, IMMDevice,
        IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
        PKEY_AudioEndpoint_FormFactor, AUDCLNT_SHAREMODE_EXCLUSIVE, DEVICE_STATE,
        DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantToStringAlloc, PropVariantToUInt32WithDefault,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows_core::{implement, Result as WinResult, PCWSTR};

    static MONITOR_SHUTDOWN: AtomicBool = AtomicBool::new(false);

    /// Signals the Windows Core Audio hotplug monitor loop to exit cleanly.
    pub fn shutdown_windows_device_monitor() {
        MONITOR_SHUTDOWN.store(true, Ordering::Release);
    }

    fn read_prop_string(
        store: &IPropertyStore,
        key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> Option<String> {
        unsafe {
            let pv = store.GetValue(key).ok()?;
            let pwstr = PropVariantToStringAlloc(&pv as *const _).ok()?;
            let s = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        }
    }

    fn read_prop_u32(
        store: &IPropertyStore,
        key: &windows::Win32::Foundation::PROPERTYKEY,
        default_val: u32,
    ) -> u32 {
        unsafe {
            match store.GetValue(key) {
                Ok(pv) => PropVariantToUInt32WithDefault(&pv as *const _, default_val),
                Err(_) => default_val,
            }
        }
    }

    fn make_probe_wfx(rate: u32, container_bits: u16, valid_bits: u16) -> WAVEFORMATEXTENSIBLE {
        let channels: u16 = 2;
        let block_align = channels * (container_bits / 8);
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * (block_align as u32),
                nBlockAlign: block_align,
                wBitsPerSample: container_bits,
                cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                    - std::mem::size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: 0x3,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        }
    }

    fn probe_device_exclusive_caps(device: &IMMDevice) -> (Vec<u32>, Vec<u16>) {
        let Ok(audio_client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) })
        else {
            return (vec![44100, 48000], vec![16, 24]);
        };

        let mut rates = BTreeSet::<u32>::new();
        let mut depths = BTreeSet::<u16>::new();

        let test_rates = [
            44100_u32, 48000, 88200, 96000, 176400, 192000, 352800, 384000,
        ];
        let test_depths: [(u16, u16, u16); 4] =
            [(16, 16, 16), (32, 24, 24), (24, 24, 24), (32, 32, 32)];

        for &rate in &test_rates {
            let mut rate_ok = false;
            for &(container_bits, valid_bits, logical_depth) in &test_depths {
                let wfx = make_probe_wfx(rate, container_bits, valid_bits);
                let hr = unsafe {
                    audio_client.IsFormatSupported(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        &wfx.Format as *const WAVEFORMATEX,
                        None,
                    )
                };
                if hr.is_ok() {
                    rate_ok = true;
                    depths.insert(logical_depth);
                }
            }
            if rate_ok {
                rates.insert(rate);
            }
        }

        if rates.is_empty() {
            // Fall back to shared mix format rate if exclusive probe was rejected
            if let Ok(mix_ptr) = unsafe { audio_client.GetMixFormat() } {
                if !mix_ptr.is_null() {
                    let sr = unsafe { (*mix_ptr).nSamplesPerSec };
                    if sr >= 8000 {
                        rates.insert(sr);
                    }
                    unsafe { CoTaskMemFree(Some(mix_ptr as *const _)) };
                }
            }
        }

        if rates.is_empty() {
            rates.insert(44100);
            rates.insert(48000);
        }
        if depths.is_empty() {
            depths.insert(16);
            depths.insert(24);
        }

        (rates.into_iter().collect(), depths.into_iter().collect())
    }

    fn classify_windows_endpoint(
        friendly_name: &str,
        iface_name: &str,
        device_desc: &str,
        form_factor: u32,
    ) -> (TransportType, bool) {
        let combined = format!("{friendly_name} {iface_name} {device_desc}").to_lowercase();
        if form_factor == DigitalAudioDisplayDevice.0 as u32
            || combined.contains("hdmi")
            || combined.contains("displayport")
            || combined.contains("nvidia high definition")
            || combined.contains("amd high definition")
            || combined.contains("intel(r) display audio")
        {
            return (TransportType::Hdmi, false);
        }

        let looks_usb = combined.contains("usb")
            || combined.contains("dac")
            || combined.contains("xmos")
            || combined.contains("schiit")
            || combined.contains("ifi")
            || combined.contains("topping")
            || combined.contains("fiio")
            || combined.contains("smsl")
            || combined.contains("chord")
            || combined.contains("focusrite")
            || combined.contains("motu")
            || combined.contains("rme")
            || combined.contains("audioquest")
            || combined.contains("dragonfly")
            || combined.contains("sound blaster");

        if looks_usb {
            return (TransportType::Usb, false);
        }

        let looks_internal = combined.contains("realtek")
            || combined.contains("intel smart sound")
            || combined.contains("high definition audio")
            || combined.contains("conexant")
            || combined.contains("cirrus")
            || combined.contains("laptop")
            || combined.contains("internal");

        if looks_internal {
            (TransportType::Internal, true)
        } else {
            // Treat unknown external headphones/interfaces as non-isolated selectable endpoints
            (TransportType::Usb, false)
        }
    }

    fn make_short_id(transport: TransportType, name: &str, idx: u32) -> String {
        let cleaned: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(14)
            .collect();
        let slug = if cleaned.is_empty() {
            format!("DAC{idx}")
        } else {
            cleaned
        };
        match transport {
            TransportType::Hdmi => format!("hdmi:{slug}"),
            TransportType::Usb | TransportType::Internal => format!("wasapi:{slug}"),
        }
    }

    pub fn enumerate_windows_devices() -> Vec<AudioDeviceInfo> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_hr.is_ok();

        let result = (|| -> Vec<AudioDeviceInfo> {
            let Ok(enumerator) = (unsafe {
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            }) else {
                return Vec::new();
            };

            let Ok(collection) =
                (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
            else {
                return Vec::new();
            };

            let count = unsafe { collection.GetCount() }.unwrap_or(0);
            let mut devices = Vec::with_capacity(count as usize);

            for idx in 0..count {
                let Ok(device) = (unsafe { collection.Item(idx) }) else {
                    continue;
                };
                let Ok(raw_id_pwstr) = (unsafe { device.GetId() }) else {
                    continue;
                };
                let raw_id = unsafe { raw_id_pwstr.to_string() }.unwrap_or_default();
                unsafe { CoTaskMemFree(Some(raw_id_pwstr.0 as *const _)) };
                if raw_id.is_empty() {
                    continue;
                }

                let (friendly_name, iface_name, device_desc, form_factor) =
                    match unsafe { device.OpenPropertyStore(STGM_READ) } {
                        Ok(store) => (
                            read_prop_string(&store, &PKEY_Device_FriendlyName)
                                .unwrap_or_else(|| format!("Windows Audio Device #{idx}")),
                            read_prop_string(&store, &PKEY_DeviceInterface_FriendlyName)
                                .unwrap_or_default(),
                            read_prop_string(&store, &PKEY_Device_DeviceDesc).unwrap_or_default(),
                            read_prop_u32(&store, &PKEY_AudioEndpoint_FormFactor, 0),
                        ),
                        Err(_) => (
                            format!("Windows Audio Device #{idx}"),
                            String::new(),
                            String::new(),
                            0,
                        ),
                    };

                let (transport_type, is_isolated_internal) = classify_windows_endpoint(
                    &friendly_name,
                    &iface_name,
                    &device_desc,
                    form_factor,
                );
                let (supported_sample_rates, supported_bit_depths) =
                    probe_device_exclusive_caps(&device);

                let max_rate = supported_sample_rates
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(48000);
                let supports_24_or_32 =
                    supported_bit_depths.contains(&24) || supported_bit_depths.contains(&32);

                let (dsd_capability, max_dsd_multiplier) = if transport_type == TransportType::Usb
                    && max_rate >= 176400
                    && supports_24_or_32
                {
                    let mult = if max_rate >= 705600 {
                        Some(256)
                    } else if max_rate >= 352800 {
                        Some(128)
                    } else {
                        Some(64)
                    };
                    (DsdCapability::Dop, mult)
                } else if transport_type == TransportType::Usb {
                    (DsdCapability::PcmFallback, None)
                } else {
                    (DsdCapability::None, None)
                };

                let alsa_id = if transport_type == TransportType::Hdmi {
                    format!("wasapi:HDMI:{raw_id}")
                } else {
                    format!("wasapi:{raw_id}")
                };
                let short_id = make_short_id(transport_type, &friendly_name, idx);
                let vendor = if !iface_name.is_empty() {
                    iface_name.clone()
                } else {
                    "Windows Core Audio".into()
                };
                let dac_chipset = if is_isolated_internal {
                    format!("{vendor} · WASAPI (Isolated by Policy)")
                } else if transport_type == TransportType::Hdmi {
                    format!("{vendor} · WASAPI HDMI / IEC 61937")
                } else {
                    format!("{vendor} · WASAPI Exclusive")
                };

                devices.push(AudioDeviceInfo {
                    alsa_id,
                    short_id,
                    card_index: idx,
                    vendor,
                    display_name: friendly_name,
                    usb_vid_pid: if transport_type == TransportType::Usb {
                        Some("WASAPI UAC2 Endpoint".into())
                    } else {
                        None
                    },
                    transport_type,
                    supported_sample_rates,
                    supported_bit_depths,
                    dsd_capability,
                    max_dsd_multiplier,
                    reservation_status: ReservationStatus::Available,
                    holding_process: None,
                    holding_pid: None,
                    is_isolated_internal,
                    supports_hardware_volume: is_isolated_internal,
                    iec958_passthrough: transport_type == TransportType::Hdmi,
                    stream0_path: Some(format!("WASAPI\\{raw_id}")),
                    dac_chipset,
                });
            }

            devices
        })();

        if com_initialized {
            unsafe { CoUninitialize() };
        }
        result
    }

    #[implement(IMMNotificationClient)]
    struct WasapiHotplugClient {
        added: Arc<AtomicBool>,
        removed: Arc<AtomicBool>,
    }

    impl IMMNotificationClient_Impl for WasapiHotplugClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            dwnewstate: DEVICE_STATE,
        ) -> WinResult<()> {
            if dwnewstate == DEVICE_STATE_ACTIVE {
                self.added.store(true, Ordering::Release);
            } else {
                self.removed.store(true, Ordering::Release);
            }
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            self.added.store(true, Ordering::Release);
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            self.removed.store(true, Ordering::Release);
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            _flow: EDataFlow,
            _role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> WinResult<()> {
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &windows::Win32::Foundation::PROPERTYKEY,
        ) -> WinResult<()> {
            Ok(())
        }
    }

    pub fn spawn_windows_device_monitor(app_state: AppState) {
        MONITOR_SHUTDOWN.store(false, Ordering::Release);
        let _ = thread::Builder::new()
            .name("aurahifi-wasapi-hotplug".into())
            .spawn(move || {
                let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let com_initialized = com_hr.is_ok();

                let Ok(enumerator) = (unsafe {
                    CoCreateInstance::<_, IMMDeviceEnumerator>(
                        &MMDeviceEnumerator,
                        None,
                        CLSCTX_ALL,
                    )
                }) else {
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    return;
                };

                let added = Arc::new(AtomicBool::new(false));
                let removed = Arc::new(AtomicBool::new(false));

                let client: IMMNotificationClient = WasapiHotplugClient {
                    added: added.clone(),
                    removed: removed.clone(),
                }
                .into();

                let registered =
                    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok();
                if !registered {
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    return;
                }

                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    return;
                };

                while !MONITOR_SHUTDOWN.load(Ordering::Acquire) {
                    let has_add = added.swap(false, Ordering::AcqRel);
                    let has_remove = removed.swap(false, Ordering::AcqRel);
                    if has_add || has_remove {
                        // Brief settle delay for Windows Audio Endpoint Builder
                        thread::sleep(Duration::from_millis(150));
                        if MONITOR_SHUTDOWN.load(Ordering::Acquire) {
                            break;
                        }
                        let live_devices = enumerate_windows_devices();
                        rt.block_on(reconcile_hotplug_devices(
                            &app_state,
                            live_devices,
                            has_add,
                            has_remove,
                            "WASAPI PnP",
                        ));
                    } else {
                        thread::sleep(Duration::from_millis(200));
                    }
                }

                let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
            });
    }
}

#[cfg(target_os = "linux")]
fn classify_transport(entry: &AlsaCardEntry, has_stream0: bool) -> (TransportType, bool) {
    let driver_l = entry.driver.to_lowercase();
    let desc_l = entry.long_desc.to_lowercase();
    let name_l = entry.alsa_short_name.to_lowercase();

    if driver_l.contains("usb") || has_stream0 {
        (TransportType::Usb, false)
    } else if driver_l.contains("hdmi")
        || name_l.contains("hdmi")
        || name_l.contains("nvidia")
        || desc_l.contains("hdmi")
    {
        (TransportType::Hdmi, false)
    } else {
        (TransportType::Internal, true)
    }
}

/// Enumerates live audio hardware devices (Windows Core Audio WASAPI endpoints on Windows,
/// `/proc/asound` cards + `stream0` on Linux).
#[cfg(target_os = "windows")]
pub fn enumerate_audio_devices() -> Vec<AudioDeviceInfo> {
    windows_audio_monitor::enumerate_windows_devices()
}

/// Enumerates live Linux ALSA devices from `/proc/asound/cards` and `stream0`.
#[cfg(target_os = "linux")]
pub fn enumerate_audio_devices() -> Vec<AudioDeviceInfo> {
    let Ok(cards_text) = fs::read_to_string("/proc/asound/cards") else {
        return Vec::new();
    };

    let entries = parse_proc_asound_cards(&cards_text);
    let mut devices = Vec::with_capacity(entries.len());

    for entry in entries {
        let stream0_path = format!("/proc/asound/card{}/stream0", entry.card_index);
        let stream0_contents = fs::read_to_string(&stream0_path).ok();
        let has_stream0 = stream0_contents.is_some();
        let caps = stream0_contents
            .as_deref()
            .map(parse_stream0)
            .unwrap_or_default();

        let (transport_type, is_isolated_internal) = classify_transport(&entry, has_stream0);

        let alsa_id = if transport_type == TransportType::Hdmi {
            format!("hdmi:CARD={},DEV=0", entry.alsa_short_name)
        } else {
            format!("hw:CARD={},DEV=0", entry.alsa_short_name)
        };
        let short_id = if transport_type == TransportType::Hdmi {
            format!("hdmi:{}", entry.alsa_short_name)
        } else {
            format!("hw:{}", entry.alsa_short_name)
        };

        let usbid_path = format!("/proc/asound/card{}/usbid", entry.card_index);
        let usb_vid_pid = fs::read_to_string(&usbid_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or(caps.usb_vid_pid);

        let supported_sample_rates = if !caps.supported_sample_rates.is_empty() {
            caps.supported_sample_rates
        } else if transport_type == TransportType::Hdmi {
            vec![44100, 48000, 88200, 96000, 176400, 192000]
        } else {
            vec![44100, 48000]
        };

        let supported_bit_depths = if !caps.supported_bit_depths.is_empty() {
            caps.supported_bit_depths
        } else {
            vec![16, 24]
        };

        let dsd_capability =
            caps.dsd_capability
                .unwrap_or(if transport_type == TransportType::Usb {
                    DsdCapability::PcmFallback
                } else {
                    DsdCapability::None
                });

        let dac_chipset = if !caps.native_dsd_formats.is_empty() {
            format!(
                "{} · Native DSD ({})",
                entry.driver,
                caps.native_dsd_formats.join(", ")
            )
        } else if is_isolated_internal {
            format!("{} (Isolated by Policy)", entry.driver)
        } else {
            entry.driver.clone()
        };

        devices.push(AudioDeviceInfo {
            alsa_id,
            short_id,
            card_index: entry.card_index,
            vendor: entry.driver.clone(),
            display_name: if entry.short_desc.is_empty() {
                entry.alsa_short_name.clone()
            } else {
                entry.short_desc.clone()
            },
            usb_vid_pid,
            transport_type,
            supported_sample_rates,
            supported_bit_depths,
            dsd_capability,
            max_dsd_multiplier: caps.max_dsd_multiplier,
            reservation_status: ReservationStatus::Available,
            holding_process: None,
            holding_pid: None,
            is_isolated_internal,
            supports_hardware_volume: is_isolated_internal,
            iec958_passthrough: transport_type == TransportType::Hdmi,
            stream0_path: if Path::new(&stream0_path).exists() {
                Some(stream0_path)
            } else {
                None
            },
            dac_chipset,
        });
    }

    devices
}

/// Spawns the OS audio hotplug monitor (`IMMNotificationClient` on Windows, `udev` on Linux).
#[cfg(target_os = "windows")]
pub fn spawn_udev_monitor(app_state: AppState) {
    windows_audio_monitor::spawn_windows_device_monitor(app_state);
}

/// Signals the background audio hotplug monitor to stop cleanly.
#[cfg(target_os = "windows")]
pub fn shutdown_device_monitor() {
    windows_audio_monitor::shutdown_windows_device_monitor();
}

/// Signals the background audio hotplug monitor to stop cleanly (no-op on non-Windows).
#[cfg(not(target_os = "windows"))]
pub fn shutdown_device_monitor() {}

/// Spawns a background OS thread monitoring Linux `udev` subsystem `sound` for USB DAC hotplug.
#[cfg(target_os = "linux")]
pub fn spawn_udev_monitor(app_state: AppState) {
    let _ = thread::Builder::new()
        .name("aurahifi-udev-sound".into())
        .spawn(move || {
            let Ok(builder) = udev::MonitorBuilder::new() else {
                return;
            };
            let Ok(builder) = builder.match_subsystem("sound") else {
                return;
            };
            let Ok(socket) = builder.listen() else {
                return;
            };

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(rt) = rt else {
                return;
            };

            loop {
                let mut has_add = false;
                let mut has_remove = false;
                for event in socket.iter() {
                    let action = event.action().and_then(|a| a.to_str()).unwrap_or("");
                    if action == "add" {
                        has_add = true;
                    } else if action == "remove" {
                        has_remove = true;
                    }
                }

                if has_add || has_remove {
                    thread::sleep(Duration::from_millis(120));
                    let live_devices = enumerate_audio_devices();
                    rt.block_on(reconcile_hotplug_devices(
                        &app_state,
                        live_devices,
                        has_add,
                        has_remove,
                        "udev",
                    ));
                } else {
                    thread::sleep(Duration::from_millis(250));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_asound_cards_usb_hda_and_hdmi() {
        let sample = r#" 0 [sofhdadsp      ]: sof-hda-dsp - sof-hda-dsp
                      HP-HPEnvyx3602_in_1Laptop14_es0xxx
 1 [NVidia         ]: HDA-Intel - HDA NVidia
                      HDA NVidia at 0xa4000000 irq 17
 2 [Bifrost2       ]: USB-Audio - Schiit Bifrost 2/64
                      Schiit Audio Schiit Bifrost 2/64 at usb-0000:00:14.0-2, high speed
"#;
        let cards = parse_proc_asound_cards(sample);
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].card_index, 0);
        assert_eq!(cards[0].alsa_short_name, "sofhdadsp");
        assert_eq!(cards[2].card_index, 2);
        assert_eq!(cards[2].alsa_short_name, "Bifrost2");
        assert_eq!(cards[2].driver, "USB-Audio");
        assert_eq!(cards[2].short_desc, "Schiit Bifrost 2/64");
    }

    #[test]
    fn parses_stream0_rates_and_native_dsd_u32_be() {
        let stream0 = r#"iFi (by AMR) iFi (by AMR) HD+ USB Audio at usb-0000:00:14.0-3, high speed : USB Audio

Playback:
  Status: Stop
  Interface 1
    Altset 1
    Format: S32_LE
    Channels: 2
    Bits: 32
    Rates: 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000
  Interface 1
    Altset 2
    Format: SPECIAL DSD_U32_BE
    Channels: 2
    Rates: 44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000
Capture:
  Status: Stop
  Interface 2
    Altset 1
    Format: S16_LE
    Rates: 48000
"#;
        let caps = parse_stream0(stream0);
        assert_eq!(
            caps.supported_sample_rates,
            vec![44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000]
        );
        assert!(caps.supported_bit_depths.contains(&32));
        assert_eq!(caps.dsd_capability, Some(DsdCapability::Native));
        assert_eq!(caps.max_dsd_multiplier, Some(256));
        assert!(caps
            .native_dsd_formats
            .iter()
            .any(|f| f.contains("DSD_U32_BE")));
    }
}
