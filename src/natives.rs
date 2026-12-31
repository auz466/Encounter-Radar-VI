//! Binary-verified title build 1.0.2.1 native hashes and typed cell-layout wrappers
//! over `pengvin_mod::hooks::Natives`.

use std::sync::OnceLock;

use pengvin_mod::hooks::Natives;

/// Verified PE timestamp and `SizeOfImage` for title build `1.0.2.1`.
pub const TITLE_BUILD_TIMESTAMP: u32 = 0x6AF7_83D4;
pub const TITLE_BUILD_IMAGE_SIZE: u32 = 0x0B06_D000;

/// 16-byte title entity/ped handle (`lo | hi == 0` is invalid).
pub type EntityHandle = [u64; 2];

/// 4-byte title blip handle (`0` is invalid).
pub type BlipHandle = i32;

// --- Watched encounter / world-event natives ---
/// `HUD::TRIGGER_SONAR_BLIP` — brief minimap sonar pulse used by ambient/random encounters.
pub const H_TRIGGER_SONAR_BLIP: u64 = 0xC320_3F11_8D22_BCD0;
/// `MAP::_TRIGGER_SONAR_BLIP_ON_ENTITY` — entity-attached minimap sonar pulse.
pub const H_TRIGGER_SONAR_BLIP_ON_ENTITY: u64 = 0x5A3B_2836_F385_DD76;
/// `MISC::_ADD_FORCED_EVENT_AT_COORDS` — world forced-event / encounter spawn at coords.
pub const H_ADD_FORCED_EVENT_AT_COORDS: u64 = 0xD66C_DDD3_B29D_CF00;
/// `MISC::_CLEAR_FORCED_EVENT` — clears an active forced event.
pub const H_CLEAR_FORCED_EVENT: u64 = 0xD9EA_EE48_3BF3_33D0;
/// `SCRIPT::_CLEAR_FORCED_EVENT_SITE_STATE` — clears forced event site state.
pub const H_CLEAR_FORCED_EVENT_SITE_STATE: u64 = 0x0603_75BA_5678_B755;
/// `MISC::_SELECT_WORLD_EVENT_ASYNC` — selects an open-world random event for a nearby area.
pub const H_SELECT_WORLD_EVENT_ASYNC: u64 = 0xDA34_BB10_F77B_476C;
/// `MISC::_GET_WORLD_EVENTS_OF_AREA_DEFINITION` — queries world events defined for an area.
pub const H_GET_WORLD_EVENTS_OF_AREA_DEFINITION: u64 = 0x8522_5889_AB61_7288;
/// `SCRIPT::_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID` — begins a world-event script instance.
pub const H_TRY_BEGIN_SCRIPT_INSTANCE_FOR_GUID: u64 = 0x0302_9916_C19A_E4B1;
/// `MISC::_UPDATE_SCRIPT_INSTANCE_POSITION` — updates a live script instance's world coordinates.
pub const H_UPDATE_SCRIPT_INSTANCE_POSITION: u64 = 0x2018_D503_E01E_C7B9;
/// `MISC::_SET_INSTANCE_INITIALIZED` — marks a world-event script instance as initialized.
pub const H_SET_INSTANCE_INITIALIZED: u64 = 0x9EBF_C4FF_DE6E_FF9F;
/// `MISC::_SET_INSTANCE_STATE` — transitions a world-event script instance's state.
pub const H_SET_INSTANCE_STATE: u64 = 0xDC18_7D6C_AD04_9810;
/// `MISC::_SET_INSTANCE_OPTION_FLAG` — sets option/type flags on a script instance.
pub const H_SET_INSTANCE_OPTION_FLAG: u64 = 0x76FF_D428_E41F_DC9E;
/// `SCRIPT::_DESTROY_SCRIPT_INSTANCE` — tears down a finished script instance.
pub const H_DESTROY_SCRIPT_INSTANCE: u64 = 0x5279_47B6_825C_609A;
/// `SCRIPT::_RECORD_SCRIPT_INSTANCE_OUTCOME` — records completion/failure of a script instance.
pub const H_RECORD_SCRIPT_INSTANCE_OUTCOME: u64 = 0xB485_7418_71C7_10D6;
/// `PLAYER::_NOTIFY_PLAYER_OF_SCRIPT_AREA` — notifies the player of an active script area.
pub const H_NOTIFY_PLAYER_OF_SCRIPT_AREA: u64 = 0xEE60_0F22_A065_7B1F;
/// `SCRIPT::_GET_TRANSFORM_POSITION_FROM_GUID` — resolves a 16-byte `scrGuid` to a world `Vec3`.
pub const H_GET_TRANSFORM_POSITION_FROM_GUID: u64 = 0x80FE_FC77_1728_5E68;
/// `MISC::_GET_SCRIPT_AREA_POSITION` — resolves a script area handle to a world `Vec3`.
pub const H_GET_SCRIPT_AREA_POSITION: u64 = 0xF77F_6F37_AB9B_41BA;

// --- Player & Entity natives ---
/// `PLAYER::PLAYER_PED_ID` (`() -> Entity`).
pub const H_PLAYER_PED_ID: u64 = 0x6471_F11F_F69D_8A77;
/// `ENTITY::DOES_ENTITY_EXIST` (`(Entity) -> BOOL`).
pub const H_DOES_ENTITY_EXIST: u64 = 0xD1F0_E988_2BD4_2914;
/// `ENTITY::GET_ENTITY_COORDS` (`(Entity, BOOL alive) -> Vec3`).
pub const H_GET_ENTITY_COORDS: u64 = 0x6C66_0BB2_5792_A0F9;

// --- Map & Blip natives (exact 1.0.2.1 ABI verified in VISE `vise_game.hpp`) ---
/// `MAP::BLIP_ADD_FOR_COORDS` (`(u32 style_hash, Vec3 pos) -> i32`, 3 cells).
pub const H_BLIP_ADD_FOR_COORDS: u64 = 0x0969_2FFD_AAB2_62AC;
/// `MAP::BLIP_ADD_FOR_ENTITY` (`(u32 style, Entity, i32, i32, Vec3 offset, BOOL) -> i32`, 8 cells).
pub const H_BLIP_ADD_FOR_ENTITY: u64 = 0x2591_839E_DC08_B3D0;
/// `MAP::DOES_BLIP_EXIST` (`(i32 blip) -> BOOL`, 1 cell).
pub const H_DOES_BLIP_EXIST: u64 = 0xBF7F_4C4E_327D_05E8;
/// `MAP::REMOVE_BLIP` (`(i32* blip) -> void`, 1 cell; zeroes 4 bytes at `*blip`).
pub const H_REMOVE_BLIP: u64 = 0xB855_5AB5_0D3C_3625;
/// `MAP::_BLIP_SET_TEXT_BY_HASH` (`(i32 blip, u32 label_hash) -> void`, 2 cells).
pub const H_BLIP_SET_TEXT_BY_HASH: u64 = 0xDDBB_343E_2839_E45E;
/// `HUD::SET_BLIP_SCALE` (`(i32 blip, f32 scale) -> BOOL`, 2 cells).
pub const H_SET_BLIP_SCALE: u64 = 0x84D0_5DA8_2C78_BBE9;
/// `HUD::_SET_NEW_WAYPOINT_AT_COORD` (`(f32 x, f32 y, f32 z, i32 p3) -> void`, 4 UNPACKED cells).
pub const H_SET_NEW_WAYPOINT_AT_COORD: u64 = 0x43D5_F41A_ED04_7FF0;

// --- Script thread lifecycle ---
/// `SCRIPT::GET_ID_OF_THIS_THREAD` (`() -> i32`, 0 cells).
pub const H_GET_ID_OF_THIS_THREAD: u64 = 0x9410_969F_AAAD_A3CB;
/// `SCRIPT::GET_HASH_OF_THIS_SCRIPT_NAME` (`() -> u32`, 0 cells).
pub const H_GET_HASH_OF_THIS_SCRIPT_NAME: u64 = 0xA3D9_B69F_43D3_6D80;
/// `SCRIPT::IS_THREAD_ACTIVE` (`(i32 thread_id, BOOL include_exiting_or_paused) -> BOOL`, 2 cells).
pub const H_IS_THREAD_ACTIVE: u64 = 0x2705_9BE8_B916_51C9;

/// Binary-verified title 1.0.2.1 fallback blip styles (used if built-in ABI v1.6 blip detours are unavailable).
pub const BLIP_STYLE_WAYPOINT: u32 = 0x85C4_987B;
pub const BLIP_STYLE_OBJECTIVE: u32 = 0x1857_A152;

/// Case-insensitive 32-bit Jenkins One-At-A-Time hash (matches title script & blip hashes).
pub const fn joaat32(bytes: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// Packs a 3D world position into the title's 16-byte Vec3 representation (2 script stack cells).
#[inline]
pub fn pack_vec3(pos: [f32; 3]) -> [u64; 2] {
    [
        u64::from(pos[0].to_bits()) | (u64::from(pos[1].to_bits()) << 32),
        u64::from(pos[2].to_bits()),
    ]
}

/// Unpacks a 16-byte Vec3 from 2 consecutive script stack cells.
#[inline]
pub fn unpack_vec3(cells: [u64; 2]) -> [f32; 3] {
    [
        f32::from_bits(cells[0] as u32),
        f32::from_bits((cells[0] >> 32) as u32),
        f32::from_bits(cells[1] as u32),
    ]
}

#[inline]
pub fn is_valid_entity(entity: EntityHandle) -> bool {
    (entity[0] | entity[1]) != 0
}

#[inline]
pub fn is_finite_pos(pos: [f32; 3]) -> bool {
    pos[0].is_finite() && pos[1].is_finite() && pos[2].is_finite()
}

/// Returns the player ped handle if valid.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn player_ped_id(natives: &Natives) -> Option<EntityHandle> {
    let [lo, hi] = unsafe { natives.call::<2>(H_PLAYER_PED_ID, &[])? };
    let handle = [lo, hi];
    is_valid_entity(handle).then_some(handle)
}

/// Returns whether a 16-byte entity handle currently exists in the world.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn does_entity_exist(natives: &Natives, entity: EntityHandle) -> bool {
    if !is_valid_entity(entity) {
        return false;
    }
    unsafe { natives.call::<1>(H_DOES_ENTITY_EXIST, &[entity[0], entity[1]]) }
        .is_some_and(|[r]| (r as u32) != 0)
}

/// Resolves a script area handle to its world coordinates via `MISC::_GET_SCRIPT_AREA_POSITION`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn get_script_area_position(natives: &Natives, area_handle: u64) -> Option<[f32; 3]> {
    if (area_handle as u32) == 0 {
        return None;
    }
    let cells = unsafe { natives.call::<2>(H_GET_SCRIPT_AREA_POSITION, &[area_handle])? };
    let pos = unpack_vec3(cells);
    is_finite_pos(pos).then_some(pos)
}

/// Returns an entity's current world coordinates, or `None` if the entity no longer exists.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn get_entity_coords(natives: &Natives, entity: EntityHandle) -> Option<[f32; 3]> {
    if !unsafe { does_entity_exist(natives, entity) } {
        return None;
    }
    let cells = unsafe { natives.call::<2>(H_GET_ENTITY_COORDS, &[entity[0], entity[1], 1])? };
    let pos = unpack_vec3(cells);
    is_finite_pos(pos).then_some(pos)
}

/// Adds a map blip at world coordinates using `MAP::BLIP_ADD_FOR_COORDS`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn add_blip_for_coords(
    natives: &Natives,
    style_hash: u32,
    pos: [f32; 3],
) -> Option<BlipHandle> {
    if style_hash == 0 || !is_finite_pos(pos) {
        return None;
    }
    let v = pack_vec3(pos);
    let [ret] =
        unsafe { natives.call::<1>(H_BLIP_ADD_FOR_COORDS, &[u64::from(style_hash), v[0], v[1]])? };
    let blip = ret as i32;
    (blip != 0).then_some(blip)
}

/// Adds a map blip attached to an entity using `MAP::BLIP_ADD_FOR_ENTITY`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn add_blip_for_entity(
    natives: &Natives,
    style_hash: u32,
    entity: EntityHandle,
) -> Option<BlipHandle> {
    if style_hash == 0 || !is_valid_entity(entity) {
        return None;
    }
    let args = [
        u64::from(style_hash),
        entity[0],
        entity[1],
        0, // p2
        0, // p3
        0, // offset.xy
        0, // offset.z
        0, // p5 (false)
    ];
    let [ret] = unsafe { natives.call::<1>(H_BLIP_ADD_FOR_ENTITY, &args)? };
    let blip = ret as i32;
    (blip != 0).then_some(blip)
}

/// Checks whether a blip handle still exists.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn does_blip_exist(natives: &Natives, blip: BlipHandle) -> bool {
    if blip == 0 {
        return false;
    }
    unsafe { natives.call::<1>(H_DOES_BLIP_EXIST, &[u64::from(blip as u32)]) }
        .is_some_and(|[r]| (r as u32) != 0)
}

/// Safely removes a map blip via `MAP::REMOVE_BLIP` (passes a 4-byte `i32*`).
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn remove_blip(natives: &Natives, blip: BlipHandle) {
    if blip == 0 {
        return;
    }
    let mut local: i32 = blip;
    let ptr = (&raw mut local) as usize as u64;
    unsafe {
        let _ = natives.call_void(H_REMOVE_BLIP, &[ptr]);
    }
}

/// Sets a map blip's hover label text via `MAP::_BLIP_SET_TEXT_BY_HASH`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn set_blip_text_by_hash(natives: &Natives, blip: BlipHandle, label_hash: u32) -> bool {
    if blip == 0 || label_hash == 0 {
        return false;
    }
    unsafe {
        natives.call_void(
            H_BLIP_SET_TEXT_BY_HASH,
            &[u64::from(blip as u32), u64::from(label_hash)],
        )
    }
}

/// Scales a map blip via `HUD::SET_BLIP_SCALE`.
/// Returns `None` if the native could not be invoked, or `Some(raw_ret)`.
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn set_blip_scale(natives: &Natives, blip: BlipHandle, scale: f32) -> Option<u64> {
    if blip == 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    unsafe {
        natives.call::<1>(
            H_SET_BLIP_SCALE,
            &[u64::from(blip as u32), u64::from(scale.to_bits())],
        )
    }
    .map(|[r]| r)
}

/// Sets the player's GPS waypoint using `HUD::_SET_NEW_WAYPOINT_AT_COORD` (4 UNPACKED cells).
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn set_waypoint(natives: &Natives, pos: [f32; 3]) -> bool {
    if !is_finite_pos(pos) {
        return false;
    }
    unsafe {
        natives.call_void(
            H_SET_NEW_WAYPOINT_AT_COORD,
            &[
                u64::from(pos[0].to_bits()),
                u64::from(pos[1].to_bits()),
                u64::from(pos[2].to_bits()),
                0,
            ],
        )
    }
}

/// Returns the active script thread ID (`SCRIPT::GET_ID_OF_THIS_THREAD`).
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn get_id_of_this_thread(natives: &Natives) -> u32 {
    unsafe { natives.call::<1>(H_GET_ID_OF_THIS_THREAD, &[]) }.map_or(0, |[r]| r as u32)
}

/// Returns the active script's JOAAT32 name hash (`SCRIPT::GET_HASH_OF_THIS_SCRIPT_NAME`).
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn get_hash_of_this_script_name(natives: &Natives) -> u32 {
    unsafe { natives.call::<1>(H_GET_HASH_OF_THIS_SCRIPT_NAME, &[]) }.map_or(0, |[r]| r as u32)
}

/// Checks whether a script thread is currently active (`SCRIPT::IS_THREAD_ACTIVE`).
///
/// # Safety
/// Must be called on the title's script thread.
pub unsafe fn is_thread_active(natives: &Natives, thread_id: u32) -> bool {
    if thread_id == 0 {
        return false;
    }
    unsafe { natives.call::<1>(H_IS_THREAD_ACTIVE, &[u64::from(thread_id), 0]) }
        .is_some_and(|[r]| (r as u32) != 0)
}

/// Returns true if `script_hash` matches a known story mission script in the title.
pub fn is_story_mission_script(script_hash: u32) -> bool {
    if script_hash == 0 {
        return false;
    }
    static STORY_HASHES: OnceLock<Vec<u32>> = OnceLock::new();
    let hashes = STORY_HASHES.get_or_init(|| {
        const STORY_SCRIPTS: &[&str] = &[
            "moneyescort",
            "airportheistbondbus",
            "safehousetaxiflashback",
            "motelmanagercops",
            "coastguardstealhelis",
            "bodybuilderworkout",
            "cubanintro",
            "motelmontage",
            "clubtowerblock",
            "introbankaccount",
            "safehouseflatpackfurniture",
            "robbergetawaydriverprep",
            "airportheistbondbeach",
            "billionairered",
            "billionairemotel",
            "moneykidnap",
            "pilotrecoverstash",
            "introplaneshepherd",
            "airportheistdrone",
            "hangoutpartnerfreeroamintro",
            "introprison",
            "mny_car_live",
            "bankheistprepacquireexplosives",
            "clubvideo",
            "credit_check",
            "robberboatchase",
            "billionairefun",
            "clubdeal",
            "showroomtrailercardeliver",
            "airportheistdatahack",
            "airportheistgangintegration",
            "billionairewheelchairescape",
            "coastguardsnifferdog",
            "keysbosscleanup",
            "keysbossplanedinnerdate",
            "antiquechase",
            "antiquegive",
            "antiqueintro",
            "antiquerecover",
            "antiquesearch",
            "safehousemovefurniture",
            "robbergetawaydriver",
            "clubgetevidence",
            "airportheistcateringtruck",
            "gunshoptutorial",
            "moteldrivetotown",
            "gone_fishing",
            "clublaunchparty",
            "airportheisttailbodybuilders",
            "dealermissingperson",
            "keysbossradarstation",
            "bankheistpreppickupbombs",
            "billionairehouseattack",
            "billionairevisitlawyer",
            "treasurehuntercharter",
            "keysmodshoptutorial",
            "motelshoppinglist",
            "keysbossshoprent",
            "dirtdiggerdatatheft",
            "airportheisttrainingmontage",
            "luciasmomhouseflip",
            "robbergetvehicle",
            "mechanicintro",
            "moneyhotelmeet",
            "coastguardcargoship",
            "motelspeaktomanager",
            "moneypartyhard",
            "clubheli",
            "keysbossneighborrent",
            "motelcheck",
            "airportheistarmouredtruck",
            "introcredits",
            "introprologue",
            "billionaireprecinctassault",
            "hangoutpartnerkeyscookout",
            "clubstealcar",
            "bankheistprepstealsafe",
            "bankheistpreprescuesafecracker",
            "bankheistsetup",
            "slam_dunk",
            "luciasmomm7",
            "dealersyntheticscook",
            "billionaireconfront",
            "robberdeathambush",
            "introairboat",
            "syntheticslab",
            "billionairemeetboss",
            "airportheistrecruit",
            "bankheistfinale",
            "billionairefinale",
            "billionairepenthouse",
            "finalecontinue",
            "bankheistprepcartelkidnap",
            "motelmudclub",
            "airportheistscope",
            "clubscuffle",
            "billionairepickup",
            "dirtracerconvoyrobbery",
            "dealerintro",
            "keysbosscarcollateral",
            "billionairepregnant",
            "airportheistfinale",
            "clubpromoter",
            "clubmeet",
            "motelwakeup",
        ];
        let mut list: Vec<u32> = STORY_SCRIPTS
            .iter()
            .map(|s| joaat32(s.as_bytes()))
            .collect();
        list.sort_unstable();
        list
    });
    hashes.binary_search(&script_hash).is_ok()
}
