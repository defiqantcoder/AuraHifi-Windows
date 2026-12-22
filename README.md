# AuraHiFi for Windows

<p align="center">
  <strong>High-Precision Windows Audiophile Music Console</strong><br>
  Bit-Perfect WASAPI Exclusive Transport &middot; In-Process Spatial Atmos / SOFA HRTF DSP &middot; Live 60 fps Telemetry &middot; Sandboxed WebAssembly Add-Ons
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%20%7C%2011%20(x64)-0078D6?logo=windows&logoColor=white" alt="Windows">
  <img src="https://img.shields.io/badge/Tauri-v2-FFC131?logo=tauri&logoColor=black" alt="Tauri v2">
  <img src="https://img.shields.io/badge/Rust-1.85%2B-DEA584?logo=rust&logoColor=white" alt="Rust">
  <img src="https://img.shields.io/badge/React-19-61DAFB?logo=react&logoColor=black" alt="React 19">
  <img src="https://img.shields.io/badge/Audio-Bit--Perfect%20WASAPI%20Exclusive-10B981" alt="Bit-Perfect WASAPI Exclusive">
  <img src="https://img.shields.io/badge/License-Apache--2.0-blue.svg" alt="License">
</p>

---

## Port Overview (Ubuntu ALSA -> Windows WASAPI)

This directory contains the native **Windows 10 / 11** port of AuraHiFi while preserving Linux compilation compatibility behind `#[cfg(target_os = ...)]`:

| Subsystem | Ubuntu (Original) | Windows (This Port) |
| --- | --- | --- |
| **Bit-Perfect Hardware Output** | Direct ALSA (`hw:CARD=<ID>,DEV=0`) | Native **WASAPI Exclusive** (`AUDCLNT_SHAREMODE_EXCLUSIVE`) + **WASAPI Shared** (`IAudioClient` / `IAudioRenderClient`, event-driven, `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` handling) |
| **Real-Time Thread Priority** | RTKit over D-Bus (`SCHED_FIFO`) | Windows **MMCSS `Pro Audio`** (`audio_thread_priority`) + `SetThreadExecutionState` sleep prevention |
| **Device Enumeration & Hotplug** | `/proc/asound` + `udev` | Windows Core Audio **`IMMDeviceEnumerator`**, `IPropertyStore`, `IAudioClient::IsFormatSupported` rate/depth probing, and live **`IMMNotificationClient`** COM PnP hotplug watcher |
| **Desktop Media Controls** | MPRIS2 over D-Bus (`mpris-server`) | Native Windows **SMTC** (`SystemMediaTransportControls` via `ISystemMediaTransportControlsInterop::GetForWindow`) |
| **Secret Key Storage** | Ubuntu Secret Service / GNOME Keyring | **Windows Credential Manager** (`tauri-plugin-keyring-store`) |
| **WebView & Packaging** | WebKitGTK 4.1 (`.deb` / `.AppImage`) | Microsoft **WebView2** (NSIS `.exe` & `.msi` installers) |
| **Add-On Build Script** | `scripts/build-addons.sh` (Bash) | `scripts/build-addons.ps1` (PowerShell) |

---

## Build & Run on Windows

### Prerequisites
- **Windows 10 / 11 (x64)** with Microsoft Edge WebView2 Runtime (pre-installed on Windows 11)
- **Visual Studio 2022 Build Tools** (Desktop development with C++ workload / MSVC)
- **Rust** (`x86_64-pc-windows-msvc` + `wasm32-unknown-unknown` target: `rustup target add wasm32-unknown-unknown`)
- **Node.js 20+**

### Development & Installer Build (PowerShell)

```powershell
# 1. Install frontend dependencies & verify TypeScript / tests / Vite bundle
npm install
npm run typecheck
npm test
npm run build

# 2. Build, sign, and SHA-256 verify first-party Wasm add-ons into src-tauri\addons\dist\
.\scripts\build-addons.ps1

# 3. Run in development mode (launches native Windows Tauri app)
npx tauri dev

# 4. Build Windows installers (NSIS .exe and WiX .msi)
npx tauri build --bundles nsis msi
```

Installers will be generated in:
- `src-tauri\target\release\bundle\nsis\AuraHiFi_0.1.5_x64-setup.exe`
- `src-tauri\target\release\bundle\msi\AuraHiFi_0.1.5_x64_en-US.msi`

---

## Architecture

```mermaid
flowchart TD
    subgraph Frontend["Frontend Shell (WebView2 / React 19 / Vite)"]
        UI["Studio Dark UI & Views"]
        Zustand["Zustand State Store"]
        Canvas["60 fps HTML5 Canvas (FFT / VU Meters)"]
        Bridge["AudioBridge (Tauri IPC Bridge)"]
        UI --> Zustand
        UI --> Canvas
        UI --> Bridge
    end

    subgraph IPC["Typed Tauri v2 IPC Bridge"]
        Invoke["tauri::invoke (Commands)"]
        Channel["tauri::ipc::Channel (Telemetry & Events)"]
    end

    Bridge --> Invoke
    Channel -.-> Canvas
    Channel -.-> Zustand

    subgraph Backend["Rust Core Engine (src-tauri)"]
        State["AppState (Lock-Free Atomics & State)"]
        Audio["Audio Engine (WASAPI Exclusive / Symphonia / DSD DoP)"]
        Spatial["Spatial DSP (TrueHD Atmos / SOFA HRTF / BS2B / PEQ)"]
        Lib["Library DB (rusqlite + sqlite-vec + FTS5 + Lofty)"]
        Sandbox["Add-On Sandbox (Extism / Wasmtime / Ed25519)"]

        Invoke --> State
        State --> Audio
        State --> Spatial
        State --> Lib
        State --> Sandbox
        Audio -.-> Channel
    end

    subgraph System["Windows Subsystem"]
        WASAPI["WASAPI Exclusive & Shared (IAudioClient)"]
        PnP["IMMDeviceEnumerator & IMMNotificationClient"]
        SMTC["Windows Media Controls (SMTC)"]
        MMCSS["MMCSS Pro Audio & Sleep Inhibitor"]
        CredMan["Windows Credential Manager"]

        Audio --> WASAPI
        Audio --> PnP
        Audio --> SMTC
        Audio --> MMCSS
        Lib --> CredMan
    end
```

---

## Verification Commands

```powershell
# Frontend checks
npm run typecheck
npm test
npm run build

# Rust & Security Audits
.\scripts\build-addons.ps1
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --test tauri_security_audit --release
cargo test --test addon_sandbox_security --release
```
