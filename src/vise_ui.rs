//! Native VISE GameUI bridge (`vise.gameui.ready` / `vise.gameui.query`) for registering
//! custom white/red map blip styles and hover text labels without writing into VISE's directory
//! or polling append-only log files.

use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use pengvin_mod::events::EVENT_EXCLUDE_SELF;
use pengvin_mod::{Host, LogLevel, Utf8};

use crate::natives::BLIP_STYLE_OBJECTIVE;

const TOPIC_GAMEUI_READY: &str = "vise.gameui.ready";
const TOPIC_GAMEUI_QUERY: &str = "vise.gameui.query";

const VISE_OK: i32 = 0;
const VISE_ERR_UNAVAILABLE: i32 = -3;
const VISE_GAMEUI_API_VERSION: u32 = 1;
const MIN_API_HEADER_SIZE: u32 = 24;
const MAX_EVENT_PAYLOAD_BYTES: usize = 4096;

const VISE_GAMEUI_MAP_STYLE_SPRITE_COLOR: u32 = 0x1;
const VISE_GAMEUI_MAP_STYLE_FRAME_COLOR: u32 = 0x2;
const VISE_GAMEUI_MAP_STYLE_SCALE: u32 = 0x4;

const WHITE_STYLE_NAME: &CStr = c"encounter_radar_white";
const RED_STYLE_NAME: &CStr = c"encounter_radar_red";
const LABEL_WHITE_TEXT: &CStr = c"Ambient Event";
const LABEL_RED_TEXT: &CStr = c"Interactive Encounter";

const RGB_WHITE: u32 = 0x00FF_FFFF;
const RGB_RED: u32 = 0x00FF_2828;

#[repr(C)]
struct ViseGameUiMapStyleV1 {
    size: u32,
    flags: u32,
    name: *const c_char,
    parent_style: u32,
    sprite: u32,
    sprite_color: u32,
    frame_color: u32,
    scale: f32,
    category: u32,
}

type TextKeyFn = unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32) -> i32;
type TextKeyReleaseFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type MapStyleAddFn =
    unsafe extern "C" fn(*mut c_void, *const ViseGameUiMapStyleV1, *mut u32) -> i32;
type MapStyleRemoveFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;

/// Prefix of VISE's `vise_gameui_api_v1` C ABI table up through `map_style_remove`.
/// Layout verified against VISE's `include/vise/game_ui.hpp`.
#[repr(C)]
struct ViseGameUiApiV1 {
    size: u32,
    version: u32,
    available: u32,
    reserved: u32,
    ctx: *mut c_void,
    _slots_before_text_key: [usize; 55],
    text_key: Option<TextKeyFn>,
    text_key_release: Option<TextKeyReleaseFn>,
    _slots_before_map_style: [usize; 4],
    map_style_add: Option<MapStyleAddFn>,
    map_style_remove: Option<MapStyleRemoveFn>,
}

const _: () = assert!(std::mem::size_of::<ViseGameUiMapStyleV1>() == 40);
const _: () = assert!(std::mem::offset_of!(ViseGameUiApiV1, ctx) == 16);
const _: () = assert!(std::mem::offset_of!(ViseGameUiApiV1, text_key) == 464);
const _: () = assert!(std::mem::offset_of!(ViseGameUiApiV1, text_key_release) == 472);
const _: () = assert!(std::mem::offset_of!(ViseGameUiApiV1, map_style_add) == 512);
const _: () = assert!(std::mem::offset_of!(ViseGameUiApiV1, map_style_remove) == 520);

const MIN_SIZE_TEXT_KEY: u32 =
    (std::mem::offset_of!(ViseGameUiApiV1, text_key_release) + std::mem::size_of::<usize>()) as u32;
const MIN_SIZE_MAP_STYLE: u32 =
    (std::mem::offset_of!(ViseGameUiApiV1, map_style_remove) + std::mem::size_of::<usize>()) as u32;

/// Manages the native VISE GameUI connection and registered blip styles / hover labels.
#[derive(Default)]
pub struct ViseUiBridge {
    sub: Mutex<Option<u64>>,
    api_ptr: AtomicUsize,
    style_white: AtomicU32,
    style_red: AtomicU32,
    label_white: AtomicU32,
    label_red: AtomicU32,
    styles_failed: AtomicBool,
    labels_failed: AtomicBool,
}

impl ViseUiBridge {
    /// Subscribes to `vise.gameui.ready` and queries VISE in case it already initialized.
    pub fn subscribe(&self, host: &Host) {
        let user = std::ptr::from_ref(self) as usize;
        let events = host.events();
        if let Some(handle) = events.subscribe(TOPIC_GAMEUI_READY, on_gameui_ready, user)
            && let Ok(mut sub) = self.sub.lock()
        {
            *sub = Some(handle);
        }
        let _ = events.emit(TOPIC_GAMEUI_QUERY, "{}", EVENT_EXCLUDE_SELF);
    }

    pub fn style_white(&self) -> u32 {
        self.style_white.load(Ordering::Acquire)
    }

    pub fn style_red(&self) -> u32 {
        self.style_red.load(Ordering::Acquire)
    }

    pub fn label_white(&self) -> u32 {
        self.label_white.load(Ordering::Acquire)
    }

    pub fn label_red(&self) -> u32 {
        self.label_red.load(Ordering::Acquire)
    }

    pub fn is_done(&self) -> bool {
        let styles_done = self.styles_failed.load(Ordering::Acquire)
            || (self.style_white() != 0 && self.style_red() != 0);
        let labels_done = self.labels_failed.load(Ordering::Acquire)
            || (self.label_white() != 0 && self.label_red() != 0);
        styles_done && labels_done
    }

    /// Attempts to register any missing custom blip styles and hover text labels on the script
    /// thread. Returns `true` if one or more styles or labels became newly available on this call.
    ///
    /// # Safety
    /// Must be called on the title's script thread.
    pub unsafe fn poll_register(&self, host: &Host) -> bool {
        if self.is_done() {
            return false;
        }
        let raw_ptr = self.api_ptr.load(Ordering::Acquire);
        if raw_ptr == 0 || (raw_ptr & 7) != 0 {
            return false;
        }
        // SAFETY: `raw_ptr` is 8-byte aligned and was published by VISE via `vise.gameui.ready`.
        // Validate `size` first before reading `ctx` or function slots.
        let table_size = unsafe { *(raw_ptr as *const u32) };
        if table_size < MIN_API_HEADER_SIZE {
            self.styles_failed.store(true, Ordering::Release);
            self.labels_failed.store(true, Ordering::Release);
            return false;
        }
        let api = unsafe { &*(raw_ptr as *const ViseGameUiApiV1) };
        if api.version != VISE_GAMEUI_API_VERSION {
            self.styles_failed.store(true, Ordering::Release);
            self.labels_failed.store(true, Ordering::Release);
            return false;
        }
        if api.available == 0 || api.ctx.is_null() {
            return false;
        }

        let mut changed = false;

        if !self.styles_failed.load(Ordering::Acquire) {
            if api.size < MIN_SIZE_MAP_STYLE {
                self.styles_failed.store(true, Ordering::Release);
            } else if let Some(add_fn) = api.map_style_add {
                if self.style_white() == 0 {
                    match unsafe { register_style(api.ctx, add_fn, WHITE_STYLE_NAME, RGB_WHITE) } {
                        Ok(h) => {
                            self.style_white.store(h, Ordering::Release);
                            changed = true;
                        }
                        Err(VISE_ERR_UNAVAILABLE) => {}
                        Err(_) => self.styles_failed.store(true, Ordering::Release),
                    }
                }
                if self.style_red() == 0 && !self.styles_failed.load(Ordering::Acquire) {
                    match unsafe { register_style(api.ctx, add_fn, RED_STYLE_NAME, RGB_RED) } {
                        Ok(h) => {
                            self.style_red.store(h, Ordering::Release);
                            changed = true;
                        }
                        Err(VISE_ERR_UNAVAILABLE) => {}
                        Err(_) => self.styles_failed.store(true, Ordering::Release),
                    }
                }
            }
        }

        if !self.labels_failed.load(Ordering::Acquire) {
            if api.size < MIN_SIZE_TEXT_KEY {
                self.labels_failed.store(true, Ordering::Release);
            } else if let Some(text_fn) = api.text_key {
                if self.label_white() == 0 {
                    match unsafe { register_label(api.ctx, text_fn, LABEL_WHITE_TEXT) } {
                        Ok(h) => {
                            self.label_white.store(h, Ordering::Release);
                            changed = true;
                        }
                        Err(VISE_ERR_UNAVAILABLE) => {}
                        Err(_) => self.labels_failed.store(true, Ordering::Release),
                    }
                }
                if self.label_red() == 0 && !self.labels_failed.load(Ordering::Acquire) {
                    match unsafe { register_label(api.ctx, text_fn, LABEL_RED_TEXT) } {
                        Ok(h) => {
                            self.label_red.store(h, Ordering::Release);
                            changed = true;
                        }
                        Err(VISE_ERR_UNAVAILABLE) => {}
                        Err(_) => self.labels_failed.store(true, Ordering::Release),
                    }
                }
            }
        }

        if changed {
            host.log(
                LogLevel::Info,
                &format!(
                    "registered VISE GameUI blip styles/labels: white={:#010x} red={:#010x} label_white={:#010x} label_red={:#010x}",
                    self.style_white(),
                    self.style_red(),
                    self.label_white(),
                    self.label_red(),
                ),
            );
        }

        changed
    }

    /// Unsubscribes from VISE events and clears cached handles.
    ///
    /// Does not dereference the VISE table during mod shutdown: VISE may already have unloaded
    /// (freeing its table and context), and VISE releases all GameUI holds on exit.
    pub fn shutdown(&self, host: &Host) {
        if let Ok(mut sub) = self.sub.lock()
            && let Some(handle) = sub.take()
        {
            let _ = host.events().unsubscribe(handle);
        }

        self.api_ptr.store(0, Ordering::Release);
        self.style_white.store(0, Ordering::Release);
        self.style_red.store(0, Ordering::Release);
        self.label_white.store(0, Ordering::Release);
        self.label_red.store(0, Ordering::Release);
    }
}

unsafe fn register_style(
    ctx: *mut c_void,
    add_fn: MapStyleAddFn,
    name: &CStr,
    rgb: u32,
) -> Result<u32, i32> {
    let desc = ViseGameUiMapStyleV1 {
        size: std::mem::size_of::<ViseGameUiMapStyleV1>() as u32,
        flags: VISE_GAMEUI_MAP_STYLE_SPRITE_COLOR
            | VISE_GAMEUI_MAP_STYLE_FRAME_COLOR
            | VISE_GAMEUI_MAP_STYLE_SCALE,
        name: name.as_ptr(),
        parent_style: BLIP_STYLE_OBJECTIVE,
        sprite: 0,
        sprite_color: rgb,
        frame_color: rgb,
        scale: 1.0,
        category: 0,
    };
    let mut out_style = 0u32;
    let status = unsafe { add_fn(ctx, &raw const desc, &raw mut out_style) };
    if status == VISE_OK && out_style != 0 {
        Ok(out_style)
    } else {
        Err(status)
    }
}

unsafe fn register_label(ctx: *mut c_void, text_fn: TextKeyFn, text: &CStr) -> Result<u32, i32> {
    let mut out_hash = 0u32;
    let status = unsafe { text_fn(ctx, text.as_ptr(), &raw mut out_hash) };
    if status == VISE_OK && out_hash != 0 {
        Ok(out_hash)
    } else {
        Err(status)
    }
}

unsafe extern "C" fn on_gameui_ready(user: usize, _name: Utf8, payload: Utf8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user == 0 {
            return;
        }
        // SAFETY: `user` is the live `ViseUiBridge` pointer registered in `subscribe()`.
        let bridge = unsafe { &*(user as *const ViseUiBridge) };
        if payload.data.is_null() || payload.len == 0 {
            return;
        }
        let len = payload.len.min(MAX_EVENT_PAYLOAD_BYTES);
        // SAFETY: host guarantees `payload.data` points to `payload.len` readable UTF-8 bytes.
        let bytes = unsafe { std::slice::from_raw_parts(payload.data, len) };
        if let Ok(text) = std::str::from_utf8(bytes)
            && let Some(api_ptr) = parse_gameui_api_ptr(text)
        {
            bridge.api_ptr.store(api_ptr, Ordering::Release);
            bridge.styles_failed.store(false, Ordering::Release);
            bridge.labels_failed.store(false, Ordering::Release);
        }
    }));
}

/// Parses the `"api":"0x..."` pointer from a `vise.gameui.ready` JSON payload.
pub fn parse_gameui_api_ptr(payload: &str) -> Option<usize> {
    let key = "\"api\"";
    let key_idx = payload.find(key)?;
    let after_key = payload[key_idx + key.len()..].trim_start();
    let after_colon = after_key.strip_prefix(':')?.trim_start();
    if let Some(quoted) = after_colon.strip_prefix('"') {
        let end = quoted.find('"')?;
        let token = quoted[..end].trim();
        let hex = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))?;
        usize::from_str_radix(hex, 16).ok().filter(|&p| p != 0)
    } else {
        let digits: String = after_colon
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse::<usize>().ok().filter(|&p| p != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_gameui_api_ptr;

    #[test]
    fn parses_hex_api_pointer_from_ready_payload() {
        let payload = r#"{"api":"0x7f1234567890","ticks":"0x7f1234567900"}"#;
        assert_eq!(parse_gameui_api_ptr(payload), Some(0x7f12_3456_7890));
    }

    #[test]
    fn rejects_zero_or_missing_api_pointer() {
        assert_eq!(parse_gameui_api_ptr(r#"{"api":"0x0"}"#), None);
        assert_eq!(parse_gameui_api_ptr(r#"{"ticks":"0x1234"}"#), None);
        assert_eq!(parse_gameui_api_ptr(""), None);
    }
}
