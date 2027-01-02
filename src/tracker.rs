//! Pure-logic encounter state machine: deduplication, distance/bearing calculation,
//! blip lifecycle management, and HUD alert snapshots.

use crate::natives::{BlipHandle, EntityHandle, is_valid_entity};

/// High-level notification & marker category for an encounter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventCategory {
    Ambient,
    Interactive,
    Active,
}

/// How the encounter spawn was detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalSource {
    SonarCoords,
    SonarEntity,
    ForcedEvent,
    ScriptInstance,
    MiniMission,
    ScriptArea,
    Test,
    TestRed,
    TestActive,
}

impl SignalSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SonarCoords | Self::SonarEntity | Self::ScriptInstance | Self::Test => {
                "Ambient Event"
            }
            Self::MiniMission | Self::ForcedEvent | Self::ScriptArea | Self::TestRed => {
                "Interactive Encounter"
            }
            Self::TestActive => "Active Encounter",
        }
    }

    pub const fn is_test(self) -> bool {
        matches!(self, Self::Test | Self::TestRed | Self::TestActive)
    }

    /// Returns `true` for script-instance-backed encounters (stabilized & instance-tracked).
    pub const fn is_script_instance(self) -> bool {
        matches!(self, Self::ScriptInstance | Self::MiniMission)
    }

    /// Returns `true` for mini-missions and scripted world-event areas (red map marker).
    pub const fn is_major_event(self) -> bool {
        matches!(
            self,
            Self::MiniMission | Self::ForcedEvent | Self::ScriptArea | Self::TestRed
        )
    }
}

/// A raw spawn signal captured from a watched native callback (queued for the next `tick`).
#[derive(Clone, Copy, Debug)]
pub struct PendingSignal {
    pub source: SignalSource,
    pub pos: Option<[f32; 3]>,
    pub entity: Option<EntityHandle>,
    pub thread_id: u32,
    pub instance_id: u32,
    pub area_id: u32,
    pub forced_event_key: u32,
    pub script_hash: u32,
}

/// Active tracked encounter with optional persistent map blip.
#[derive(Clone, Debug)]
pub struct ActiveEncounter {
    pub source: SignalSource,
    pub pos: [f32; 3],
    pub entity: Option<EntityHandle>,
    pub thread_id: u32,
    pub instance_id: u32,
    pub area_id: u32,
    pub forced_event_key: u32,
    pub blip: BlipHandle,
    pub age_secs: f64,
    pub last_refresh_secs: f64,
    /// `false` while a `ScriptInstance` is still inside its stabilization window.
    pub confirmed: bool,
    /// `true` once the encounter has been confirmed AND entered `max_range_m` (visible/alerted).
    pub alerted: bool,
    /// `true` once the player has engaged / entered arrival range or the instance transitioned
    /// to an active state, promoting its marker to the gold `"Active Encounter"` pip.
    pub active: bool,
    /// `true` once the player has approached within `ARRIVAL_RADIUS_M` of the encounter.
    pub arrived: bool,
    /// `true` if `_DESTROY_SCRIPT_INSTANCE` or `_RECORD_SCRIPT_INSTANCE_OUTCOME` fired before
    /// the player arrived; keeps the marker visible until the player arrives (or leaves range /
    /// hits the fallback TTL).
    pub teardown_pending: bool,
    /// Remaining hand-off / post-arrival grace time (seconds) before removing the marker.
    pub grace_remaining_secs: Option<f64>,
}

impl ActiveEncounter {
    pub const fn category(&self) -> EventCategory {
        if self.active || matches!(self.source, SignalSource::TestActive) {
            EventCategory::Active
        } else if self.source.is_major_event() {
            EventCategory::Interactive
        } else {
            EventCategory::Ambient
        }
    }

    pub const fn display_label(&self) -> &'static str {
        if self.active {
            "Active Encounter"
        } else {
            self.source.label()
        }
    }
}

/// Outcome of a periodic `EncounterTracker::advance_and_prune` step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdvanceResult {
    /// Blip handles of encounters pruned this step.
    pub stale_blips: Vec<BlipHandle>,
    /// Indices of encounters that just became alerted (confirmed AND within `max_range_m`).
    pub newly_alerted: Vec<usize>,
    /// Indices of already-alerted encounters that just transitioned to `active = true`.
    pub newly_activated: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
struct CooldownSite {
    pos: [f32; 3],
    remaining_secs: f64,
}

/// Lightweight snapshot copied for the HUD overlay thread.
#[derive(Clone, Debug, Default)]
pub struct HudSnapshot {
    pub active_count: usize,
    pub nearest_label: &'static str,
    pub nearest_distance_m: f32,
    pub nearest_dir: &'static str,
    pub pulse_secs: f32,
}

/// Runtime parameters passed to the tracker from live settings.
#[derive(Clone, Copy, Debug)]
pub struct TrackerConfig {
    pub max_range_m: f32,
    pub marker_ttl_secs: f64,
    pub ignore_missions: bool,
}

/// Spatial deduplication radius (meters): signals within this distance merge into the same encounter.
const DEDUP_RADIUS_M: f32 = 35.0;
/// Spatial cooldown radius (meters) to suppress repeated re-pings at the same world site.
const COOLDOWN_RADIUS_M: f32 = 45.0;
/// How long (seconds) a site stays on cooldown after an encounter is confirmed or cleared.
const SITE_COOLDOWN_SECS: f64 = 120.0;
/// How long (seconds) a `ScriptInstance` must survive without being destroyed before alerting.
const SCRIPT_INSTANCE_STABILIZE_SECS: f64 = 1.5;
/// Distance (meters) within which the player is considered to have arrived at / seen the encounter.
const ARRIVAL_RADIUS_M: f32 = 30.0;
/// Grace period (seconds) to keep a confirmed `ScriptInstance` marker alive after
/// `_DESTROY_SCRIPT_INSTANCE` once the player has already arrived.
const HANDOFF_GRACE_SECS: f64 = 10.0;
/// Short delay (seconds) before clearing a marker whose manager instance already tore down once
/// the player arrives within `ARRIVAL_RADIUS_M`.
const POST_ARRIVAL_CLEAR_SECS: f64 = 6.0;
/// Maximum number of simultaneously tracked encounters (including silently tracked out-of-range
/// spawns awaiting player approach).
const MAX_ACTIVE: usize = 32;

/// Result of registering a new signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Brand-new encounter added and immediately confirmed; caller should create blip + notify.
    Added {
        idx: usize,
        evicted_blip: Option<BlipHandle>,
    },
    /// Brand-new `ScriptInstance` queued for stabilization; do not alert until confirmed.
    Pending {
        idx: usize,
        evicted_blip: Option<BlipHandle>,
    },
    /// Existing encounter refreshed (same thread/instance or within dedup radius); no duplicate alert.
    /// `moved` is `true` when the encounter's world position shifted by more than 1m.
    Updated { idx: usize, moved: bool },
    /// Signal ignored (too far, story mission, on site cooldown, or invalid coords).
    Ignored,
}

#[derive(Default)]
pub struct EncounterTracker {
    encounters: Vec<ActiveEncounter>,
    recent_sites: Vec<CooldownSite>,
}

impl EncounterTracker {
    pub fn new() -> Self {
        Self {
            encounters: Vec::new(),
            recent_sites: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn encounters(&self) -> &[ActiveEncounter] {
        &self.encounters
    }

    pub fn encounters_mut(&mut self) -> &mut Vec<ActiveEncounter> {
        &mut self.encounters
    }

    /// Ingests a resolved world-position signal, deduplicating by `instance_id`, `area_id`,
    /// `forced_event_key`, `thread_id`, and proximity.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest(
        &mut self,
        source: SignalSource,
        pos: [f32; 3],
        entity: Option<EntityHandle>,
        thread_id: u32,
        instance_id: u32,
        area_id: u32,
        forced_event_key: u32,
        script_hash: u32,
        player_pos: [f32; 3],
        cfg: TrackerConfig,
    ) -> IngestOutcome {
        if !pos.iter().all(|v| v.is_finite())
            || (source.is_script_instance() && instance_id == u32::MAX)
        {
            return IngestOutcome::Ignored;
        }
        if cfg.ignore_missions
            && !source.is_test()
            && crate::natives::is_story_mission_script(script_hash)
        {
            return IngestOutcome::Ignored;
        }
        let dist = distance_2d(player_pos, pos);
        let track_range = (cfg.max_range_m * 1.6).max(600.0);
        if !source.is_test() && dist > track_range {
            return IngestOutcome::Ignored;
        }

        let script_instance_id = if source.is_script_instance() {
            instance_id
        } else {
            0
        };
        let script_area_id = if source == SignalSource::ScriptArea {
            area_id
        } else {
            0
        };
        let forced_key = if source == SignalSource::ForcedEvent {
            forced_event_key
        } else {
            0
        };

        // Deduplicate by script instance_id, area_id, forced_event_key, non-manager thread_id,
        // then spatial proximity.
        if let Some(idx) = self.find_matching(
            source,
            script_instance_id,
            script_area_id,
            forced_key,
            thread_id,
            pos,
        ) {
            let enc = &mut self.encounters[idx];
            let is_confirmed_instance_replacement =
                source.is_script_instance() && enc.source.is_script_instance() && enc.confirmed;

            if source.is_script_instance()
                && script_instance_id != 0
                && enc.source.is_script_instance()
            {
                enc.instance_id = script_instance_id;
            }
            if script_area_id != 0 && enc.area_id == 0 {
                enc.area_id = script_area_id;
            }
            if forced_key != 0
                && enc.source == SignalSource::ForcedEvent
                && enc.forced_event_key == 0
            {
                enc.forced_event_key = forced_key;
            }
            if !source.is_script_instance()
                && !enc.source.is_script_instance()
                && enc.source != SignalSource::ScriptArea
                && !enc.source.is_test()
                && enc.thread_id == 0
                && thread_id != 0
            {
                enc.thread_id = thread_id;
            }

            if is_confirmed_instance_replacement {
                enc.teardown_pending = false;
                enc.grace_remaining_secs = None;
            }

            let moved = if !enc.teardown_pending && enc.grace_remaining_secs.is_none() {
                let moved = distance_2d(enc.pos, pos) > 1.0 || (enc.pos[2] - pos[2]).abs() > 1.0;
                enc.pos = pos;
                if entity.is_some_and(is_valid_entity) {
                    enc.entity = entity;
                }
                enc.last_refresh_secs = enc.age_secs;
                moved
            } else {
                false
            };
            return IngestOutcome::Updated { idx, moved };
        }

        // Suppress repeated re-pings at the same world site while on cooldown.
        if !source.is_test() && self.is_site_on_cooldown(pos) {
            return IngestOutcome::Ignored;
        }

        // Keep the list bounded by evicting the oldest unalerted entry first (or oldest entry
        // overall if all are alerted), returning its blip handle so the caller can remove it.
        let evicted_blip = if self.encounters.len() >= MAX_ACTIVE {
            let evict_idx = self.encounters.iter().position(|e| !e.alerted).unwrap_or(0);
            let evicted = self.encounters.remove(evict_idx);
            (evicted.blip != 0).then_some(evicted.blip)
        } else {
            None
        };

        let confirmed = !source.is_script_instance();
        let in_alert_range = source.is_test() || dist <= cfg.max_range_m;
        let arrived = dist <= ARRIVAL_RADIUS_M;
        let alerted = confirmed && in_alert_range;
        let active = source == SignalSource::TestActive || (alerted && arrived);
        self.encounters.push(ActiveEncounter {
            source,
            pos,
            entity: entity.filter(|&e| is_valid_entity(e)),
            thread_id,
            instance_id: script_instance_id,
            area_id: script_area_id,
            forced_event_key: forced_key,
            blip: 0,
            age_secs: 0.0,
            last_refresh_secs: 0.0,
            confirmed,
            alerted,
            active,
            arrived,
            teardown_pending: false,
            grace_remaining_secs: None,
        });
        let idx = self.encounters.len() - 1;
        if alerted {
            if !source.is_test() {
                self.record_site_cooldown(pos);
            }
            IngestOutcome::Added { idx, evicted_blip }
        } else {
            IngestOutcome::Pending { idx, evicted_blip }
        }
    }

    fn is_site_on_cooldown(&self, pos: [f32; 3]) -> bool {
        self.recent_sites
            .iter()
            .any(|s| distance_2d(s.pos, pos) <= COOLDOWN_RADIUS_M)
    }

    fn record_site_cooldown(&mut self, pos: [f32; 3]) {
        if let Some(site) = self
            .recent_sites
            .iter_mut()
            .find(|s| distance_2d(s.pos, pos) <= COOLDOWN_RADIUS_M)
        {
            site.pos = pos;
            site.remaining_secs = SITE_COOLDOWN_SECS;
            return;
        }
        if self.recent_sites.len() >= 64 {
            self.recent_sites.remove(0);
        }
        self.recent_sites.push(CooldownSite {
            pos,
            remaining_secs: SITE_COOLDOWN_SECS,
        });
    }

    fn find_matching(
        &self,
        source: SignalSource,
        instance_id: u32,
        area_id: u32,
        forced_event_key: u32,
        thread_id: u32,
        pos: [f32; 3],
    ) -> Option<usize> {
        if instance_id != 0
            && let Some(idx) = self
                .encounters
                .iter()
                .position(|e| e.source.is_script_instance() && e.instance_id == instance_id)
        {
            return Some(idx);
        }
        if area_id != 0
            && let Some(idx) = self.encounters.iter().position(|e| e.area_id == area_id)
        {
            return Some(idx);
        }
        if forced_event_key != 0
            && let Some(idx) = self.encounters.iter().position(|e| {
                e.source == SignalSource::ForcedEvent && e.forced_event_key == forced_event_key
            })
        {
            return Some(idx);
        }
        if instance_id == 0
            && forced_event_key == 0
            && thread_id != 0
            && let Some(idx) = self.encounters.iter().position(|e| {
                !e.source.is_script_instance()
                    && e.instance_id == 0
                    && e.forced_event_key == 0
                    && e.thread_id == thread_id
            })
        {
            return Some(idx);
        }
        self.encounters.iter().position(|e| {
            !(source.is_test() && e.source.is_test() && e.source != source)
                && distance_2d(e.pos, pos) <= DEDUP_RADIUS_M
        })
    }

    /// Handles `SCRIPT::_RECORD_SCRIPT_INSTANCE_OUTCOME` for `instance_id`:
    /// - Unconfirmed instances or confirmed encounters the player has already reached (`arrived`)
    ///   are removed immediately.
    /// - Confirmed encounters the player hasn't reached yet enter `teardown_pending` so the pip
    ///   stays visible until the player arrives, leaves `despawn_range`, or hits fallback TTL.
    pub fn remove_by_instance(&mut self, instance_id: u32) -> Vec<BlipHandle> {
        if instance_id == 0 {
            return Vec::new();
        }
        let mut blips = Vec::new();
        self.encounters.retain_mut(|e| {
            if !e.source.is_script_instance() || e.instance_id != instance_id {
                return true;
            }
            if !e.confirmed || !e.alerted || e.arrived {
                if e.blip != 0 {
                    blips.push(e.blip);
                }
                false
            } else {
                e.teardown_pending = true;
                true
            }
        });
        blips
    }

    /// Handles `SCRIPT::_DESTROY_SCRIPT_INSTANCE` for `instance_id`:
    /// - Unconfirmed (stabilizing) instances are dropped immediately.
    /// - Confirmed encounters the player has already reached enter `HANDOFF_GRACE_SECS`.
    /// - Confirmed encounters the player hasn't reached yet enter `teardown_pending` so the pip
    ///   stays visible while driving to the scripted sequence.
    pub fn on_instance_destroyed(&mut self, instance_id: u32) -> Vec<BlipHandle> {
        if instance_id == 0 {
            return Vec::new();
        }
        let mut blips = Vec::new();
        self.encounters.retain_mut(|e| {
            if !e.source.is_script_instance() || e.instance_id != instance_id {
                return true;
            }
            if !e.confirmed || !e.alerted {
                if e.blip != 0 {
                    blips.push(e.blip);
                }
                false
            } else if e.arrived {
                e.grace_remaining_secs = Some(HANDOFF_GRACE_SECS);
                true
            } else {
                e.teardown_pending = true;
                true
            }
        });
        blips
    }

    /// Marks a tracked script-instance encounter as `active = true` (e.g. when the title
    /// transitions its instance state to an active playing state).
    ///
    /// Returns `Some(idx)` if the encounter was already alerted and just transitioned to active
    /// so the caller can replace its map pip and fire Active Encounter notifications.
    pub fn mark_instance_active(&mut self, instance_id: u32) -> Option<usize> {
        if instance_id == 0 || instance_id == u32::MAX {
            return None;
        }
        let (idx, enc) = self
            .encounters
            .iter_mut()
            .enumerate()
            .find(|(_, e)| e.source.is_script_instance() && e.instance_id == instance_id)?;
        if enc.active {
            return None;
        }
        enc.active = true;
        enc.alerted.then_some(idx)
    }

    /// Re-binds an already-confirmed `ScriptInstance` near `pos` to `new_instance_id` and cancels
    /// any pending hand-off grace or teardown timer. If the encounter has not yet alerted, also
    /// updates `enc.source` to `new_source` so classification stays accurate. Returns
    /// `Some((idx, moved))` if a confirmed encounter was re-bound.
    pub fn rebind_confirmed_near(
        &mut self,
        new_source: SignalSource,
        new_instance_id: u32,
        pos: [f32; 3],
    ) -> Option<(usize, bool)> {
        if new_instance_id == 0 || new_instance_id == u32::MAX || !pos.iter().all(|v| v.is_finite())
        {
            return None;
        }
        if let Some((idx, enc)) = self.encounters.iter_mut().enumerate().find(|(_, e)| {
            e.confirmed
                && e.source.is_script_instance()
                && distance_2d(e.pos, pos) <= DEDUP_RADIUS_M
        }) {
            let moved = distance_2d(enc.pos, pos) > 1.0 || (enc.pos[2] - pos[2]).abs() > 1.0;
            enc.instance_id = new_instance_id;
            if !enc.alerted && new_source.is_script_instance() {
                enc.source = new_source;
            }
            enc.pos = pos;
            enc.teardown_pending = false;
            enc.grace_remaining_secs = None;
            enc.last_refresh_secs = enc.age_secs;
            return Some((idx, moved));
        }
        None
    }

    /// Removes forced-event encounters matching `key` (from `args[0]` of `_CLEAR_FORCED_EVENT` /
    /// `_CLEAR_FORCED_EVENT_SITE_STATE`), or falling back to `thread_id` for `ForcedEvent`
    /// encounters when `key == 0`, without clearing unrelated sonar markers on the same thread.
    pub fn remove_forced_event(&mut self, key: u32, thread_id: u32) -> Vec<BlipHandle> {
        if key == 0 && thread_id == 0 {
            return Vec::new();
        }
        let mut blips = Vec::new();
        self.encounters.retain(|e| {
            let matches = if key != 0 {
                e.source == SignalSource::ForcedEvent && e.forced_event_key == key
            } else {
                e.source == SignalSource::ForcedEvent && e.thread_id == thread_id
            };
            if matches {
                if e.blip != 0 {
                    blips.push(e.blip);
                }
                false
            } else {
                true
            }
        });
        blips
    }

    /// Advances timers, promotes stabilized encounters that are within `max_range_m`, promotes
    /// arrived encounters to `Active`, and prunes expired ones.
    pub fn advance_and_prune(
        &mut self,
        dt: f64,
        player_pos: [f32; 3],
        cfg: TrackerConfig,
        mut thread_alive: impl FnMut(u32) -> bool,
        mut entity_pos: impl FnMut(EntityHandle) -> Option<[f32; 3]>,
    ) -> AdvanceResult {
        let dt = dt.max(0.0);
        let mut stale_blips = Vec::new();
        let despawn_range = (cfg.max_range_m * 1.6).max(600.0);

        self.recent_sites.retain_mut(|site| {
            site.remaining_secs -= dt;
            site.remaining_secs > 0.0
        });

        self.encounters.retain_mut(|enc| {
            enc.age_secs += dt;

            // Refresh live position if attached to an entity.
            let mut despawned_unalerted_sonar = false;
            if let Some(ent) = enc.entity {
                match entity_pos(ent) {
                    Some(p) => enc.pos = p,
                    None => {
                        // Entity despawned; drop unalerted SonarEntity immediately so it cannot
                        // fire a phantom alert later, while keeping fallback TTL for already-alerted
                        // markers.
                        enc.entity = None;
                        if enc.source == SignalSource::SonarEntity {
                            if !enc.alerted {
                                despawned_unalerted_sonar = true;
                            } else {
                                enc.thread_id = 0;
                            }
                        }
                    }
                }
            }

            let dist = distance_2d(player_pos, enc.pos);
            if dist <= ARRIVAL_RADIUS_M {
                enc.arrived = true;
            }
            if enc.teardown_pending && enc.arrived && enc.grace_remaining_secs.is_none() {
                enc.grace_remaining_secs = Some(POST_ARRIVAL_CLEAR_SECS);
            }

            let grace_expired = if let Some(rem) = &mut enc.grace_remaining_secs {
                *rem -= dt;
                *rem <= 0.0
            } else {
                false
            };

            let has_lifecycle_tracking = !enc.teardown_pending
                && ((enc.source.is_script_instance() && enc.instance_id != 0)
                    || (!enc.source.is_script_instance() && enc.thread_id != 0));
            let thread_ended = !enc.source.is_script_instance()
                && enc.thread_id != 0
                && !thread_alive(enc.thread_id);
            let idle_secs = enc.age_secs - enc.last_refresh_secs;
            let ttl_expired = cfg.marker_ttl_secs > 0.0
                && !has_lifecycle_tracking
                && idle_secs > cfg.marker_ttl_secs;
            let too_far = !enc.source.is_test() && dist > despawn_range;

            if despawned_unalerted_sonar || grace_expired || thread_ended || ttl_expired || too_far
            {
                if enc.blip != 0 {
                    stale_blips.push(enc.blip);
                }
                false
            } else {
                true
            }
        });

        let mut newly_alerted = Vec::new();
        let mut newly_activated = Vec::new();
        for idx in 0..self.encounters.len() {
            if !self.encounters[idx].confirmed
                && self.encounters[idx].age_secs >= SCRIPT_INSTANCE_STABILIZE_SECS
            {
                self.encounters[idx].confirmed = true;
            }
            let enc = &self.encounters[idx];
            if !enc.confirmed {
                continue;
            }
            let dist = distance_2d(player_pos, enc.pos);
            let pos = enc.pos;
            let is_test = enc.source.is_test();
            if !enc.alerted {
                if is_test || dist <= cfg.max_range_m {
                    if !is_test && self.is_site_on_cooldown(pos) {
                        continue;
                    }
                    let enc = &mut self.encounters[idx];
                    enc.alerted = true;
                    if enc.arrived || enc.source == SignalSource::TestActive {
                        enc.active = true;
                    }
                    newly_alerted.push(idx);
                    if !is_test {
                        self.record_site_cooldown(pos);
                    }
                }
            } else if !enc.active && enc.arrived {
                self.encounters[idx].active = true;
                newly_activated.push(idx);
            }
        }

        AdvanceResult {
            stale_blips,
            newly_alerted,
            newly_activated,
        }
    }

    /// Clears all encounters and site cooldowns, returning their blip handles.
    pub fn clear_all(&mut self) -> Vec<BlipHandle> {
        let blips = self
            .encounters
            .iter()
            .filter_map(|e| (e.blip != 0).then_some(e.blip))
            .collect();
        self.encounters.clear();
        self.recent_sites.clear();
        blips
    }

    /// Returns the nearest alerted active encounter to `player_pos` matching `include`.
    pub fn nearest_matching(
        &self,
        player_pos: [f32; 3],
        include: impl Fn(&ActiveEncounter) -> bool,
    ) -> Option<(&ActiveEncounter, f32)> {
        self.encounters
            .iter()
            .filter(|e| e.confirmed && e.alerted && include(e))
            .map(|e| (e, distance_2d(player_pos, e.pos)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Returns the nearest alerted active encounter to `player_pos`.
    #[cfg(test)]
    pub fn nearest(&self, player_pos: [f32; 3]) -> Option<(&ActiveEncounter, f32)> {
        self.nearest_matching(player_pos, |_| true)
    }

    /// Builds a HUD snapshot relative to `player_pos` (alerted encounters matching the enabled
    /// event-type HUD toggles only).
    pub fn hud_snapshot(
        &self,
        player_pos: [f32; 3],
        show_ambient: bool,
        show_interactive: bool,
        show_active: bool,
    ) -> HudSnapshot {
        let include = |e: &ActiveEncounter| match e.category() {
            EventCategory::Active => show_active,
            EventCategory::Interactive => show_interactive,
            EventCategory::Ambient => show_ambient,
        };
        let active_count = self
            .encounters
            .iter()
            .filter(|e| e.confirmed && e.alerted && include(e))
            .count();
        let Some((nearest, dist)) = self.nearest_matching(player_pos, include) else {
            return HudSnapshot::default();
        };
        HudSnapshot {
            active_count,
            nearest_label: nearest.display_label(),
            nearest_distance_m: dist,
            nearest_dir: cardinal_direction(player_pos, nearest.pos),
            pulse_secs: nearest.age_secs as f32,
        }
    }
}

/// Horizontal (XY) Euclidean distance in meters.
pub fn distance_2d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

/// 8-way compass direction from `from` to `to` (+Y = North, +X = East in RAGE world space).
pub fn cardinal_direction(from: [f32; 3], to: [f32; 3]) -> &'static str {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    if dx.abs() < 1e-3 && dy.abs() < 1e-3 {
        return "HERE";
    }
    // atan2(dx, dy): 0 = North (+Y), +pi/2 = East (+X), pi = South (-Y), -pi/2 = West (-X).
    let deg = dx.atan2(dy).to_degrees().rem_euclid(360.0);
    const DIRS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
    let idx = (((deg + 22.5) / 45.0).floor() as usize) % 8;
    DIRS[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_cfg() -> TrackerConfig {
        TrackerConfig {
            max_range_m: 450.0,
            marker_ttl_secs: 180.0,
            ignore_missions: true,
        }
    }

    #[test]
    fn cardinal_directions_match_rage_axes() {
        let origin = [0.0, 0.0, 0.0];
        assert_eq!(cardinal_direction(origin, [0.0, 100.0, 0.0]), "N");
        assert_eq!(cardinal_direction(origin, [100.0, 100.0, 0.0]), "NE");
        assert_eq!(cardinal_direction(origin, [100.0, 0.0, 0.0]), "E");
        assert_eq!(cardinal_direction(origin, [100.0, -100.0, 0.0]), "SE");
        assert_eq!(cardinal_direction(origin, [0.0, -100.0, 0.0]), "S");
        assert_eq!(cardinal_direction(origin, [-100.0, -100.0, 0.0]), "SW");
        assert_eq!(cardinal_direction(origin, [-100.0, 0.0, 0.0]), "W");
        assert_eq!(cardinal_direction(origin, [-100.0, 100.0, 0.0]), "NW");
    }

    #[test]
    fn deduplicates_by_thread_and_proximity() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        let r1 = tracker.ingest(
            SignalSource::SonarCoords,
            [100.0, 50.0, 10.0],
            None,
            42,
            0,
            0,
            0,
            0x1234,
            player,
            cfg,
        );
        assert_eq!(
            r1,
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None
            }
        );

        // Same thread, moved slightly -> Updated
        let r2 = tracker.ingest(
            SignalSource::ForcedEvent,
            [110.0, 55.0, 10.0],
            None,
            42,
            0,
            0,
            0,
            0x1234,
            player,
            cfg,
        );
        assert_eq!(
            r2,
            IngestOutcome::Updated {
                idx: 0,
                moved: true
            }
        );
        assert_eq!(tracker.encounters().len(), 1);

        // Different thread but within 35m -> Updated
        let r3 = tracker.ingest(
            SignalSource::SonarCoords,
            [115.0, 60.0, 10.0],
            None,
            99,
            0,
            0,
            0,
            0x5678,
            player,
            cfg,
        );
        assert_eq!(
            r3,
            IngestOutcome::Updated {
                idx: 0,
                moved: true
            }
        );
        assert_eq!(tracker.encounters().len(), 1);
    }

    #[test]
    fn ignores_out_of_range_and_story_missions() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Out of range
        assert_eq!(
            tracker.ingest(
                SignalSource::SonarCoords,
                [800.0, 0.0, 10.0],
                None,
                10,
                0,
                0,
                0,
                0xAAAA,
                player,
                cfg,
            ),
            IngestOutcome::Ignored
        );

        // Story mission hash ("gone_fishing")
        let mission_hash = crate::natives::joaat32(b"gone_fishing");
        assert_eq!(
            tracker.ingest(
                SignalSource::SonarCoords,
                [50.0, 50.0, 10.0],
                None,
                11,
                0,
                0,
                0,
                mission_hash,
                player,
                cfg,
            ),
            IngestOutcome::Ignored
        );
    }

    #[test]
    fn prunes_when_thread_ends_or_ttl_expires() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        assert_eq!(
            tracker.ingest(
                SignalSource::ForcedEvent,
                [80.0, 0.0, 10.0],
                None,
                77,
                0,
                0,
                0,
                0x1111,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 9001;

        let res = tracker.advance_and_prune(1.0, player, cfg, |_| false, |_| None);
        assert_eq!(res.stale_blips, vec![9001]);
        assert!(res.newly_alerted.is_empty());
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn instance_removal_only_clears_matching_instance() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // ScriptInstance starts pending until it survives the stabilization window.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [60.0, 0.0, 10.0],
                None,
                6,
                0x2c03,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert!(tracker.nearest(player).is_none());

        // Advance past stabilization window -> confirmed & alerted.
        let res = tracker.advance_and_prune(2.0, player, cfg, |_| true, |_| None);
        assert!(res.stale_blips.is_empty());
        assert_eq!(res.newly_alerted, vec![0]);
        assert!(tracker.nearest(player).is_some());
        tracker.encounters_mut()[0].blip = 79365;

        // Destroying a different candidate on the same manager thread (6) must NOT remove 0x2c03.
        assert!(tracker.remove_by_instance(0x2c02).is_empty());
        assert_eq!(tracker.encounters().len(), 1);

        // Once the player arrives near the encounter, outcome removes it immediately.
        let _ = tracker.advance_and_prune(0.5, [55.0, 0.0, 10.0], cfg, |_| true, |_| None);
        assert_eq!(tracker.remove_by_instance(0x2c03), vec![79365]);
        assert!(tracker.encounters().is_empty());

        // Re-spawning at the same site while on cooldown is ignored.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [62.0, 1.0, 10.0],
                None,
                6,
                0x2c04,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Ignored
        );
    }

    #[test]
    fn transient_script_instance_destroyed_before_stabilizing_never_confirms() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [100.0, 0.0, 10.0],
                None,
                6,
                0x202,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(0.5, player, cfg, |_| true, |_| None);
        assert!(res.newly_alerted.is_empty());
        assert!(tracker.on_instance_destroyed(0x202).is_empty());
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn confirmed_instance_survives_handoff_and_rebinds() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();
        let site = [300.0, 0.0, 10.0];

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site,
                None,
                6,
                0x2602,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![0]);
        tracker.encounters_mut()[0].blip = 79617;

        // Destroy during approach (player far away) -> teardown_pending, marker stays alive.
        assert!(tracker.on_instance_destroyed(0x2602).is_empty());
        assert_eq!(tracker.encounters().len(), 1);
        assert!(tracker.encounters()[0].teardown_pending);

        // Game retries at same site with new instance_id -> re-binds & clears teardown_pending.
        assert_eq!(
            tracker.rebind_confirmed_near(SignalSource::ScriptInstance, 0x2303, site),
            Some((0, false))
        );
        assert_eq!(tracker.encounters()[0].instance_id, 0x2303);
        assert!(!tracker.encounters()[0].teardown_pending);
        assert!(tracker.encounters()[0].grace_remaining_secs.is_none());

        // Advancing 15s does NOT expire it since teardown_pending was cleared.
        let res2 = tracker.advance_and_prune(15.0, player, cfg, |_| true, |_| None);
        assert!(res2.stale_blips.is_empty());
        assert_eq!(tracker.encounters().len(), 1);

        // Once the player arrives near the site, outcome for 0x2303 removes it immediately.
        let _ = tracker.advance_and_prune(0.5, [290.0, 0.0, 10.0], cfg, |_| true, |_| None);
        assert_eq!(tracker.remove_by_instance(0x2303), vec![79617]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn confirmed_instance_waits_for_arrival_after_teardown_then_clears() {
        let mut tracker = EncounterTracker::new();
        let player_far = [0.0, 0.0, 10.0];
        let site = [200.0, 0.0, 10.0];
        let player_arrived = [190.0, 0.0, 10.0];
        let cfg = default_cfg();

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site,
                None,
                6,
                0x2401,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let _ = tracker.advance_and_prune(2.0, player_far, cfg, |_| true, |_| None);
        tracker.encounters_mut()[0].blip = 79362;

        // Destroyed while player is still 200m away -> stays alive while driving over.
        assert!(tracker.on_instance_destroyed(0x2401).is_empty());
        let res1 = tracker.advance_and_prune(30.0, player_far, cfg, |_| true, |_| None);
        assert!(res1.stale_blips.is_empty());
        assert_eq!(tracker.encounters().len(), 1);

        // Player arrives within 30m -> starts short post-arrival clear timer (and activates).
        let res2 = tracker.advance_and_prune(2.0, player_arrived, cfg, |_| true, |_| None);
        assert!(res2.stale_blips.is_empty());
        let res3 = tracker.advance_and_prune(5.0, player_arrived, cfg, |_| true, |_| None);
        assert_eq!(res3.stale_blips, vec![79362]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn tracked_encounters_do_not_expire_on_fallback_ttl() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Tracked ScriptInstance
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [100.0, 0.0, 10.0],
                None,
                6,
                0x2602,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        // Untracked ScriptArea (thread_id=0, area_id=0xf97f62c9)
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptArea,
                [200.0, 0.0, 10.0],
                None,
                0,
                0,
                0xf97f62c9,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 1,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 1001;
        tracker.encounters_mut()[1].blip = 1002;

        // Advance well past marker_ttl_secs (180s): ScriptArea expires, ScriptInstance stays.
        let res = tracker.advance_and_prune(250.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.stale_blips, vec![1002]);
        assert_eq!(res.newly_alerted, vec![0]);
        assert_eq!(tracker.encounters().len(), 1);
        assert_eq!(tracker.encounters()[0].instance_id, 0x2602);
    }

    #[test]
    fn marker_ttl_zero_disables_timeout_but_still_despawns_out_of_range() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let mut cfg = default_cfg();
        cfg.marker_ttl_secs = 0.0;

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptArea,
                [200.0, 0.0, 10.0],
                None,
                0,
                0,
                0xf97f62c9,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 2002;

        // Even after a very long time in range, TTL=0 does not expire the marker.
        let res1 = tracker.advance_and_prune(10_000.0, player, cfg, |_| true, |_| None);
        assert!(res1.stale_blips.is_empty());
        assert_eq!(tracker.encounters().len(), 1);

        // Moving past despawn_range still despawns the marker.
        let far_player = [2_000.0, 0.0, 10.0];
        let res2 = tracker.advance_and_prune(1.0, far_player, cfg, |_| true, |_| None);
        assert_eq!(res2.stale_blips, vec![2002]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn capacity_eviction_returns_oldest_blip_handle() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let mut cfg = default_cfg();
        cfg.max_range_m = 5_000.0;

        for i in 0..MAX_ACTIVE {
            let x = (i as f32 + 1.0) * 100.0;
            let outcome = tracker.ingest(
                SignalSource::ForcedEvent,
                [x, 0.0, 10.0],
                None,
                100 + i as u32,
                0,
                0,
                0,
                0x1111,
                player,
                cfg,
            );
            assert_eq!(
                outcome,
                IngestOutcome::Added {
                    idx: i,
                    evicted_blip: None,
                }
            );
            tracker.encounters_mut()[i].blip = 5000 + i as i32;
        }

        // Inserting one more evicts index 0 and returns its blip handle (5000).
        let outcome = tracker.ingest(
            SignalSource::ForcedEvent,
            [(MAX_ACTIVE as f32 + 2.0) * 100.0, 0.0, 10.0],
            None,
            999,
            0,
            0,
            0,
            0x1111,
            player,
            cfg,
        );
        assert_eq!(
            outcome,
            IngestOutcome::Added {
                idx: MAX_ACTIVE - 1,
                evicted_blip: Some(5000),
            }
        );
        assert_eq!(tracker.encounters().len(), MAX_ACTIVE);
        assert_eq!(tracker.encounters()[0].blip, 5001);
    }

    #[test]
    fn same_tick_init_then_destroy_or_outcome_never_confirms() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Case 1: init followed immediately by destroy in the same tick.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [120.0, 0.0, 10.0],
                None,
                6,
                0x4101,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert!(tracker.on_instance_destroyed(0x4101).is_empty());
        assert!(tracker.encounters().is_empty());

        // Case 2: init followed immediately by outcome in the same tick.
        assert_eq!(
            tracker.ingest(
                SignalSource::MiniMission,
                [220.0, 0.0, 10.0],
                None,
                6,
                0x4102,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert!(tracker.remove_by_instance(0x4102).is_empty());
        assert!(tracker.encounters().is_empty());

        // Advancing past stabilization produces no phantom confirmations.
        let res = tracker.advance_and_prune(3.0, player, cfg, |_| true, |_| None);
        assert!(res.stale_blips.is_empty());
        assert!(res.newly_alerted.is_empty());
    }

    #[test]
    fn rebind_rejects_sentinel_handle_and_tracks_position_move() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();
        let site = [180.0, 0.0, 10.0];

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site,
                None,
                6,
                0x5001,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![0]);

        // Sentinel 0xFFFF_FFFF must be rejected by both rebind and ingest.
        assert_eq!(
            tracker.rebind_confirmed_near(SignalSource::ScriptInstance, u32::MAX, site),
            None
        );
        assert_eq!(tracker.encounters()[0].instance_id, 0x5001);
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [260.0, 0.0, 10.0],
                None,
                6,
                u32::MAX,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Ignored
        );

        // Valid rebind with a shifted position reports moved=true.
        let moved_site = [185.0, 0.0, 10.0];
        assert_eq!(
            tracker.rebind_confirmed_near(SignalSource::ScriptInstance, 0x5002, moved_site),
            Some((0, true))
        );
        assert_eq!(tracker.encounters()[0].instance_id, 0x5002);
        assert_eq!(tracker.encounters()[0].pos, moved_site);
    }

    #[test]
    fn script_area_spatial_match_does_not_clobber_script_instance_id() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Pending ScriptInstance starts stabilizing.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [120.0, 0.0, 10.0],
                None,
                6,
                0x6001,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );

        // Nearby ScriptArea signal within 35m must NOT overwrite `instance_id`.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptArea,
                [130.0, 0.0, 10.0],
                None,
                0,
                0,
                0xDEAD_BEEF,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Updated {
                idx: 0,
                moved: true,
            }
        );
        assert_eq!(tracker.encounters()[0].instance_id, 0x6001);
        assert_eq!(tracker.encounters()[0].area_id, 0xDEAD_BEEF);

        // Destroying the original script instance still matches and drops it before confirmation.
        assert!(tracker.on_instance_destroyed(0x6001).is_empty());
        assert!(tracker.encounters().is_empty());

        let res = tracker.advance_and_prune(3.0, player, cfg, |_| true, |_| None);
        assert!(res.stale_blips.is_empty());
        assert!(res.newly_alerted.is_empty());
    }

    #[test]
    fn unrelated_spatial_match_preserves_teardown_and_grace_timers() {
        let mut tracker = EncounterTracker::new();
        let player_far = [0.0, 0.0, 10.0];
        let site = [200.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Case 1: `teardown_pending` is preserved when unrelated signals match spatially.
        assert_eq!(
            tracker.ingest(
                SignalSource::MiniMission,
                site,
                None,
                6,
                0x6002,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player_far, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![0]);
        tracker.encounters_mut()[0].blip = 7001;

        assert!(tracker.on_instance_destroyed(0x6002).is_empty());
        assert!(tracker.encounters()[0].teardown_pending);

        for (src, area_id) in [
            (SignalSource::ScriptArea, 0xCAFE_BABE),
            (SignalSource::SonarCoords, 0),
            (SignalSource::ForcedEvent, 0),
            (SignalSource::Test, 0),
        ] {
            assert_eq!(
                tracker.ingest(
                    src,
                    [205.0, 0.0, 10.0],
                    None,
                    99,
                    0,
                    area_id,
                    0,
                    0x1234,
                    player_far,
                    cfg,
                ),
                IngestOutcome::Updated {
                    idx: 0,
                    moved: false,
                }
            );
            assert_eq!(tracker.encounters()[0].instance_id, 0x6002);
            assert!(tracker.encounters()[0].teardown_pending);
        }

        // Fallback TTL still expires the tearing-down encounter.
        let res = tracker.advance_and_prune(200.0, player_far, cfg, |_| true, |_| None);
        assert_eq!(res.stale_blips, vec![7001]);
        assert!(tracker.encounters().is_empty());

        // Case 2: active `grace_remaining_secs` is preserved on unrelated spatial match.
        let player_near = [190.0, 0.0, 10.0];
        let site2 = [210.0, 0.0, 10.0];
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site2,
                None,
                6,
                0x6003,
                0,
                0,
                0x5b5eeffe,
                player_near,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player_near, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![0]);
        tracker.encounters_mut()[0].blip = 7002;

        // Player already arrived -> destroy enters HANDOFF_GRACE_SECS.
        assert!(tracker.on_instance_destroyed(0x6003).is_empty());
        assert!(tracker.encounters()[0].grace_remaining_secs.is_some());

        // Unrelated sonar ping within 35m must NOT cancel grace timer.
        assert_eq!(
            tracker.ingest(
                SignalSource::SonarCoords,
                [215.0, 0.0, 10.0],
                None,
                88,
                0,
                0,
                0,
                0x1234,
                player_near,
                cfg,
            ),
            IngestOutcome::Updated {
                idx: 0,
                moved: false,
            }
        );
        assert!(tracker.encounters()[0].grace_remaining_secs.is_some());

        let res = tracker.advance_and_prune(12.0, player_near, cfg, |_| true, |_| None);
        assert_eq!(res.stale_blips, vec![7002]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn script_instance_spatial_match_does_not_copy_manager_thread_onto_script_area() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Active ScriptArea with thread_id=0 (relies on fallback marker_ttl_secs).
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptArea,
                [150.0, 0.0, 10.0],
                None,
                0,
                0,
                0xCAFE_1234,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 8001;

        // ScriptInstance on shared manager thread 6 matches within 35m.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [160.0, 0.0, 10.0],
                None,
                6,
                0x7001,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Updated {
                idx: 0,
                moved: true,
            }
        );
        // Neither a ScriptInstance nor a nearby SonarCoords on a long-lived thread may copy
        // `thread_id` onto the ScriptArea encounter.
        assert_eq!(
            tracker.ingest(
                SignalSource::SonarCoords,
                [155.0, 0.0, 10.0],
                None,
                12,
                0,
                0,
                0,
                0x1234,
                player,
                cfg,
            ),
            IngestOutcome::Updated {
                idx: 0,
                moved: true,
            }
        );
        assert_eq!(tracker.encounters()[0].thread_id, 0);
        assert_eq!(tracker.encounters()[0].instance_id, 0);

        // Fallback TTL still expires the ScriptArea even while thread 6 remains alive.
        let res = tracker.advance_and_prune(250.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.stale_blips, vec![8001]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn forced_event_clear_scopes_by_key_and_preserves_unrelated_sonar() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // ForcedEvent with key 0xFACE_0001 on thread 50.
        assert_eq!(
            tracker.ingest(
                SignalSource::ForcedEvent,
                [100.0, 0.0, 10.0],
                None,
                50,
                0,
                0,
                0xFACE_0001,
                0x1111,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 9101;

        // Unrelated SonarCoords on the same thread 50 at a different site.
        assert_eq!(
            tracker.ingest(
                SignalSource::SonarCoords,
                [250.0, 0.0, 10.0],
                None,
                50,
                0,
                0,
                0,
                0x1111,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 1,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[1].blip = 9102;

        // Cross-thread clear for key 0xFACE_0001 removes only the ForcedEvent, keeping sonar.
        assert_eq!(tracker.remove_forced_event(0xFACE_0001, 99), vec![9101]);
        assert_eq!(tracker.encounters().len(), 1);
        assert_eq!(tracker.encounters()[0].blip, 9102);

        // Nearby ForcedEvent spatially matching a ScriptInstance must NOT let remove_forced_event
        // bypass the ScriptInstance's lifecycle tracking.
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [400.0, 0.0, 10.0],
                None,
                6,
                0x8001,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 1,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![1]);
        tracker.encounters_mut()[1].blip = 9103;
        assert_eq!(
            tracker.ingest(
                SignalSource::ForcedEvent,
                [405.0, 0.0, 10.0],
                None,
                50,
                0,
                0,
                0xFACE_0002,
                0x1111,
                player,
                cfg,
            ),
            IngestOutcome::Updated {
                idx: 1,
                moved: true,
            }
        );
        assert_eq!(tracker.encounters()[1].forced_event_key, 0);
        assert!(tracker.remove_forced_event(0xFACE_0002, 50).is_empty());
        assert_eq!(tracker.encounters().len(), 2);
    }

    #[test]
    fn despawned_sonar_entity_clears_thread_and_retires_on_fallback_ttl() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        assert_eq!(
            tracker.ingest(
                SignalSource::SonarEntity,
                [120.0, 0.0, 10.0],
                Some([0x1234, 0x5678]),
                42,
                0,
                0,
                0,
                0x1111,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        tracker.encounters_mut()[0].blip = 9201;

        // Entity despawns (`entity_pos` returns `None`) while caller thread 42 stays alive.
        let res1 = tracker.advance_and_prune(1.0, player, cfg, |_| true, |_| None);
        assert!(res1.stale_blips.is_empty());
        assert!(tracker.encounters()[0].entity.is_none());
        assert_eq!(tracker.encounters()[0].thread_id, 0);
        // Position stays at last known coordinates (not overwritten with origin).
        assert_eq!(tracker.encounters()[0].pos, [120.0, 0.0, 10.0]);

        // Fallback TTL now retires the blip even while thread 42 remains alive.
        let res2 = tracker.advance_and_prune(200.0, player, cfg, |_| true, |_| None);
        assert_eq!(res2.stale_blips, vec![9201]);
        assert!(tracker.encounters().is_empty());
    }

    #[test]
    fn hud_snapshot_and_nearest_respect_event_type_filters() {
        let mut tracker = EncounterTracker::new();
        let player = [0.0, 0.0, 10.0];
        let cfg = default_cfg();

        // Closer Ambient Event (40m N), farther Interactive Encounter (90m E), and Active Encounter (20m W).
        assert_eq!(
            tracker.ingest(
                SignalSource::Test,
                [0.0, 40.0, 10.0],
                None,
                0,
                0,
                0,
                0,
                0,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert_eq!(
            tracker.ingest(
                SignalSource::TestRed,
                [90.0, 0.0, 10.0],
                None,
                0,
                0,
                0,
                0,
                0,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 1,
                evicted_blip: None,
            }
        );
        assert_eq!(
            tracker.ingest(
                SignalSource::TestActive,
                [-20.0, 0.0, 10.0],
                None,
                0,
                0,
                0,
                0,
                0,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 2,
                evicted_blip: None,
            }
        );

        // All enabled -> nearest is Active Encounter (20m W), total count 3.
        let all = tracker.hud_snapshot(player, true, true, true);
        assert_eq!(all.active_count, 3);
        assert_eq!(all.nearest_label, "Active Encounter");
        assert_eq!(all.nearest_dir, "W");
        assert!((all.nearest_distance_m - 20.0).abs() < 0.1);

        // Ambient + Interactive only -> nearest is Ambient (40m N), count 2.
        let both = tracker.hud_snapshot(player, true, true, false);
        assert_eq!(both.active_count, 2);
        assert_eq!(both.nearest_label, "Ambient Event");
        assert_eq!(both.nearest_dir, "N");
        assert!((both.nearest_distance_m - 40.0).abs() < 0.1);

        // Interactive only -> ignores closer Active & Ambient, shows Interactive (90m E), count 1.
        let interactive_only = tracker.hud_snapshot(player, false, true, false);
        assert_eq!(interactive_only.active_count, 1);
        assert_eq!(interactive_only.nearest_label, "Interactive Encounter");
        assert_eq!(interactive_only.nearest_dir, "E");
        assert!((interactive_only.nearest_distance_m - 90.0).abs() < 0.1);

        // Active only -> shows Active (20m W), count 1.
        let active_only = tracker.hud_snapshot(player, false, false, true);
        assert_eq!(active_only.active_count, 1);
        assert_eq!(active_only.nearest_label, "Active Encounter");
        assert_eq!(active_only.nearest_dir, "W");

        // None enabled -> empty snapshot.
        let none = tracker.hud_snapshot(player, false, false, false);
        assert_eq!(none.active_count, 0);

        // nearest_matching filters by predicate as expected.
        let (maj, maj_dist) = tracker
            .nearest_matching(player, |e| e.category() == EventCategory::Interactive)
            .expect("interactive encounter should match");
        assert_eq!(maj.source, SignalSource::TestRed);
        assert!((maj_dist - 90.0).abs() < 0.1);
    }

    #[test]
    fn short_max_range_tracks_distant_spawn_silently_then_alerts_and_activates_on_approach() {
        let mut tracker = EncounterTracker::new();
        let mut cfg = default_cfg();
        cfg.max_range_m = 75.0;

        let site = [180.0, 0.0, 10.0];
        let player_far = [0.0, 0.0, 10.0];

        // Encounter spawns at 180m while max_range is 75m -> silently tracked (Pending).
        assert_eq!(
            tracker.ingest(
                SignalSource::MiniMission,
                site,
                None,
                6,
                0x3a01,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );

        // Stabilizes past 1.5s while still 180m away -> confirmed, but NOT alerted yet.
        let res1 = tracker.advance_and_prune(2.0, player_far, cfg, |_| true, |_| None);
        assert!(res1.newly_alerted.is_empty());
        assert!(res1.newly_activated.is_empty());
        assert!(tracker.nearest(player_far).is_none());
        assert!(tracker.encounters()[0].confirmed);
        assert!(!tracker.encounters()[0].alerted);

        // Player drives within 75m (60m away) -> alerts as Interactive Encounter!
        let player_in_range = [120.0, 0.0, 10.0];
        let res2 = tracker.advance_and_prune(0.5, player_in_range, cfg, |_| true, |_| None);
        assert_eq!(res2.newly_alerted, vec![0]);
        assert!(res2.newly_activated.is_empty());
        assert_eq!(
            tracker.encounters()[0].category(),
            EventCategory::Interactive
        );
        assert!(tracker.nearest(player_in_range).is_some());

        // Player drives within 30m (20m away) -> promotes to Active Encounter!
        let player_arrived = [160.0, 0.0, 10.0];
        let res3 = tracker.advance_and_prune(0.5, player_arrived, cfg, |_| true, |_| None);
        assert!(res3.newly_alerted.is_empty());
        assert_eq!(res3.newly_activated, vec![0]);
        assert_eq!(tracker.encounters()[0].category(), EventCategory::Active);
        assert_eq!(tracker.encounters()[0].display_label(), "Active Encounter");
    }

    #[test]
    fn instance_state_transition_promotes_encounter_to_active() {
        let mut tracker = EncounterTracker::new();
        let cfg = default_cfg();
        let player = [0.0, 0.0, 10.0];
        let site = [120.0, 0.0, 10.0];

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site,
                None,
                6,
                0x3b02,
                0,
                0,
                0x5b5eeffe,
                player,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res = tracker.advance_and_prune(2.0, player, cfg, |_| true, |_| None);
        assert_eq!(res.newly_alerted, vec![0]);
        assert_eq!(tracker.encounters()[0].category(), EventCategory::Ambient);

        // Title transitions instance state to active (state == 2) while player is still 120m away.
        assert_eq!(tracker.mark_instance_active(0x3b02), Some(0));
        assert_eq!(tracker.encounters()[0].category(), EventCategory::Active);
        // Repeat calls are idempotent.
        assert_eq!(tracker.mark_instance_active(0x3b02), None);
    }

    #[test]
    fn test_hotkey_markers_all_spawn_distinctly_without_dedup_collision() {
        let mut tracker = EncounterTracker::new();
        let cfg = default_cfg();
        let player = [0.0, 0.0, 10.0];

        // Exact Shift+F10 offsets and insertion order along +Y (20m, 60m, 100m N).
        let tests = [
            (SignalSource::TestActive, 20.0, EventCategory::Active),
            (SignalSource::Test, 60.0, EventCategory::Ambient),
            (SignalSource::TestRed, 100.0, EventCategory::Interactive),
        ];
        for (idx, (source, dy, expected_cat)) in tests.into_iter().enumerate() {
            assert_eq!(
                tracker.ingest(
                    source,
                    [player[0], player[1] + dy, player[2]],
                    None,
                    0,
                    0,
                    0,
                    0,
                    0,
                    player,
                    cfg,
                ),
                IngestOutcome::Added {
                    idx,
                    evicted_blip: None,
                }
            );
            assert_eq!(tracker.encounters()[idx].category(), expected_cat);
        }
        assert_eq!(tracker.encounters().len(), 3);

        // Even if two distinct test categories are placed within DEDUP_RADIUS_M (e.g. 20m apart),
        // they must not swallow each other.
        let mut close_tracker = EncounterTracker::new();
        assert_eq!(
            close_tracker.ingest(
                SignalSource::TestActive,
                [0.0, 20.0, 10.0],
                None,
                0,
                0,
                0,
                0,
                0,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert_eq!(
            close_tracker.ingest(
                SignalSource::Test,
                [0.0, 40.0, 10.0],
                None,
                0,
                0,
                0,
                0,
                0,
                player,
                cfg,
            ),
            IngestOutcome::Added {
                idx: 1,
                evicted_blip: None,
            }
        );
        assert_eq!(close_tracker.encounters().len(), 2);
    }

    #[test]
    fn despawned_deferred_sonar_entity_is_dropped_immediately_without_phantom_alert() {
        let mut tracker = EncounterTracker::new();
        let mut cfg = default_cfg();
        cfg.max_range_m = 75.0;
        cfg.marker_ttl_secs = 0.0; // timeout disabled

        let player_far = [0.0, 0.0, 10.0];
        let site = [180.0, 0.0, 10.0];

        assert_eq!(
            tracker.ingest(
                SignalSource::SonarEntity,
                site,
                Some([0x1234, 0x5678]),
                42,
                0,
                0,
                0,
                0x1111,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );

        // Entity despawns while encounter is still unalerted -> dropped immediately.
        let res1 = tracker.advance_and_prune(1.0, player_far, cfg, |_| true, |_| None);
        assert!(res1.newly_alerted.is_empty());
        assert!(tracker.encounters().is_empty());

        // Driving right up to the old coordinates later produces no phantom alert.
        let res2 = tracker.advance_and_prune(1.0, [170.0, 0.0, 10.0], cfg, |_| true, |_| None);
        assert!(res2.newly_alerted.is_empty());
    }

    #[test]
    fn simultaneous_deferred_range_entry_enforces_site_cooldown() {
        let mut tracker = EncounterTracker::new();
        let mut cfg = default_cfg();
        cfg.max_range_m = 75.0;

        let player_far = [0.0, 0.0, 10.0];
        // Two deferred encounters 40m apart (> 35m dedup radius, < 45m cooldown radius).
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [160.0, 0.0, 10.0],
                None,
                6,
                0x9001,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                [200.0, 0.0, 10.0],
                None,
                6,
                0x9002,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 1,
                evicted_blip: None,
            }
        );

        // Both stabilize while out of range.
        let res1 = tracker.advance_and_prune(2.0, player_far, cfg, |_| true, |_| None);
        assert!(res1.newly_alerted.is_empty());

        // Player enters within 75m of BOTH on the same poll (180m is 20m from each) ->
        // only the first alerts; the second is suppressed by site cooldown.
        let res2 = tracker.advance_and_prune(0.5, [180.0, 0.0, 10.0], cfg, |_| true, |_| None);
        assert_eq!(res2.newly_alerted, vec![0]);
    }

    #[test]
    fn deferred_rebind_updates_source_before_alerting() {
        let mut tracker = EncounterTracker::new();
        let mut cfg = default_cfg();
        cfg.max_range_m = 75.0;

        let player_far = [0.0, 0.0, 10.0];
        let site = [180.0, 0.0, 10.0];

        assert_eq!(
            tracker.ingest(
                SignalSource::ScriptInstance,
                site,
                None,
                6,
                0x9101,
                0,
                0,
                0x5b5eeffe,
                player_far,
                cfg,
            ),
            IngestOutcome::Pending {
                idx: 0,
                evicted_blip: None,
            }
        );
        let res1 = tracker.advance_and_prune(2.0, player_far, cfg, |_| true, |_| None);
        assert!(res1.newly_alerted.is_empty());
        assert_eq!(tracker.encounters()[0].category(), EventCategory::Ambient);

        // Rebind to MiniMission while still unalerted -> upgrades source to MiniMission.
        assert_eq!(
            tracker.rebind_confirmed_near(SignalSource::MiniMission, 0x9102, site),
            Some((0, false))
        );
        assert_eq!(
            tracker.encounters()[0].category(),
            EventCategory::Interactive
        );

        // Entering range now alerts as Interactive Encounter.
        let res2 = tracker.advance_and_prune(0.5, [120.0, 0.0, 10.0], cfg, |_| true, |_| None);
        assert_eq!(res2.newly_alerted, vec![0]);
        assert_eq!(
            tracker.encounters()[0].category(),
            EventCategory::Interactive
        );
    }
}
