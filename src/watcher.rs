//! ABI v1.6 `native_watch` hooks for random encounter / world event detection,
//! plus defensive script-argument coordinate/entity extraction and TLS thread inspection.

use pengvin_mod::Host;
use pengvin_mod::hooks::{Memory, Natives};
use pengvin_mod::native_watch::{NativePostFn, NativeWatchDesc};

use crate::natives::{
    EntityHandle, H_ADD_FORCED_EVENT_AT_COORDS, H_BLIP_ADD_FOR_COORDS, H_BLIP_ADD_FOR_ENTITY,
    H_CLEAR_FORCED_EVENT, H_CLEAR_FORCED_EVENT_SITE_STATE, H_DESTROY_SCRIPT_INSTANCE,
    H_GET_SCRIPT_AREA_POSITION, H_GET_TRANSFORM_POSITION_FROM_GUID,
    H_GET_WORLD_EVENTS_OF_AREA_DEFINITION, H_NOTIFY_PLAYER_OF_SCRIPT_AREA,
    H_RECORD_SCRIPT_INSTANCE_OUTCOME, H_SELECT_WORLD_EVENT_ASYNC, H_SET_INSTANCE_INITIALIZED,
    H_SET_INSTANCE_OPTION_FLAG, H_SET_INSTANCE_STATE, H_TRIGGER_SONAR_BLIP,
    H_TRIGGER_SONAR_BLIP_ON_ENTITY, H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID,
    H_UPDATE_SCRIPT_INSTANCE_POSITION, TITLE_BUILD_IMAGE_SIZE, TITLE_BUILD_TIMESTAMP,
    does_entity_exist, get_hash_of_this_script_name, get_id_of_this_thread, is_valid_entity,
    unpack_vec3,
};
use crate::tracker::distance_2d;

/// HUD controller singleton RVA (title build 1.0.2.1).
const HUD_CONTROLLER_RVA: usize = 0x78A_EED0;
/// Group index for the title's top compass / radar bar inside the HUD controller table (`+0x20`).
const COMPASS_GROUP_ID: usize = 0x58;

/// Reads the live `[u32; 3]` visibility state words of the title's top compass HUD group (`0x58`).
/// Gated on build 1.0.2.1 PE timestamp and `SizeOfImage`; returns `None` on other builds or if the
/// HUD controller isn't live.
pub fn read_compass_group_states(host: &Host) -> Option<[u32; 3]> {
    if host.title_timestamp() != TITLE_BUILD_TIMESTAMP
        || host.title_image_size() != TITLE_BUILD_IMAGE_SIZE
    {
        return None;
    }
    let title_base = host.title_base();
    if title_base == 0 {
        return None;
    }
    let memory = host.memory();
    let hud_ptr = read_u64(&memory, (title_base + HUD_CONTROLLER_RVA) as u64)? as usize;
    if !(0x1_0000..=0x7FFF_FFFF_FFFF).contains(&hud_ptr) {
        return None;
    }
    let group_ptr = read_u64(&memory, (hud_ptr + 0x20 + COMPASS_GROUP_ID * 8) as u64)? as usize;
    if !(0x1_0000..=0x7FFF_FFFF_FFFF).contains(&group_ptr) {
        return None;
    }
    let mut buf = [0u8; 16];
    if !memory.read(group_ptr, &mut buf) {
        return None;
    }
    let s0 = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let s1 = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    let s2 = u32::from_le_bytes(buf[8..12].try_into().ok()?);
    let id = u32::from_le_bytes(buf[12..16].try_into().ok()?);
    (id == COMPASS_GROUP_ID as u32).then_some([s0, s1, s2])
}

/// World coordinate sanity bounds for the title (meters).
const MAX_WORLD_XY: f32 = 12_000.0;
const MIN_WORLD_Z: f32 = -500.0;
const MAX_WORLD_Z: f32 = 2_500.0;

/// Metadata about the script thread currently invoking a watched native.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallerThread {
    pub thread_id: u32,
    pub script_hash: u32,
}

/// Queries the active script thread's real `thread_id` and `script_hash` via verified natives.
///
/// # Safety
/// Must be called on the title's script thread (e.g. inside a `native_watch` callback).
pub unsafe fn current_caller_thread(natives: &Natives) -> CallerThread {
    let thread_id = unsafe { get_id_of_this_thread(natives) };
    let script_hash = unsafe { get_hash_of_this_script_name(natives) };
    CallerThread {
        thread_id,
        script_hash,
    }
}

/// Reads a single `u32` from title memory using PengVIn's fault-guarded reader.
pub fn read_u32(memory: &Memory, addr: u64) -> Option<u32> {
    if !(0x1_0000..=0x7FFF_FFFF_FFFF).contains(&addr) {
        return None;
    }
    let mut buf = [0u8; 4];
    memory
        .read(addr as usize, &mut buf)
        .then(|| u32::from_le_bytes(buf))
}

/// Reads a single `u64` from title memory using PengVIn's fault-guarded reader.
pub fn read_u64(memory: &Memory, addr: u64) -> Option<u64> {
    if !(0x1_0000..=0x7FFF_FFFF_FFFF).contains(&addr) {
        return None;
    }
    let mut buf = [0u8; 8];
    memory
        .read(addr as usize, &mut buf)
        .then(|| u64::from_le_bytes(buf))
}

/// Reads up to `N` 64-bit words from a title pointer for debug logging.
pub fn preview_struct_words(memory: &Memory, addr: u64, count: usize) -> Option<Vec<u64>> {
    if !(0x1_0000..=0x7FFF_FFFF_FFFF).contains(&addr) {
        return None;
    }
    let count = count.min(16);
    let mut buf = vec![0u8; count * 8];
    if !memory.read(addr as usize, &mut buf) {
        return None;
    }
    let words = buf
        .as_chunks::<8>()
        .0
        .iter()
        .map(|&c| u64::from_le_bytes(c))
        .collect();
    Some(words)
}

/// Returns true if `pos` looks like a real world coordinate in the title (not all-zero, not NaN/huge).
pub fn is_plausible_world_pos(pos: [f32; 3]) -> bool {
    let [x, y, z] = pos;
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return false;
    }
    if x.abs() > MAX_WORLD_XY || y.abs() > MAX_WORLD_XY || !(MIN_WORLD_Z..=MAX_WORLD_Z).contains(&z)
    {
        return false;
    }
    // Reject near-origin (0, 0, 0) / small integer bit-patterns misinterpreted as subnormal floats.
    (x.abs() > 1.0 || y.abs() > 1.0)
        && (x == 0.0 || x.abs() >= 1e-3)
        && (y == 0.0 || y.abs() >= 1e-3)
}

/// Extracts world coordinates from a watched native's script stack cells.
///
/// Supports both the title's packed 16-byte Vec3 convention (`[x|y, z]`) and unpacked 3-cell floats
/// (`[x, y, z]`), starting at any cell offset (e.g. after a leading hash argument).
pub fn extract_coords_from_args(args: &[u64]) -> Option<[f32; 3]> {
    // 1. Prefer packed 16-byte Vec3 pairs where `args[i]` actually has a non-zero upper 32-bit
    //    `y` lane and `args[i + 1]` has zero upper 32 bits (`z` lane).
    for i in 0..args.len().saturating_sub(1) {
        if (args[i] >> 32) != 0 && (args[i + 1] >> 32) == 0 {
            let pos = unpack_vec3([args[i], args[i + 1]]);
            if is_plausible_world_pos(pos) {
                return Some(pos);
            }
        }
    }

    // 2. Check 3 consecutive unpacked f32 cells (each with upper 32 bits == 0).
    for i in 0..args.len().saturating_sub(2) {
        if (args[i] >> 32) == 0 && (args[i + 1] >> 32) == 0 && (args[i + 2] >> 32) == 0 {
            let pos = [
                f32::from_bits(args[i] as u32),
                f32::from_bits(args[i + 1] as u32),
                f32::from_bits(args[i + 2] as u32),
            ];
            if is_plausible_world_pos(pos) {
                return Some(pos);
            }
        }
    }

    // 3. Final fallback: packed Vec3 whose `y` happens to be exactly 0.0.
    for i in 0..args.len().saturating_sub(1) {
        if (args[i] >> 32) == 0 && (args[i + 1] >> 32) == 0 {
            let pos = unpack_vec3([args[i], args[i + 1]]);
            if is_plausible_world_pos(pos) {
                return Some(pos);
            }
        }
    }

    None
}

/// Extracts a valid 16-byte `EntityHandle` from a watched native's script stack cells by probing
/// consecutive pairs with `ENTITY::DOES_ENTITY_EXIST`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn extract_entity_from_args(natives: &Natives, args: &[u64]) -> Option<EntityHandle> {
    if args.len() < 2 {
        return None;
    }
    // Check index 1 first (`(type_hash, Entity)`), then index 0 (`(Entity, ...)`), then any other.
    let mut order: Vec<usize> = Vec::with_capacity(args.len() - 1);
    if args.len() >= 3 {
        order.push(1);
    }
    order.push(0);
    for i in 2..args.len() - 1 {
        order.push(i);
    }

    for i in order {
        let candidate = [args[i], args[i + 1]];
        if is_valid_entity(candidate) && unsafe { does_entity_exist(natives, candidate) } {
            return Some(candidate);
        }
    }
    None
}

/// Extracts coordinates from `args`, falling back to scanning pointed-to structs (first 256 bytes)
/// for a `Vec3` near `player_pos` (within `search_radius_m`).
pub fn extract_coords_with_memory(
    memory: &Memory,
    args: &[u64],
    player_pos: Option<[f32; 3]>,
    search_radius_m: f32,
) -> Option<[f32; 3]> {
    if let Some(pos) = extract_coords_from_args(args) {
        return Some(pos);
    }
    let player = player_pos?;
    let radius = search_radius_m.clamp(50.0, 2_000.0);
    for &arg in args {
        if (0x1_0000..=0x7FFF_FFFF_FFFF).contains(&arg) {
            let mut buf = [0u8; 256];
            if memory.read(arg as usize, &mut buf)
                && let Some(pos) = find_vec3_near(&buf, player, radius)
            {
                return Some(pos);
            }
        }
    }
    None
}

/// Scans a raw struct buffer at 4-byte offsets for a finite world `Vec3` within `max_dist` of
/// `player` (both XY distance and reasonable Z delta).
pub fn find_vec3_near(buf: &[u8], player: [f32; 3], max_dist: f32) -> Option<[f32; 3]> {
    let mut off = 0;
    while off + 12 <= buf.len() {
        let pos = [
            f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]),
            f32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]),
            f32::from_le_bytes([buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11]]),
        ];
        if is_plausible_world_pos(pos)
            && distance_2d(player, pos) <= max_dist
            && (pos[2] - player[2]).abs() <= 400.0
        {
            return Some(pos);
        }
        off += 4;
    }
    None
}

/// Extracts a packed `Vec3` at a specific cell offset if plausible.
pub fn extract_packed_vec3_at(args: &[u64], offset: usize) -> Option<[f32; 3]> {
    if offset + 2 > args.len() {
        return None;
    }
    let pos = unpack_vec3([args[offset], args[offset + 1]]);
    is_plausible_world_pos(pos).then_some(pos)
}

/// Extracts world coordinates for `HUD::TRIGGER_SONAR_BLIP`, preferring the verified packed
/// `Vec3` argument slots before falling back to generic scanning.
pub fn extract_coord_native_pos(args: &[u64]) -> Option<[f32; 3]> {
    extract_packed_vec3_at(args, 1)
        .or_else(|| extract_packed_vec3_at(args, 0))
        .or_else(|| extract_coords_from_args(args))
}

/// Extracts world coordinates for `MISC::_ADD_FORCED_EVENT_AT_COORDS` (11 args in build 1.0.2.1),
/// which passes its packed `Vec3` in cells `3..5`.
pub fn extract_forced_event_pos(args: &[u64]) -> Option<[f32; 3]> {
    extract_packed_vec3_at(args, 3)
}

/// Verified return-value cell count for each watched native in title build 1.0.2.1.
/// Prevents reading past the script interpreter's native return slot in `on_native_post`.
pub const fn watched_native_return_cells(hash: u64) -> usize {
    match hash {
        H_BLIP_ADD_FOR_COORDS | H_BLIP_ADD_FOR_ENTITY | H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID => 1,
        H_GET_TRANSFORM_POSITION_FROM_GUID | H_GET_SCRIPT_AREA_POSITION => 2,
        _ => 0,
    }
}

/// All native watches installed by Encounter Radar.
pub const WATCHED_NATIVES: &[(&str, u64)] = &[
    ("HUD::TRIGGER_SONAR_BLIP", H_TRIGGER_SONAR_BLIP),
    (
        "MAP::_TRIGGER_SONAR_BLIP_ON_ENTITY",
        H_TRIGGER_SONAR_BLIP_ON_ENTITY,
    ),
    (
        "MISC::_ADD_FORCED_EVENT_AT_COORDS",
        H_ADD_FORCED_EVENT_AT_COORDS,
    ),
    ("MISC::_CLEAR_FORCED_EVENT", H_CLEAR_FORCED_EVENT),
    (
        "SCRIPT::_CLEAR_FORCED_EVENT_SITE_STATE",
        H_CLEAR_FORCED_EVENT_SITE_STATE,
    ),
    (
        "MISC::_SELECT_WORLD_EVENT_ASYNC",
        H_SELECT_WORLD_EVENT_ASYNC,
    ),
    (
        "MISC::_GET_WORLD_EVENTS_OF_AREA_DEFINITION",
        H_GET_WORLD_EVENTS_OF_AREA_DEFINITION,
    ),
    (
        "SCRIPT::_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID",
        H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID,
    ),
    (
        "MISC::_UPDATE_SCRIPT_INSTANCE_POSITION",
        H_UPDATE_SCRIPT_INSTANCE_POSITION,
    ),
    (
        "MISC::_SET_INSTANCE_INITIALIZED",
        H_SET_INSTANCE_INITIALIZED,
    ),
    ("MISC::_SET_INSTANCE_STATE", H_SET_INSTANCE_STATE),
    (
        "MISC::_SET_INSTANCE_OPTION_FLAG",
        H_SET_INSTANCE_OPTION_FLAG,
    ),
    (
        "SCRIPT::_DESTROY_SCRIPT_INSTANCE",
        H_DESTROY_SCRIPT_INSTANCE,
    ),
    (
        "SCRIPT::_RECORD_SCRIPT_INSTANCE_OUTCOME",
        H_RECORD_SCRIPT_INSTANCE_OUTCOME,
    ),
    (
        "PLAYER::_NOTIFY_PLAYER_OF_SCRIPT_AREA",
        H_NOTIFY_PLAYER_OF_SCRIPT_AREA,
    ),
    (
        "SCRIPT::_GET_TRANSFORM_POSITION_FROM_GUID",
        H_GET_TRANSFORM_POSITION_FROM_GUID,
    ),
    (
        "MISC::_GET_SCRIPT_AREA_POSITION",
        H_GET_SCRIPT_AREA_POSITION,
    ),
    ("MAP::BLIP_ADD_FOR_COORDS", H_BLIP_ADD_FOR_COORDS),
    ("MAP::BLIP_ADD_FOR_ENTITY", H_BLIP_ADD_FOR_ENTITY),
];

/// Registers post-call native watches for all encounter/world-event natives.
pub fn install_watches(host: Host, post: NativePostFn, user: usize) -> Vec<(&'static str, u64)> {
    let api = host.raw().native_watch;
    let mut handles = Vec::new();
    for &(name, hash) in WATCHED_NATIVES {
        let desc = NativeWatchDesc {
            size: NativeWatchDesc::SIZE_V1_6,
            hash,
            pre: None,
            post: Some(post),
            user,
        };
        // SAFETY: `desc` is a valid v1.6 descriptor and `post` stays valid until `shutdown`.
        let handle = unsafe { (api.watch)(api.ctx, &desc) };
        if handle != 0 {
            handles.push((name, handle));
        }
    }
    handles
}

/// Removes all active native watches.
pub fn remove_watches(host: Host, handles: &mut Vec<(&'static str, u64)>) {
    let api = host.raw().native_watch;
    for (_, handle) in handles.drain(..) {
        if handle != 0 {
            // SAFETY: `handle` came from `api.watch` and `shutdown` runs outside callbacks.
            unsafe { (api.unwatch)(api.ctx, handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::natives::pack_vec3;

    #[test]
    fn extracts_packed_vec3_after_hash() {
        let pos = [1234.5_f32, -842.25_f32, 31.5_f32];
        let packed = pack_vec3(pos);
        let args = [0x9A7F_B0BF_u64, packed[0], packed[1]];
        assert_eq!(extract_coords_from_args(&args), Some(pos));
    }

    #[test]
    fn extracts_unpacked_f32_coords_after_hash() {
        let pos = [-512.0_f32, 2048.5_f32, 18.25_f32];
        let args = [
            0x1234_5678_u64,
            u64::from(pos[0].to_bits()),
            u64::from(pos[1].to_bits()),
            u64::from(pos[2].to_bits()),
        ];
        assert_eq!(extract_coords_from_args(&args), Some(pos));
    }

    #[test]
    fn rejects_zero_or_integer_garbage() {
        let args = [0u64, 1u64, 2u64, 3u64];
        assert_eq!(extract_coords_from_args(&args), None);
    }

    #[test]
    fn extracts_forced_event_pos_from_cells_3_to_5() {
        let decoy = pack_vec3([100.0_f32, 200.0_f32, 15.0_f32]);
        let actual = [1450.25_f32, -912.5_f32, 28.0_f32];
        let packed = pack_vec3(actual);
        let args = [
            0xABCD_1234_u64,
            decoy[0],
            decoy[1],
            packed[0],
            packed[1],
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        assert_eq!(extract_forced_event_pos(&args), Some(actual));
    }
}
