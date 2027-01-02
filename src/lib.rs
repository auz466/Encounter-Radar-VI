//! Encounter Radar — Native PengVIn Mod (ABI v1.6)
//!
//! Watches the title's radar sonar, script-instance, and forced world-event script natives via
//! PengVIn's ABI v1.6 `native_watch`, notifies the player (toast, live HUD radar pill, optional
//! audio chime), and adds a persistent map marker (`MAP::BLIP_ADD_FOR_ENTITY` /
//! `MAP::BLIP_ADD_FOR_COORDS`) with custom white/red styles and hover labels via built-in
//! PengVIn ABI v1.6 shared detours (`host.raw().detours`).

mod audio;
mod blips;
mod natives;
mod tracker;
mod watcher;

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

use pengvin_mod::actions::{ActionId, KeyChord};
use pengvin_mod::config::ConfigId;
use pengvin_mod::input::{MOD_SHIFT, VK_F8, VK_F9, VK_F10};
use pengvin_mod::overlay::Overlay;
use pengvin_mod::{Host, LogLevel, NativeMod, declare_mod};

use crate::blips::BlipHooks;
use crate::natives::{
    BLIP_STYLE_OBJECTIVE, BLIP_STYLE_WAYPOINT, H_ADD_FORCED_EVENT_AT_COORDS, H_BLIP_ADD_FOR_COORDS,
    H_BLIP_ADD_FOR_ENTITY, H_CLEAR_FORCED_EVENT, H_CLEAR_FORCED_EVENT_SITE_STATE,
    H_DESTROY_SCRIPT_INSTANCE, H_GET_SCRIPT_AREA_POSITION, H_GET_TRANSFORM_POSITION_FROM_GUID,
    H_GET_WORLD_EVENTS_OF_AREA_DEFINITION, H_NOTIFY_PLAYER_OF_SCRIPT_AREA,
    H_RECORD_SCRIPT_INSTANCE_OUTCOME, H_SELECT_WORLD_EVENT_ASYNC, H_SET_INSTANCE_INITIALIZED,
    H_SET_INSTANCE_OPTION_FLAG, H_SET_INSTANCE_STATE, H_TRIGGER_SONAR_BLIP,
    H_TRIGGER_SONAR_BLIP_ON_ENTITY, H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID,
    H_UPDATE_SCRIPT_INSTANCE_POSITION, add_blip_for_coords, add_blip_for_entity, does_blip_exist,
    get_entity_coords, get_script_area_position, is_thread_active, player_ped_id, remove_blip,
    set_blip_scale, set_blip_text_by_hash, set_waypoint, unpack_vec3,
};
use crate::tracker::{
    EncounterTracker, EventCategory, HudSnapshot, IngestOutcome, PendingSignal, SignalSource,
    TrackerConfig, cardinal_direction, distance_2d,
};
use crate::watcher::{
    current_caller_thread, extract_coord_native_pos, extract_coords_with_memory,
    extract_entity_from_args, extract_forced_event_pos, install_watches, is_plausible_world_pos,
    preview_struct_words, read_compass_group_states, read_u32, remove_watches,
    watched_native_return_cells,
};

/// How often (in script frames) we poll active encounter lifecycles and refresh HUD distance.
const POLL_INTERVAL_FRAMES: u32 = 15;
/// Maximum number of queued watched-native events buffered between script ticks.
const MAX_QUEUED_EVENTS: usize = 128;

/// Candidate script instance observed in `_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID` while awaiting
/// `_SET_INSTANCE_INITIALIZED`.
#[derive(Clone, Copy, Debug)]
struct PendingInstance {
    pos: [f32; 3],
    from_guid_pos: bool,
    has_nonzero_state: bool,
}

/// Unified chronological event queue preserving exact callback ordering between signals and
/// instance/forced-event teardowns within the same tick.
#[derive(Clone, Copy, Debug)]
enum QueuedEvent {
    Signal(PendingSignal),
    InstanceActivated(u32),
    InstanceDestroyed(u32),
    InstanceOutcome(u32),
    ForcedEventClear { key: u32, thread_id: u32 },
}

/// Hard-bounded event queue that coalesces duplicate teardowns and records an overflow flag
/// instead of growing unboundedly under sustained teardown bursts.
#[derive(Default)]
struct EventQueue {
    events: Vec<QueuedEvent>,
    teardown_overflow: bool,
}

impl EventQueue {
    fn clear(&mut self) {
        self.events.clear();
        self.teardown_overflow = false;
    }

    fn take(&mut self) -> (Vec<QueuedEvent>, bool) {
        (
            std::mem::take(&mut self.events),
            std::mem::replace(&mut self.teardown_overflow, false),
        )
    }

    fn take_teardowns(&mut self) -> (Vec<QueuedEvent>, bool) {
        let overflow = std::mem::replace(&mut self.teardown_overflow, false);
        let mut teardowns = Vec::new();
        self.events.retain(|e| {
            if matches!(
                e,
                QueuedEvent::Signal(_) | QueuedEvent::InstanceActivated(_)
            ) {
                true
            } else {
                teardowns.push(*e);
                false
            }
        });
        (teardowns, overflow)
    }

    fn push(&mut self, ev: QueuedEvent) {
        match ev {
            QueuedEvent::Signal(_) => {
                if !self.teardown_overflow && self.events.len() < MAX_QUEUED_EVENTS {
                    self.events.push(ev);
                }
            }
            QueuedEvent::InstanceActivated(iid) => {
                if self
                    .events
                    .iter()
                    .any(|e| matches!(e, QueuedEvent::InstanceActivated(id) if *id == iid))
                {
                    return;
                }
                if !self.teardown_overflow && self.events.len() < MAX_QUEUED_EVENTS {
                    self.events.push(ev);
                }
            }
            QueuedEvent::InstanceDestroyed(iid) => {
                // Cancel any matching queued init/activate signal for this instance.
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Signal(sig)
                            if sig.source.is_script_instance() && sig.instance_id == iid
                    ) && !matches!(e, QueuedEvent::InstanceActivated(id) if *id == iid)
                });
                // Coalesce duplicate teardown (or skip if a stronger InstanceOutcome is queued).
                if self.events.iter().any(|e| {
                    matches!(
                        e,
                        QueuedEvent::InstanceDestroyed(id) | QueuedEvent::InstanceOutcome(id)
                            if *id == iid
                    )
                }) {
                    return;
                }
                self.push_teardown(ev);
            }
            QueuedEvent::InstanceOutcome(iid) => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Signal(sig)
                            if sig.source.is_script_instance() && sig.instance_id == iid
                    ) && !matches!(e, QueuedEvent::InstanceActivated(id) if *id == iid)
                });
                // Coalesce duplicate outcome, or upgrade a queued InstanceDestroyed in place.
                for existing in &mut self.events {
                    match existing {
                        QueuedEvent::InstanceOutcome(id) if *id == iid => return,
                        QueuedEvent::InstanceDestroyed(id) if *id == iid => {
                            *existing = QueuedEvent::InstanceOutcome(iid);
                            return;
                        }
                        _ => {}
                    }
                }
                self.push_teardown(ev);
            }
            QueuedEvent::ForcedEventClear { key, thread_id } => {
                self.events.retain(|e| {
                    !matches!(
                        e,
                        QueuedEvent::Signal(sig)
                            if sig.source == SignalSource::ForcedEvent
                                && ((key != 0 && sig.forced_event_key == key)
                                    || (key == 0 && thread_id != 0 && sig.thread_id == thread_id))
                    )
                });
                if self.events.iter().any(|e| {
                    matches!(
                        e,
                        QueuedEvent::ForcedEventClear { key: k, thread_id: t }
                            if (key != 0 && *k == key) || (key == 0 && *k == 0 && *t == thread_id)
                    )
                }) {
                    return;
                }
                self.push_teardown(ev);
            }
        }
    }

    fn push_teardown(&mut self, ev: QueuedEvent) {
        if self.events.len() >= MAX_QUEUED_EVENTS {
            if let Some(pos) = self.events.iter().position(|e| {
                matches!(
                    e,
                    QueuedEvent::Signal(_) | QueuedEvent::InstanceActivated(_)
                )
            }) {
                self.events.remove(pos);
                self.events.push(ev);
            } else {
                // Every slot already holds a unique teardown: cap memory and reconcile on next tick.
                self.teardown_overflow = true;
            }
        } else {
            self.events.push(ev);
        }
    }
}

/// Per-event-type notification toggles (toast, HUD radar pill, audio chime, map marker).
struct EventNotifySettings {
    toast: AtomicBool,
    hud: AtomicBool,
    chime: AtomicBool,
    map_marker: AtomicBool,
}

impl EventNotifySettings {
    fn new_all_enabled() -> Self {
        Self {
            toast: AtomicBool::new(true),
            hud: AtomicBool::new(true),
            chime: AtomicBool::new(true),
            map_marker: AtomicBool::new(true),
        }
    }

    fn any_enabled(&self) -> bool {
        self.toast.load(Ordering::Acquire)
            || self.hud.load(Ordering::Acquire)
            || self.chime.load(Ordering::Acquire)
            || self.map_marker.load(Ordering::Acquire)
    }
}

struct EncounterRadar {
    host: Host,

    // Live settings (editable in Pause -> Settings -> PengVIn -> Mods).
    enabled: AtomicBool,
    max_range_bits: AtomicU64,
    interactive_notify: EventNotifySettings,
    ambient_notify: EventNotifySettings,
    active_notify: EventNotifySettings,
    blip_scale_bits: AtomicU64,
    auto_waypoint: AtomicBool,
    marker_timeout_enabled: AtomicBool,
    marker_ttl_secs: AtomicI64,
    ignore_missions: AtomicBool,
    debug_log: AtomicBool,

    // Last reconciled setting values on the script thread (for live transition handling).
    last_enabled: AtomicBool,
    last_interactive_map_marker: AtomicBool,
    last_ambient_map_marker: AtomicBool,
    last_active_map_marker: AtomicBool,
    last_interactive_hud: AtomicBool,
    last_ambient_hud: AtomicBool,
    last_active_hud: AtomicBool,
    last_blip_scale_bits: AtomicU64,

    // Pending actions requested from hotkeys / config buttons (executed on script tick).
    want_waypoint: AtomicBool,
    want_clear: AtomicBool,
    want_test: AtomicBool,

    // Runtime state.
    in_own_blip_call: AtomicBool,
    in_own_area_query: AtomicBool,
    watches: Mutex<Vec<(&'static str, u64)>>,
    pending_events: Mutex<EventQueue>,
    /// Cached `scrGuid -> Vec3` positions observed from `_GET_TRANSFORM_POSITION_FROM_GUID`.
    guid_positions: Mutex<HashMap<[u64; 2], [f32; 3]>>,
    /// Cached `area_id -> Vec3` positions observed from `MISC::_GET_SCRIPT_AREA_POSITION`.
    area_positions: Mutex<HashMap<u32, [f32; 3]>>,
    /// Candidate script instances created by `_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID`, keyed by
    /// 4-byte `instance_id` (`*arg2`). Promoted to a real encounter ONLY when
    /// `MISC::_SET_INSTANCE_INITIALIZED` fires for a non-rejected `GuidPos` instance.
    pending_instances: Mutex<HashMap<u32, PendingInstance>>,
    /// Latest known player world position, updated each script tick.
    player_pos: Mutex<Option<[f32; 3]>>,
    tracker: Mutex<EncounterTracker>,
    hud: Mutex<HudSnapshot>,
    last_poll_frame: AtomicU32,
    /// Accumulated elapsed frame time (seconds) between lifecycle polls.
    poll_accum_secs: Mutex<f64>,
    /// Built-in PengVIn ABI v1.6 detours for custom white/red blip styles and hover text labels.
    blip_hooks: BlipHooks,
    /// Whether the title's top compass / radar bar (`HUD` group `0x58`) is currently visible.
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

    fn notify_settings(&self, category: EventCategory) -> &EventNotifySettings {
        match category {
            EventCategory::Active => &self.active_notify,
            EventCategory::Interactive => &self.interactive_notify,
            EventCategory::Ambient => &self.ambient_notify,
        }
    }

    fn blip_scale(&self) -> f32 {
        (f64::from_bits(self.blip_scale_bits.load(Ordering::Acquire)) as f32).clamp(0.5, 2.5)
    }

    fn blip_style_for(&self, category: EventCategory) -> u32 {
        let custom = match category {
            EventCategory::Active => self.blip_hooks.style_gold(),
            EventCategory::Interactive => self.blip_hooks.style_red(),
            EventCategory::Ambient => self.blip_hooks.style_white(),
        };
        if custom != 0 {
            custom
        } else if matches!(category, EventCategory::Interactive | EventCategory::Active) {
            BLIP_STYLE_OBJECTIVE
        } else {
            BLIP_STYLE_WAYPOINT
        }
    }

    fn blip_label_for(&self, category: EventCategory) -> u32 {
        match category {
            EventCategory::Active => self.blip_hooks.label_gold(),
            EventCategory::Interactive => self.blip_hooks.label_red(),
            EventCategory::Ambient => self.blip_hooks.label_white(),
        }
    }

    fn push_event(&self, ev: QueuedEvent) {
        if let Ok(mut queue) = self.pending_events.lock() {
            queue.push(ev);
        }
    }

    /// Drains queued teardowns (and reconciles teardown overflow) when `tick()` must exit early
    /// due to a missing player ped or coordinates, keeping `pending_events` drained and bounded.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    unsafe fn drain_teardowns_only(&self, natives: &pengvin_mod::hooks::Natives) {
        let (teardowns, overflow) = self
            .pending_events
            .lock()
            .map(|mut q| q.take_teardowns())
            .unwrap_or_default();
        if !overflow && teardowns.is_empty() {
            return;
        }
        if let Ok(mut tracker) = self.tracker.lock() {
            if overflow {
                for blip in tracker.clear_all() {
                    if unsafe { does_blip_exist(natives, blip) } {
                        unsafe { remove_blip(natives, blip) };
                    }
                }
                if let Ok(mut hud) = self.hud.lock() {
                    *hud = HudSnapshot::default();
                }
                return;
            }
            for ev in teardowns {
                let blips = match ev {
                    QueuedEvent::InstanceDestroyed(iid) => tracker.on_instance_destroyed(iid),
                    QueuedEvent::InstanceOutcome(iid) => tracker.remove_by_instance(iid),
                    QueuedEvent::ForcedEventClear { key, thread_id } => {
                        tracker.remove_forced_event(key, thread_id)
                    }
                    QueuedEvent::Signal(_) | QueuedEvent::InstanceActivated(_) => Vec::new(),
                };
                for blip in blips {
                    unsafe { remove_blip(natives, blip) };
                }
            }
        }
    }

    /// Creates a persistent world-map + minimap blip for an encounter and applies the configured scale.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    unsafe fn create_marker(
        &self,
        category: EventCategory,
        pos: [f32; 3],
        entity: Option<[u64; 2]>,
    ) -> i32 {
        if !self
            .notify_settings(category)
            .map_marker
            .load(Ordering::Acquire)
        {
            return 0;
        }
        let natives = self.host.natives();
        let style = self.blip_style_for(category);
        self.in_own_blip_call.store(true, Ordering::Release);

        let blip = entity
            .and_then(|e| unsafe { add_blip_for_entity(&natives, style, e) })
            .or_else(|| unsafe { add_blip_for_coords(&natives, style, pos) })
            .unwrap_or(0);

        self.in_own_blip_call.store(false, Ordering::Release);

        if blip != 0 {
            let _ = unsafe { set_blip_scale(&natives, blip, self.blip_scale()) };
            let label_hash = self.blip_label_for(category);
            if label_hash != 0 {
                let _ = unsafe { set_blip_text_by_hash(&natives, blip, label_hash) };
            }
            if self.debug_log.load(Ordering::Acquire) {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "create_marker blip={blip} category={category:?} style={style:#x} label={label_hash:#x}"
                    ),
                );
            }
        }
        blip
    }

    fn notify_spawn(
        &self,
        category: EventCategory,
        label: &str,
        player_pos: [f32; 3],
        target_pos: [f32; 3],
    ) {
        let settings = self.notify_settings(category);
        let dist = distance_2d(player_pos, target_pos).round() as i32;
        let dir = cardinal_direction(player_pos, target_pos);
        if settings.toast.load(Ordering::Acquire) {
            let msg = format!("{label} nearby — {dist}m {dir}");
            self.host.toast(&msg, 5_000);
        }
        if settings.chime.load(Ordering::Acquire) {
            audio::play_ping(&self.host.audio());
        }
    }

    /// Replaces any existing notification pip with the Active Encounter gold pip (if enabled)
    /// and fires Active Encounter notifications.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    unsafe fn on_encounter_activated(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        tracker: &mut EncounterTracker,
        idx: usize,
        player_pos: [f32; 3],
    ) {
        let Some((old_blip, source, pos, entity, instance_id, thread_id)) =
            tracker.encounters_mut().get(idx).map(|e| {
                (
                    e.blip,
                    e.source,
                    e.pos,
                    e.entity,
                    e.instance_id,
                    e.thread_id,
                )
            })
        else {
            return;
        };
        if old_blip != 0 {
            unsafe { remove_blip(natives, old_blip) };
        }
        let new_blip = unsafe { self.create_marker(EventCategory::Active, pos, entity) };
        if let Some(enc) = tracker.encounters_mut().get_mut(idx) {
            enc.blip = new_blip;
        }
        self.notify_spawn(EventCategory::Active, "Active Encounter", player_pos, pos);
        self.host.log(
            LogLevel::Info,
            &format!(
                "encounter active: {:?} at ({:.1}, {:.1}, {:.1}) dist={:.0}m id={:#x} thread={} blip={} (replaced={})",
                source,
                pos[0],
                pos[1],
                pos[2],
                distance_2d(player_pos, pos),
                instance_id,
                thread_id,
                new_blip,
                old_blip,
            ),
        );
    }

    fn on_watched_native(&self, hash: u64, args: &[u64], results: &[u64]) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let debug = self.debug_log.load(Ordering::Acquire);

        // Fast-path skip for our own re-entrant calls and debug-only watches when debug_log is off.
        if matches!(hash, H_BLIP_ADD_FOR_COORDS | H_BLIP_ADD_FOR_ENTITY) {
            if !debug || self.in_own_blip_call.load(Ordering::Acquire) {
                return;
            }
        } else if hash == H_GET_SCRIPT_AREA_POSITION {
            if self.in_own_area_query.load(Ordering::Acquire) {
                return;
            }
        } else if !debug
            && matches!(
                hash,
                H_SELECT_WORLD_EVENT_ASYNC
                    | H_GET_WORLD_EVENTS_OF_AREA_DEFINITION
                    | H_SET_INSTANCE_OPTION_FLAG
                    | H_UPDATE_SCRIPT_INSTANCE_POSITION
            )
        {
            return;
        }

        let natives = self.host.natives();
        let memory = self.host.memory();
        // SAFETY: `native_watch` post callbacks execute on the title's script thread.
        let caller = unsafe { current_caller_thread(&natives) };
        let player_pos = self.player_pos.lock().ok().and_then(|g| *g);
        let max_range = f64::from_bits(self.max_range_bits.load(Ordering::Acquire)) as f32;

        if matches!(hash, H_BLIP_ADD_FOR_COORDS | H_BLIP_ADD_FOR_ENTITY) {
            let style = args.first().copied().unwrap_or(0) as u32;
            let blip_out = results.first().copied().unwrap_or(0) as i32;
            self.host.log(
                LogLevel::Info,
                &format!(
                    "watch TitleBlip hash={hash:#x} style={style:#x} blip={blip_out} thread={} script={:#x}",
                    caller.thread_id, caller.script_hash,
                ),
            );
            return;
        }

        if matches!(hash, H_SET_INSTANCE_STATE | H_SET_INSTANCE_OPTION_FLAG) {
            if hash == H_SET_INSTANCE_STATE {
                let instance_id = args.first().copied().unwrap_or(0) as u32;
                let state = args.get(1).copied().unwrap_or(0) as u32;
                if instance_id != 0 && instance_id != u32::MAX && state != 0 {
                    // Script instances that transition to state!=0 before init (when paired with
                    // `from_guid_pos`) indicate mini-mission encounters; transitions to state==2
                    // after init indicate the encounter has become active.
                    let in_pending = if let Ok(mut pending) = self.pending_instances.lock()
                        && let Some(cand) = pending.get_mut(&instance_id)
                    {
                        cand.has_nonzero_state = true;
                        true
                    } else {
                        false
                    };
                    if !in_pending && state == 2 {
                        self.push_event(QueuedEvent::InstanceActivated(instance_id));
                    }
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

        // Cache `scrGuid -> Vec3` whenever the title resolves a transform position.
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

        if hash == H_GET_SCRIPT_AREA_POSITION {
            let ret_pos = if results.len() >= 2 {
                let p = unpack_vec3([results[0], results[1]]);
                is_plausible_world_pos(p).then_some(p)
            } else {
                None
            };
            if let Some(p) = ret_pos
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
            if instance_id != 0 && instance_id != u32::MAX {
                if let Ok(mut pending) = self.pending_instances.lock() {
                    pending.remove(&instance_id);
                }
                let ev = if hash == H_RECORD_SCRIPT_INSTANCE_OUTCOME {
                    QueuedEvent::InstanceOutcome(instance_id)
                } else {
                    QueuedEvent::InstanceDestroyed(instance_id)
                };
                self.push_event(ev);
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
            let key = args.first().copied().unwrap_or(0) as u32;
            if key != 0 || caller.thread_id != 0 {
                self.push_event(QueuedEvent::ForcedEventClear {
                    key,
                    thread_id: caller.thread_id,
                });
            }
            if debug {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch forced clear hash={hash:#x} key={key:#x} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash
                    ),
                );
            }
            return;
        }

        // Speculative script instance creation: verify return status >= 5 and read the 4-byte
        // handle from `*arg2`, rejecting `0` and `0xFFFF_FFFF`. Defer any rebinding or alerting
        // until `MISC::_SET_INSTANCE_INITIALIZED` confirms the instance actually initialized.
        if hash == H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID {
            let status = results.first().copied().unwrap_or(0) as i32;
            let instance_id = if status >= 5 {
                args.get(2)
                    .and_then(|&ptr| read_u32(&memory, ptr))
                    .unwrap_or(0)
            } else {
                0
            };
            let valid_id = instance_id != 0 && instance_id != u32::MAX;
            let cached = (args.len() >= 2)
                .then(|| {
                    self.guid_positions
                        .lock()
                        .ok()
                        .and_then(|m| m.get(&[args[0], args[1]]).copied())
                })
                .flatten();
            let from_guid_pos = cached.is_some();
            let pos = if valid_id {
                cached.or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range))
            } else {
                None
            };
            if valid_id
                && from_guid_pos
                && let Some(p) = pos
                && let Ok(mut pending) = self.pending_instances.lock()
            {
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
            if debug {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "watch candidate status={status} instance_id={instance_id:#x} pos={pos:?} guid_pos={from_guid_pos} thread={} script={:#x}",
                        caller.thread_id, caller.script_hash,
                    ),
                );
            }
            return;
        }

        // Real spawn confirmation: promote any pending candidate resolved via `GuidPos`.
        if hash == H_SET_INSTANCE_INITIALIZED {
            let instance_id = args.first().copied().unwrap_or(0) as u32;
            let cand = (instance_id != 0 && instance_id != u32::MAX)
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
            {
                let source = if c.has_nonzero_state {
                    SignalSource::MiniMission
                } else {
                    SignalSource::ScriptInstance
                };
                self.push_event(QueuedEvent::Signal(PendingSignal {
                    source,
                    pos: Some(c.pos),
                    entity: None,
                    thread_id: caller.thread_id,
                    instance_id,
                    area_id: 0,
                    forced_event_key: 0,
                    script_hash: caller.script_hash,
                }));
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
            if let Some(p) = pos {
                self.push_event(QueuedEvent::Signal(PendingSignal {
                    source: SignalSource::ScriptArea,
                    pos: Some(p),
                    entity: None,
                    // Manager thread is shared across world events; key by `area_id` separately
                    // from script `instance_id` so area pings cannot clobber script instances.
                    thread_id: 0,
                    instance_id: 0,
                    area_id,
                    forced_event_key: 0,
                    script_hash: caller.script_hash,
                }));
            }
            return;
        }

        // World-event query natives do not by themselves guarantee an encounter spawned; keep
        // them debug-log-only to avoid false positives.
        if matches!(
            hash,
            H_SELECT_WORLD_EVENT_ASYNC | H_GET_WORLD_EVENTS_OF_AREA_DEFINITION
        ) {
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
                        "watch WorldEventQuery hash={hash:#x} argc={} args=[{}]{extra} thread={} script={:#x}",
                        args.len(),
                        preview.join(", "),
                        caller.thread_id,
                        caller.script_hash,
                    ),
                );
            }
            return;
        }

        let (source, pos, entity) = match hash {
            H_TRIGGER_SONAR_BLIP => (
                SignalSource::SonarCoords,
                extract_coord_native_pos(args)
                    .or_else(|| extract_coords_with_memory(&memory, args, player_pos, max_range)),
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
                extract_forced_event_pos(args),
                None,
            ),
            H_UPDATE_SCRIPT_INSTANCE_POSITION => {
                // Only log position updates; never create a new `id=0x0` ScriptInstance encounter
                // here (which would bypass the `GuidPos` filter).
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
            self.host.log(
                LogLevel::Info,
                &format!(
                    "watch {source:?} hash={hash:#x} argc={} args=[{}] thread={} script={:#x} pos={pos:?} ent={entity:?}",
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

        let forced_event_key = if source == SignalSource::ForcedEvent {
            args.first().copied().unwrap_or(0) as u32
        } else {
            0
        };
        self.push_event(QueuedEvent::Signal(PendingSignal {
            source,
            pos,
            entity,
            thread_id: caller.thread_id,
            instance_id: 0,
            area_id: 0,
            forced_event_key,
            script_hash: caller.script_hash,
        }));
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
            interactive_notify: EventNotifySettings::new_all_enabled(),
            ambient_notify: EventNotifySettings::new_all_enabled(),
            active_notify: EventNotifySettings::new_all_enabled(),
            blip_scale_bits: AtomicU64::new(1.15_f64.to_bits()),
            auto_waypoint: AtomicBool::new(false),
            marker_timeout_enabled: AtomicBool::new(true),
            marker_ttl_secs: AtomicI64::new(300),
            ignore_missions: AtomicBool::new(true),
            debug_log: AtomicBool::new(false),
            last_enabled: AtomicBool::new(true),
            last_interactive_map_marker: AtomicBool::new(true),
            last_ambient_map_marker: AtomicBool::new(true),
            last_active_map_marker: AtomicBool::new(true),
            last_interactive_hud: AtomicBool::new(true),
            last_ambient_hud: AtomicBool::new(true),
            last_active_hud: AtomicBool::new(true),
            last_blip_scale_bits: AtomicU64::new(1.15_f64.to_bits()),
            want_waypoint: AtomicBool::new(false),
            want_clear: AtomicBool::new(false),
            want_test: AtomicBool::new(false),
            in_own_blip_call: AtomicBool::new(false),
            in_own_area_query: AtomicBool::new(false),
            watches: Mutex::new(Vec::new()),
            pending_events: Mutex::new(EventQueue::default()),
            guid_positions: Mutex::new(HashMap::new()),
            area_positions: Mutex::new(HashMap::new()),
            pending_instances: Mutex::new(HashMap::new()),
            player_pos: Mutex::new(None),
            tracker: Mutex::new(EncounterTracker::new()),
            hud: Mutex::new(HudSnapshot::default()),
            last_poll_frame: AtomicU32::new(0),
            poll_accum_secs: Mutex::new(0.0),
            blip_hooks: BlipHooks::default(),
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
            let v = cfg.get_bool(id);
            self.enabled.store(v, Ordering::Release);
            self.last_enabled.store(v, Ordering::Release);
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
            "interactive_toast",
            "Interactive: Toast Notification",
            "Displays a corner toast with distance and direction when an Interactive Encounter spawns.",
            true,
            Some(on_interactive_toast_change),
            user,
        ) {
            self.interactive_notify
                .toast
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "interactive_hud",
            "Interactive: HUD Radar Pill",
            "Shows Interactive Encounters in the live top-center HUD radar pill.",
            true,
            Some(on_interactive_hud_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.interactive_notify.hud.store(v, Ordering::Release);
            self.last_interactive_hud.store(v, Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "interactive_chime",
            "Interactive: Radar Chime",
            "Plays a soft two-tone audio ping when an Interactive Encounter spawns nearby.",
            true,
            Some(on_interactive_chime_change),
            user,
        ) {
            self.interactive_notify
                .chime
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "interactive_map_marker",
            "Interactive: Map Marker",
            "Places a persistent red blip on the minimap and pause map for active Interactive Encounters.",
            true,
            Some(on_interactive_map_marker_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.interactive_notify
                .map_marker
                .store(v, Ordering::Release);
            self.last_interactive_map_marker.store(v, Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "ambient_toast",
            "Ambient: Toast Notification",
            "Displays a corner toast with distance and direction when an Ambient Event spawns.",
            true,
            Some(on_ambient_toast_change),
            user,
        ) {
            self.ambient_notify
                .toast
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "ambient_hud",
            "Ambient: HUD Radar Pill",
            "Shows Ambient Events in the live top-center HUD radar pill.",
            true,
            Some(on_ambient_hud_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.ambient_notify.hud.store(v, Ordering::Release);
            self.last_ambient_hud.store(v, Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "ambient_chime",
            "Ambient: Radar Chime",
            "Plays a soft two-tone audio ping when an Ambient Event spawns nearby.",
            true,
            Some(on_ambient_chime_change),
            user,
        ) {
            self.ambient_notify
                .chime
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "ambient_map_marker",
            "Ambient: Map Marker",
            "Places a persistent white blip on the minimap and pause map for active Ambient Events.",
            true,
            Some(on_ambient_map_marker_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.ambient_notify.map_marker.store(v, Ordering::Release);
            self.last_ambient_map_marker.store(v, Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "active_toast",
            "Active: Toast Notification",
            "Displays a corner toast when a nearby encounter becomes active.",
            true,
            Some(on_active_toast_change),
            user,
        ) {
            self.active_notify
                .toast
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "active_hud",
            "Active: HUD Radar Pill",
            "Shows Active Encounters in the live top-center HUD radar pill.",
            true,
            Some(on_active_hud_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.active_notify.hud.store(v, Ordering::Release);
            self.last_active_hud.store(v, Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "active_chime",
            "Active: Radar Chime",
            "Plays a soft two-tone audio ping when a nearby encounter becomes active.",
            true,
            Some(on_active_chime_change),
            user,
        ) {
            self.active_notify
                .chime
                .store(cfg.get_bool(id), Ordering::Release);
        }

        if let Some(id) = cfg.register_bool(
            "active_map_marker",
            "Active: Map Marker",
            "Places a persistent gold blip on the minimap and pause map for Active Encounters, replacing any previous notification pip.",
            true,
            Some(on_active_map_marker_change),
            user,
        ) {
            let v = cfg.get_bool(id);
            self.active_notify.map_marker.store(v, Ordering::Release);
            self.last_active_map_marker.store(v, Ordering::Release);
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
            let bits = cfg.get_float(id).to_bits();
            self.blip_scale_bits.store(bits, Ordering::Release);
            self.last_blip_scale_bits.store(bits, Ordering::Release);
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
            "Spawns test encounter notifications and map markers north of your character.",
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

        // Install all title code-page detours (`text_lookup`, `map_set_lookup`, and the
        // `map_style_search` chain anchor) during `register()` before title threads execute.
        self.blip_hooks.install_register_detours(&host);

        // Install ABI v1.6 native watches now that `self` has a stable heap address.
        let installed = install_watches(host, on_native_post, user);
        if installed.is_empty() {
            host.log(
                LogLevel::Warn,
                "no native watches could be installed (requires PengVIn ABI v1.6+ and title build 1.0.2.1)",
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

        Ok(())
    }

    fn tick(&self, frame: u32, dt: f64, player_ready: bool) {
        // Prepend the active `map_style_search` link onto the already-established chain on the
        // first tick (atomic `head_slot` update only, ahead of VISE's non-forwarding search hook).
        self.blip_hooks.activate_style_detour(&self.host);

        let natives = self.host.natives();

        if !player_ready {
            self.want_waypoint.store(false, Ordering::Release);
            self.want_clear.store(false, Ordering::Release);
            self.want_test.store(false, Ordering::Release);
            if let Ok(mut evs) = self.pending_events.lock() {
                evs.clear();
            }
            if let Ok(mut insts) = self.pending_instances.lock() {
                insts.clear();
            }
            if let Ok(mut map) = self.guid_positions.lock() {
                map.clear();
            }
            if let Ok(mut map) = self.area_positions.lock() {
                map.clear();
            }
            if let Ok(mut cached) = self.player_pos.lock() {
                *cached = None;
            }
            if let Ok(mut tracker) = self.tracker.lock() {
                // Remove any blips that still exist (e.g. transient character switch / transition)
                // while safely skipping handles invalidated by a save reload.
                for blip in tracker.clear_all() {
                    if unsafe { does_blip_exist(&natives, blip) } {
                        unsafe { remove_blip(&natives, blip) };
                    }
                }
            }
            if let Ok(mut hud) = self.hud.lock() {
                *hud = HudSnapshot::default();
            }
            if let Ok(mut acc) = self.poll_accum_secs.lock() {
                *acc = 0.0;
            }
            return;
        }

        // 0. Reconcile `enabled` setting transitions: when disabled, clear pending/active
        //    encounters, remove their blips, and suppress hotkeys and polling promotions.
        if !self.enabled.load(Ordering::Acquire) {
            self.want_waypoint.store(false, Ordering::Release);
            self.want_test.store(false, Ordering::Release);
            self.want_clear.store(false, Ordering::Release);
            if let Ok(mut evs) = self.pending_events.lock() {
                evs.clear();
            }
            if let Ok(mut insts) = self.pending_instances.lock() {
                insts.clear();
            }
            if let Ok(mut acc) = self.poll_accum_secs.lock() {
                *acc = 0.0;
            }
            let was_enabled = self.last_enabled.swap(false, Ordering::AcqRel);
            if let Ok(mut tracker) = self.tracker.lock() {
                let blips = tracker.clear_all();
                for blip in blips {
                    unsafe { remove_blip(&natives, blip) };
                }
            }
            if was_enabled && let Ok(mut hud) = self.hud.lock() {
                *hud = HudSnapshot::default();
            }
            return;
        }
        self.last_enabled.store(true, Ordering::Release);

        // SAFETY: `tick` runs on the title's script thread.
        let Some(player) = (unsafe { player_ped_id(&natives) }) else {
            unsafe { self.drain_teardowns_only(&natives) };
            return;
        };
        let Some(player_pos) = (unsafe { get_entity_coords(&natives, player) }) else {
            unsafe { self.drain_teardowns_only(&natives) };
            return;
        };
        if let Ok(mut cached) = self.player_pos.lock() {
            *cached = Some(player_pos);
        }

        // Accumulate true elapsed time across variable-FPS frames.
        if let Ok(mut acc) = self.poll_accum_secs.lock() {
            *acc += dt.max(0.0);
        }

        // Reconcile per-event map marker, HUD pill, and `blip_scale` live transitions.
        let interactive_marker = self.interactive_notify.map_marker.load(Ordering::Acquire);
        let ambient_marker = self.ambient_notify.map_marker.load(Ordering::Acquire);
        let active_marker = self.active_notify.map_marker.load(Ordering::Acquire);
        let prev_interactive_marker = self
            .last_interactive_map_marker
            .swap(interactive_marker, Ordering::AcqRel);
        let prev_ambient_marker = self
            .last_ambient_map_marker
            .swap(ambient_marker, Ordering::AcqRel);
        let prev_active_marker = self
            .last_active_map_marker
            .swap(active_marker, Ordering::AcqRel);
        if (prev_interactive_marker != interactive_marker
            || prev_ambient_marker != ambient_marker
            || prev_active_marker != active_marker)
            && let Ok(mut tracker) = self.tracker.lock()
        {
            for enc in tracker.encounters_mut() {
                let category = enc.category();
                let want = self
                    .notify_settings(category)
                    .map_marker
                    .load(Ordering::Acquire);
                if !want && enc.blip != 0 {
                    unsafe { remove_blip(&natives, enc.blip) };
                    enc.blip = 0;
                } else if want && enc.confirmed && enc.alerted && enc.blip == 0 {
                    enc.blip = unsafe { self.create_marker(category, enc.pos, enc.entity) };
                }
            }
        }

        let interactive_hud = self.interactive_notify.hud.load(Ordering::Acquire);
        let ambient_hud = self.ambient_notify.hud.load(Ordering::Acquire);
        let active_hud = self.active_notify.hud.load(Ordering::Acquire);
        let prev_interactive_hud = self
            .last_interactive_hud
            .swap(interactive_hud, Ordering::AcqRel);
        let prev_ambient_hud = self.last_ambient_hud.swap(ambient_hud, Ordering::AcqRel);
        let prev_active_hud = self.last_active_hud.swap(active_hud, Ordering::AcqRel);
        if (prev_interactive_hud != interactive_hud
            || prev_ambient_hud != ambient_hud
            || prev_active_hud != active_hud)
            && let Ok(tracker) = self.tracker.lock()
        {
            let snap = tracker.hud_snapshot(player_pos, ambient_hud, interactive_hud, active_hud);
            if let Ok(mut hud) = self.hud.lock() {
                *hud = snap;
            }
        }

        let scale_bits = self.blip_scale_bits.load(Ordering::Acquire);
        let prev_scale_bits = self.last_blip_scale_bits.swap(scale_bits, Ordering::AcqRel);
        if scale_bits != prev_scale_bits
            && (interactive_marker || ambient_marker || active_marker)
            && let Ok(mut tracker) = self.tracker.lock()
        {
            let scale = self.blip_scale();
            for enc in tracker.encounters_mut() {
                if enc.blip != 0 {
                    let _ = unsafe { set_blip_scale(&natives, enc.blip, scale) };
                }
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

        // 2. Handle test button / hotkey: spawn gold Active (20m N), white Ambient (60m N),
        //    and red Interactive (100m N) test markers (spaced > DEDUP_RADIUS_M apart).
        if self.want_test.swap(false, Ordering::AcqRel) {
            let tests = [
                (SignalSource::TestActive, 20.0),
                (SignalSource::Test, 60.0),
                (SignalSource::TestRed, 100.0),
            ];
            for (source, dy) in tests {
                self.push_event(QueuedEvent::Signal(PendingSignal {
                    source,
                    pos: Some([player_pos[0], player_pos[1] + dy, player_pos[2]]),
                    entity: None,
                    thread_id: 0,
                    instance_id: 0,
                    area_id: 0,
                    forced_event_key: 0,
                    script_hash: 0,
                }));
            }
        }

        // 3. Process unified chronological event queue so same-tick init + teardown preserves
        //    exact callback ordering.
        let (events, teardown_overflow) = self
            .pending_events
            .lock()
            .map(|mut q| q.take())
            .unwrap_or_default();
        let cfg = self.tracker_config();
        if (teardown_overflow || !events.is_empty())
            && let Ok(mut tracker) = self.tracker.lock()
        {
            if teardown_overflow {
                for blip in tracker.clear_all() {
                    if unsafe { does_blip_exist(&natives, blip) } {
                        unsafe { remove_blip(&natives, blip) };
                    }
                }
                if let Ok(mut hud) = self.hud.lock() {
                    *hud = HudSnapshot::default();
                }
            }
            for ev in events {
                match ev {
                    QueuedEvent::InstanceActivated(iid) => {
                        if let Some(idx) = tracker.mark_instance_active(iid) {
                            unsafe {
                                self.on_encounter_activated(&natives, &mut tracker, idx, player_pos)
                            };
                        }
                    }
                    QueuedEvent::InstanceDestroyed(iid) => {
                        for blip in tracker.on_instance_destroyed(iid) {
                            unsafe { remove_blip(&natives, blip) };
                        }
                    }
                    QueuedEvent::InstanceOutcome(iid) => {
                        for blip in tracker.remove_by_instance(iid) {
                            unsafe { remove_blip(&natives, blip) };
                        }
                    }
                    QueuedEvent::ForcedEventClear { key, thread_id } => {
                        for blip in tracker.remove_forced_event(key, thread_id) {
                            unsafe { remove_blip(&natives, blip) };
                        }
                    }
                    QueuedEvent::Signal(sig) => {
                        let pos = sig
                            .entity
                            .and_then(|e| unsafe { get_entity_coords(&natives, e) })
                            .or(sig.pos);
                        let Some(pos) = pos else { continue };

                        // Confirmed replacement ScriptInstance at an existing marked site:
                        // rebind after `_SET_INSTANCE_INITIALIZED` rather than speculatively,
                        // while still respecting `ignore_missions`.
                        let blocked_mission = cfg.ignore_missions
                            && !sig.source.is_test()
                            && crate::natives::is_story_mission_script(sig.script_hash);
                        if !blocked_mission
                            && sig.source.is_script_instance()
                            && let Some((idx, moved)) =
                                tracker.rebind_confirmed_near(sig.source, sig.instance_id, pos)
                        {
                            if let Some(enc) = tracker.encounters_mut().get_mut(idx)
                                && enc.alerted
                                && self
                                    .notify_settings(enc.category())
                                    .map_marker
                                    .load(Ordering::Acquire)
                                && enc.entity.is_none()
                                && (moved
                                    || enc.blip == 0
                                    || !unsafe { does_blip_exist(&natives, enc.blip) })
                            {
                                if enc.blip != 0 {
                                    unsafe { remove_blip(&natives, enc.blip) };
                                }
                                let category = enc.category();
                                enc.blip =
                                    unsafe { self.create_marker(category, enc.pos, enc.entity) };
                            }
                            continue;
                        }

                        match tracker.ingest(
                            sig.source,
                            pos,
                            sig.entity,
                            sig.thread_id,
                            sig.instance_id,
                            sig.area_id,
                            sig.forced_event_key,
                            sig.script_hash,
                            player_pos,
                            cfg,
                        ) {
                            IngestOutcome::Added { idx, evicted_blip } => {
                                if let Some(old_blip) = evicted_blip {
                                    unsafe { remove_blip(&natives, old_blip) };
                                }
                                let (category, label) = tracker
                                    .encounters_mut()
                                    .get(idx)
                                    .map(|e| (e.category(), e.display_label()))
                                    .unwrap_or_else(|| {
                                        (
                                            if sig.source.is_major_event() {
                                                EventCategory::Interactive
                                            } else {
                                                EventCategory::Ambient
                                            },
                                            sig.source.label(),
                                        )
                                    });
                                let blip = unsafe { self.create_marker(category, pos, sig.entity) };
                                if let Some(enc) = tracker.encounters_mut().get_mut(idx) {
                                    enc.blip = blip;
                                }
                                self.notify_spawn(category, label, player_pos, pos);
                                if self.auto_waypoint.load(Ordering::Acquire)
                                    && self.notify_settings(category).any_enabled()
                                {
                                    unsafe {
                                        let _ = set_waypoint(&natives, pos);
                                    }
                                }
                                self.host.log(
                                    LogLevel::Info,
                                    &format!(
                                        "encounter spawned: {:?} ({:?}) at ({:.1}, {:.1}, {:.1}) dist={:.0}m id={:#x} thread={} blip={}",
                                        sig.source,
                                        category,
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
                            IngestOutcome::Pending { evicted_blip, .. } => {
                                if let Some(old_blip) = evicted_blip {
                                    unsafe { remove_blip(&natives, old_blip) };
                                }
                            }
                            IngestOutcome::Updated { idx, moved } => {
                                if let Some(enc) = tracker.encounters_mut().get_mut(idx)
                                    && enc.confirmed
                                    && enc.alerted
                                    && self
                                        .notify_settings(enc.category())
                                        .map_marker
                                        .load(Ordering::Acquire)
                                {
                                    let needs_recreate = (moved && enc.entity.is_none())
                                        || enc.blip == 0
                                        || !unsafe { does_blip_exist(&natives, enc.blip) };
                                    if needs_recreate {
                                        if enc.blip != 0 {
                                            unsafe { remove_blip(&natives, enc.blip) };
                                        }
                                        let category = enc.category();
                                        enc.blip = unsafe {
                                            self.create_marker(category, enc.pos, enc.entity)
                                        };
                                    }
                                }
                            }
                            IngestOutcome::Ignored => {}
                        }
                    }
                }
            }
        }

        // 4. Handle waypoint hotkey.
        if self.want_waypoint.swap(false, Ordering::AcqRel) {
            let target = self.tracker.lock().ok().and_then(|t| {
                t.nearest_matching(player_pos, |e| {
                    self.notify_settings(e.category()).any_enabled()
                })
                .map(|(e, d)| (e.display_label(), e.pos, d))
            });
            if let Some((label, pos, dist)) = target {
                unsafe {
                    let _ = set_waypoint(&natives, pos);
                }
                let dir = cardinal_direction(player_pos, pos);
                self.host
                    .toast(&format!("Waypoint set: {label} ({dist:.0}m {dir})"), 3_000);
            } else {
                self.host.toast("No active random encounters nearby", 2_500);
            }
        }

        // 5. Periodic lifecycle polling, stabilization & HUD refresh.
        let last = self.last_poll_frame.load(Ordering::Relaxed);
        if frame.wrapping_sub(last) >= POLL_INTERVAL_FRAMES {
            self.last_poll_frame.store(frame, Ordering::Relaxed);
            if let Some(states) = read_compass_group_states(&self.host) {
                // Observed HUD group 0x58 states in title build 1.0.2.1:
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
            let step_dt = self
                .poll_accum_secs
                .lock()
                .map(|mut acc| std::mem::replace(&mut *acc, 0.0))
                .unwrap_or(0.0);
            if let Ok(mut tracker) = self.tracker.lock() {
                let res = tracker.advance_and_prune(
                    step_dt,
                    player_pos,
                    cfg,
                    |tid| unsafe { is_thread_active(&natives, tid) },
                    |ent| unsafe { get_entity_coords(&natives, ent) },
                );
                for blip in res.stale_blips {
                    unsafe { remove_blip(&natives, blip) };
                }
                for idx in res.newly_alerted {
                    let Some((category, label, source, pos, entity, instance_id, thread_id)) =
                        tracker.encounters_mut().get(idx).map(|e| {
                            (
                                e.category(),
                                e.display_label(),
                                e.source,
                                e.pos,
                                e.entity,
                                e.instance_id,
                                e.thread_id,
                            )
                        })
                    else {
                        continue;
                    };
                    let blip = unsafe { self.create_marker(category, pos, entity) };
                    if let Some(enc) = tracker.encounters_mut().get_mut(idx) {
                        enc.blip = blip;
                    }
                    self.notify_spawn(category, label, player_pos, pos);
                    if self.auto_waypoint.load(Ordering::Acquire)
                        && self.notify_settings(category).any_enabled()
                    {
                        unsafe {
                            let _ = set_waypoint(&natives, pos);
                        }
                    }
                    self.host.log(
                        LogLevel::Info,
                        &format!(
                            "encounter spawned: {:?} ({:?}) at ({:.1}, {:.1}, {:.1}) dist={:.0}m id={:#x} thread={} blip={}",
                            source,
                            category,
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
                for idx in res.newly_activated {
                    unsafe { self.on_encounter_activated(&natives, &mut tracker, idx, player_pos) };
                }
                let snap =
                    tracker.hud_snapshot(player_pos, ambient_hud, interactive_hud, active_hud);
                if let Ok(mut hud) = self.hud.lock() {
                    *hud = snap;
                }
            }
        }
    }

    fn overlay(&self, surface: &Overlay) {
        if !self.enabled.load(Ordering::Acquire)
            || (!self.interactive_notify.hud.load(Ordering::Acquire)
                && !self.ambient_notify.hud.load(Ordering::Acquire)
                && !self.active_notify.hud.load(Ordering::Acquire))
        {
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
        self.blip_hooks.shutdown(&self.host);
        if let Ok(mut watches) = self.watches.lock() {
            remove_watches(self.host, &mut watches);
        }
        self.host
            .log(LogLevel::Info, "encounter-radar shutting down");
    }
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
        let ret_cells = watched_native_return_cells(hash);
        let res_slice = if results.is_null() || ret_cells == 0 {
            &[]
        } else {
            // SAFETY: host forwards the native's return buffer with at least `ret_cells` cells.
            unsafe { std::slice::from_raw_parts(results, ret_cells) }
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

unsafe extern "C" fn on_interactive_toast_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.interactive_notify.toast.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_interactive_hud_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.interactive_notify.hud.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_interactive_chime_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.interactive_notify.chime.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_interactive_map_marker_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.interactive_notify.map_marker.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_ambient_toast_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.ambient_notify.toast.store(v, Ordering::Release));
}

unsafe extern "C" fn on_ambient_hud_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.ambient_notify.hud.store(v, Ordering::Release));
}

unsafe extern "C" fn on_ambient_chime_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.ambient_notify.chime.store(v, Ordering::Release));
}

unsafe extern "C" fn on_ambient_map_marker_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.ambient_notify.map_marker.store(v, Ordering::Release)
    });
}

unsafe extern "C" fn on_active_toast_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.active_notify.toast.store(v, Ordering::Release));
}

unsafe extern "C" fn on_active_hud_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.active_notify.hud.store(v, Ordering::Release));
}

unsafe extern "C" fn on_active_chime_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| m.active_notify.chime.store(v, Ordering::Release));
}

unsafe extern "C" fn on_active_map_marker_change(user: usize, _: ConfigId, v: bool) {
    with_mod(user, |m| {
        m.active_notify.map_marker.store(v, Ordering::Release)
    });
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
    use super::*;

    fn dummy_signal(
        source: SignalSource,
        thread_id: u32,
        instance_id: u32,
        forced_event_key: u32,
    ) -> PendingSignal {
        PendingSignal {
            source,
            pos: Some([100.0, 50.0, 10.0]),
            entity: None,
            thread_id,
            instance_id,
            area_id: 0,
            forced_event_key,
            script_hash: 0x1234,
        }
    }

    #[test]
    fn queue_overflow_never_drops_teardowns_and_cancels_queued_init() {
        let mut queue = EventQueue::default();

        // Queue a ScriptInstance init and a ForcedEvent, then fill the rest with sonar signals.
        queue.push(QueuedEvent::Signal(dummy_signal(
            SignalSource::ScriptInstance,
            6,
            0x7001,
            0,
        )));
        queue.push(QueuedEvent::Signal(dummy_signal(
            SignalSource::ForcedEvent,
            5,
            0,
            0xFACE_0005,
        )));
        for i in 2..MAX_QUEUED_EVENTS {
            queue.push(QueuedEvent::Signal(dummy_signal(
                SignalSource::SonarCoords,
                i as u32,
                0,
                0,
            )));
        }
        assert_eq!(queue.events.len(), MAX_QUEUED_EVENTS);

        // Extra Signal beyond capacity is dropped.
        queue.push(QueuedEvent::Signal(dummy_signal(
            SignalSource::SonarCoords,
            999,
            0,
            0,
        )));
        assert_eq!(queue.events.len(), MAX_QUEUED_EVENTS);

        // Teardown for 0x7001 cancels the queued init signal and is retained.
        queue.push(QueuedEvent::InstanceDestroyed(0x7001));
        assert!(!queue.events.iter().any(|e| matches!(
            e,
            QueuedEvent::Signal(s) if s.source.is_script_instance() && s.instance_id == 0x7001
        )));
        assert!(
            queue
                .events
                .iter()
                .any(|e| matches!(e, QueuedEvent::InstanceDestroyed(0x7001)))
        );

        // Duplicate InstanceDestroyed is coalesced; InstanceOutcome upgrades it in place.
        let len_before = queue.events.len();
        queue.push(QueuedEvent::InstanceDestroyed(0x7001));
        assert_eq!(queue.events.len(), len_before);
        queue.push(QueuedEvent::InstanceOutcome(0x7001));
        assert_eq!(queue.events.len(), len_before);
        assert!(
            queue
                .events
                .iter()
                .any(|e| matches!(e, QueuedEvent::InstanceOutcome(0x7001)))
        );

        // Teardown for an already-active instance evicts oldest signal and is retained.
        queue.push(QueuedEvent::InstanceOutcome(0x8888));
        assert_eq!(queue.events.len(), MAX_QUEUED_EVENTS);
        assert!(
            queue
                .events
                .iter()
                .any(|e| matches!(e, QueuedEvent::InstanceOutcome(0x8888)))
        );

        // ForcedEventClear cancels matching queued ForcedEvent signal and is retained.
        queue.push(QueuedEvent::ForcedEventClear {
            key: 0xFACE_0005,
            thread_id: 99,
        });
        assert!(!queue.events.iter().any(|e| matches!(
            e,
            QueuedEvent::Signal(s) if s.source == SignalSource::ForcedEvent && s.forced_event_key == 0xFACE_0005
        )));
        assert!(queue.events.iter().any(|e| matches!(
            e,
            QueuedEvent::ForcedEventClear {
                key: 0xFACE_0005,
                ..
            }
        )));
        assert!(!queue.teardown_overflow);
    }

    #[test]
    fn queue_stays_hard_bounded_under_sustained_teardown_bursts() {
        let mut queue = EventQueue::default();
        for i in 1..=(MAX_QUEUED_EVENTS as u32 * 4) {
            queue.push(QueuedEvent::InstanceDestroyed(i));
            assert!(queue.events.len() <= MAX_QUEUED_EVENTS);
        }
        assert_eq!(queue.events.len(), MAX_QUEUED_EVENTS);
        assert!(queue.teardown_overflow);

        // `take_teardowns` drains the queue and resets the overflow flag.
        let (teardowns, overflow) = queue.take_teardowns();
        assert_eq!(teardowns.len(), MAX_QUEUED_EVENTS);
        assert!(overflow);
        assert!(queue.events.is_empty());
        assert!(!queue.teardown_overflow);
    }
}
