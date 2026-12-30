--!strict
-- Encounter Radar — VISE Companion Script (`scripts/encounter_radar_styles.luau`)
--
-- Registers custom white ("Ambient Event") and red ("Interactive Encounter") map
-- blip styles via VISE's `GameUI.map.style` hook, plus matching map hover labels
-- via `vise.gameui.text_key`, and logs/publishes their hashes for `encounter-radar`.

local ok_ui, GameUI = pcall(require, "game_ui")
if not ok_ui or type(GameUI) ~= "table" or type(GameUI.map) ~= "table" then
    vise.log("encounter_radar_styles: game_ui not available; custom blip styles inactive")
    return
end

local TOPIC_STYLES = "encounter_radar:styles"
local TOPIC_ASK = "encounter_radar:styles_ask"

-- BLIP_STYLE_OBJECTIVE (0x1857A152) renders as a clean dot on both the world map and minimap.
local PARENT_STYLE = 0x1857A152
local WHITE_NAME = "encounter_radar_white"
local RED_NAME = "encounter_radar_red"
local LABEL_WHITE = "Ambient Event"
local LABEL_RED = "Interactive Encounter"

local bus: any = (vise :: any).events
if type(bus) ~= "table" or type(bus.on) ~= "function" or type(bus.emit) ~= "function" then
    bus = nil
end

local white_hash: number? = nil
local red_hash: number? = nil
local label_white_hash: number? = nil
local label_red_hash: number? = nil
local retry_cooldown = 0.0

local function publish_styles()
    if bus == nil or white_hash == nil or red_hash == nil then
        return
    end
    pcall(bus.emit, TOPIC_STYLES, {
        white = white_hash,
        red = red_hash,
        label_white = label_white_hash or 0,
        label_red = label_red_hash or 0,
    })
end

local function alloc_label(text: string): number?
    local g: any = (vise :: any).gameui
    if type(g) == "table" and type(g.text_key) == "function" then
        local ok, h = pcall(g.text_key, text)
        if ok and type(h) == "number" and h ~= 0 then
            return h
        end
    end
    return nil
end

local function ensure_labels()
    if label_white_hash == nil then
        label_white_hash = alloc_label(LABEL_WHITE)
    end
    if label_red_hash == nil then
        label_red_hash = alloc_label(LABEL_RED)
    end
end

local function ensure_styles(): boolean
    ensure_labels()
    if white_hash ~= nil and red_hash ~= nil then
        return true
    end
    if white_hash == nil then
        local h, err = GameUI.map.style(WHITE_NAME, {
            parent = PARENT_STYLE,
            sprite_color = 0xFFFFFF,
            frame_color = 0xFFFFFF,
            size = 1.0,
        })
        if type(h) == "number" and h ~= 0 then
            white_hash = h
        elseif err ~= nil then
            vise.log("encounter_radar_styles: white style pending: " .. tostring(err))
        end
    end
    if red_hash == nil then
        local h, err = GameUI.map.style(RED_NAME, {
            parent = PARENT_STYLE,
            sprite_color = 0xFF2828,
            frame_color = 0xFF2828,
            size = 1.0,
        })
        if type(h) == "number" and h ~= 0 then
            red_hash = h
        elseif err ~= nil then
            vise.log("encounter_radar_styles: red style pending: " .. tostring(err))
        end
    end
    if white_hash ~= nil and red_hash ~= nil then
        vise.log(string.format(
            "encounter_radar_styles: registered white=0x%08X red=0x%08X label_white=0x%08X label_red=0x%08X",
            white_hash :: number,
            red_hash :: number,
            label_white_hash or 0,
            label_red_hash or 0
        ))
        publish_styles()
        return true
    end
    return false
end

if bus ~= nil then
    pcall(bus.on, TOPIC_ASK, function(_payload: any)
        if ensure_styles() then
            publish_styles()
        end
    end)
end

ensure_styles()

if type((vise :: any).on_tick) == "function" then
    (vise :: any).on_tick(function(dt: number?)
        if white_hash ~= nil and red_hash ~= nil then
            return
        end
        retry_cooldown -= (if type(dt) == "number" then dt else 0.016)
        if retry_cooldown <= 0.0 then
            retry_cooldown = 1.0
            ensure_styles()
        end
    end)
end

if type((vise :: any).on_unload) == "function" then
    (vise :: any).on_unload(function()
        pcall(GameUI.map.remove_style, WHITE_NAME)
        pcall(GameUI.map.remove_style, RED_NAME)
        local g: any = (vise :: any).gameui
        if type(g) == "table" and type(g.text_key_release) == "function" then
            if label_white_hash ~= nil then
                pcall(g.text_key_release, label_white_hash)
                label_white_hash = nil
            end
            if label_red_hash ~= nil then
                pcall(g.text_key_release, label_red_hash)
                label_red_hash = nil
            end
        end
    end)
end
