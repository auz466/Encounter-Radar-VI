//! Encounter Radar — Native PengVIn Mod (ABI v1.6)
//!
//! Watches GTA VI's radar sonar and forced world-event script natives via PengVIn's ABI v1.6
//! `native_watch`, notifies the player (toast, live HUD radar pill, optional audio chime), and
//! adds a persistent map marker (`MAP::BLIP_ADD_FOR_ENTITY` / `MAP::BLIP_ADD_FOR_COORDS`) so
//! nearby random encounters are never missed.

mod audio;
mod natives;
mod tracker;
mod watcher;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

use pengvin_mod::actions::{ActionId, KeyChord};
use pengvin_mod::config::ConfigId;
use pengvin_mod::events::EVENT_EXCLUDE_SELF;
use pengvin_mod::input::{MOD_SHIFT, VK_F8, VK_F9, VK_F10};
use pengvin_mod::overlay::Overlay;
use pengvin_mod::{Host, LogLevel, NativeMod, Utf8, declare_mod};

use crate::natives::{
    BLIP_STYLE_OBJECTIVE, BLIP_STYLE_WAYPOINT, H_ADD_FORCED_EVENT_AT_COORDS, H_BLIP_ADD_FOR_COORDS,
    H_BLIP_ADD_FOR_ENTITY, H_CLEAR_FORCED_EVENT, H_CLEAR_FORCED_EVENT_SITE_STATE,
    H_DESTROY_SCRIPT_INSTANCE, H_GET_SCRIPT_AREA_POSITION, H_GET_TRANSFORM_POSITION_FROM_GUID,
    H_GET_WORLD_EVENTS_OF_AREA_DEFINITION, H_NOTIFY_PLAYER_OF_SCRIPT_AREA,
    H_RECORD_SCRIPT_INSTANCE_OUTCOME, H_SELECT_WORLD_EVENT_ASYNC, H_SET_INSTANCE_INITIALIZED,
    H_SET_INSTANCE_OPTION_FLAG, H_SET_INSTANCE_STATE, H_SYNC_GET_PROPERTY_COORDS,
    H_TRIGGER_SONAR_BLIP, H_TRIGGER_SONAR_BLIP_ON_ENTITY, H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID,
    H_UPDATE_SCRIPT_INSTANCE_POSITION, add_blip_for_coords, add_blip_for_entity, does_blip_exist,
    get_entity_coords, get_script_area_position, is_thread_active, player_ped_id, remove_blip,
    set_blip_scale, set_blip_text_by_hash, set_waypoint, unpack_vec3,
};
use crate::tracker::{
    EncounterTracker, HudSnapshot, IngestOutcome, PendingSignal, SignalSource, TrackerConfig,
    cardinal_direction, distance_2d,
};
use crate::watcher::{
    current_caller_thread, extract_coords_with_memory, extract_entity_from_args, install_watches,
    is_plausible_world_pos, preview_struct_words, read_compass_group_states, read_u64,
    remove_watches,
};

/// How often (in script frames) we poll active encounter lifecycles and refresh HUD distance.
const POLL_INTERVAL_FRAMES: u32 = 15;
/// Cross-mod event topic published by VISE's `encounter_radar_styles.luau` with custom style hashes.
const TOPIC_VISE_STYLES: &str = "encounter_radar:styles";
/// Cross-mod event topic emitted by `encounter-radar` to request custom style hashes from VISE.
const TOPIC_VISE_STYLES_ASK: &str = "encounter_radar:styles_ask";
/// Embedded VISE companion script auto-installed into `<mods>/vise/scripts/`.
const VISE_STYLES_SCRIPT: &str = include_str!("../vise/encounter_radar_styles.luau");
const VISE_STYLES_FILENAME: &str = "encounter_radar_styles.luau";

/// Candidate script instance observed in `_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID` while awaiting
/// `_SET_INSTANCE_INITIALIZED`.
#[derive(Clone, Copy, Debug)]
struct PendingInstance {
    pos: [f32; 3],
    from_guid_pos: bool,
    has_nonzero_state: bool,
}

/// Chronological script-instance lifecycle event queued from watched natives for `tick()`.
#[derive(Clone, Copy, Debug)]
enum InstanceEvent {
    Rebind { instance_id: u32, pos: [f32; 3] },
    Destroyed(u32),
    Outcome(u32),
}

struct EncounterRadar {
    host: Host,

    // Live settings (editable in Pause -> Settings -> PengVIn -> Mods).
    enabled: AtomicBool,
    max_range_bits: AtomicU64,
    show_toast: AtomicBool,
    show_hud: AtomicBool,
    play_chime: AtomicBool,
    add_map_marker: AtomicBool,
    blip_scale_bits: AtomicU64,
    auto_waypoint: AtomicBool,
    marker_timeout_enabled: AtomicBool,
    marker_ttl_secs: AtomicI64,
    ignore_missions: AtomicBool,
    debug_log: AtomicBool,

    // Pending actions requested from hotkeys / config buttons (executed on script tick).
    want_waypoint: AtomicBool,
    want_clear: AtomicBool,
    want_test: AtomicBool,

    // Runtime state.
    in_own_blip_call: AtomicBool,
    in_own_area_query: AtomicBool,
    watches: Mutex<Vec<(&'static str, u64)>>,
    pending_signals: Mutex<Vec<PendingSignal>>,
    pending_thread_clears: Mutex<Vec<u32>>,
    pending_instance_events: Mutex<Vec<InstanceEvent>>,
    /// Cached `scrGuid -> Vec3` positions observed from `_GET_TRANSFORM_POSITION_FROM_GUID`.
    guid_positions: Mutex<HashMap<[u64; 2], [f32; 3]>>,
    /// Cached `area_id -> Vec3` positions observed from `MISC::_GET_SCRIPT_AREA_POSITION`.
    area_positions: Mutex<HashMap<u32, [f32; 3]>>,
    /// Candidate script instances created by `_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID`, keyed by
    /// low 32-bit `instance_id` (`*arg2[0]`). Promoted to a real encounter ONLY when
    /// `MISC::_SET_INSTANCE_INITIALIZED` fires for a non-rejected `GuidPos` instance.
    pending_instances: Mutex<HashMap<u32, PendingInstance>>,
    /// Latest known player world position, updated each script tick.
    player_pos: Mutex<Option<[f32; 3]>>,
    tracker: Mutex<EncounterTracker>,
    hud: Mutex<HudSnapshot>,
    last_poll_frame: AtomicU32,
    /// Custom blip style & hover label hashes published by VISE (`encounter_radar_styles.luau`).
    custom_style_white: AtomicU32,
    custom_style_red: AtomicU32,
    custom_label_white: AtomicU32,
    custom_label_red: AtomicU32,
    style_event_sub: Mutex<Option<u64>>,
    last_style_ask_frame: AtomicU32,
    /// Whether GTA VI's top compass / radar bar (`HUD` group `0x58`) is currently visible.
    top_compass_visible: AtomicBool,
    last_compass_states: Mutex<Option<[u32; 3]>>,
}

impl EncounterRadar {
    fn tracker_config(&self) -> TrackerConfig {
        TrackerConfig {
            max_range_m: f64::from_bits(self.max_range_bits.load(Ordering::Acquire)) as f32,
            marker_ttl_secs: if self.marker_timeout_enabled.load(Ordering::Acquire) {
                self.marker_ttl_secs.load(Ordering::Acquire).max(0) as f64
            } else {
                0.0
            },
            ignore_missions: self.ignore_missions.load(Ordering::Acquire),
        }
    }

    fn blip_scale(&self) -> f32 {
        (f64::from_bits(self.blip_scale_bits.load(Ordering::Acquire)) as f32).clamp(0.5, 2.5)
    }

    fn blip_style_for(&self, source: SignalSource) -> u32 {
        if source.is_major_event() {
            let custom = self.custom_style_red.load(Ordering::Acquire);
            if custom != 0 {
                custom
            } else {
                BLIP_STYLE_OBJECTIVE
            }
        } else {
            let custom = self.custom_style_white.load(Ordering::Acquire);
            if custom != 0 {
                custom
            } else {
                BLIP_STYLE_WAYPOINT
            }
        }
    }

    /// Creates a persistent world-map + minimap blip for an encounter and applies the configured scale.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    unsafe fn create_marker(
        &self,
        source: SignalSource,
        pos: [f32; 3],
        entity: Option<[u64; 2]>,
    ) -> i32 {
        if !self.add_map_marker.load(Ordering::Acquire) {
            return 0;
        }
        let natives = self.host.natives();
        let style = self.blip_style_for(source);
        self.in_own_blip_call.store(true, Ordering::Release);

        let blip = entity
            .and_then(|e| unsafe { add_blip_for_entity(&natives, style, e) })
            .or_else(|| unsafe { add_blip_for_coords(&natives, style, pos) })
            .unwrap_or(0);

        self.in_own_blip_call.store(false, Ordering::Release);

        if blip != 0 {
            let _ = unsafe { set_blip_scale(&natives, blip, self.blip_scale()) };
            let label_hash = if source.is_major_event() {
                self.custom_label_red.load(Ordering::Acquire)
            } else {
                self.custom_label_white.load(Ordering::Acquire)
            };
            if label_hash != 0 {
                let _ = unsafe { set_blip_text_by_hash(&natives, blip, label_hash) };
            }
            if self.debug_log.load(Ordering::Acquire) {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "create_marker blip={blip} source={source:?} style={style:#x} label={label_hash:#x}"
                    ),
                );
            }
        }
        blip
    }

    fn on_vise_styles_event(&self, payload: &str) {
        let styles = parse_vise_styles(payload);
        self.apply_vise_styles(styles, "event");
    }

    fn apply_vise_styles(&self, s: ViseStyles, via: &str) {
        if s.white != 0 {
            self.custom_style_white.store(s.white, Ordering::Release);
        }
        if s.red != 0 {
            self.custom_style_red.store(s.red, Ordering::Release);
        }
        if s.label_white != 0 {
            self.custom_label_white
                .store(s.label_white, Ordering::Release);
        }
        if s.label_red != 0 {
            self.custom_label_red.store(s.label_red, Ordering::Release);
        }
        if s.white != 0 || s.red != 0 || s.label_white != 0 || s.label_red != 0 {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "loaded VISE custom blip styles ({via}): white={:#010x} red={:#010x} label_white={:#010x} label_red={:#010x}",
                    s.white, s.red, s.label_white, s.label_red
                ),
            );
        }
    }

    fn try_load_vise_styles_from_log(&self) {
        let Some(path) = vise_log_path() else {
            return;
        };
        let Ok(mut file) = File::open(&path) else {
            return;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(64 * 1024);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        let text = String::from_utf8_lossy(&buf);
        let styles = parse_vise_log_styles(&text);
        if styles.white != 0 && styles.red != 0 {
            self.apply_vise_styles(styles, "vise.log");
        }
    }

    fn notify_spawn(&self, source: SignalSource, player_pos: [f32; 3], target_pos: [f32; 3]) {
        let dist = distance_2d(player_pos, target_pos).round() as i32;
        let dir = cardinal_direction(player_pos, target_pos);
        if self.show_toast.load(Ordering::Acquire) {
            let msg = format!("{} nearby — {}m {}", source.label(), dist, dir);
            self.host.toast(&msg, 5_000);
        }
        if self.play_chime.load(Ordering::Acquire) {
            audio::play_ping(&self.host.audio());
        }
    }

    fn on_watched_native(&self, hash: u64, args: &[u64], results: &[u64]) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let natives = self.host.natives();
        let memory = self.host.memory();
        // SAFETY: `native_watch` post callbacks execute on the title's script thread.
        let caller = unsafe { current_caller_thread(&natives) };
        let debug = self.debug_log.load(Ordering::Acquire);
        let player_pos = self.player_pos.lock().ok().and_then(|g| *g);
        let max_range = f64::from_bits(self.max_range_bits.load(Ordering::Acquire)) as f32;

        if matches!(hash, H_BLIP_ADD_FOR_COORDS | H_BLIP_ADD_FOR_ENTITY) {
            if self.in_own_blip_call.load(Ordering::Acquire) {
                return;
            }
            if debug {
                let style = args.first().copied().unwrap_or(0) as u32;
                let blip_out = results.first().copied().unwrap_or(0) as i32;
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch TitleBlip hash={hash:#x} style={style:#x} blip={blip_out} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash,
                    ),
                );
            }
            return;
        }

        if matches!(hash, H_SET_INSTANCE_STATE | H_SET_INSTANCE_OPTION_FLAG) {
            if hash == H_SET_INSTANCE_STATE {
                let instance_id = args.first().copied().unwrap_or(0) as u32;
                let state = args.get(1).copied().unwrap_or(0) as u32;
                // Script instances that transition to state!=0 before init (when paired with
                // `from_guid_pos`) indicate mini-mission encounters like gang raids.
                if instance_id != 0
                    && state != 0
                    && let Ok(mut pending) = self.pending_instances.lock()
                    && let Some(cand) = pending.get_mut(&instance_id)
                {
                    cand.has_nonzero_state = true;
                }
            }
            if debug {
                let preview: Vec<String> = args.iter().take(4).map(|a| format!("{a:#x}")).collect();
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch InstanceMeta hash={hash:#x} args=[{}] thread={} script={:#x}",
                        preview.join(", "),
                        caller.thread_id,
                        caller.script_hash,
                    ),
                );
            }
            return;
        }

        // Cache `scrGuid -> Vec3` whenever the game resolves a transform position.
        if hash == H_GET_TRANSFORM_POSITION_FROM_GUID {
            let ret_pos = if results.len() >= 2 {
                let p = unpack_vec3([results[0], results[1]]);
                is_plausible_world_pos(p).then_some(p)
            } else {
                None
            };
            let pos = ret_pos
                .or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range));
            if let Some(p) = pos
                && args.len() >= 2
                && (args[0] | args[1]) != 0
                && let Ok(mut map) = self.guid_positions.lock()
            {
                if map.len() > 256 {
                    map.clear();
                }
                map.insert([args[0], args[1]], p);
            }
            if debug {
                let preview: Vec<String> = args.iter().take(4).map(|a| format!("{a:#x}")).collect();
                let rprev: Vec<String> =
                    results.iter().take(2).map(|r| format!("{r:#x}")).collect();
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch GuidPos argc={} args=[{}] res=[{}] pos={pos:?} thread={} script={:#x}",
                        args.len(),
                        preview.join(", "),
                        rprev.join(", "),
                        caller.thread_id,
                        caller.script_hash,
                    ),
                );
            }
            return;
        }

        if hash == H_GET_SCRIPT_AREA_POSITION || hash == H_SYNC_GET_PROPERTY_COORDS {
            if hash == H_GET_SCRIPT_AREA_POSITION && self.in_own_area_query.load(Ordering::Acquire)
            {
                return;
            }
            let ret_pos = if results.len() >= 2 {
                let p = unpack_vec3([results[0], results[1]]);
                is_plausible_world_pos(p).then_some(p)
            } else {
                None
            };
            if hash == H_GET_SCRIPT_AREA_POSITION
                && let Some(p) = ret_pos
                && let Some(&raw_handle) = args.first()
                && let area_id = raw_handle as u32
                && area_id != 0
                && let Ok(mut map) = self.area_positions.lock()
            {
                if map.len() > 256 {
                    map.clear();
                }
                map.insert(area_id, p);
            }
            if debug {
                let preview: Vec<String> = args.iter().take(4).map(|a| format!("{a:#x}")).collect();
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch PosQuery hash={hash:#x} argc={} args=[{}] ret_pos={ret_pos:?} thread={} script={:#x}",
                        args.len(),
                        preview.join(", "),
                        caller.thread_id,
                        caller.script_hash,
                    ),
                );
            }
            return;
        }

        if matches!(
            hash,
            H_DESTROY_SCRIPT_INSTANCE | H_RECORD_SCRIPT_INSTANCE_OUTCOME
        ) {
            let instance_id = args.first().copied().unwrap_or(0) as u32;
            if instance_id != 0 {
                if let Ok(mut pending) = self.pending_instances.lock() {
                    pending.remove(&instance_id);
                }
                if let Ok(mut events) = self.pending_instance_events.lock() {
                    let ev = if hash == H_RECORD_SCRIPT_INSTANCE_OUTCOME {
                        InstanceEvent::Outcome(instance_id)
                    } else {
                        InstanceEvent::Destroyed(instance_id)
                    };
                    events.push(ev);
                }
            }
            if debug {
                let arg0 = args.first().copied().unwrap_or(0);
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch instance clear hash={hash:#x} arg0={arg0:#x} id={instance_id:#x} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash
                    ),
                );
            }
            return;
        }

        if matches!(hash, H_CLEAR_FORCED_EVENT | H_CLEAR_FORCED_EVENT_SITE_STATE) {
            if caller.thread_id != 0
                && let Ok(mut clears) = self.pending_thread_clears.lock()
            {
                clears.push(caller.thread_id);
            }
            if debug {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch forced clear hash={hash:#x} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash
                    ),
                );
            }
            return;
        }

        // Speculative script instance creation: record candidate position keyed by `*arg2[0]`,
        // but DO NOT alert until `MISC::_SET_INSTANCE_INITIALIZED` confirms it actually spawned!
        if hash == H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID {
            let instance_id = args
                .get(2)
                .and_then(|&ptr| read_u64(&memory, ptr))
                .map_or(0, |v| v as u32);
            let cached = (args.len() >= 2)
                .then(|| {
                    self.guid_positions
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&[args[0], args[1]]).copied())
                })
                .flatten();
            let from_guid_pos = cached.is_some();
            let pos =
                cached.or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range));
            if instance_id != 0
                && let Some(p) = pos
            {
                if let Ok(mut pending) = self.pending_instances.lock() {
                    if pending.len() > 128 {
                        pending.clear();
                    }
                    pending.insert(
                        instance_id,
                        PendingInstance {
                            pos: p,
                            from_guid_pos,
                            has_nonzero_state: false,
                        },
                    );
                }
                // If this is a GuidPos retry/hand-off at an already-marked site, notify the
                // tracker so it can re-bind the live marker to `instance_id`.
                if from_guid_pos && let Ok(mut events) = self.pending_instance_events.lock() {
                    events.push(InstanceEvent::Rebind {
                        instance_id,
                        pos: p,
                    });
                }
            }
            if debug {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch candidate instance_id={instance_id:#x} pos={pos:?} guid_pos={from_guid_pos} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash,
                    ),
                );
            }
            return;
        }

        // Real spawn confirmation: promote any pending candidate resolved via `GuidPos`.
        // Note: real scripted encounters (e.g. gang raid / wounded man `0x3001`) can transition
        // through `state=1` before `_SET_INSTANCE_INITIALIZED`, so we rely on `from_guid_pos`
        // plus the 1.5s stabilization window rather than rejecting `state=1` on `GuidPos` spawns.
        if hash == H_SET_INSTANCE_INITIALIZED {
            let instance_id = args.first().copied().unwrap_or(0) as u32;
            let cand = (instance_id != 0)
                .then(|| {
                    self.pending_instances
                        .lock()
                        .ok()
                        .and_then(|mut m| m.remove(&instance_id))
                })
                .flatten();
            if debug {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch initialized instance_id={instance_id:#x} cand={cand:?} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash,
                    ),
                );
            }
            if let Some(c) = cand
                && c.from_guid_pos
                && let Ok(mut queue) = self.pending_signals.lock()
                && queue.len() < 32
            {
                let source = if c.has_nonzero_state {
                    SignalSource::MiniMission
                } else {
                    SignalSource::ScriptInstance
                };
                queue.push(PendingSignal {
                    source,
                    pos: Some(c.pos),
                    entity: None,
                    thread_id: caller.thread_id,
                    instance_id,
                    script_hash: caller.script_hash,
                });
            }
            return;
        }

        // `PLAYER::_NOTIFY_PLAYER_OF_SCRIPT_AREA(player_idx, area_handle)` — resolve `area_handle`
        // from our `_GET_SCRIPT_AREA_POSITION` cache or via a direct native fallback.
        if hash == H_NOTIFY_PLAYER_OF_SCRIPT_AREA {
            let raw_handle = args.get(1).copied().unwrap_or(0);
            let area_id = raw_handle as u32;
            let cached = (area_id != 0)
                .then(|| {
                    self.area_positions
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&area_id).copied())
                })
                .flatten();
            let pos = cached
                .or_else(|| {
                    if area_id == 0 {
                        return None;
                    }
                    self.in_own_area_query.store(true, Ordering::Release);
                    let p = unsafe { get_script_area_position(&natives, raw_handle) }
                        .filter(|&p| is_plausible_world_pos(p));
                    self.in_own_area_query.store(false, Ordering::Release);
                    p
                })
                .or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range));
            if debug {
                let preview: Vec<String> = args.iter().take(4).map(|a| format!("{a:#x}")).collect();
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch ScriptArea hash={hash:#x} argc={} args=[{}] area_id={area_id:#x} thread={} script={:#x} pos={pos:?}",
                        args.len(),
                        preview.join(", "),
                        caller.thread_id,
                        caller.script_hash,
                    ),
                );
            }
            if let Some(p) = pos
                && let Ok(mut queue) = self.pending_signals.lock()
                && queue.len() < 32
            {
                queue.push(PendingSignal {
                    source: SignalSource::ScriptArea,
                    pos: Some(p),
                    entity: None,
                    // Manager thread (e.g. thread 6) is shared across world events; key by `area_id`.
                    thread_id: 0,
                    instance_id: area_id,
                    script_hash: caller.script_hash,
                });
            }
            return;
        }

        let (source, pos, entity) = match hash {
            H_TRIGGER_SONAR_BLIP => (
                SignalSource::SonarCoords,
                extract_coords_with_memory(&memory, args, player_pos, max_range),
                None,
            ),
            H_TRIGGER_SONAR_BLIP_ON_ENTITY => {
                // SAFETY: `native_watch` post callbacks execute on the title's script thread.
                let ent = unsafe { extract_entity_from_args(&natives, args) };
                let p = ent
                    .and_then(|e| unsafe { get_entity_coords(&natives, e) })
                    .or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range));
                (SignalSource::SonarEntity, p, ent)
            }
            H_ADD_FORCED_EVENT_AT_COORDS => (
                SignalSource::ForcedEvent,
                extract_coords_with_memory(&memory, args, player_pos, max_range),
                None,
            ),
            H_SELECT_WORLD_EVENT_ASYNC | H_GET_WORLD_EVENTS_OF_AREA_DEFINITION => (
                SignalSource::WorldEvent,
                extract_coords_with_memory(&memory, args, player_pos, max_range),
                None,
            ),
            H_UPDATE_SCRIPT_INSTANCE_POSITION => {
                // Only log position updates; never create a new `id=0x0` ScriptInstance encounter
                // here (which would bypass the `GuidPos && !rejected_state` filter).
                if debug {
                    let pos = extract_coords_with_memory(&memory, args, player_pos, max_range);
                    let preview: Vec<String> =
                        args.iter().take(4).map(|a| format!("{a:#x}")).collect();
                    self.host.log(
                        LogLevel::Info,
                        &format!(
                            "watch InstancePosUpdate hash={hash:#x} argc={} args=[{}] thread={} script={:#x} pos={pos:?}",
                            args.len(),
                            preview.join(", "),
                            caller.thread_id,
                            caller.script_hash,
                        ),
                    );
                }
                return;
            }
            _ => return,
        };

        if debug {
            let preview: Vec<String> = args.iter().take(6).map(|a| format!("{a:#x}")).collect();
            let extra = if hash == H_SELECT_WORLD_EVENT_ASYNC && args.len() >= 2 {
                preview_struct_words(&memory, args[1], 8)
                    .map(|w| {
                        let s: Vec<String> = w.iter().map(|v| format!("{v:#x}")).collect();
                        format!(" *arg1=[{}]", s.join(", "))
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            self.host.log(
                LogLevel::Info,
                &format!(
                    "watch {source:?} hash={hash:#x} argc={} args=[{}]{extra} thread={} script={:#x} pos={pos:?} ent={entity:?}",
                    args.len(),
                    preview.join(", "),
                    caller.thread_id,
                    caller.script_hash,
                ),
            );
        }

        if pos.is_none() && entity.is_none() {
            return;
        }

        if let Ok(mut queue) = self.pending_signals.lock()
            && queue.len() < 32
        {
            queue.push(PendingSignal {
                source,
                pos,
                entity,
                thread_id: caller.thread_id,
                instance_id: 0,
                script_hash: caller.script_hash,
            });
        }
    }
}

impl NativeMod for EncounterRadar {
    const HAS_OVERLAY: bool = true;

    fn init(host: Host) -> Result<Self, String> {
        host.log(
            LogLevel::Info,
            &format!(
                "encounter-radar initialized (mod_id={}, title_base={:#x})",
                host.mod_id(),
                host.title_base(),
            ),
        );
        Ok(Self {
            host,
            enabled: AtomicBool::new(true),
            max_range_bits: AtomicU64::new(450.0_f64.to_bits()),
            show_toast: AtomicBool::new(true),
            show_hud: AtomicBool::new(true),
            play_chime: AtomicBool::new(true),
            add_map_marker: AtomicBool::new(true),
            blip_scale_bits: AtomicU64::new(1.15_f64.to_bits()),
            auto_waypoint: AtomicBool::new(false),
            marker_timeout_enabled: AtomicBool::new(true),
            marker_ttl_secs: AtomicI64::new(300),
            ignore_missions: AtomicBool::new(true),
            debug_log: AtomicBool::new(false),
            want_waypoint: AtomicBool::new(false),
            want_clear: AtomicBool::new(false),
            want_test: AtomicBool::new(false),
            in_own_blip_call: AtomicBool::new(false),
            in_own_area_query: AtomicBool::new(false),
            watches: Mutex::new(Vec::new()),
            pending_signals: Mutex::new(Vec::new()),
            pending_thread_clears: Mutex::new(Vec::new()),
            pending_instance_events: Mutex::new(Vec::new()),
            guid_positions: Mutex::new(HashMap::new()),
            area_positions: Mutex::new(HashMap::new()),
            pending_instances: Mutex::new(HashMap::new()),
            player_pos: Mutex::new(None),
            tracker: Mutex::new(EncounterTracker::new()),
            hud: Mutex::new(HudSnapshot::default()),
            last_poll_frame: AtomicU32::new(0),
            custom_style_white: AtomicU32::new(0),
            custom_style_red: AtomicU32::new(0),
            custom_label_white: AtomicU32::new(0),
            custom_label_red: AtomicU32::new(0),
            style_event_sub: Mutex::new(None),
            last_style_ask_frame: AtomicU32::new(0),
            top_compass_visible: AtomicBool::new(false),
            last_compass_states: Mutex::new(None),
        })
    }

    fn register(&self, host: Host) -> Result<(), String> {
        let user = std::ptr::from_ref(self) as usize;
        let cfg = host.config();

        if let Some(id) = cfg.register_bool(
            "enabled",
            "Enable Encounter Radar",
            "Detects nearby random encounters, alerts you, and adds map markers.",
            true,
            Some(on_enabled_change),
            user,
        ) {
            self.enabled.store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_float(
            "max_range",
            "Detection Range (m)",
            "Maximum distance from the player to alert and mark a spawning encounter.",
            450.0,
            50.0,
            1500.0,
            25.0,
            Some(on_max_range_change),
            user,
        ) {
            self.max_range_bits
                .store(cfg.get_float(id).to_bits(), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "show_toast",
            "Show Toast Notification",
            "Displays a corner toast with distance and direction when an encounter spawns.",
            true,
            Some(on_show_toast_change),
            user,
        ) {
            self.show_toast.store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "show_hud",
            "Show HUD Radar Pill",
            "Draws a live distance and compass indicator while an encounter is active nearby.",
            true,
            Some(on_show_hud_change),
            user,
        ) {
            self.show_hud.store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "play_chime",
            "Play Radar Chime",
            "Plays a soft two-tone audio ping when a new encounter spawns nearby.",
            true,
            Some(on_play_chime_change),
            user,
        ) {
            self.play_chime.store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "add_map_marker",
            "Add Map Marker",
            "Places a persistent blip on the minimap and pause map for each active encounter.",
            true,
            Some(on_add_map_marker_change),
            user,
        ) {
            self.add_map_marker
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_float(
            "blip_scale",
            "Map Marker Scale",
            "Adjusts the size of encounter blips on the minimap.",
            1.15,
            0.5,
            2.5,
            0.1,
            Some(on_blip_scale_change),
            user,
        ) {
            self.blip_scale_bits
                .store(cfg.get_float(id).to_bits(), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "auto_waypoint",
            "Auto-Set GPS Waypoint",
            "Automatically plots a GPS route to newly spawned encounters.",
            false,
            Some(on_auto_waypoint_change),
            user,
        ) {
            self.auto_waypoint
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "marker_timeout_enabled",
            "Enable Marker Timeout",
            "Automatically removes untracked encounter markers after the timeout below. Disable to keep markers until out of range.",
            true,
            Some(on_marker_timeout_enabled_change),
            user,
        ) {
            self.marker_timeout_enabled
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_int(
            "marker_ttl_secs",
            "Marker Timeout (sec)",
            "Fallback lifetime in seconds for untracked encounters when Marker Timeout is enabled.",
            300,
            30,
            900,
            30,
            Some(on_marker_ttl_change),
            user,
        ) {
            self.marker_ttl_secs
                .store(cfg.get_int(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "ignore_missions",
            "Ignore Story Missions",
            "Suppresses encounter alerts triggered by known story mission scripts.",
            true,
            Some(on_ignore_missions_change),
            user,
        ) {
            self.ignore_missions
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "debug_log",
            "Debug Native Logging",
            "Logs raw watched world-event and sonar native calls to encounter-radar.log.",
            false,
            Some(on_debug_log_change),
            user,
        ) {
            self.debug_log.store(cfg.get_bool(id), Ordering::Release);
        }

        let _ = cfg.register_button(
            "test_alert",
            "Test Encounter Alert",
            "Spawns a test encounter notification and map marker 40m north of your character.",
            on_test_alert_press,
            user,
        );

        let _ = host
            .actions()
            .action("set_waypoint", "Waypoint to Nearest Encounter")
            .description("Sets the GPS waypoint to the closest active random encounter.")
            .default_key(KeyChord::new(VK_F8, MOD_SHIFT))
            .on_trigger(on_waypoint_action, user);

        let _ = host
            .actions()
            .action("clear_markers", "Clear Encounter Markers")
            .description("Removes all active encounter map markers and dismisses the HUD pill.")
            .default_key(KeyChord::new(VK_F9, MOD_SHIFT))
            .on_trigger(on_clear_action, user);

        let _ = host
            .actions()
            .action("test_alert", "Spawn Test Encounter Blip")
            .description("Spawns test encounter blips north of your character.")
            .default_key(KeyChord::new(VK_F10, MOD_SHIFT))
            .on_trigger(on_test_action, user);

        // Install ABI v1.6 native watches now that `self` has a stable heap address.
        let installed = install_watches(host, on_native_post, user);
        if installed.is_empty() {
            host.log(
                LogLevel::Warn,
                "no native watches could be installed (requires PengVIn ABI v1.6+ and GTA VI 1.0.2.1)",
            );
        } else {
            let names: Vec<&str> = installed.iter().map(|(n, _)| *n).collect();
            host.log(
                LogLevel::Info,
                &format!(
                    "installed {} native watches: {}",
                    installed.len(),
                    names.join(", ")
                ),
            );
        }
        if let Ok(mut guard) = self.watches.lock() {
            *guard = installed;
        }

        // Auto-install or update the embedded VISE companion script so launcher install is one step.
        ensure_vise_script_installed(&host);

        // Subscribe to VISE companion custom blip styles and also check `vise.log` directly.
        if let Some(sub) = host
            .events()
            .subscribe(TOPIC_VISE_STYLES, on_vise_styles, user)
            && let Ok(mut guard) = self.style_event_sub.lock()
        {
            *guard = Some(sub);
        }
        let _ = host
            .events()
            .emit(TOPIC_VISE_STYLES_ASK, "{}", EVENT_EXCLUDE_SELF);
        self.try_load_vise_styles_from_log();

        Ok(())
    }

    fn tick(&self, frame: u32, dt: f64, player_ready: bool) {
        if !player_ready {
            return;
        }

        let natives = self.host.natives();
        // SAFETY: `tick` runs on the title's script thread.
        let Some(player) = (unsafe { player_ped_id(&natives) }) else {
            return;
        };
        let Some(player_pos) = (unsafe { get_entity_coords(&natives, player) }) else {
            return;
        };
        if let Ok(mut cached) = self.player_pos.lock() {
            *cached = Some(player_pos);
        }

        // 0. If VISE custom blip styles haven't arrived yet, check `vise.log` periodically.
        if self.custom_style_white.load(Ordering::Acquire) == 0 {
            let last_ask = self.last_style_ask_frame.load(Ordering::Relaxed);
            if frame.wrapping_sub(last_ask) >= 60 {
                self.last_style_ask_frame.store(frame, Ordering::Relaxed);
                self.try_load_vise_styles_from_log();
            }
        }

        // 1. Handle clear hotkey.
        if self.want_clear.swap(false, Ordering::AcqRel) {
            let blips = self
                .tracker
                .lock()
                .map(|mut t| t.clear_all())
                .unwrap_or_default();
            for blip in blips {
                unsafe { remove_blip(&natives, blip) };
            }
            if let Ok(mut hud) = self.hud.lock() {
                *hud = HudSnapshot::default();
            }
            self.host.toast("Encounter markers cleared", 2_000);
        }

        // 2. Handle test button / hotkey: spawn white (40m N) and red (90m N) test markers.
        if self.want_test.swap(false, Ordering::AcqRel) {
            let tests = [(SignalSource::Test, 40.0), (SignalSource::TestRed, 90.0)];
            if let Ok(mut q) = self.pending_signals.lock() {
                for (source, dy) in tests {
                    q.push(PendingSignal {
                        source,
                        pos: Some([player_pos[0], player_pos[1] + dy, player_pos[2]]),
                        entity: None,
                        thread_id: 0,
                        instance_id: 0,
                        script_hash: 0,
                    });
                }
            }
        }

        // 3. Process queued instance lifecycle events (`_DESTROY_SCRIPT_INSTANCE`,
        //    `_RECORD_SCRIPT_INSTANCE_OUTCOME`, and `GuidPos` hand-off re-binds) plus forced-event
        //    thread clears.
        let instance_events: Vec<InstanceEvent> = self
            .pending_instance_events
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let thread_clears: Vec<u32> = self
            .pending_thread_clears
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        if (!instance_events.is_empty() || !thread_clears.is_empty())
            && let Ok(mut tracker) = self.tracker.lock()
        {
            for ev in instance_events {
                match ev {
                    InstanceEvent::Rebind { instance_id, pos } => {
                        let _ = tracker.rebind_confirmed_near(instance_id, pos);
                    }
                    InstanceEvent::Destroyed(iid) => {
                        for blip in tracker.on_instance_destroyed(iid) {
                            unsafe { remove_blip(&natives, blip) };
                        }
                    }
                    InstanceEvent::Outcome(iid) => {
                        for blip in tracker.remove_by_instance(iid) {
                            unsafe { remove_blip(&natives, blip) };
                        }
                    }
                }
            }
            for tid in thread_clears {
                for blip in tracker.remove_by_thread(tid) {
                    unsafe { remove_blip(&natives, blip) };
                }
            }
        }

        // 4. Process newly captured encounter signals.
        let signals: Vec<PendingSignal> = self
            .pending_signals
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        let cfg = self.tracker_config();
        if !signals.is_empty()
            && self.enabled.load(Ordering::Acquire)
            && let Ok(mut tracker) = self.tracker.lock()
        {
            for sig in signals {
                let pos = sig
                    .entity
                    .and_then(|e| unsafe { get_entity_coords(&natives, e) })
                    .or(sig.pos);
                let Some(pos) = pos else { continue };

                match tracker.ingest(
                    sig.source,
                    pos,
                    sig.entity,
                    sig.thread_id,
                    sig.instance_id,
                    sig.script_hash,
                    player_pos,
                    cfg,
                ) {
                    IngestOutcome::Added(idx) => {
                        let blip = unsafe { self.create_marker(sig.source, pos, sig.entity) };
                        if let Some(enc) = tracker.encounters_mut().get_mut(idx) {
                            enc.blip = blip;
                        }
                        self.notify_spawn(sig.source, player_pos, pos);
                        if self.auto_waypoint.load(Ordering::Acquire) {
                            unsafe {
                                let _ = set_waypoint(&natives, pos);
                            }
                        }
                        self.host.log(
                            LogLevel::Info,
                            &format!(
                                "encounter spawned: {:?} at ({:.1}, {:.1}, {:.1}) dist={:.0}m id={:#x} thread={} blip={}",
                                sig.source,
                                pos[0],
                                pos[1],
                                pos[2],
                                distance_2d(player_pos, pos),
                                sig.instance_id,
                                sig.thread_id,
                                blip
                            ),
                        );
                    }
                    IngestOutcome::Pending(_) => {}
                    IngestOutcome::Updated(idx) => {
                        // Ensure the marker still exists if the game cleared it (confirmed only).
                        if let Some(enc) = tracker.encounters_mut().get_mut(idx)
                            && enc.confirmed
                            && self.add_map_marker.load(Ordering::Acquire)
                            && (enc.blip == 0 || !unsafe { does_blip_exist(&natives, enc.blip) })
                        {
                            enc.blip =
                                unsafe { self.create_marker(enc.source, enc.pos, enc.entity) };
                        }
                    }
                    IngestOutcome::Ignored => {}
                }
            }
        }

        // 5. Handle waypoint hotkey.
        if self.want_waypoint.swap(false, Ordering::AcqRel) {
            let target = self
                .tracker
                .lock()
                .ok()
                .and_then(|t| t.nearest(player_pos).map(|(e, d)| (e.source, e.pos, d)));
            if let Some((source, pos, dist)) = target {
                unsafe {
                    let _ = set_waypoint(&natives, pos);
                }
                let dir = cardinal_direction(player_pos, pos);
                self.host.toast(
                    &format!("Waypoint set: {} ({:.0}m {})", source.label(), dist, dir),
                    3_000,
                );
            } else {
                self.host.toast("No active random encounters nearby", 2_500);
            }
        }

        // 6. Periodic lifecycle polling, stabilization confirmation & HUD snapshot refresh.
        let last = self.last_poll_frame.load(Ordering::Relaxed);
        if frame.wrapping_sub(last) >= POLL_INTERVAL_FRAMES {
            self.last_poll_frame.store(frame, Ordering::Relaxed);
            if let Some(states) =
                read_compass_group_states(&self.host.memory(), self.host.title_base())
            {
                // Observed HUD group 0x58 states in GTA VI 1.0.2.1:
                // 4 / 1 = visible (on-foot / active), 8 = faded/transitioning, 2 = hidden (menu/off).
                let visible = matches!(states[0], 1 | 4);
                self.top_compass_visible.store(visible, Ordering::Release);
                if self.debug_log.load(Ordering::Acquire)
                    && let Ok(mut prev) = self.last_compass_states.lock()
                    && *prev != Some(states)
                {
                    *prev = Some(states);
                    self.host.log(
                        LogLevel::Info,
                        &format!("compass_group states={states:?} visible={visible}"),
                    );
                }
            }
            let step_dt = dt * f64::from(POLL_INTERVAL_FRAMES);
            if let Ok(mut tracker) = self.tracker.lock() {
                let (stale, newly_confirmed) = tracker.advance_and_prune(
                    step_dt,
                    player_pos,
                    cfg,
                    |tid| unsafe { is_thread_active(&natives, tid) },
                    |ent| unsafe { get_entity_coords(&natives, ent) },
                );
                for blip in stale {
                    unsafe { remove_blip(&natives, blip) };
                }
                for idx in newly_confirmed {
                    let Some((source, pos, entity, instance_id, thread_id)) = tracker
                        .encounters_mut()
                        .get(idx)
                        .map(|e| (e.source, e.pos, e.entity, e.instance_id, e.thread_id))
                    else {
                        continue;
                    };
                    let blip = unsafe { self.create_marker(source, pos, entity) };
                    if let Some(enc) = tracker.encounters_mut().get_mut(idx) {
                        enc.blip = blip;
                    }
                    self.notify_spawn(source, player_pos, pos);
                    if self.auto_waypoint.load(Ordering::Acquire) {
                        unsafe {
                            let _ = set_waypoint(&natives, pos);
                        }
                    }
                    self.host.log(
                        LogLevel::Info,
                        &format!(
                            "encounter spawned: {:?} at ({:.1}, {:.1}, {:.1}) dist={:.0}m id={:#x} thread={} blip={}",
                            source,
                            pos[0],
                            pos[1],
                            pos[2],
                            distance_2d(player_pos, pos),
                            instance_id,
                            thread_id,
                            blip
                        ),
                    );
                }
                let snap = tracker.hud_snapshot(player_pos);
                if let Ok(mut hud) = self.hud.lock() {
                    *hud = snap;
                }
            }
        }
    }

    fn overlay(&self, surface: &Overlay) {
        if !self.enabled.load(Ordering::Acquire) || !self.show_hud.load(Ordering::Acquire) {
            return;
        }
        let snap = match self.hud.lock() {
            Ok(g) if g.active_count > 0 => g.clone(),
            _ => return,
        };

        let label = if snap.active_count > 1 {
            format!(
                "{} (+{})  •  {:.0}m {}",
                snap.nearest_label.to_uppercase(),
                snap.active_count - 1,
                snap.nearest_distance_m,
                snap.nearest_dir,
            )
        } else {
            format!(
                "{}  •  {:.0}m {}",
                snap.nearest_label.to_uppercase(),
                snap.nearest_distance_m,
                snap.nearest_dir,
            )
        };

        let scale = (surface.height / 1080.0).clamp(0.75, 2.0);
        let text_scale = 0.95 * scale;
        let (text_w, text_h) = surface.measure(&label, text_scale);
        let pad_x = 14.0 * scale;
        let pad_y = 8.0 * scale;
        let dot_r = 5.0 * scale;
        let dot_gap = 9.0 * scale;
        let box_w = pad_x * 2.0 + dot_r * 2.0 + dot_gap + text_w;
        let box_h = pad_y * 2.0 + text_h.max(16.0 * scale);
        let x = (surface.width - box_w) * 0.5;
        let y = if self.top_compass_visible.load(Ordering::Acquire) {
            92.0 * scale
        } else {
            26.0 * scale
        };

        let pulse = 0.55 + 0.45 * (snap.pulse_secs * 4.5).sin().abs();
        let bg = [0.06, 0.09, 0.13, 0.86];
        let border = [0.18, 0.84, 0.72, 0.85];
        let dot = [1.0, 0.84, 0.25, pulse];
        let fg = [0.95, 0.97, 0.99, 1.0];

        let radius = box_h * 0.5;
        surface.rect(x, y, box_w, box_h, bg, radius);
        surface.outline(x, y, box_w, box_h, border, radius, 1.5 * scale);
        surface.circle(x + pad_x + dot_r, y + box_h * 0.5, dot_r, dot, 0.0);
        let text_x = x + pad_x + dot_r * 2.0 + dot_gap;
        let text_y = y + (box_h - text_h) * 0.5;
        surface.text(text_x, text_y, &label, text_scale, fg, 0);
    }

    fn shutdown(&self) {
        if let Ok(mut sub) = self.style_event_sub.lock()
            && let Some(handle) = sub.take()
        {
            let _ = self.host.events().unsubscribe(handle);
        }
        if let Ok(mut watches) = self.watches.lock() {
            remove_watches(self.host, &mut watches);
        }
        self.host
            .log(LogLevel::Info, "encounter-radar shutting down");
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ViseStyles {
    white: u32,
    red: u32,
    label_white: u32,
    label_red: u32,
}

/// Resolves PengVIn's `mods` directory (`$XDG_DATA_HOME/PengVIn/mods` or `$HOME/.local/share/PengVIn/mods`).
fn pengvin_mods_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("PengVIn/mods"))
}

/// Resolves PengVIn's `vise.log` path (`$XDG_DATA_HOME` or `$HOME/.local/share`).
fn vise_log_path() -> Option<PathBuf> {
    Some(pengvin_mods_dir()?.join(".pengvin/logs/vise.log"))
}

/// Writes the embedded VISE companion script into `<mods>/vise/scripts/` when missing or outdated.
fn ensure_vise_script_installed(host: &Host) {
    let Some(mods_dir) = pengvin_mods_dir() else {
        return;
    };
    let scripts_dir = mods_dir.join("vise/scripts");
    let dest = scripts_dir.join(VISE_STYLES_FILENAME);
    match std::fs::read_to_string(&dest) {
        Ok(existing) if existing == VISE_STYLES_SCRIPT => return,
        _ => {}
    }
    if let Err(err) = std::fs::create_dir_all(&scripts_dir) {
        host.log(
            LogLevel::Warn,
            &format!("failed to create {}: {err}", scripts_dir.display()),
        );
        return;
    }
    match std::fs::write(&dest, VISE_STYLES_SCRIPT) {
        Ok(()) => host.log(
            LogLevel::Info,
            &format!(
                "installed VISE companion script to {} (restart or reload VISE if custom dot colors are not active yet)",
                dest.display()
            ),
        ),
        Err(err) => host.log(
            LogLevel::Warn,
            &format!("failed to write {}: {err}", dest.display()),
        ),
    }
}

/// Parses the latest `encounter_radar_styles: registered white=0x... red=0x... label_white=0x... label_red=0x...` line.
fn parse_vise_log_styles(text: &str) -> ViseStyles {
    const MARKER: &str = "encounter_radar_styles: registered ";
    let Some(pos) = text.rfind(MARKER) else {
        return ViseStyles::default();
    };
    let line = text[pos + MARKER.len()..]
        .lines()
        .next()
        .unwrap_or_default();
    fn parse_hex_field(line: &str, prefix: &str) -> u32 {
        let Some(idx) = line.find(prefix) else {
            return 0;
        };
        let hex: String = line[idx + prefix.len()..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        u32::from_str_radix(&hex, 16).unwrap_or(0)
    }
    ViseStyles {
        white: parse_hex_field(line, "white=0x"),
        red: parse_hex_field(line, "red=0x"),
        label_white: parse_hex_field(line, "label_white=0x"),
        label_red: parse_hex_field(line, "label_red=0x"),
    }
}

/// Extracts custom style & label hashes from VISE's JSON event payload.
fn parse_vise_styles(payload: &str) -> ViseStyles {
    fn extract_u32(s: &str, key: &str) -> u32 {
        let pattern = format!("\"{key}\"");
        let Some(pos) = s.find(&pattern) else {
            return 0;
        };
        let rest = &s[pos + pattern.len()..];
        let Some(colon) = rest.find(':') else {
            return 0;
        };
        let digits: String = rest[colon + 1..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse::<u32>().unwrap_or(0)
    }
    ViseStyles {
        white: extract_u32(payload, "white"),
        red: extract_u32(payload, "red"),
        label_white: extract_u32(payload, "label_white"),
        label_red: extract_u32(payload, "label_red"),
    }
}

unsafe extern "C" fn on_vise_styles(user: usize, _name: Utf8, payload: Utf8) {
    with_mod(user, |m| {
        if let Some(text) = unsafe { payload.text(4096) } {
            m.on_vise_styles_event(text);
        }
    });
}

unsafe extern "C" fn on_native_post(
    user: usize,
    hash: u64,
    args: *const u64,
    argc: u32,
    results: *const u64,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user == 0 {
            return;
        }
        // SAFETY: `user` is the pinned `EncounterRadar` pointer registered in `register()`.
        let m = unsafe { &*(user as *const EncounterRadar) };
        let arg_slice = if args.is_null() || argc == 0 {
            &[]
        } else {
            // SAFETY: host guarantees `argc` readable 64-bit script stack cells at `args`.
            unsafe { std::slice::from_raw_parts(args, (argc as usize).min(32)) }
        };
        let res_slice = if results.is_null() {
            &[]
        } else {
            // SAFETY: host provides a 16-cell result buffer when non-null; read first 4 cells.
            unsafe { std::slice::from_raw_parts(results, 4) }
        };
        m.on_watched_native(hash, arg_slice, res_slice);
    }));
}

fn with_mod(user: usize, f: impl FnOnce(&EncounterRadar)) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user != 0 {
            // SAFETY: `user` is the live `EncounterRadar` pointer registered in `register()`.
            f(unsafe { &*(user as *const EncounterRadar) });
        }
    }));
}

unsafe extern "C" fn on_enabled_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.enabled.store(v, Ordering::Release));
}

unsafe extern "C" fn on_max_range_change(user: usize, _: ConfigId, v: f64) {
    with_mod(user, |m| {
        m.max_range_bits.store(v.to_bits(), Ordering::Release)
    });
}

unsafe extern "C" fn on_show_toast_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.show_toast.store(v, Ordering::Release));
}

unsafe extern "C" fn on_show_hud_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.show_hud.store(v, Ordering::Release));
}

unsafe extern "C" fn on_play_chime_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.play_chime.store(v, Ordering::Release));
}

unsafe extern "C" fn on_add_map_marker_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.add_map_marker.store(v, Ordering::Release));
}

unsafe extern "C" fn on_blip_scale_change(user: usize, _: ConfigId, v: f64) {
    with_mod(user, |m| {
        m.blip_scale_bits.store(v.to_bits(), Ordering::Release)
    });
}

unsafe extern "C" fn on_auto_waypoint_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.auto_waypoint.store(v, Ordering::Release));
}

unsafe extern "C" fn on_marker_timeout_enabled_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.marker_timeout_enabled.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_marker_ttl_change(user: usize, _: ConfigId, v: i64) {
    with_mod(user, |m| m.marker_ttl_secs.store(v, Ordering::Release));
}

unsafe extern "C" fn on_ignore_missions_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.ignore_missions.store(v, Ordering::Release));
}

unsafe extern "C" fn on_debug_log_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.debug_log.store(v, Ordering::Release));
}

unsafe extern "C" fn on_test_alert_press(user: usize, _: ConfigId) {
    with_mod(user, |m| m.want_test.store(true, Ordering::Release));
}

unsafe extern "C" fn on_waypoint_action(user: usize, _: ActionId) {
    with_mod(user, |m| m.want_waypoint.store(true, Ordering::Release));
}

unsafe extern "C" fn on_clear_action(user: usize, _: ActionId) {
    with_mod(user, |m| m.want_clear.store(true, Ordering::Release));
}

unsafe extern "C" fn on_test_action(user: usize, _: ActionId) {
    with_mod(user, |m| m.want_test.store(true, Ordering::Release));
}

declare_mod!(EncounterRadar);

#[cfg(test)]
mod tests {
    use super::{ViseStyles, parse_vise_log_styles, parse_vise_styles};

    #[test]
    fn parses_vise_style_hashes_from_json_payload() {
        let s = parse_vise_styles(
            r#"{"label_red":67890,"label_white":12345,"red":305419896,"white":2271560481}"#,
        );
        assert_eq!(
            s,
            ViseStyles {
                white: 2271560481,
                red: 305419896,
                label_white: 12345,
                label_red: 67890,
            }
        );
    }

    #[test]
    fn parses_vise_style_hashes_from_log_tail() {
        let log = "[INFO] encounter_radar_styles: registered white=0x11111111 red=0x22222222\n\
                   [INFO] encounter_radar_styles: registered white=0x4D53544C red=0x4D53544D label_white=0xCAFEBABE label_red=0xDEADBEEF\n";
        assert_eq!(
            parse_vise_log_styles(log),
            ViseStyles {
                white: 0x4D53_544C,
                red: 0x4D53_544D,
                label_white: 0xCAFE_BABE,
                label_red: 0xDEAD_BEEF,
            }
        );
    }
}
