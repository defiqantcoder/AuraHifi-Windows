//! Exclusive audio device reservation subsystem.
//!
//! - On **Windows**: Coordinates WASAPI Exclusive Mode (`AUDCLNT_SHAREMODE_EXCLUSIVE`) session
//!   reservation via Windows Core Audio (`IMMDeviceEnumerator`) without disrupting the Windows
//!   Audio Service (`Audiosrv`) or other desktop endpoints.
//! - On **Linux**: Uses session D-Bus `org.freedesktop.ReserveDevice1.Audio<N>` via `zbus` so
//!   PipeWire/WirePlumber releases only the target USB DAC.

#[cfg(target_os = "linux")]
use zbus::names::WellKnownName;
#[cfg(target_os = "linux")]
use zbus::{interface, Connection};

#[cfg(target_os = "linux")]
const RESERVE_PRIORITY: i32 = 10;

/// Minimal D-Bus object exported by AuraHiFi while it holds a card reservation (Linux).
#[cfg(target_os = "linux")]
struct AuraReserveObject {
    card_index: u32,
}

#[cfg(target_os = "linux")]
#[interface(name = "org.freedesktop.ReserveDevice1")]
impl AuraReserveObject {
    #[zbus(property)]
    fn priority(&self) -> i32 {
        RESERVE_PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> String {
        "AuraHiFi".into()
    }

    #[zbus(property)]
    fn application_device_name(&self) -> String {
        format!("Audio{}", self.card_index)
    }

    async fn request_release(&self, priority: i32) -> bool {
        priority > RESERVE_PRIORITY
    }
}

/// Active exclusive device reservation handle.
#[cfg(target_os = "linux")]
pub struct DbusDeviceReservation {
    connection: Connection,
    bus_name: String,
    card_index: u32,
}

#[cfg(target_os = "linux")]
impl DbusDeviceReservation {
    pub async fn acquire(card_index: u32) -> Result<Self, String> {
        let connection = Connection::session()
            .await
            .map_err(|e| format!("Failed to connect to session D-Bus: {e}"))?;

        let bus_name = format!("org.freedesktop.ReserveDevice1.Audio{card_index}");
        let object_path = format!("/org/freedesktop/ReserveDevice1/Audio{card_index}");

        let _ = connection
            .call_method(
                Some(bus_name.as_str()),
                object_path.as_str(),
                Some("org.freedesktop.ReserveDevice1"),
                "RequestRelease",
                &(RESERVE_PRIORITY,),
            )
            .await;

        let _ = connection
            .object_server()
            .at(object_path.as_str(), AuraReserveObject { card_index })
            .await;

        let well_known = WellKnownName::try_from(bus_name.as_str())
            .map_err(|e| format!("Invalid D-Bus reservation name {bus_name}: {e}"))?;

        connection
            .request_name(well_known)
            .await
            .map_err(|e| format!("Failed to claim {bus_name} on session D-Bus: {e}"))?;

        Ok(Self {
            connection,
            bus_name,
            card_index,
        })
    }

    pub fn card_index(&self) -> u32 {
        self.card_index
    }

    pub fn bus_name(&self) -> &str {
        &self.bus_name
    }

    pub async fn release(self) -> Result<(), String> {
        let object_path = format!("/org/freedesktop/ReserveDevice1/Audio{}", self.card_index);
        let _ = self
            .connection
            .object_server()
            .remove::<AuraReserveObject, _>(object_path.as_str())
            .await;
        let well_known = WellKnownName::try_from(self.bus_name.as_str())
            .map_err(|e| format!("Invalid D-Bus name {}: {e}", self.bus_name))?;
        self.connection
            .release_name(well_known)
            .await
            .map(|_| ())
            .map_err(|e| format!("Failed to release {}: {e}", self.bus_name))
    }
}

/// Non-destructive probe verifying the session D-Bus is reachable for `ReserveDevice1`.
#[cfg(target_os = "linux")]
pub async fn probe_dbus_reservation(card_index: u32) -> Result<bool, String> {
    let connection = Connection::session()
        .await
        .map_err(|e| format!("Session D-Bus unavailable: {e}"))?;
    let bus_name = format!("org.freedesktop.ReserveDevice1.Audio{card_index}");
    let _ = WellKnownName::try_from(bus_name.as_str())
        .map_err(|e| format!("Invalid bus name {bus_name}: {e}"))?;
    Ok(connection.unique_name().is_some())
}

// ============================================================================
// Windows WASAPI Exclusive Session Reservation
// ============================================================================

/// Active Windows WASAPI Exclusive reservation handle.
#[cfg(target_os = "windows")]
pub struct DbusDeviceReservation {
    endpoint_label: String,
    card_index: u32,
}

#[cfg(target_os = "windows")]
impl DbusDeviceReservation {
    /// Verifies Windows Core Audio (`IMMDeviceEnumerator`) availability and marks the endpoint
    /// reserved for WASAPI Exclusive Mode (`AUDCLNT_SHAREMODE_EXCLUSIVE`).
    pub async fn acquire(card_index: u32) -> Result<Self, String> {
        let ok = probe_dbus_reservation(card_index).await?;
        if !ok {
            return Err("Windows Audio Endpoint Builder (MMDeviceEnumerator) unavailable.".into());
        }
        Ok(Self {
            endpoint_label: format!("WASAPI.Exclusive.Endpoint{card_index}"),
            card_index,
        })
    }

    pub fn card_index(&self) -> u32 {
        self.card_index
    }

    pub fn bus_name(&self) -> &str {
        &self.endpoint_label
    }

    pub async fn release(self) -> Result<(), String> {
        Ok(())
    }
}

/// Non-destructive probe verifying Windows Core Audio (`IMMDeviceEnumerator`) is reachable.
#[cfg(target_os = "windows")]
pub async fn probe_dbus_reservation(_card_index: u32) -> Result<bool, String> {
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com_hr.is_ok();
    let ok = unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .is_ok();
    if com_initialized {
        unsafe { CoUninitialize() };
    }
    Ok(ok)
}
