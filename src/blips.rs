//! Built-in custom map blip styles (white/red) and hover text labels using PengVIn's ABI v1.6
//! shared detour chains (`host.raw().detours`), removing any external VISE dependency.
//!
//! All RVAs and prologues are verified for build `1.0.2.1`. All title code-page patches
//! (`text_lookup`, `map_set_lookup`, and a pass-through anchor link on `map_style_search`) are
//! installed during `register()` before title threads begin executing. On the first script tick,
//! the active `map_style_search` link is prepended onto that already-established chain (atomic
//! `head_slot` pointer update only, zero live code-page patching) so it sits ahead of VISE's
//! non-forwarding search hook if VISE is also enabled.

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use pengvin_mod::detours::{DetourDesc, DetoursApi, HOOK_OK};
use pengvin_mod::{Host, LogLevel};

use crate::natives::{BLIP_STYLE_OBJECTIVE, TITLE_BUILD_IMAGE_SIZE, TITLE_BUILD_TIMESTAMP};

/// Custom blip style hash for Ambient Events (white dot on minimap + world map).
pub const STYLE_AMBIENT_WHITE: u32 = 0x4552_5301;
/// Custom blip style hash for Interactive Encounters (red dot on minimap + world map).
pub const STYLE_INTERACTIVE_RED: u32 = 0x4552_5302;
/// Custom blip style hash for Active Encounters (gold dot on minimap + world map).
pub const STYLE_ACTIVE_GOLD: u32 = 0x4552_5303;

/// Custom hover label hash for Ambient Events (`"Ambient Event"`).
pub const LABEL_AMBIENT_WHITE: u32 = 0x4552_4C01;
/// Custom hover label hash for Interactive Encounters (`"Interactive Encounter"`).
pub const LABEL_INTERACTIVE_RED: u32 = 0x4552_4C02;
/// Custom hover label hash for Active Encounters (`"Active Encounter"`).
pub const LABEL_ACTIVE_GOLD: u32 = 0x4552_4C03;

// Verified build 1.0.2.1 RVAs and expected function prologues.
const MAP_STYLE_TABLE_RVA: usize = 0x999_AA00;
const MAP_COLOUR_VTABLE_RVA: usize = 0x631_63C0;

const MAP_STYLE_SEARCH_RVA: usize = 0x13C_AC80;
const MAP_STYLE_SEARCH_PROLOGUE: [u8; 6] = [0x56, 0x66, 0x85, 0xD2, 0x74, 0x4D];

const MAP_SET_LOOKUP_RVA: usize = 0x01D_6340;
const MAP_SET_LOOKUP_PROLOGUE: [u8; 5] = [0x56, 0x83, 0x79, 0x04, 0x00];

const TEXT_LOOKUP_RVA: usize = 0x375_80D0;
const TEXT_LOOKUP_PROLOGUE: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x78,
];

const MAP_GLYPH_SLOT: u8 = 0x08;
const MAP_FRAME_SLOT: u8 = 0x10;
const TEXT_ANY_TABLE: u64 = 0xFFFF_FFFE_A5B6_7FD4;

const RGB_WHITE: u32 = 0x00FF_FFFF;
const RGB_RED: u32 = 0x00FF_2828;
const RGB_GOLD: u32 = 0x00FF_D700;

const LABEL_WHITE_CSTR: &CStr = c"Ambient Event";
const LABEL_RED_CSTR: &CStr = c"Interactive Encounter";
const LABEL_GOLD_CSTR: &CStr = c"Active Encounter";

#[repr(C)]
struct MapColourComponent {
    vtable: *const c_void,
    mask: u8,
    _pad: [u8; 7],
    colour: u32,
    raw: u8,
    _tail: [u8; 3],
}

#[repr(C)]
struct MapStyleRecord {
    parent: u32,
    group: u32,
    unknown: u32,
    count: u32,
    components: *const *const c_void,
    condition: u64,
}

#[repr(C)]
struct CustomStyle {
    record: MapStyleRecord,
    components: [*const c_void; 2],
    glyph_colour: MapColourComponent,
    frame_colour: MapColourComponent,
}

struct StyleBundle {
    white: *const MapStyleRecord,
    red: *const MapStyleRecord,
    gold: *const MapStyleRecord,
}

// SAFETY: `StyleBundle` holds immutable pointers into permanently leaked `CustomStyle` allocations
// whose self-referential fields are wired before publication in `STYLES`.
unsafe impl Send for StyleBundle {}
unsafe impl Sync for StyleBundle {}

#[repr(transparent)]
struct TextEntryVtable([*const c_void; 6]);

// SAFETY: `TextEntryVtable` holds immutable function pointers.
unsafe impl Sync for TextEntryVtable {}

#[repr(C)]
struct TextEntry {
    vtable: *const TextEntryVtable,
    text: *const c_char,
}

// SAFETY: `TextEntry` holds immutable pointers to static C strings and a static vtable.
unsafe impl Sync for TextEntry {}

const _: () = assert!(std::mem::size_of::<MapColourComponent>() == 0x18);
const _: () = assert!(std::mem::size_of::<MapStyleRecord>() == 0x20);
const _: () = assert!(std::mem::size_of::<TextEntry>() == 2 * std::mem::size_of::<*const c_void>());

/// Converts `0xRRGGBB` to the title's `0x00BBGGRR` map colour format.
const fn map_title_colour(rgb: u32) -> u32 {
    ((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF)
}

fn build_style(colour_vtable: *const c_void, rgb: u32) -> *const MapStyleRecord {
    let bgr = map_title_colour(rgb);
    // Establish permanent heap storage before wiring any self-referential pointers so the owning
    // `Box` is never moved after raw pointers into its allocation are derived.
    let raw: *mut CustomStyle = Box::into_raw(Box::new(CustomStyle {
        record: MapStyleRecord {
            parent: BLIP_STYLE_OBJECTIVE,
            group: 0,
            unknown: 0,
            count: 2,
            components: std::ptr::null(),
            condition: 0,
        },
        components: [std::ptr::null(); 2],
        glyph_colour: MapColourComponent {
            vtable: colour_vtable,
            mask: MAP_GLYPH_SLOT,
            _pad: [0; 7],
            colour: bgr,
            raw: 1,
            _tail: [0; 3],
        },
        frame_colour: MapColourComponent {
            vtable: colour_vtable,
            mask: MAP_FRAME_SLOT,
            _pad: [0; 7],
            colour: bgr,
            raw: 1,
            _tail: [0; 3],
        },
    }));
    // SAFETY: `raw` is a freshly allocated, properly aligned, leaked `CustomStyle` that is
    // uniquely owned here before publication in `STYLES`.
    unsafe {
        let glyph_ptr = (&raw const (*raw).glyph_colour).cast::<c_void>();
        let frame_ptr = (&raw const (*raw).frame_colour).cast::<c_void>();
        let comps_ptr = (&raw mut (*raw).components).cast::<*const c_void>();
        comps_ptr.write(glyph_ptr);
        comps_ptr.add(1).write(frame_ptr);
        (&raw mut (*raw).record.components).write(comps_ptr.cast_const());
        &raw const (*raw).record
    }
}

static STYLES: OnceLock<StyleBundle> = OnceLock::new();
static STYLES_ACTIVE: AtomicBool = AtomicBool::new(false);
static LABELS_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAP_STYLE_TABLE_PTR: AtomicUsize = AtomicUsize::new(0);

static MAP_STYLE_SEARCH_ANCHOR_ORIG: AtomicUsize = AtomicUsize::new(0);
static MAP_STYLE_SEARCH_ORIG: AtomicUsize = AtomicUsize::new(0);
static MAP_SET_LOOKUP_ORIG: AtomicUsize = AtomicUsize::new(0);
static TEXT_LOOKUP_ORIG: AtomicUsize = AtomicUsize::new(0);

extern "win64" fn text_entry_get(self_ptr: *const TextEntry, _unk: i32, record: *mut u8) -> bool {
    if self_ptr.is_null() || record.is_null() {
        return false;
    }
    // SAFETY: `self_ptr` points to one of our static `TextEntry` records; `record` is the title's
    // localized-text output struct whose `+0x18` field receives the UTF-8 string pointer.
    unsafe {
        let text = (*self_ptr).text;
        if text.is_null() {
            return false;
        }
        std::ptr::write_unaligned(record.add(0x18).cast::<*const c_char>(), text);
    }
    true
}

extern "win64" fn text_entry_other(
    _self_ptr: *const c_void,
    _unk: i32,
    _record: *mut c_void,
) -> bool {
    false
}

extern "win64" fn text_entry_noop(_self_ptr: *const c_void) -> bool {
    false
}

static TEXT_ENTRY_VTABLE: TextEntryVtable = TextEntryVtable([
    text_entry_other as *const c_void,
    text_entry_get as *const c_void,
    text_entry_noop as *const c_void,
    text_entry_noop as *const c_void,
    text_entry_noop as *const c_void,
    text_entry_noop as *const c_void,
]);

static TEXT_ENTRY_WHITE: TextEntry = TextEntry {
    vtable: &raw const TEXT_ENTRY_VTABLE,
    text: LABEL_WHITE_CSTR.as_ptr(),
};

static TEXT_ENTRY_RED: TextEntry = TextEntry {
    vtable: &raw const TEXT_ENTRY_VTABLE,
    text: LABEL_RED_CSTR.as_ptr(),
};

static TEXT_ENTRY_GOLD: TextEntry = TextEntry {
    vtable: &raw const TEXT_ENTRY_VTABLE,
    text: LABEL_GOLD_CSTR.as_ptr(),
};

/// Pass-through anchor link installed during `register()` to establish the `map_style_search`
/// PengVIn detour chain before title threads start, allowing the active style link to be
/// prepended on the first `tick()` via an atomic `head_slot` update with zero live code patching.
extern "win64" fn map_style_search_anchor_detour(
    table: *const c_void,
    count: u16,
    key: u32,
) -> *const c_void {
    let orig = MAP_STYLE_SEARCH_ANCHOR_ORIG.load(Ordering::Acquire);
    if orig == 0 {
        return std::ptr::null();
    }
    // SAFETY: `orig` is the Win64 trampoline populated by PengVIn's detour chain.
    let f: extern "win64" fn(*const c_void, u16, u32) -> *const c_void =
        unsafe { std::mem::transmute(orig) };
    f(table, count, key)
}

extern "win64" fn map_style_search_detour(
    table: *const c_void,
    count: u16,
    key: u32,
) -> *const c_void {
    if STYLES_ACTIVE.load(Ordering::Acquire)
        && matches!(
            key,
            STYLE_AMBIENT_WHITE | STYLE_INTERACTIVE_RED | STYLE_ACTIVE_GOLD
        )
        && let Some(bundle) = STYLES.get()
    {
        let table_slot = MAP_STYLE_TABLE_PTR.load(Ordering::Acquire);
        // SAFETY: `table_slot` is `title_base + MAP_STYLE_TABLE_RVA`, holding the live map style
        // table pointer. Answering only when `table` matches avoids colliding with other tables.
        let is_style_table =
            table_slot != 0 && unsafe { *(table_slot as *const *const c_void) } == table;
        if is_style_table {
            return match key {
                STYLE_AMBIENT_WHITE => bundle.white.cast::<c_void>(),
                STYLE_INTERACTIVE_RED => bundle.red.cast::<c_void>(),
                _ => bundle.gold.cast::<c_void>(),
            };
        }
    }
    let orig = MAP_STYLE_SEARCH_ORIG.load(Ordering::Acquire);
    if orig == 0 {
        return std::ptr::null();
    }
    // SAFETY: `orig` is the Win64 trampoline populated by PengVIn's detour chain.
    let f: extern "win64" fn(*const c_void, u16, u32) -> *const c_void =
        unsafe { std::mem::transmute(orig) };
    f(table, count, key)
}

extern "win64" fn map_set_lookup_detour(set: *const c_void, key: u32) -> u8 {
    let effective_key = if STYLES_ACTIVE.load(Ordering::Acquire)
        && matches!(
            key,
            STYLE_AMBIENT_WHITE | STYLE_INTERACTIVE_RED | STYLE_ACTIVE_GOLD
        ) {
        BLIP_STYLE_OBJECTIVE
    } else {
        key
    };
    let orig = MAP_SET_LOOKUP_ORIG.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    // SAFETY: `orig` is the Win64 trampoline populated by PengVIn's detour chain.
    let f: extern "win64" fn(*const c_void, u32) -> u8 = unsafe { std::mem::transmute(orig) };
    f(set, effective_key)
}

extern "win64" fn text_lookup_detour(
    table: *mut u64,
    hash: u32,
    exact: u8,
    table_found: *mut u64,
) -> *mut c_void {
    if LABELS_ACTIVE.load(Ordering::Acquire) {
        let entry: Option<*const TextEntry> = match hash {
            LABEL_AMBIENT_WHITE => Some(&raw const TEXT_ENTRY_WHITE),
            LABEL_INTERACTIVE_RED => Some(&raw const TEXT_ENTRY_RED),
            LABEL_ACTIVE_GOLD => Some(&raw const TEXT_ENTRY_GOLD),
            _ => None,
        };
        if let Some(entry_ptr) = entry {
            // SAFETY: when non-null, `table` and `table_found` are out-params written by the
            // title's text lookup function.
            unsafe {
                if !table.is_null() {
                    *table = TEXT_ANY_TABLE;
                }
                if !table_found.is_null() {
                    *table_found = TEXT_ANY_TABLE;
                }
            }
            return entry_ptr.cast_mut().cast::<c_void>();
        }
    }
    let orig = TEXT_LOOKUP_ORIG.load(Ordering::Acquire);
    if orig == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: `orig` is the Win64 trampoline populated by PengVIn's detour chain.
    let f: extern "win64" fn(*mut u64, u32, u8, *mut u64) -> *mut c_void =
        unsafe { std::mem::transmute(orig) };
    f(table, hash, exact, table_found)
}

#[derive(Default)]
struct DetourHandles {
    style_search_anchor: Option<u64>,
    style_search: Option<u64>,
    set_lookup: Option<u64>,
    text_lookup: Option<u64>,
}

/// Manages built-in PengVIn ABI v1.6 detours for custom white/red blip styles and hover labels.
#[derive(Default)]
pub struct BlipHooks {
    register_attempted: AtomicBool,
    style_chain_ready: AtomicBool,
    styles_attempted: AtomicBool,
    styles_ready: AtomicBool,
    labels_ready: AtomicBool,
    handles: Mutex<DetourHandles>,
}

impl BlipHooks {
    pub fn style_white(&self) -> u32 {
        if self.styles_ready.load(Ordering::Acquire) {
            STYLE_AMBIENT_WHITE
        } else {
            0
        }
    }

    pub fn style_red(&self) -> u32 {
        if self.styles_ready.load(Ordering::Acquire) {
            STYLE_INTERACTIVE_RED
        } else {
            0
        }
    }

    pub fn style_gold(&self) -> u32 {
        if self.styles_ready.load(Ordering::Acquire) {
            STYLE_ACTIVE_GOLD
        } else {
            0
        }
    }

    pub fn label_white(&self) -> u32 {
        if self.labels_ready.load(Ordering::Acquire) {
            LABEL_AMBIENT_WHITE
        } else {
            0
        }
    }

    pub fn label_red(&self) -> u32 {
        if self.labels_ready.load(Ordering::Acquire) {
            LABEL_INTERACTIVE_RED
        } else {
            0
        }
    }

    pub fn label_gold(&self) -> u32 {
        if self.labels_ready.load(Ordering::Acquire) {
            LABEL_ACTIVE_GOLD
        } else {
            0
        }
    }

    fn is_supported_build(host: &Host) -> bool {
        host.title_timestamp() == TITLE_BUILD_TIMESTAMP
            && host.title_image_size() == TITLE_BUILD_IMAGE_SIZE
    }

    /// Performs all title code-page detour installations during `register()` (before title threads
    /// begin executing):
    /// - `text_lookup` (16-byte prologue, active immediately)
    /// - `map_set_lookup` (5-byte prologue, no VISE ordering dependency)
    /// - `map_style_search` pass-through anchor (establishes the PengVIn chain so the active link
    ///   can be prepended on the first `tick()` via an atomic `head_slot` update only)
    pub fn install_register_detours(&self, host: &Host) {
        if self.register_attempted.swap(true, Ordering::AcqRel) {
            return;
        }
        if !Self::is_supported_build(host) {
            host.log(
                LogLevel::Warn,
                "custom blip styles/labels skipped: unsupported title build (expected 1.0.2.1)",
            );
            return;
        }
        let base = host.title_base();
        if base == 0 {
            host.log(
                LogLevel::Warn,
                "custom blip styles/labels skipped: title_base is 0",
            );
            return;
        }

        MAP_STYLE_TABLE_PTR.store(base + MAP_STYLE_TABLE_RVA, Ordering::Release);
        let colour_vtable = (base + MAP_COLOUR_VTABLE_RVA) as *const c_void;
        let _ = STYLES.get_or_init(|| StyleBundle {
            white: build_style(colour_vtable, RGB_WHITE),
            red: build_style(colour_vtable, RGB_RED),
            gold: build_style(colour_vtable, RGB_GOLD),
        });

        let detours = &host.raw().detours;
        let mut h = DetourHandles::default();

        // 1. Hover text label detour.
        match install_detour(
            detours,
            base + TEXT_LOOKUP_RVA,
            &TEXT_LOOKUP_PROLOGUE,
            text_lookup_detour as *const () as usize,
            &TEXT_LOOKUP_ORIG,
        ) {
            Ok(h_text) => {
                h.text_lookup = Some(h_text);
                LABELS_ACTIVE.store(true, Ordering::Release);
                self.labels_ready.store(true, Ordering::Release);
                host.log(
                    LogLevel::Info,
                    &format!(
                        "installed built-in blip label detour: white={LABEL_AMBIENT_WHITE:#010x} red={LABEL_INTERACTIVE_RED:#010x} gold={LABEL_ACTIVE_GOLD:#010x}"
                    ),
                );
            }
            Err(rc) => {
                host.log(
                    LogLevel::Warn,
                    &format!("custom blip labels inactive: text_lookup detour failed (code={rc})"),
                );
            }
        }

        // 2. Map style filter-set detour + pass-through anchor on `map_style_search`.
        let set_res = install_detour(
            detours,
            base + MAP_SET_LOOKUP_RVA,
            &MAP_SET_LOOKUP_PROLOGUE,
            map_set_lookup_detour as *const () as usize,
            &MAP_SET_LOOKUP_ORIG,
        );
        let anchor_res = if set_res.is_ok() {
            install_detour(
                detours,
                base + MAP_STYLE_SEARCH_RVA,
                &MAP_STYLE_SEARCH_PROLOGUE,
                map_style_search_anchor_detour as *const () as usize,
                &MAP_STYLE_SEARCH_ANCHOR_ORIG,
            )
        } else {
            Err(0)
        };

        match (set_res, anchor_res) {
            (Ok(h_set), Ok(h_anchor)) => {
                h.set_lookup = Some(h_set);
                h.style_search_anchor = Some(h_anchor);
                self.style_chain_ready.store(true, Ordering::Release);
            }
            (Ok(h_set), Err(rc)) => {
                unsafe {
                    let _ = (detours.remove)(detours.ctx, h_set);
                }
                host.log(
                    LogLevel::Warn,
                    &format!(
                        "custom blip styles inactive: map_style_search anchor failed (code={rc}); using stock blip styles"
                    ),
                );
            }
            (Err(rc), _) => {
                host.log(
                    LogLevel::Warn,
                    &format!(
                        "custom blip styles inactive: map_set_lookup detour failed (code={rc}); using stock blip styles"
                    ),
                );
            }
        }

        if let Ok(mut guard) = self.handles.lock() {
            *guard = h;
        }
    }

    /// Prepends the active `map_style_search_detour` link onto the already-established
    /// `map_style_search` chain on the first script tick (after all mods have finished
    /// `register()`). Because the chain was established in `register()`, this performs only an
    /// atomic `head_slot` update with zero live code-page patching, placing our link ahead of
    /// VISE's non-forwarding search hook when VISE is also enabled.
    pub fn activate_style_detour(&self, host: &Host) -> bool {
        if self.styles_attempted.swap(true, Ordering::AcqRel) {
            return false;
        }
        if !self.style_chain_ready.load(Ordering::Acquire) {
            return false;
        }
        let base = host.title_base();
        if base == 0 {
            return false;
        }

        let detours = &host.raw().detours;
        match install_detour(
            detours,
            base + MAP_STYLE_SEARCH_RVA,
            &MAP_STYLE_SEARCH_PROLOGUE,
            map_style_search_detour as *const () as usize,
            &MAP_STYLE_SEARCH_ORIG,
        ) {
            Ok(h_search) => {
                if let Ok(mut guard) = self.handles.lock() {
                    guard.style_search = Some(h_search);
                }
                STYLES_ACTIVE.store(true, Ordering::Release);
                self.styles_ready.store(true, Ordering::Release);
                host.log(
                    LogLevel::Info,
                    &format!(
                        "activated built-in blip style detours: white={STYLE_AMBIENT_WHITE:#010x} red={STYLE_INTERACTIVE_RED:#010x} gold={STYLE_ACTIVE_GOLD:#010x}"
                    ),
                );
                true
            }
            Err(rc) => {
                host.log(
                    LogLevel::Warn,
                    &format!(
                        "custom blip styles inactive: map_style_search link failed (code={rc}); using stock blip styles"
                    ),
                );
                false
            }
        }
    }

    /// Unlinks all installed detours cleanly on mod shutdown.
    pub fn shutdown(&self, host: &Host) {
        STYLES_ACTIVE.store(false, Ordering::Release);
        LABELS_ACTIVE.store(false, Ordering::Release);
        self.styles_ready.store(false, Ordering::Release);
        self.labels_ready.store(false, Ordering::Release);
        let detours = &host.raw().detours;
        if let Ok(mut guard) = self.handles.lock() {
            if let Some(h) = guard.style_search.take() {
                unsafe {
                    let _ = (detours.remove)(detours.ctx, h);
                }
            }
            if let Some(h) = guard.style_search_anchor.take() {
                unsafe {
                    let _ = (detours.remove)(detours.ctx, h);
                }
            }
            if let Some(h) = guard.set_lookup.take() {
                unsafe {
                    let _ = (detours.remove)(detours.ctx, h);
                }
            }
            if let Some(h) = guard.text_lookup.take() {
                unsafe {
                    let _ = (detours.remove)(detours.ctx, h);
                }
            }
        }
    }
}

fn install_detour(
    detours: &DetoursApi,
    target: usize,
    expected: &[u8],
    detour: usize,
    orig_slot: &AtomicUsize,
) -> Result<u64, u32> {
    let desc = DetourDesc {
        size: DetourDesc::SIZE_V1_6,
        flags: 0,
        target,
        expected: expected.as_ptr(),
        expected_len: expected.len(),
        detour,
        // PengVIn writes the trampoline pointer before activating the link.
        out_original: orig_slot.as_ptr(),
    };
    let mut handle: u64 = 0;
    // SAFETY: `desc` borrows `expected` synchronously; `orig_slot` is a static `AtomicUsize`.
    let rc = unsafe { (detours.install)(detours.ctx, &raw const desc, &raw mut handle) };
    if rc == HOOK_OK { Ok(handle) } else { Err(rc) }
}

#[cfg(test)]
mod tests {
    use super::{RGB_GOLD, RGB_RED, RGB_WHITE, map_title_colour};

    #[test]
    fn converts_rgb_to_title_bgr() {
        assert_eq!(map_title_colour(RGB_WHITE), 0x00FF_FFFF);
        assert_eq!(map_title_colour(RGB_RED), 0x0028_28FF);
        assert_eq!(map_title_colour(RGB_GOLD), 0x0000_D7FF);
        assert_eq!(map_title_colour(0x123456), 0x0056_3412);
    }
}
