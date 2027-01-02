# Encounter Radar

A native Linux mod for PengVIn (ABI v1.6) that watches the title's world-event, script-instance, and radar-sonar native calls so you never miss nearby **Ambient Events** or missable **Interactive Encounters**.

## Features

- **Ambient Events, Interactive Encounters & Active Encounters**:
  - **Ambient Events** *(white pip)*: Repeatable open-world flavor scenes that play out in the world around you.
  - **Interactive Encounters** *(red pip)*: Deeper, one-time missable scripted encounters that can lead into mini-missions and are tracked by outcome/cooldowns.
  - **Active Encounters** *(gold pip)*: Replaces the previous white/red pip once you enter engagement range (`30m`) or an encounter's script instance transitions to an active state. Encounters that stream in beyond your configured detection range are tracked silently so short ranges (e.g. `75m`) still alert as you approach.
- **Multi-signal detection** via PengVIn ABI v1.6 `native_watch` (verified for title build 1.0.2.1):
  - World-event script instances (`SCRIPT::_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID`, `MISC::_SET_INSTANCE_INITIALIZED`, `MISC::_SET_INSTANCE_STATE`, `SCRIPT::_GET_TRANSFORM_POSITION_FROM_GUID`) with a 1.5s stabilization window and per-site cooldown to filter transient background spawns.
  - Script area notifications (`PLAYER::_NOTIFY_PLAYER_OF_SCRIPT_AREA` + `MISC::_GET_SCRIPT_AREA_POSITION`).
  - Radar sonar pulses (`HUD::TRIGGER_SONAR_BLIP`, `MAP::_TRIGGER_SONAR_BLIP_ON_ENTITY`) and forced world events (`MISC::_ADD_FORCED_EVENT_AT_COORDS`).
- **Persistent Minimap & World-Map Markers**:
  - Places markers visible on both the minimap and the pause/world map.
  - **Arrival-aware teardown**: If the title's spawner instance hands off to the encounter's scripted sequence while you are still driving over, the marker stays alive until you arrive within 30m (then clears shortly after), leave despawn range, or hit the optional fallback timeout.
  - **Custom styles & hover labels**: Registers crisp custom white (`"Ambient Event"`), red (`"Interactive Encounter"`), and gold (`"Active Encounter"`) dot styles and map hover labels directly via PengVIn's ABI v1.6 shared detour chains — no external script framework required.
- **Notifications & Top HUD Pill**:
  - Corner toast with encounter type, distance, and compass direction.
  - Live top-center HUD radar pill that automatically shifts below the title's top compass bar when it is visible.
  - Optional synthesized two-tone radar chime.
- **Story Mission Filtering**: Ignores known story mission scripts so mission pings don't trigger false alerts.

## Settings & Hotkeys

All settings are live-editable under **Pause → Settings → PengVIn → Mods → Encounter Radar**:

- Enable/disable Encounter Radar, detection range (`50–1500m`), independent **Interactive Encounter**, **Ambient Event**, and **Active Encounter** toggles for corner toast, HUD radar pill, audio chime, and map marker, map marker scale, auto-GPS waypoint, fallback marker timeout toggle & duration (`30–900s`, out-of-range despawn still applies when disabled), story mission filtering, and debug logging.
- **Shift+F8**: Set GPS waypoint to the nearest active encounter.
- **Shift+F9**: Clear all active encounter markers.
- **Shift+F10**: Spawn test Active Encounter (20m N), Ambient Event (60m N), and Interactive Encounter (100m N) markers.
- *Note on default hotkeys:* `Shift+F8`, `Shift+F9`, and `Shift+F10` overlap with **VIUI** (and `Shift+F8` also overlaps with **ViceDrive** and **Uno com Escada**). All three bindings are live-rebindable in **Pause → Settings → PengVIn → Mods**.

## Requirements

- **PengVIn** (ABI v1.6+)

## Installation

### From PengVIn Mod Browser / Source
1. Install and enable **Encounter Radar** from **PengVIn Launcher → Mods** (or add this repository under **Sources**).

### Manual Build

Requires Rust (`rust-toolchain.toml` pins `1.100.1`):

```sh
cargo build --release --locked
```

1. Copy `target/release/libencounter_radar.so`, `mod.toml`, `icon.svg`, and `README.md` into `<your-mods-folder>/encounter-radar/`.
2. Enable **Encounter Radar** in **PengVIn Launcher → Mods**.

## License

MIT — see [LICENSE](LICENSE).
