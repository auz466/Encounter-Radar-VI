# Encounter Radar

A native Linux mod for PengVIn (ABI v1.6) that watches the title's world-event, script-instance, and radar-sonar native calls so you never miss nearby **Ambient Events** or missable **Interactive Encounters**.

## Features

- **Ambient Events vs. Interactive Encounters**:
  - **Ambient Events** *(white pip)*: Repeatable open-world flavor scenes that play out in the world around you.
  - **Interactive Encounters** *(red pip)*: Deeper, one-time missable scripted encounters that can lead into mini-missions and are tracked by outcome/cooldowns.
- **Multi-signal detection** via PengVIn ABI v1.6 `native_watch` (verified for title build 1.0.2.1):
  - World-event script instances (`SCRIPT::_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID`, `MISC::_SET_INSTANCE_INITIALIZED`, `MISC::_SET_INSTANCE_STATE`, `SCRIPT::_GET_TRANSFORM_POSITION_FROM_GUID`) with a 1.5s stabilization window and per-site cooldown to filter transient background spawns.
  - Script area notifications (`PLAYER::_NOTIFY_PLAYER_OF_SCRIPT_AREA` + `MISC::_GET_SCRIPT_AREA_POSITION`).
  - Radar sonar pulses (`HUD::TRIGGER_SONAR_BLIP`, `MAP::_TRIGGER_SONAR_BLIP_ON_ENTITY`) and forced world events (`MISC::_ADD_FORCED_EVENT_AT_COORDS`).
- **Persistent Minimap & World-Map Markers**:
  - Places markers visible on both the minimap and the pause/world map.
  - **Arrival-aware teardown**: If the title's spawner instance hands off to the encounter's scripted sequence while you are still driving over, the marker stays alive until you arrive within 30m (then clears shortly after), leave despawn range, or hit the optional fallback timeout.
  - **Custom VISE styles & hover labels** ([`vise/encounter_radar_styles.luau`](vise/encounter_radar_styles.luau)): Registers crisp custom white (`"Ambient Event"`) and red (`"Interactive Encounter"`) dot styles and map hover labels via VISE.
- **Notifications & Top HUD Pill**:
  - Corner toast with encounter type, distance, and compass direction.
  - Live top-center HUD radar pill that automatically shifts below the title's top compass bar when it is visible.
  - Optional synthesized two-tone radar chime.
- **Story Mission Filtering**: Ignores known story mission scripts so mission pings don't trigger false alerts.

## Settings & Hotkeys

All settings are live-editable under **Pause → Settings → PengVIn → Mods → Encounter Radar**:

- Enable/disable Encounter Radar, detection range (`50–1500m`), map marker toggle & scale, HUD pill, corner toast, audio chime, auto-GPS waypoint, fallback marker timeout toggle & duration (`30–900s`, out-of-range despawn still applies when disabled), story mission filtering, and debug logging.
- **Shift+F8**: Set GPS waypoint to the nearest active encounter.
- **Shift+F9**: Clear all active encounter markers.
- **Shift+F10**: Spawn test Ambient Event (40m N) and Interactive Encounter (90m N) markers.

## Requirements

- **PengVIn** (ABI v1.6+)
- **VISE** (for custom white/red world-map & minimap blip styles and `"Ambient Event"` / `"Interactive Encounter"` hover labels)

## Installation

### From PengVIn Mod Browser / Source
1. Install and enable **VISE** and **Encounter Radar** from **PengVIn Launcher → Mods** (or add this repository under **Sources**).

The companion VISE script (`encounter_radar_styles.luau`) is embedded in the mod and installed automatically into `<your-mods-folder>/vise/scripts/` on first launch. (If custom white/red dot colors don't appear on that very first launch, restart once so VISE loads the newly written script.)

### Manual Build

Requires Rust (`rust-toolchain.toml` pins `1.100.1`):

```sh
cargo build --release --locked
```

1. Copy `target/release/libencounter_radar.so`, `mod.toml`, `icon.svg`, and `README.md` into `<your-mods-folder>/encounter-radar/`.
2. Enable **VISE** and **Encounter Radar** in **PengVIn Launcher → Mods**.

## License

MIT — see [LICENSE](LICENSE).
