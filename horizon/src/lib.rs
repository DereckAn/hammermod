//! The Hammer Mod's tools on Horizon: hammers, excavators, paxels and sickles mine an area, lumber
//! axes fell trees, sickles harvest and replant, paxels strip/till/path, and the seven enchantments
//! change drops. Sneak + mouse wheel changes a tool's area size (or lumber/single mode); sneaking
//! alone mines one block. A coloured outline shows what the tool will break.
//!
//! Compiles against SDK build f1bb66f (2026-11-22). While Horizon's GitHub org is flagged, fetch the
//! signed SDK from the developers' mirror:
//! `HORIZON_SDK_BASE=https://horizon-mirror.nikitagrimm.de cargo horizon-mod build`.
//!
//! ponytail: the Fabric config (Mod Menu) is not ported. Outline colours are client settings; the
//! Miners' Delight chance (5%) is a constant below; sickles always replant ("requires seeds" off).
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use mod_api::text::TextStyle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use mod_api::{
    self, BlockFace, BlockState, BlockUpdateFlags, BuildCreativeModeTabContentsEvent, ClientHost,
    Compound, CrosshairTarget, EquipmentSlot, Flow, Hand, Host, HostBlockStates, HostSide, Hooks,
    IPayloadContext, Identifier, ItemKey, ItemStack, ItemTooltipEvent, LootDropsEvent,
    MouseScrollingEvent, PayloadCodec, PayloadId, PlayerRef, RecipeInput, Registrar,
    RegistrationContext, RenderLevelStage, RenderLevelStageEvent, ServerHost, SettingSpec,
    SoundPlay, SoundSource, Tag, Text, ToServer, UseItemOnBlockEvent, WorldDepth,
    WorldLine,
};

const NS: &str = "thehammermod";
/// Percent chance per stone-like block (Fabric config `chanceMinersDelight`).
const MINERS_DELIGHT_CHANCE: u64 = 5;
/// The Fabric outline colours: can mine, can right-click transform, neither.
const COLOURS: [(&str, &str, u32); 3] = [
    ("primary_colour", "Outline: can mine", 0x00FF00),
    ("secondary_colour", "Outline: can transform", 0xFF8B3D),
    ("non_colour", "Outline: can't mine", 0x990501),
];
/// The enchantments and their max levels, for the creative tab's books.
const ENCHANTMENTS: [(&str, i32); 7] = [
    ("diggers_aoe", 5),
    ("diggers_magnet", 1),
    ("diggers_melter", 1),
    ("diggers_void", 1),
    ("lumbers_planker", 1),
    ("lumbers_stripper", 1),
    ("miners_delight", 1),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tool {
    Hammer,
    Excavator,
    Lumber,
    Sickle,
    Paxel,
}

/// Client → server: sneak + wheel changed the held tool's mode by `delta`.
#[derive(Debug, PartialEq, PayloadCodec)]
struct ScrollMode {
    delta: i32,
}

static SCROLL: OnceLock<ToServer<ScrollMode>> = OnceLock::new();
static SWEEP: OnceLock<mod_api::ParticleKey> = OnceLock::new();
static BLOCK_PARTICLE: OnceLock<mod_api::ParticleKey> = OnceLock::new();
/// The extra blocks showing cracks, per breaking player, so a changed area clears the old ones.
static CRACKED: Mutex<Option<HashMap<u128, Vec<[i32; 3]>>>> = Mutex::new(None);
/// Set while sneak-scrolling, so the outline shows the full area although sneaking means 1x1.
static SCROLLING: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Mod {
    busy: AtomicBool,
}

#[mod_api::horizon_mod]
impl Hooks for Mod {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        let token = r
            .payload_handlers()
            .registrar("1")
            .play_to_server_typed(PayloadId(format!("{NS}:scroll_mode")), on_scroll_mode);
        let _ = SCROLL.set(token);
        let _ = SWEEP.set(r.particle_key("minecraft:sweep_attack"));
        let _ = BLOCK_PARTICLE.set(r.particle_key("minecraft:block"));
        for (key, label, default) in COLOURS {
            let _ = r.register_setting(SettingSpec::color(key, label, default));
        }
    }

    // --- mining -----------------------------------------------------------------------------

    fn break_block(&self, host: &mut dyn ServerHost, event: &mut mod_api::BreakBlockEvent<'_>) -> Flow {
        if self.busy.load(Ordering::Relaxed) {
            return Flow::Continue; // our own extra breaks
        }
        let Some(player) = host.players().acting_player() else { return Flow::Continue };
        let Some(stack) = main_hand(host, player) else { return Flow::Continue };
        let Some(tool) = tool_of(host, stack.item()) else { return Flow::Continue };
        let Some(level) = player.level(host) else { return Flow::Continue };
        let sneaking = is_sneaking(host, player);
        self.busy.store(true, Ordering::Relaxed);
        let flow = match tool {
            Tool::Lumber => {
                if !sneaking && mode(&stack) == 0 && is_trunk(host, event.state) {
                    let mut pos = up(event.pos);
                    while level.block_state(host, pos).is_some_and(|s| s.block() == event.state.block())
                        && holds(host, player, stack.item())
                    {
                        player.destroy_block(host, pos, false);
                        pos = up(pos);
                    }
                }
                Flow::Continue
            }
            Tool::Sickle if plant_kind(host, level, event.pos, event.state) != 0 => {
                harvest_area(host, player, level, event.pos, event.state, &stack, sneaking)
            }
            _ => {
                mine_area(host, player, level, event.pos, event.state, &stack, tool, sneaking);
                if matches!(tool, Tool::Hammer | Tool::Paxel) {
                    miners_delight_per_swing(host, player, level, event.pos, event.state, &stack);
                }
                Flow::Continue
            }
        };
        self.busy.store(false, Ordering::Relaxed);
        flow
    }

    /// The crack overlay on the extra blocks, at the clicked block's stage.
    fn block_break_progress_update(&self, host: &mut dyn ServerHost, event: &mut mod_api::BlockBreakProgressUpdateEvent<'_>) {
        let Some(player) = host.player(event.player) else { return };
        let Some(level) = player.level(host) else { return };
        let cracking = (0..=9).contains(&event.progress);
        let targets = if cracking { extra_targets(host, player, level, event.pos) } else { Vec::new() };
        let old = CRACKED.lock().unwrap().get_or_insert_with(HashMap::new).remove(&event.player).unwrap_or_default();
        let base = crack_breaker_base(player);
        for (i, pos) in old.iter().enumerate() {
            if !targets.contains(pos) {
                level.set_break_progress(host, base - i as i32, *pos, -1);
            }
        }
        for (i, pos) in targets.iter().enumerate() {
            level.set_break_progress(host, base - i as i32, *pos, event.progress);
        }
        if !targets.is_empty() {
            CRACKED.lock().unwrap().get_or_insert_with(HashMap::new).insert(event.player, targets);
        }
    }

    /// Void, Planker, Stripper, Miners' Delight, Melter and Magnet on every block a player breaks.
    fn loot_drops(&self, host: &mut dyn ServerHost, event: &mut LootDropsEvent<'_>) {
        let ctx = event.context;
        let (Some((_, state)), Some(uuid), Some(tool)) = (ctx.block, ctx.player, ctx.tool) else { return };
        let Some(player) = host.player(uuid) else { return };
        let Some(level) = player.level(host) else { return };
        if ench(tool, "diggers_void") > 0 {
            event.drops.clear();
            return;
        }
        let logs = item_tag(host, "minecraft:logs");
        if ench(tool, "lumbers_planker") > 0 {
            for d in event.drops.iter_mut() {
                if logs.contains(&d.item()) {
                    *d = craft_1x1(host, level, d).unwrap_or_else(|| d.clone());
                }
            }
        }
        if ench(tool, "lumbers_stripper") > 0 {
            for d in event.drops.iter_mut() {
                if logs.contains(&d.item()) {
                    if let Some(s) = stripped(host, d) {
                        *d = s;
                    }
                }
            }
        }
        let tool_type = tool_of(host, tool.item());
        if !matches!(tool_type, Some(Tool::Hammer | Tool::Paxel)) {
            if let Some(ore) = roll_miners_delight(host, tool, state) {
                event.drops.push(ore);
                egg_sound(host, player);
            }
        }
        if ench(tool, "diggers_melter") > 0 {
            for d in event.drops.iter_mut() {
                if let Some(s) = smelt(host, level, d) {
                    *d = s;
                }
            }
        }
        if ench(tool, "diggers_magnet") > 0 && !event.drops.is_empty() {
            // ponytail: give_stack throws what doesn't fit at the player's feet, Fabric left it at the block.
            for d in event.drops.drain(..) {
                let _ = player.give_stack(host, d);
            }
            pickup_sound(host, player);
        }
    }

    // --- right click --------------------------------------------------------------------------

    /// Paxels strip/scrape/wax off like an axe, otherwise till like a hoe, or make a path while sneaking.
    fn use_item_on_block(&self, host: HostSide, event: &mut UseItemOnBlockEvent<'_>) -> Flow {
        let click = event.click;
        let Some(stack) = click.stack else { return Flow::Continue };
        match host {
            HostSide::Server(host) => {
                let tool = tool_of(host, stack.item());
                let Some(player) = host.player(click.player) else { return Flow::Continue };
                let Some(level) = player.level(host) else { return Flow::Continue };
                if matches!(tool, Some(Tool::Lumber | Tool::Sickle)) {
                    // Their template's own right-click does the change; add the particles.
                    if can_transform(host, tool.unwrap(), player, level, click.pos, click.hit) {
                        break_particles(host, level, click.pos);
                    }
                    return Flow::Continue;
                }
                if tool != Some(Tool::Paxel) {
                    return Flow::Continue;
                }
                let sneaking = is_sneaking(host, player);
                let Some(t) = paxel_transform(host, player, level, click.hand, click.pos, click.hit, sneaking) else {
                    return Flow::Continue;
                };
                break_particles(host, level, click.pos);
                let _ = level.set_block(host, click.pos, t.state, BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS);
                let at = center(click.pos);
                level.play_sound(host, &t.sound, at, SoundSource::Blocks, 1.0, 1.0);
                if let Some(living) = host.living(player.entity()) {
                    let slot = if click.hand == Hand::Main { EquipmentSlot::MainHand } else { EquipmentSlot::OffHand };
                    living.hurt_and_break(host, slot, t.durability.max(1) as i32);
                }
            }
            HostSide::Client(host) => {
                if tool_of(host, stack.item()) != Some(Tool::Paxel) {
                    return Flow::Continue;
                }
                let Some(player) = host.local_player() else { return Flow::Continue };
                let Some(level) = player.level(host) else { return Flow::Continue };
                let sneaking = is_sneaking(host, player);
                if paxel_transform(host, player, level, click.hand, click.pos, click.hit, sneaking).is_none() {
                    return Flow::Continue;
                }
            }
        }
        *event.cancellation_result = mod_api::InteractionResult::Success;
        Flow::Cancel
    }

    // --- client: scroll, outline, tooltip, creative tab ----------------------------------------

    fn mouse_scrolling(&self, host: &mut dyn ClientHost, event: &mut MouseScrollingEvent) -> Flow {
        let Some(player) = host.local_player() else { return Flow::Continue };
        if !is_sneaking(host, player) || event.scroll[1] == 0.0 {
            return Flow::Continue;
        }
        let Some(stack) = main_hand(host, player) else { return Flow::Continue };
        if tool_of(host, stack.item()).is_none() {
            return Flow::Continue;
        }
        let delta = if event.scroll[1] > 0.0 { 1 } else { -1 };
        SCROLLING.store(true, Ordering::Relaxed);
        host.play_local_sound(&SoundPlay::ui("minecraft:ui.button.click"), 0);
        if let Some(token) = SCROLL.get() {
            let _ = token.send(host, &ScrollMode { delta });
        }
        Flow::Cancel
    }

    fn render_level_stage(&self, host: &dyn ClientHost, event: &mut RenderLevelStageEvent<'_>) {
        if event.stage != RenderLevelStage::AfterLevel {
            return;
        }
        let Some((positions, colour)) = outline(host) else { return };
        let mut lines = Vec::with_capacity(positions.len() * 12);
        for pos in positions {
            box_lines(pos, colour, &mut lines);
        }
        let _ = event.draw.lines(&lines);
    }

    fn item_tooltip(&self, host: &dyn ClientHost, event: &mut ItemTooltipEvent<'_>) {
        let Some(tool) = tool_of(host, event.stack.item()) else { return };
        let grey = style("dark_gray");
        let m = mode(event.stack);
        if tool == Tool::Lumber {
            let key = if m == 0 { "tip.thehammermod.fella" } else { "tip.thehammermod.single" };
            event.lines.push((Text::translate(key, vec![]).with_style(grey), 0));
        } else {
            let cur = size_text(m);
            let max = size_text(ench(event.stack, "diggers_aoe") + 1);
            event.lines.push((Text::translate("tip.thehammermod.aoe", vec![Text::literal(cur)]).with_style(grey.clone()), 0));
            event.lines.push((Text::translate("tip.thehammermod.maxaoe", vec![Text::literal(max)]).with_style(grey), 0));
        }
    }

    /// The enchanted books (the tab file lists plain items only).
    fn build_creative_mode_tab_contents(&self, host: &mut dyn ClientHost, event: &mut BuildCreativeModeTabContentsEvent<'_>) {
        if event.tab != format!("{NS}:tab") {
            return;
        }
        let Some(book) = item(host, "minecraft:enchanted_book") else { return };
        for (name, level) in ENCHANTMENTS {
            let mut stack = ItemStack::of(book);
            let mut levels = Compound::new();
            levels.insert(format!("{NS}:{name}").as_str().into(), Tag::Int(level));
            let mut patch = Compound::new();
            patch.insert("minecraft:stored_enchantments".into(), Tag::Compound(levels));
            if stack.apply_components(&patch).is_ok() {
                event.items.push(stack);
            }
        }
    }
}

// --- scroll mode (server) ---------------------------------------------------------------------

fn on_scroll_mode(msg: ScrollMode, cx: &mut dyn IPayloadContext) -> Result<(), String> {
    let player = cx.player().map_err(|e| format!("{e:?}"))?;
    let host = cx.server_host().map_err(|e| format!("{e:?}"))?;
    let Some(living) = host.living(player.entity()) else { return Ok(()) };
    let Some(mut stack) = living.hand_item(host, Hand::Main) else { return Ok(()) };
    let Some(tool) = tool_of(host, stack.item()) else { return Ok(()) };
    let lumber = tool == Tool::Lumber;
    let max = if lumber { 1 } else { ench(&stack, "diggers_aoe") + 1 };
    let m = wrap_mode(mode(&stack) + msg.delta.signum(), max);
    set_mode(&mut stack, m);
    let _ = living.set_hand_item(host, Hand::Main, Some(stack));
    let text = if lumber {
        Text::translate(if m == 1 { "tip.thehammermod.single" } else { "tip.thehammermod.fella" }, vec![])
    } else {
        Text::translate("tip.thehammermod.aoe", vec![Text::literal(size_text(m))])
    };
    let _ = player.action_bar(host, text.with_style(style("green")));
    Ok(())
}

/// Past the ends wraps around, as in the Fabric mod.
fn wrap_mode(m: i32, max: i32) -> i32 {
    if m < 0 {
        max
    } else if m > max {
        0
    } else {
        m
    }
}

fn size_text(radius: i32) -> String {
    let n = 1 + radius * 2;
    format!("{n}x{n}")
}

// --- area mining ------------------------------------------------------------------------------

fn mine_area(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    level: mod_api::LevelRef,
    origin: [i32; 3],
    origin_state: BlockState,
    stack: &ItemStack,
    tool: Tool,
    sneaking: bool,
) {
    for pos in area_targets(host, player, level, origin, origin_state, stack, tool, sneaking) {
        if !holds(host, player, stack.item()) {
            break; // the tool broke
        }
        player.destroy_block(host, pos, false);
    }
}

/// The blocks around `origin` that go with it (the clicked block left out).
fn area_targets(
    host: &dyn Host,
    player: PlayerRef,
    level: mod_api::LevelRef,
    origin: [i32; 3],
    origin_state: BlockState,
    stack: &ItemStack,
    tool: Tool,
    sneaking: bool,
) -> Vec<[i32; 3]> {
    let radius = if sneaking { 0 } else { mode(stack) };
    let (Some(face), Some(origin_hardness)) = (hit_face(host, player, origin), host.block_states().destroy_speed(origin_state)) else {
        return Vec::new();
    };
    if radius == 0 {
        return Vec::new();
    }
    area_positions(origin, face, radius, facing(host, player), player_y(host, player), false)
        .into_iter()
        .skip(1)
        .filter(|&pos| level.block_state(host, pos).is_some_and(|s| can_break(host, tool, stack, s, origin_state, origin_hardness)))
        .collect()
}

/// The extra blocks a player's current break will take: an area, or a lumber axe's log column.
/// Plants break instantly, so a sickle's harvest has no cracks.
fn extra_targets(host: &dyn Host, player: PlayerRef, level: mod_api::LevelRef, origin: [i32; 3]) -> Vec<[i32; 3]> {
    let (Some(stack), Some(state)) = (main_hand(host, player), level.block_state(host, origin)) else { return Vec::new() };
    let Some(tool) = tool_of(host, stack.item()) else { return Vec::new() };
    let sneaking = is_sneaking(host, player);
    match tool {
        Tool::Lumber => {
            let mut out = Vec::new();
            if !sneaking && mode(&stack) == 0 && is_trunk(host, state) {
                let mut pos = up(origin);
                while level.block_state(host, pos).is_some_and(|s| s.block() == state.block()) {
                    out.push(pos);
                    pos = up(pos);
                }
            }
            out
        }
        Tool::Sickle if plant_kind(host, level, origin, state) != 0 => Vec::new(),
        _ => area_targets(host, player, level, origin, state, &stack, tool, sneaking),
    }
}

/// Vanilla keys cracks by breaker, one block each, so every extra block gets its own stable
/// negative id from the player's entity id.
fn crack_breaker_base(player: PlayerRef) -> i32 {
    let id = player.entity().id() as i32;
    -1_000_000 - id.wrapping_mul(128)
}

/// The block-break particles of the block at `pos` (as when stripping or tilling it).
fn break_particles(host: &mut dyn ServerHost, level: mod_api::LevelRef, pos: [i32; 3]) {
    let (Some(key), Some(state)) = (BLOCK_PARTICLE.get(), level.block_state(host, pos)) else { return };
    level.send_particles(host, &mod_api::ParticleOptions::simple(*key), Some(state), center(pos), [0.25; 3], 0.0, 30);
}

/// Similar hardness (at most 3x) and, except for paxels, the same kind of block: the tool is
/// effective on both, or it's the exact same block when the tool isn't effective on the clicked one.
fn can_break(host: &dyn Host, tool: Tool, stack: &ItemStack, state: BlockState, origin: BlockState, origin_hardness: f32) -> bool {
    let states = host.block_states();
    let Some(hardness) = states.destroy_speed(state) else { return false };
    let air = ["minecraft:air", "minecraft:cave_air", "minecraft:void_air"].iter().any(|a| host.block_key(a) == Some(state.block()));
    if air || !similar_hardness(hardness, origin_hardness) {
        return false;
    }
    let same_kind = tool == Tool::Paxel
        || if effective(host, tool, origin) { effective(host, tool, state) } else { state.block() == origin.block() };
    same_kind && states.is_correct_tool_for_drops(state, stack) != Some(false)
}

fn similar_hardness(hardness: f32, origin: f32) -> bool {
    hardness >= 0.0 && (hardness == origin || hardness / origin <= 3.0)
}

/// Whether the tool mines `state` fast (Fabric: destroy speed > 1), read from its mineable tag.
fn effective(host: &dyn Host, tool: Tool, state: BlockState) -> bool {
    let tag = match tool {
        Tool::Hammer => "minecraft:mineable/pickaxe",
        Tool::Excavator => "minecraft:mineable/shovel",
        Tool::Lumber => "minecraft:mineable/axe",
        Tool::Sickle => "minecraft:mineable/hoe",
        Tool::Paxel => "thehammermod:mineable/paxel",
    };
    host.block_in_tag(state.block(), tag) == Some(true)
}

/// The (2r+1)² square around `origin` on the plane of `face`, in the Fabric (1.19.2) spiral order,
/// origin first. For r >= 2 a side face's square sits with its bottom edge one block below the
/// origin; mining far above/below shifts it towards where the player faces. `flat`: always the
/// horizontal plane (sickles).
fn area_positions(origin: [i32; 3], face: BlockFace, radius: i32, facing: &str, player_y: i32, flat: bool) -> Vec<[i32; 3]> {
    let count = ((1 + radius * 2) * (1 + radius * 2)) as usize;
    let shift = if radius == 0 { 0 } else { radius - 1 };
    let y_face = matches!(face, BlockFace::Up | BlockFace::Down);
    let x_face = matches!(face, BlockFace::East | BlockFace::West);
    let (mut sx, mut sz) = (0, 0);
    if y_face && (origin[1] - player_y).abs() as f64 > 5.5 {
        match facing {
            "north" => sz = -shift,
            "south" => sz = shift,
            "east" => sx = shift,
            "west" => sx = -shift,
            _ => {}
        }
    }
    let [ox, oy, oz] = origin;
    let (mut x, mut y) = (0i32, 0i32);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(if flat || y_face {
            [ox + x + sx, oy, oz + y + sz]
        } else if x_face {
            [ox, oy + x + shift, oz + y]
        } else {
            [ox + x, oy + y + shift, oz]
        });
        if x.abs() <= y.abs() && (x != y || x >= 0) {
            x += if y >= 0 { 1 } else { -1 };
        } else {
            y += if x >= 0 { -1 } else { 1 };
        }
    }
    // Start at the origin, then go round in spiral order.
    let i = out.iter().position(|p| *p == origin).unwrap_or(0);
    out.rotate_left(i);
    out
}

// --- sickle -----------------------------------------------------------------------------------

/// Plant kind: only the same kind is harvested together. 0 = not a plant (normal area mining),
/// negative = a plant that isn't ready. 3 crop, 4 flower/grass, 5 sugar cane/vines, 6 chorus, 7 nether wart.
fn plant_kind(host: &dyn Host, level: mod_api::LevelRef, pos: [i32; 3], state: BlockState) -> i32 {
    let b = state.block();
    let class = |c: &str| host.block_in_tag(b, &format!("horizon:class/{c}")) == Some(true);
    if class("crop") {
        let max = host
            .block_states()
            .definition(b)
            .and_then(|props| props.into_iter().find(|p| p.name == "age"))
            .and_then(|p| p.values.last().cloned());
        let age = level.block_property(host, pos, "age");
        return if age.is_some() && age == max { 3 } else { -3 };
    }
    if class("flower") {
        return 4;
    }
    if class("stem") || class("attached_stem") {
        return 0;
    }
    if class("sugar_cane") {
        return 5;
    }
    if class("chorus_plant") {
        return 6;
    }
    if class("nether_wart") {
        return if level.block_property(host, pos, "age").as_deref() == Some("3") { 7 } else { -7 };
    }
    if class("vegetation") {
        return 4;
    }
    if class("growing_plant_head") { 5 } else { 0 }
}

/// Harvests (and replants) plants of the same kind on a flat area. The origin is harvested here
/// too, so the vanilla break is cancelled.
fn harvest_area(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    level: mod_api::LevelRef,
    origin: [i32; 3],
    origin_state: BlockState,
    stack: &ItemStack,
    sneaking: bool,
) -> Flow {
    let kind = plant_kind(host, level, origin, origin_state);
    if kind < 0 {
        return Flow::Continue; // not ready: an ordinary break
    }
    let radius = if sneaking { 0 } else { mode(stack) };
    let face = hit_face(host, player, origin).unwrap_or(BlockFace::Up);
    let area = area_positions(origin, face, radius, facing(host, player), player_y(host, player), true);
    sweep_particles(host, player, level);
    for pos in area {
        if !holds(host, player, stack.item()) {
            break;
        }
        let Some(state) = level.block_state(host, pos) else { continue };
        if plant_kind(host, level, pos, state) == kind {
            harvest(host, player, level, pos, state, kind);
        }
    }
    Flow::Cancel
}

/// Breaks the plant and everything of the same block stacked on it (top down), then replants the
/// bottom one; flowers and grass are not replanted.
fn harvest(host: &mut dyn ServerHost, player: PlayerRef, level: mod_api::LevelRef, pos: [i32; 3], state: BlockState, kind: i32) {
    let block = state.block();
    let mut column = vec![pos];
    while let Some(next) = level.block_state(host, up(*column.last().unwrap())) {
        if next.block() != block {
            break;
        }
        column.push(up(*column.last().unwrap()));
    }
    let bottom = level.block_state(host, down(pos)).is_none_or(|s| s.block() != block);
    for p in column.iter().rev() {
        player.destroy_block(host, *p, false);
    }
    if let Some(living) = host.living(player.entity()) {
        living.hurt_and_break(host, EquipmentSlot::MainHand, 1);
    }
    if kind == 4 || !bottom {
        return;
    }
    let Some(seed_block) = replant_block(host, block) else { return };
    if let Some(seed) = host.block_state_default(seed_block) {
        let _ = level.set_block(host, pos, seed, BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS);
    }
}

/// What grows back: the head for a growing plant's body (kelp for kelp_plant), a chorus flower
/// for chorus, else the block itself.
fn replant_block(host: &dyn Host, block: mod_api::BlockKey) -> Option<mod_api::BlockKey> {
    for (body, head) in [
        ("minecraft:chorus_plant", "minecraft:chorus_flower"),
        ("minecraft:kelp_plant", "minecraft:kelp"),
        ("minecraft:weeping_vines_plant", "minecraft:weeping_vines"),
        ("minecraft:twisting_vines_plant", "minecraft:twisting_vines"),
        ("minecraft:cave_vines_plant", "minecraft:cave_vines"),
    ] {
        if host.block_key(body) == Some(block) {
            return host.block_key(head);
        }
    }
    Some(block)
}

fn sweep_particles(host: &mut dyn ServerHost, player: PlayerRef, level: mod_api::LevelRef) {
    let (Some(key), Some([dx, _, dz])) = (SWEEP.get(), player.entity().view_vector(host)) else { return };
    let Some([x, y, z]) = player.entity().position(host) else { return };
    let len = (dx * dx + dz * dz).sqrt().max(1e-6);
    let at = [x + dx / len, y + 0.9, z + dz / len];
    level.send_particles(host, &mod_api::ParticleOptions::simple(*key), None, at, [0.0; 3], 0.0, 1);
}

// --- paxel ------------------------------------------------------------------------------------

/// What an axe (then a hoe, or a shovel while sneaking) would turn the block into.
fn paxel_transform(
    host: &dyn Host,
    player: PlayerRef,
    level: mod_api::LevelRef,
    hand: Hand,
    pos: [i32; 3],
    hit: mod_api::BlockHit,
    sneaking: bool,
) -> Option<mod_api::BlockTransformPreview> {
    let second = if sneaking { "minecraft:iron_shovel" } else { "minecraft:iron_hoe" };
    ["minecraft:iron_axe", second].into_iter().find_map(|id| {
        let stand_in = ItemStack::of(item(host, id)?);
        level.block_transform(host, player, hand, &stand_in, pos, hit)
    })
}

fn can_transform(host: &dyn Host, tool: Tool, player: PlayerRef, level: mod_api::LevelRef, pos: [i32; 3], hit: mod_api::BlockHit) -> bool {
    let stand_in = match tool {
        Tool::Lumber => "minecraft:iron_axe",
        Tool::Sickle => "minecraft:iron_hoe",
        Tool::Paxel => return paxel_transform(host, player, level, Hand::Main, pos, hit, is_sneaking(host, player)).is_some(),
        _ => return false,
    };
    item(host, stand_in).is_some_and(|i| level.block_transform(host, player, Hand::Main, &ItemStack::of(i), pos, hit).is_some())
}

// --- enchantments -----------------------------------------------------------------------------

fn ench(stack: &ItemStack, name: &str) -> i32 {
    let Some(Tag::Compound(levels)) = stack.components().and_then(|c| c.as_nbt().get(&"minecraft:enchantments".into())) else { return 0 };
    match levels.get(&format!("{NS}:{name}").as_str().into()) {
        Some(Tag::Int(l)) => *l,
        _ => 0,
    }
}

/// Miners' Delight: a chance that stone, deepslate, netherrack or end stone also yields a random
/// ore from the matching tag.
fn roll_miners_delight(host: &dyn Host, tool: &ItemStack, state: BlockState) -> Option<ItemStack> {
    if ench(tool, "miners_delight") == 0 || random(100) >= MINERS_DELIGHT_CHANCE {
        return None;
    }
    let (_, tag) = [
        ("minecraft:stone", "overworld_ores"),
        ("minecraft:deepslate", "deepslate_ores"),
        ("minecraft:netherrack", "nether_ores"),
        ("minecraft:end_stone", "end_ores"),
    ]
    .into_iter()
    .find(|(b, _)| host.block_key(b) == Some(state.block()))?;
    let ores = item_tag(host, &format!("{NS}:{tag}"));
    let ore = *ores.get(random(ores.len() as u64) as usize)?;
    Some(ItemStack::of(ore))
}

/// Hammers and paxels roll Miners' Delight once per swing, not per block.
fn miners_delight_per_swing(host: &mut dyn ServerHost, player: PlayerRef, level: mod_api::LevelRef, pos: [i32; 3], state: BlockState, tool: &ItemStack) {
    if ench(tool, "diggers_void") != 0 {
        return;
    }
    let Some(mut ore) = roll_miners_delight(host, tool, state) else { return };
    // ponytail: inverted on purpose, 1.19.2 did the same (no Melter -> smelted bonus ore)
    if ench(tool, "diggers_melter") == 0 {
        ore = smelt(host, level, &ore).unwrap_or(ore);
    }
    egg_sound(host, player);
    if ench(tool, "diggers_magnet") > 0 {
        let _ = player.give_stack(host, ore);
        pickup_sound(host, player);
    } else {
        let _ = level.pop_resource(host, pos, ore);
    }
}

fn smelt(host: &dyn Host, level: mod_api::LevelRef, stack: &ItemStack) -> Option<ItemStack> {
    let one = ItemStack::new(stack.item(), 1)?;
    let out = level.recipe_for(host, &id("minecraft:smelting")?, &RecipeInput::Single(one)).ok()??.output;
    ItemStack::new(out.item(), out.count() * stack.count())
}

/// The result of the stack alone in a 1x1 crafting grid (log -> planks), scaled by its count.
fn craft_1x1(host: &dyn Host, level: mod_api::LevelRef, stack: &ItemStack) -> Option<ItemStack> {
    let one = ItemStack::new(stack.item(), 1)?;
    let input = RecipeInput::Crafting { width: 1, height: 1, slots: vec![Some(one)] };
    let out = level.recipe_for(host, &id("minecraft:crafting")?, &input).ok()??.output;
    ItemStack::new(out.item(), out.count() * stack.count())
}

/// oak_log -> stripped_oak_log by name, which covers every vanilla log, wood, stem and hyphae.
fn stripped(host: &dyn Host, log: &ItemStack) -> Option<ItemStack> {
    // ponytail: a mod can't name an item key, so scan the item registry; only runs with Stripper.
    let name = host.registry_entries("minecraft:item")?.into_iter().find(|i| host.item_key(i) == Some(log.item()))?;
    if name.path().starts_with("stripped_") {
        return None;
    }
    ItemStack::new(item(host, &format!("{}:stripped_{}", name.namespace(), name.path()))?, log.count())
}

fn egg_sound(host: &mut dyn ServerHost, player: PlayerRef) {
    let pitch = (random(1000) as f32 / 1000.0 - random(1000) as f32 / 1000.0) * 0.2 + 1.0;
    player.play_sound(host, "minecraft:entity.chicken.egg", SoundSource::Players, 1.0, pitch);
}

fn pickup_sound(host: &mut dyn ServerHost, player: PlayerRef) {
    let pitch = ((random(1000) as f32 / 1000.0 - random(1000) as f32 / 1000.0) * 0.7 + 1.0) * 2.0;
    player.play_sound(host, "minecraft:entity.item.pickup", SoundSource::Players, 0.2, pitch);
}

// --- outline (client) -------------------------------------------------------------------------

/// The blocks the held tool would break and the outline colour; a mirror of the server's choice,
/// including running out of durability part way.
fn outline(host: &dyn ClientHost) -> Option<(Vec<[i32; 3]>, u32)> {
    let CrosshairTarget::Block { pos, state, hit } = host.crosshair_target()? else { return None };
    let pos = [pos.x, pos.y, pos.z];
    let player = host.local_player()?;
    let stack = main_hand(host, player)?;
    let tool = tool_of(host, stack.item())?;
    let level = player.level(host)?;
    let sneaking = is_sneaking(host, player);
    if SCROLLING.load(Ordering::Relaxed) && !sneaking {
        SCROLLING.store(false, Ordering::Relaxed);
    }
    let colour = |i: usize| 0xFF00_0000 | host.setting_color(COLOURS[i].0).unwrap_or(COLOURS[i].2);
    let creative = player.is_creative(host) == Some(true);
    let mut durability = if creative { i64::MAX } else { remaining_durability(host, &stack) };
    let origin_hardness = host.block_states().destroy_speed(state)?;
    let cost = |h: f32| i64::from(!creative && h > 0.0);
    let mut positions = vec![pos];
    let spend = |h: f32, durability: &mut i64| {
        let c = cost(h);
        if *durability - c < 0 {
            return false;
        }
        *durability -= c;
        true
    };

    let mineable = origin_hardness >= 0.0 && {
        let plant = if tool == Tool::Sickle { plant_kind(host, level, pos, state) } else { 0 };
        if plant < 0 {
            false
        } else if tool == Tool::Lumber {
            let ok = spend(origin_hardness, &mut durability);
            if ok && !sneaking && mode(&stack) != 1 && is_trunk(host, state) {
                let mut p = up(pos);
                while level.block_state(host, p).is_some_and(|s| s.block() == state.block()) && spend(origin_hardness, &mut durability) {
                    positions.push(p);
                    p = up(p);
                }
            }
            ok && host.block_states().is_correct_tool_for_drops(state, &stack) != Some(false)
        } else {
            let radius = if !sneaking || SCROLLING.load(Ordering::Relaxed) { mode(&stack) } else { 0 };
            let face = face_of(hit.face);
            let area = area_positions(pos, face, radius, facing(host, player), player_y(host, player), plant > 0);
            let breakable = |p: [i32; 3], s: BlockState| {
                if plant > 0 { plant_kind(host, level, p, s) == plant } else { can_break(host, tool, &stack, s, state, origin_hardness) }
            };
            let ok = breakable(pos, state) && spend(origin_hardness, &mut durability);
            if ok {
                for p in area.into_iter().skip(1) {
                    let Some(s) = level.block_state(host, p) else { continue };
                    let h = host.block_states().destroy_speed(s).unwrap_or(-1.0);
                    if breakable(p, s) && spend(h, &mut durability) {
                        positions.push(p);
                    }
                }
            }
            ok
        }
    };
    let c = if mineable {
        colour(0)
    } else if can_transform(host, tool, player, level, pos, hit) {
        colour(1)
    } else {
        colour(2)
    };
    Some((positions, c))
}

fn remaining_durability(host: &dyn Host, stack: &ItemStack) -> i64 {
    let max = host.max_damage(stack.item()).unwrap_or(0) as i64;
    let damage = i64::from(stack.damage());
    if max == 0 { i64::MAX } else { max - damage }
}

/// The 12 edges of a block, pushed out a hair so they don't z-fight.
fn box_lines([x, y, z]: [i32; 3], colour: u32, out: &mut Vec<WorldLine>) {
    let e = 0.002;
    let (x0, y0, z0) = (f64::from(x) - e, f64::from(y) - e, f64::from(z) - e);
    let (x1, y1, z1) = (x0 + 1.0 + 2.0 * e, y0 + 1.0 + 2.0 * e, z0 + 1.0 + 2.0 * e);
    let c = [
        [x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1],
        [x0, y1, z0], [x1, y1, z0], [x1, y1, z1], [x0, y1, z1],
    ];
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0), (4, 5), (5, 6), (6, 7), (7, 4), (0, 4), (1, 5), (2, 6), (3, 7)] {
        out.push(WorldLine::new(c[a], c[b], colour, 2.0, WorldDepth::Tested));
    }
}

// --- small helpers ----------------------------------------------------------------------------

fn tool_of(host: &dyn Host, item: ItemKey) -> Option<Tool> {
    [
        ("hammers", Tool::Hammer),
        ("excavators", Tool::Excavator),
        ("lumber_axes", Tool::Lumber),
        ("sickles", Tool::Sickle),
        ("paxels", Tool::Paxel),
    ]
    .into_iter()
    .find(|(tag, _)| {
        let tags = host.tags();
        id(&format!("{NS}:{tag}")).and_then(|t| tags.key(&t)).and_then(|k| tags.is_in_tag(item, k)) == Some(true)
    })
    .map(|(_, t)| t)
}

fn item_tag(host: &dyn Host, tag: &str) -> Vec<ItemKey> {
    let tags = host.tags();
    id(tag).and_then(|t| tags.key(&t)).and_then(|k| tags.items(k)).unwrap_or_default()
}

fn is_trunk(host: &dyn Host, state: BlockState) -> bool {
    host.block_in_tag(state.block(), "minecraft:logs") == Some(true)
        || host.block_in_tag(state.block(), "thehammermod:mushroom_stems") == Some(true)
}

/// Horizon's server shift flag can lag the crouching pose, so either counts.
fn is_sneaking(host: &dyn Host, player: PlayerRef) -> bool {
    let e = player.entity();
    e.is_shift_key_down(host) == Some(true) || e.is_crouching(host) == Some(true)
}

fn main_hand(host: &dyn Host, player: PlayerRef) -> Option<ItemStack> {
    host.living(player.entity())?.hand_item(host, Hand::Main)
}

/// Whether the player still holds that tool (it may have broken part way through an area).
fn holds(host: &dyn Host, player: PlayerRef, item: ItemKey) -> bool {
    main_hand(host, player).is_some_and(|s| s.item() == item)
}

fn mode(stack: &ItemStack) -> i32 {
    let Some(Tag::Compound(data)) = stack.components().and_then(|c| c.as_nbt().get(&"minecraft:custom_data".into())) else { return 0 };
    match data.get(&format!("{NS}_mode").as_str().into()) {
        Some(Tag::Int(m)) => *m,
        _ => 0,
    }
}

fn set_mode(stack: &mut ItemStack, m: i32) {
    let mut data = match stack.components().and_then(|c| c.as_nbt().get(&"minecraft:custom_data".into())) {
        Some(Tag::Compound(d)) => d.clone(),
        _ => Compound::new(),
    };
    data.insert(format!("{NS}_mode").as_str().into(), Tag::Int(m));
    let mut patch = Compound::new();
    patch.insert("minecraft:custom_data".into(), Tag::Compound(data));
    let _ = stack.apply_components(&patch);
}

/// Which face of the mined block the player is looking at; None if the ray misses it.
fn hit_face(host: &dyn Host, player: PlayerRef, pos: [i32; 3]) -> Option<BlockFace> {
    let range = host.living(player.entity())?.attribute_value(host, "minecraft:block_interaction_range").unwrap_or(4.5);
    let hit = player.entity().pick(host, range)?;
    (!hit.miss && hit.block == pos).then_some(hit.face)
}

fn face_of([x, y, z]: [i32; 3]) -> BlockFace {
    match (x, y, z) {
        (_, 1, _) => BlockFace::Up,
        (_, -1, _) => BlockFace::Down,
        (_, _, -1) => BlockFace::North,
        (_, _, 1) => BlockFace::South,
        (1, _, _) => BlockFace::East,
        _ => BlockFace::West,
    }
}

fn facing(host: &dyn Host, player: PlayerRef) -> &'static str {
    player.entity().direction(host).unwrap_or("north")
}

fn player_y(host: &dyn Host, player: PlayerRef) -> i32 {
    player.entity().position(host).map_or(0, |p| p[1].floor() as i32)
}

fn item(host: &dyn Host, name: &str) -> Option<ItemKey> {
    host.item_key(&id(name)?)
}

fn id(name: &str) -> Option<Identifier> {
    let (ns, path) = name.split_once(':')?;
    Identifier::from_parts(ns, path).ok()
}

fn style(colour: &str) -> TextStyle {
    let mut s = TextStyle::default();
    s.color = Some(colour.into());
    s
}

fn up([x, y, z]: [i32; 3]) -> [i32; 3] {
    [x, y + 1, z]
}

fn down([x, y, z]: [i32; 3]) -> [i32; 3] {
    [x, y - 1, z]
}

fn center([x, y, z]: [i32; 3]) -> [f64; 3] {
    [f64::from(x) + 0.5, f64::from(y) + 0.5, f64::from(z) + 0.5]
}

/// A number in 0..n. ponytail: xorshift seeded from the clock; drops don't need a real RNG.
fn random(n: u64) -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut s = STATE.load(Ordering::Relaxed);
    if s == 0 {
        s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    }
    s ^= s << 13;
    s ^= s >> 7;
    s ^= s << 17;
    STATE.store(s, Ordering::Relaxed);
    if n == 0 { 0 } else { s % n }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_is_flat_against_the_face_and_starts_at_the_origin() {
        let o = [10, 64, -5];
        let up = area_positions(o, BlockFace::Up, 1, "north", 64, false);
        assert_eq!(up.len(), 9);
        assert_eq!(up[0], o);
        assert!(up.iter().all(|p| p[1] == 64));
        let north = area_positions(o, BlockFace::North, 1, "north", 64, false);
        assert!(north.iter().all(|p| p[2] == -5));
        let east = area_positions(o, BlockFace::East, 1, "north", 64, false);
        assert!(east.iter().all(|p| p[0] == 10));
        // 5x5 on a wall: bottom edge one below the origin.
        let wall = area_positions(o, BlockFace::South, 2, "north", 64, false);
        assert_eq!(wall.len(), 25);
        assert_eq!(wall.iter().map(|p| p[1]).min(), Some(63));
        // A sickle's area is flat whatever face was hit.
        assert!(area_positions(o, BlockFace::West, 1, "north", 64, true).iter().all(|p| p[1] == 64));
    }

    #[test]
    fn mode_wraps_and_sizes_read_like_the_fabric_mod() {
        assert_eq!(wrap_mode(-1, 1), 1);
        assert_eq!(wrap_mode(2, 1), 0);
        assert_eq!(wrap_mode(3, 5), 3);
        assert_eq!(size_text(2), "5x5");
        assert!(similar_hardness(1.5, 1.5) && similar_hardness(3.0, 1.5) && !similar_hardness(50.0, 1.5));
    }
}
