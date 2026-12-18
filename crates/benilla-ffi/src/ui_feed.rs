//! The in-game UI feed: pushes the live session into the stock FrameXML's model, and drains the
//! VM's intents back into net commands.
//!
//! The stock interface is the source of truth for behaviour: this module only carries state in
//! (unit tokens, money, actions, spellbook, auras, loot, party, death) and carries the verbs it
//! queues back out (`UseAction`, `CastSpell`, selection, `LootSlot`, the death dialog, chat,
//! movement bindings). It never paints and never invents a widget.
//!
//! Borrowing rules: the game thread owns the VM. Every accessor here clones its snapshot under
//! the session lock and returns before any Lua runs; `WORLD`/`CATS`/`FEED` are thread-locals so
//! no `Lua` path can re-enter them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

use benilla_formats::{
    load_chr_classes, load_chr_races, load_creature_type_table, load_durability_tables,
    load_faction_catalog, load_item_display_catalog, load_quest_header_names, load_quest_tag_names,
    load_race_pvp_teams, load_skill_line_catalog, load_spell_catalog, ChrClasses, ChrRaces,
    CreatureTypeTable, DurabilityTables, FactionCatalog, FactionTemplate, ItemDisplayCatalog,
    QuestHeaderNames, QuestTagNames, Reaction, SkillLineCatalog, SpellCatalog,
};
use benilla_protocol::messages::{
    roll_vote, LootAllPassed, LootRoll, LootRollWon, LootStartRoll, ObjectFields, TradeItem,
    BAG_PLAYER_INVENTORY, SLOT_BAG_FIRST, SLOT_PACK_FIRST,
};

use crate::net::find_equip_slot;
use benilla_ui::messages::{by_key, MsgKind};
use benilla_ui::script::{
    ActionSlot, ActionState, AuraState, BankBagSlots, BankState, BindingInput, ChatSend,
    ContainerSlot, ContainerState, ContainerUse, DeathAction, DeathUiState, DuelRequest,
    EnchantView, FiredInput, HeldInput, InspectView, InvSlotView, InventorySlots, LootRollEntry,
    LootRollsState, LootRow, LootState, MerchantItem, MerchantState, NearestMode, PartyMemberInfo,
    PartyRequest, PartyState, PlayerRecord, QuestAction, QuestPanel, QuestState, ScriptCall,
    ScriptValue, SelectionRequest, SessionRequest, ShapeshiftFormView, SpellBookState,
    SpellSlotView, SpellTabView, TradeSideState, TradeSlotItem, TradeState, UiScript, UnitBase,
    UnitCombatStats, UnitGuids, UnitReach, UnitState, UnitTokenParse, UseArm, UseFork, VmKind,
    WornDisplay, EQUIPMENT_BAG,
};

use crate::item_vm::ItemVm;
use crate::net::{self, Cmd};
use crate::player;
use crate::BnWorld;

/// A missing `ChrClasses` row still needs a tab name; the reference's unresolved line reads
/// "General" with no icon.
const GENERAL_TAB: &str = "General";
/// `Ability_Kick`, the patch's General-tab face.
const GENERAL_TAB_ICON: &str = "Interface\\Icons\\Ability_Kick";
/// `UNIT_NPC_FLAG_REPAIR`, the bit `CanMerchantRepair` (`0x4fadb0`) tests.
const NPC_FLAG_REPAIR: u32 = 0x4000;
/// `UNIT_NPC_FLAG_GOSSIP`, the bit `DeclineQuest`'s fork (`0x5013f0`) tests before its hello.
const NPC_FLAG_GOSSIP: u32 = 0x1;
/// Melee auto-attack, the one spell `IsAttackAction` answers true for.
const ATTACK_SPELL: u32 = 6603;
/// The corpse-run window the server force-repops after.
const RELEASE_WINDOW: f64 = 360.0;
/// The reclaim radius, squared, in yards: `0xb4e2ac` holds 1600.0, 40 yd, with no hysteresis.
const CORPSE_RANGE_SQ: f32 = 1600.0;

/// Which side of that radius the latch (`0xb4e324`) holds, and so which of the three announcements
/// the frame owes (`0x492130` in range, `0x4920f0` the instance variant).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CorpseRange {
    /// On the corpse's map, within reach: the stock `RECOVER_CORPSE` popup's button.
    In,
    /// Within reach of the entrance whose corpse lies inside an instance: the message-only variant.
    InInstance,
    /// A cached answer, too far to touch.
    Out,
}

thread_local! {
    static WORLD: Cell<*mut BnWorld> = const { Cell::new(std::ptr::null_mut()) };
    static CATS: RefCell<Option<Catalogs>> = const { RefCell::new(None) };
    static FEED: RefCell<Feed> = RefCell::new(Feed::new());
    static INSPECT: RefCell<InspectTarget> = RefCell::new(InspectTarget { token: None });
}

#[derive(Default)]
struct InspectTarget {
    token: Option<String>,
}

/// Every client table the feed reads beside a descriptor, loaded once per UI load.
pub(crate) struct Catalogs {
    pub(crate) races: Option<ChrRaces>,
    pub(crate) classes: Option<ChrClasses>,
    pub(crate) areas: Option<benilla_formats::AreaTableCatalog>,
    pub(crate) lfg_dungeons: Option<Vec<benilla_ui::script::LfgDungeon>>,
    pub(crate) spells: Option<SpellCatalog>,
    pub(crate) items: Option<ItemDisplayCatalog>,
    pub(crate) enchants: Option<benilla_formats::EnchantCatalog>,
    pub(crate) random_properties: Option<benilla_formats::RandomPropertyCatalog>,
    pub(crate) factions: Option<FactionCatalog>,
    creature_types: Option<CreatureTypeTable>,
    pub(crate) skills: Option<SkillLineCatalog>,
    pub(crate) locks: Option<benilla_formats::LockCatalog>,
    /// `ItemClass.dbc` / `ItemSubClass.dbc`: `GetItemInfo`'s type pair and the tooltip's type
    /// cell (`0x48e070`, `0x48e311`, `0xc0db90`).
    pub(crate) item_classes: Option<benilla_formats::ItemClassCatalog>,
    pub(crate) item_sub_classes: Option<benilla_formats::ItemSubClassCatalog>,
    /// `ItemSet.dbc`: the item tooltip's set block (`0x52b650`).
    pub(crate) item_sets: Option<benilla_formats::ItemSetCatalog>,
    /// The `$d`/`$o`/`$a` token tables the item tooltip's trigger lines expand through
    /// (`0x5075f0`).
    pub(crate) spell_durations: Option<benilla_formats::SpellDurationCatalog>,
    pub(crate) spell_radii: Option<benilla_formats::SpellRadiusCatalog>,
    pub(crate) spell_ranges: Option<benilla_formats::SpellRangeCatalog>,
    /// `SpellCastTimes.dbc`: the spell tooltip's cast cell (`0x6e3340` behind `0x52eb4d`).
    pub(crate) spell_cast_times: Option<benilla_formats::SpellCastTimeCatalog>,
    /// `SpellShapeshiftForm.dbc`: the spell tooltip's required-form line (`0x52f10a`).
    pub(crate) forms: std::collections::HashMap<u32, benilla_formats::ShapeshiftForm>,
    /// `QuestHeaderList.dbc`: the `ZoneOrSort` id behind each quest-log group's title.
    pub(crate) quest_headers: Option<QuestHeaderNames>,
    /// `QuestInfo.dbc`: the bare tag word behind a quest-log row.
    pub(crate) quest_tags: Option<QuestTagNames>,
    /// `TalentTab.dbc` + `Talent.dbc`: the talent window's pages (`0x4f30d0`-`0x4f3454`).
    pub(crate) talents: Option<benilla_formats::TalentCatalog>,
    /// `DurabilityCosts.dbc` + `DurabilityQuality.dbc`: the vendor's repair price.
    durability: Option<DurabilityTables>,
    /// `BankBagSlotPrices.dbc`: the next bank bag's copper price.
    bank_prices: Option<benilla_formats::BankBagSlotPrices>,
    /// `NPCSounds.dbc` + `CreatureDisplayInfo.dbc`: the greeting kits a select plays (`0x60c270`).
    pub(crate) greetings: Option<benilla_formats::NpcGreetingCatalog>,
    /// `Stationery.dbc`: the mail rows' textures and the send tab's picker (`0x4ad970`).
    pub(crate) stationery: Option<benilla_formats::StationeryCatalog>,
    /// `Package.dbc`: the send tab's package picker (`GetPackageInfo 0x4ae4ab`).
    pub(crate) packages: Option<Vec<benilla_formats::PackageRow>>,
    /// `MailTemplate.dbc`: a system mail's body when it carries no item text (`0x4af217`).
    pub(crate) mail_templates: Option<benilla_formats::MailTemplateCatalog>,
    /// `AuctionHouse.dbc`: the sender name of an auction notice (`0x4aedb6`'s type-2 leg).
    pub(crate) auction_houses: Option<benilla_formats::AuctionHouseCatalog>,
    race_teams: HashMap<u8, i8>,
}

impl Catalogs {
    fn load(world: &mut BnWorld) -> Self {
        let Some(chain) = world.chain.as_mut() else {
            return Self {
                races: None,
                classes: None,
                areas: None,
                lfg_dungeons: None,
                spells: None,
                items: None,
                enchants: None,
                random_properties: None,
                factions: None,
                creature_types: None,
                skills: None,
                locks: None,
                item_classes: None,
                item_sub_classes: None,
                item_sets: None,
                spell_durations: None,
                spell_radii: None,
                spell_ranges: None,
                spell_cast_times: None,
                forms: std::collections::HashMap::new(),
                quest_headers: None,
                quest_tags: None,
                talents: None,
                durability: None,
                bank_prices: None,
                greetings: None,
                stationery: None,
                packages: None,
                mail_templates: None,
                auction_houses: None,
                race_teams: HashMap::new(),
            };
        };
        Self {
            races: load_chr_races(chain).ok(),
            classes: load_chr_classes(chain).ok(),
            areas: benilla_formats::load_area_table_catalog(chain).ok(),
            lfg_dungeons: benilla_formats::load_lfg_dungeons(chain).ok().map(|rows| {
                rows.into_iter()
                    .map(|r| benilla_ui::script::LfgDungeon {
                        name: r.name,
                        min_level: r.min_level,
                        max_level: r.max_level,
                        kind: r.kind,
                        side: r.side,
                    })
                    .collect()
            }),
            spells: load_spell_catalog(chain).ok(),
            items: load_item_display_catalog(chain).ok(),
            enchants: benilla_formats::load_enchant_catalog(chain).ok(),
            random_properties: benilla_formats::load_random_property_catalog(chain).ok(),
            factions: load_faction_catalog(chain).ok(),
            creature_types: load_creature_type_table(chain).ok(),
            skills: load_skill_line_catalog(chain).ok(),
            locks: benilla_formats::load_lock_catalog(chain).ok(),
            item_classes: benilla_formats::load_item_classes(chain).ok(),
            item_sub_classes: benilla_formats::load_item_sub_classes(chain).ok(),
            item_sets: benilla_formats::load_item_sets(chain).ok(),
            spell_durations: benilla_formats::load_spell_durations(chain).ok(),
            spell_radii: benilla_formats::load_spell_radii(chain).ok(),
            spell_ranges: benilla_formats::load_spell_ranges(chain).ok(),
            spell_cast_times: benilla_formats::load_spell_cast_times(chain).ok(),
            forms: benilla_formats::load_shapeshift_forms(chain).unwrap_or_default(),
            quest_headers: load_quest_header_names(chain).ok(),
            quest_tags: load_quest_tag_names(chain).ok(),
            talents: benilla_formats::load_talent_catalog(chain).ok(),
            durability: load_durability_tables(chain).ok(),
            bank_prices: benilla_formats::load_bank_bag_slot_prices(chain).ok(),
            greetings: benilla_formats::load_npc_greeting_catalog(chain).ok(),
            stationery: benilla_formats::load_stationery_catalog(chain).ok(),
            packages: benilla_formats::load_packages(chain).ok(),
            mail_templates: benilla_formats::load_mail_templates(chain).ok(),
            auction_houses: benilla_formats::load_auction_houses(chain).ok(),
            race_teams: load_race_pvp_teams(chain).unwrap_or_default(),
        }
    }
}

/// Bind the feed to the world `bn_ui_load` is about to load the interface from.
pub(crate) fn attach(world: *mut BnWorld) {
    WORLD.with(|w| w.set(world));
    FEED.with(|f| *f.borrow_mut() = Feed::new());
    CATS.with(|c| *c.borrow_mut() = None);
    let Some(w) = (unsafe { world.as_mut() }) else {
        return;
    };
    let cats = Catalogs::load(w);
    CATS.with(|c| *c.borrow_mut() = Some(cats));
}

/// The world the UI session is attached to (null before [`attach`]), for the lanes that read
/// assets beside the VM: the model facts and the item-push cards.
pub(crate) fn world_ptr() -> *mut BnWorld {
    WORLD.with(|w| w.get())
}

/// Read the load's catalogs where a lane runs beside the VM (the talent window's learn clicks).
/// A race id's display name at the client's locale column (`ChrRaces`), for the `$R` macro.
pub(crate) fn race_name(id: u8) -> Option<String> {
    CATS.with(|c| {
        let c = c.borrow();
        let races = c.as_ref()?.races.as_ref()?;
        races.names(u32::from(id)).map(|(n, _)| n.to_string())
    })
}

/// A class id's display name (`ChrClasses`), for the `$C` macro.
pub(crate) fn class_name(id: u8) -> Option<String> {
    CATS.with(|c| {
        let c = c.borrow();
        let classes = c.as_ref()?.classes.as_ref()?;
        classes.name(u32::from(id)).map(str::to_string)
    })
}

pub(crate) fn with_catalogs<R>(f: impl FnOnce(&Catalogs) -> R) -> Option<R> {
    CATS.with(|c| c.borrow().as_ref().map(f))
}

/// One row of the loot window: where its take goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LootPick {
    Coin,
    Item(u8),
}

/// The open loot window as the stock frame reads it: a layout fixed at open (`LootFrame.lua:22-37`,
/// `GetNumLootItems` read once at `:132`), where a taken row keeps its place as a `None` gap and the
/// stock handler hides that button in place (`LootFrame.lua:80`).
struct LootWindow {
    guid: u64,
    /// Whether a coin row leads; fixed at open from the response's gold (`LootState::open`).
    coin: bool,
    /// Each wire row's slot, in response order.
    slots: Vec<u8>,
    /// The 1-based layout row's take target, a gap included.
    picks: Vec<Option<LootPick>>,
    /// The cells last pushed, for the change edge: `None` before the first push.
    last: Option<Vec<Option<LootRow>>>,
    /// `LOOT_OPENED` has fired, which waits for every template (`0x4c1e9f`).
    opened: bool,
    /// The emptied window's release was sent; the server's answer closes it (`0x4c2a70` → `0x48f200`).
    released: bool,
}

/// The 1-based layout's take targets for one pass: the coin row while the pile is there, then each
/// fixed wire slot still in the response. A taken row keeps a `None` gap, so the rows below it do
/// not move and a click on the gap sends nothing.
fn loot_picks(window: &LootWindow, wire: &net::BnNetLoot) -> Vec<Option<LootPick>> {
    let live = |slot: u8| {
        wire.items
            .iter()
            .take(wire.count as usize)
            .any(|i| i.slot == slot)
    };
    let mut picks = Vec::with_capacity(window.slots.len() + 1);
    if window.coin {
        picks.push((wire.gold > 0).then_some(LootPick::Coin));
    }
    for &slot in &window.slots {
        picks.push(live(slot).then_some(LootPick::Item(slot)));
    }
    picks
}

/// Where one group loot roll stands between its packet and its `GroupLootFrame`
/// (`benilla-app/src/ui_loot_roll.rs`): it waits for its item template, then takes one of the
/// stock four frames or queues behind them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RollPhase {
    Waiting,
    Deferred,
    Starting,
    Open,
}

/// One open group loot roll.
struct ActiveRoll {
    /// The client-internal `rollID` Lua addresses the frame by; the wire uses the pair below.
    roll_id: u32,
    looted_target: u64,
    item_slot: u32,
    item_id: u32,
    random_property_id: u32,
    /// The wire's countdown, kept whole: `START_LOOT_ROLL`'s second argument and the bar's maximum.
    countdown_ms: u32,
    /// Milliseconds left, saturating at 0; the server resolves the roll, not the tick.
    remaining_ms: u32,
    /// How long the roll has waited for its item template.
    held_ms: u32,
    phase: RollPhase,
}

/// Which chat announcement a queued line renders.
#[derive(Clone, Copy)]
enum RollLine {
    Announce(LootRoll),
    Won(LootRollWon),
    AllPassed(LootAllPassed),
}

/// One queued chat announcement, awaiting the item template and any player name it needs.
struct PendingRollLine {
    line: RollLine,
    tries: u16,
}

/// Every group loot roll open on our screen plus the lines they owe (`ui_loot_roll.rs`).
#[derive(Default)]
struct RollFeed {
    active: Vec<ActiveRoll>,
    /// Never reused within a session, so a late packet cannot hit a fresh roll.
    next_id: u32,
    pending: Vec<PendingRollLine>,
    /// Closed rolls, one `CANCEL_LOOT_ROLL` each.
    cancelled: Vec<u32>,
    /// `Feed::now` at the previous tick, for the bars and the template hold.
    last_tick: f64,
    /// The open-rolls snapshot last pushed.
    last: Option<LootRollsState>,
}

impl RollFeed {
    /// `SMSG_LOOT_START_ROLL`: a duplicate `(looted_target, item_slot)` is ignored, as vmangos
    /// re-sends every active roll on reconnect.
    fn start(&mut self, p: LootStartRoll) {
        if self
            .active
            .iter()
            .any(|r| r.looted_target == p.looted_target && r.item_slot == p.item_slot)
        {
            return;
        }
        self.next_id += 1;
        self.active.push(ActiveRoll {
            roll_id: self.next_id,
            looted_target: p.looted_target,
            item_slot: p.item_slot,
            item_id: p.item_id,
            random_property_id: p.random_property_id,
            countdown_ms: p.countdown_ms,
            remaining_ms: p.countdown_ms,
            held_ms: 0,
            phase: RollPhase::Waiting,
        });
    }

    /// Rolls counted open: announced, or about to be, and not closed.
    fn open_count(&self) -> usize {
        self.active
            .iter()
            .filter(|r| matches!(r.phase, RollPhase::Starting | RollPhase::Open))
            .count()
    }

    /// The stock `GroupLootFrame_OpenNewFrame` holds four frames; a fifth waits for a close.
    fn reach_ready(&mut self, mut ready: impl FnMut(&ActiveRoll) -> bool) {
        for i in 0..self.active.len() {
            if self.active[i].phase != RollPhase::Waiting || !ready(&self.active[i]) {
                continue;
            }
            self.active[i].phase = if self.open_count() < 4 {
                RollPhase::Starting
            } else {
                RollPhase::Deferred
            };
        }
    }

    /// Open the oldest deferred roll while a frame is free; run after every close.
    fn promote(&mut self) {
        for i in 0..self.active.len() {
            if self.open_count() >= 4 {
                return;
            }
            if self.active[i].phase == RollPhase::Deferred {
                self.active[i].phase = RollPhase::Starting;
            }
        }
    }

    /// `SMSG_LOOT_ROLL_WON` / `SMSG_LOOT_ALL_PASSED`: queue the line and close the frame.
    fn close(&mut self, looted_target: u64, item_slot: u32) {
        if let Some(i) = self
            .active
            .iter()
            .position(|r| r.looted_target == looted_target && r.item_slot == item_slot)
        {
            let r = self.active.remove(i);
            self.cancelled.push(r.roll_id);
            self.promote();
        }
    }

    /// Our own vote: drop the roll and return its wire identity; `None` for a stale click. The
    /// vote's `CANCEL_LOOT_ROLL` already fired inside the VM verb.
    fn vote(&mut self, roll_id: u32) -> Option<(u64, u32)> {
        let i = self.active.iter().position(|r| r.roll_id == roll_id)?;
        let r = self.active.remove(i);
        self.promote();
        Some((r.looted_target, r.item_slot))
    }

    fn tick(&mut self, delta_ms: u32) {
        for r in &mut self.active {
            r.remaining_ms = r.remaining_ms.saturating_sub(delta_ms);
            if r.phase == RollPhase::Waiting {
                r.held_ms = r.held_ms.saturating_add(delta_ms);
            }
        }
    }
}

/// The open rolls as the VM's `GroupLootFrame` reads them; the template fields stay empty while
/// the item query is out.
fn roll_snapshot(active: &[ActiveRoll], cats: Option<&Catalogs>) -> LootRollsState {
    let rolls = active
        .iter()
        .map(|r| {
            let known = net::ui_item_template(r.item_id).is_some();
            let info = net::ui_item_info(r.item_id);
            let base = known.then(|| cstr(&info.name)).filter(|n| !n.is_empty());
            let roll = r.random_property_id as i32;
            let name = base.map(|n| {
                cats.and_then(|c| c.random_properties.as_ref())
                    .map_or_else(|| n.clone(), |p| p.suffixed_name(&n, roll))
            });
            let texture = known
                .then(|| {
                    cats.and_then(|c| c.items.as_ref())
                        .and_then(|t| t.get(info.display_id))
                })
                .flatten()
                .and_then(|d| norm_icon(d.icon.clone()));
            let link = name.as_ref().map(|n| {
                format!(
                    "|c{}|Hitem:{}:0:{}:0|h[{}]|h|r",
                    quality_color(info.quality),
                    r.item_id,
                    r.random_property_id,
                    n
                )
            });
            LootRollEntry {
                roll_id: r.roll_id,
                name,
                texture,
                quality: known.then_some(info.quality),
                // The ffi's item row carries no bonding bit; unresolved like a template in flight.
                bind_on_pickup: false,
                time_left_ms: r.remaining_ms,
                item_id: r.item_id,
                link,
                random_property_id: r.random_property_id,
            }
        })
        .collect();
    LootRollsState { rolls }
}

/// One queued announcement's text, or `None` while its template or a player name is in flight.
/// The enUS shapes of `GlobalStrings.lua:2614-2633`; the vote/dice split is
/// [`LootRoll::is_dice`], and `showLootSpam` is taken as its default 1.
fn roll_chat_text(line: &RollLine, cats: Option<&Catalogs>, self_guid: u64) -> Option<String> {
    let (item_id, roll, who) = match line {
        RollLine::Announce(p) => (p.item_id, p.random_property_id, Some(p.roller)),
        RollLine::Won(p) => (p.item_id, p.random_property_id, Some(p.winner)),
        RollLine::AllPassed(p) => (p.item_id, p.random_property_id, None),
    };
    if net::ui_item_template(item_id).is_none() {
        net::ask_item_template(item_id);
        return None;
    }
    let info = net::ui_item_info(item_id);
    let base = cstr(&info.name);
    if base.is_empty() {
        return None;
    }
    let roll_i = roll as i32;
    let name = cats
        .and_then(|c| c.random_properties.as_ref())
        .map_or_else(|| base.clone(), |p| p.suffixed_name(&base, roll_i));
    let link = format!(
        "|c{}|Hitem:{item_id}:0:{roll}:0|h[{name}]|h|r",
        quality_color(info.quality)
    );
    let is_self = who == Some(self_guid) && who != Some(0);
    let actor = |guid: u64| -> Option<String> {
        match net::ui_name(guid) {
            Some(n) => Some(n),
            None => {
                let _ = net::send_cmd(Cmd::NameQuery { guid });
                None
            }
        }
    };
    match line {
        RollLine::Announce(p) if p.is_dice() => {
            // A dice line has no self form: our own roll names us third-person.
            let n = p.roll_number;
            let w = actor(p.roller)?;
            Some(match p.roll_type {
                roll_vote::NEED => format!("Need Roll - {n} for {link} by {w}"),
                _ => format!("Greed Roll - {n} for {link} by {w}"),
            })
        }
        RollLine::Announce(p) => Some(match (is_self, p.vote()) {
            (true, Some(roll_vote::NEED)) => format!("You have selected Need for: {link}"),
            (true, Some(roll_vote::GREED)) => format!("You have selected Greed for: {link}"),
            (true, _) => format!("You passed on: {link}"),
            (false, Some(roll_vote::NEED)) => {
                format!("{} has selected Need for: {link}", actor(p.roller)?)
            }
            (false, Some(roll_vote::GREED)) => {
                format!("{} has selected Greed for: {link}", actor(p.roller)?)
            }
            (false, _) => format!("{} passed on: {link}", actor(p.roller)?),
        }),
        RollLine::Won(p) if is_self => Some(format!("You won: {link}")),
        RollLine::Won(p) => Some(format!("{} won: {link}", actor(p.winner)?)),
        // `LOOT_ROLL_ALL_PASSED` names nobody.
        RollLine::AllPassed(_) => Some(format!("Everyone passed on: {link}")),
    }
}

/// The scalar fields whose move fires a unit event, diffed against the previous push.
#[derive(Clone, Default, PartialEq)]
struct Watch {
    health: u32,
    max_health: u32,
    power: u32,
    max_power: u32,
    power_type: u8,
    level: u32,
    flags: u32,
    dynamic_flags: u32,
    player_flags: u32,
    reaction: u8,
    dead: bool,
    ghost: bool,
    name: Option<String>,
}

impl From<&UnitState> for Watch {
    fn from(s: &UnitState) -> Self {
        Self {
            health: s.health,
            max_health: s.max_health,
            power: s.power,
            max_power: s.max_power,
            power_type: s.power_type,
            level: s.level,
            flags: s.flags,
            dynamic_flags: s.dynamic_flags,
            player_flags: s.player_flags,
            reaction: s.reaction,
            dead: s.dead,
            ghost: s.ghost,
            name: s.name.clone(),
        }
    }
}

/// What one UI load has already pushed, so an unchanged snapshot costs no Lua and an edge fires
/// its event exactly once.
struct Feed {
    /// Seconds since the load; the death clock and the slow pass both ride it.
    now: f64,
    /// Time until the next slow pass (units, actions, auras, loot, party).
    until_slow: f32,
    /// The first slow pass pushes the world whole without firing events; the interface has just
    /// loaded and must not hear changes from before it. The action bar is the exception: its
    /// buttons hid themselves at `OnLoad` on an empty VM, so the first pass fires
    /// `ACTIONBAR_SLOT_CHANGED` to give them back.
    first: bool,

    units: HashMap<&'static str, (Option<UnitState>, Watch)>,
    /// The guid each pushed token names, for the resolver's own bookkeeping.
    guids: UnitGuids,
    chain_guids: Vec<u64>,

    name: Option<String>,
    money: u32,
    xp: Option<(u32, u32)>,
    rest: (u8, u32, bool),
    /// Whether the load's resting push has happened: `PlayerFrame_UpdateStatus`
    /// (PlayerFrame.lua:181) hides the attack/rest icons only when an event
    /// tells it, and without that first event they keep their XML default.
    rest_pushed: bool,
    combo: (u8, u64),
    level: u32,
    selection: u64,
    combat: bool,
    /// Auto-attack (`SMSG_ATTACKSTART`), which fires `PLAYER_ENTER_COMBAT` /
    /// `PLAYER_LEAVE_COMBAT` - the same `PlayerFrame_UpdateStatus` input.
    engaged: bool,
    dead: bool,
    ghost: bool,
    cast: Option<u32>,

    spells: Vec<u32>,
    actions: Vec<(u8, u8, u32)>,
    action_slots: HashMap<u32, ActionSlot>,
    action_states: HashMap<u32, ActionState>,
    /// The cooldown triple last pushed per slot, `None` when the timer is cold. Kept apart from
    /// [`Feed::action_states`] so a sweeping timer never re-fires `ACTIONBAR_UPDATE_STATE`.
    action_cd: HashMap<u32, Option<(i64, u32, bool)>>,
    /// The last seen `SpellHistory` flush edge and prune epoch: an expiry has to reach the VM
    /// too, else the last frame of a sweep never gets its `SetTimer(0, 0, 0)`.
    cd_generation: u64,
    cd_epoch: u64,
    auras: Vec<(u32, u8, bool)>,
    target_auras: (u64, Vec<(u32, u8, bool)>),
    /// The open loot window's fixed layout, `None` while closed.
    loot: Option<LootWindow>,
    /// The vendor last pushed: its guid plus each listed row's `(entry, price,
    /// remaining stock, per-buy count, template display id)`.
    merchant_key: Option<(u64, Vec<(u32, u32, u32, u32, u32)>)>,
    /// The group last pushed: its type plus each row's `(guid, name, online, dead, leader)`. The
    /// leader bit is in the key because a leadership hand-over inside the same roster changes
    /// nothing else, and `PARTY_LEADER_CHANGED` must still fire and re-seat the crowns.
    party_key: Option<(u32, Vec<(u64, String, u32, u32, u32)>)>,
    /// The questgiver greeting last pushed, so an unchanged list costs no Lua and a
    /// re-open fires `QUEST_GREETING` once. `None` while a detail/progress/reward
    /// panel is live: the host pushes those, and this pass owns only the list.
    quest_shown: Option<QuestState>,
    /// The greeting's NPC name: the stock `QuestFrame` titles itself with
    /// `UnitName("npc")`, so the name's landing alone re-fires the show.
    quest_shown_name: Option<String>,

    /// The bag containers last pushed, diffed per bag for `BAG_UPDATE`.
    containers: HashMap<i64, ContainerState>,
    /// The last doll snapshot, so the push and its `UNIT_INVENTORY_CHANGED` ride a real change.
    last_inv: Option<InventorySlots>,
    /// The open bank's purchase row and the last bank-bag item snapshot.
    bank: Option<BankState>,
    bank_banker: Option<u64>,
    last_bank_bags: Option<BankBagSlots>,
    /// Descriptor guids distinguish identical bank items whose pushed views compare equal.
    last_bank_bag_guids: [u64; 6],
    last_vault_guids: [u64; 24],
    /// The inspected player's last equipment view for this VM.
    last_inspect: Option<InspectView>,
    /// The last stat sheet, so its events ride a real change.
    last_stats: Option<UnitCombatStats>,
    /// The bag item in containers 1..=4, indexed `id - 1`: a change from nonzero is `BAG_CLOSED`.
    bag_guids: [u64; 4],
    /// The seats the watchers last saw, whose change is the server releasing a moved item's lock.
    last_seats: Seats,

    died_at: Option<f64>,
    corpse_ms: u32,
    corpse_at: Option<f64>,
    /// The reclaim-range latch (`0xb4e324`): the range the last frame announced, so the events
    /// ride a change. `None` is the hide.
    corpse_range: Option<CorpseRange>,
    /// Whether the corpse ask is out for the current ghost (`0x491f50` runs at world entry and on
    /// the ghost bit, never as a poll).
    corpse_asked: bool,
    resurrect: (u64, bool, bool),
    /// The last `SMSG_SPIRIT_HEALER_CONFIRM` count the VM was told about, so each confirm
    /// opens the healer's dialog once.
    spirit_confirm: u32,

    held: HeldAxes,

    /// The item tooltip's templates, sets and player-requirement state.
    item_vm: ItemVm,

    /// The spell tooltips: every spell the VM's builders were hovered for.
    spell_vm: crate::spell_vm::SpellVm,

    /// The talent window's pages and learn clicks.
    talent_vm: crate::talent_vm::TalentVm,

    /// The stance bar's last pushed rows: the stock `ShapeshiftBar` rebuilds from these.
    forms: Vec<ShapeshiftFormView>,

    /// The pending group invite the VM was last told about, whose edge is `PARTY_INVITE_REQUEST`.
    invite: Option<String>,

    /// The trade offer last pushed, `None` while no trade window is up (the reference's
    /// `WindowMemo<Option<TradeState>>`): the diff that fires the per-slot events.
    trade_last: Option<TradeState>,
    /// Whether the trade window is up in the VM, so the open and close edges fire once.
    trade_open: bool,
    /// The session's `OPEN_WINDOW` generation last shown, so every new trade shows its window.
    trade_open_seq: u64,
    /// The accept pair last signalled (`TRADE_ACCEPT_UPDATE`).
    trade_accept: (bool, bool),
    /// The money offers last signalled, so `PLAYER_TRADE_MONEY`/`TRADE_MONEY_CHANGED` ride a change.
    trade_player_gold: u32,
    trade_their_gold: u32,
    /// Status lines whose `%s` still waits for a name query.
    trade_lines: Vec<net::TradeLine>,

    /// The duel's bounds state last announced (`DUEL_OUTOFBOUNDS`/`DUEL_INBOUNDS`).
    duel_oob: bool,
    /// Whether a duel is held, so `DUEL_FINISHED` fires on the arbiter's clear.
    duel_held: bool,
    /// The group loot rolls the stock `GroupLootFrame` shows.
    rolls: RollFeed,
}

/// Which binding-held movement axes are down; the world frame's `MoveForwardStart`/`Stop` pair
/// drives these instead of the host's raw key state.
#[derive(Clone, Copy, Default)]
struct HeldAxes {
    forward: bool,
    backward: bool,
    strafe_left: bool,
    strafe_right: bool,
    turn_left: bool,
    turn_right: bool,
    ascend: bool,
}

impl HeldAxes {
    /// `0x7c5360`: A/D turn the body unless the look channel is held, when they
    /// strafe and no keyboard turn runs - the facing follows the camera.
    fn axes(&self, look: bool) -> (f32, f32, f32) {
        let f = f32::from(self.forward) - f32::from(self.backward);
        let s = f32::from(self.strafe_right) - f32::from(self.strafe_left);
        let t = f32::from(self.turn_left) - f32::from(self.turn_right);
        if look {
            // The turn keys read left-positive, the strafe axis right-positive,
            // so the fold flips the sign (`0x7c5360`: `turn_right - turn_left`).
            (f, s - t, 0.0)
        } else {
            (f, s, t)
        }
    }

    fn any(&self) -> bool {
        self.forward
            || self.backward
            || self.strafe_left
            || self.strafe_right
            || self.turn_left
            || self.turn_right
    }
}

impl Feed {
    fn new() -> Self {
        Self {
            now: 0.0,
            until_slow: 0.0,
            first: true,
            units: HashMap::new(),
            guids: UnitGuids::default(),
            chain_guids: Vec::new(),
            name: None,
            money: 0,
            xp: None,
            rest: (0, 0, false),
            rest_pushed: false,
            combo: (0, 0),
            level: 0,
            selection: 0,
            combat: false,
            engaged: false,
            dead: false,
            ghost: false,
            cast: None,
            spells: Vec::new(),
            actions: Vec::new(),
            action_slots: HashMap::new(),
            action_states: HashMap::new(),
            action_cd: HashMap::new(),
            cd_generation: 0,
            cd_epoch: 0,
            auras: Vec::new(),
            target_auras: (0, Vec::new()),
            loot: None,
            merchant_key: None,
            party_key: None,
            quest_shown: None,
            quest_shown_name: None,
            containers: HashMap::new(),
            last_inv: None,
            bank: None,
            bank_banker: None,
            last_bank_bags: None,
            last_bank_bag_guids: [0; 6],
            last_vault_guids: [0; 24],
            last_inspect: None,
            last_stats: None,
            bag_guids: [0; 4],
            last_seats: Seats::new(),
            died_at: None,
            corpse_ms: 0,
            corpse_at: None,
            corpse_range: None,
            corpse_asked: false,
            resurrect: (0, false, false),
            spirit_confirm: 0,
            held: HeldAxes::default(),
            item_vm: ItemVm::default(),
            spell_vm: crate::spell_vm::SpellVm::default(),
            talent_vm: crate::talent_vm::TalentVm::default(),
            forms: Vec::new(),
            invite: None,
            trade_last: None,
            trade_open: false,
            trade_open_seq: 0,
            trade_accept: (false, false),
            trade_player_gold: 0,
            trade_their_gold: 0,
            trade_lines: Vec::new(),
            duel_oob: false,
            duel_held: false,
            rolls: RollFeed::default(),
        }
    }
}

pub(crate) fn cstr<const N: usize>(buf: &[std::ffi::c_char; N]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn norm_icon(path: Option<String>) -> Option<String> {
    path.map(|p| p.replace('/', "\\"))
}

/// The active-action predicate (`0x4e55f0`, twin `0x4b36f0`): a nonzero raw `ActiveIconID` and
/// the spell's own aura live on us with the cancelable bit, so a second press cancels instead of
/// casting. Every mount spell names icon 122, which is how its button flips to the dismount face.
fn aura_toggles(active_icon_id: u32, spell: u32, own: Option<&ObjectFields>) -> bool {
    active_icon_id != 0
        && own.is_some_and(|f| {
            f.unit_auras()
                .any(|a| a.spell_id == spell && a.is_cancelable())
        })
}

fn spell_toggles(spell: u32, own: Option<&ObjectFields>, cats: Option<&Catalogs>) -> bool {
    let active_icon_id = cats
        .and_then(|c| c.spells.as_ref())
        .and_then(|s| s.get(spell))
        .map_or(0, |d| d.active_icon_id);
    aura_toggles(active_icon_id, spell, own)
}

/// [`spell_toggles`] against the live session, for the drains below.
fn self_toggles(spell: u32) -> bool {
    CATS.with(|c| {
        let cats = c.borrow();
        spell_toggles(spell, net::ui_self_fields().as_ref(), cats.as_ref())
    })
}

/// `GetActionTexture`'s spell arm (`0x4e6a50` → `0x4e6bbd`): a live toggle shows `ActiveIconID`,
/// otherwise the spell's own icon.
fn spell_action_texture(
    spell: u32,
    own: Option<&ObjectFields>,
    cats: Option<&Catalogs>,
) -> Option<String> {
    let d = cats
        .and_then(|c| c.spells.as_ref())
        .and_then(|s| s.get(spell))?;
    let face = if spell_toggles(spell, own, cats) {
        d.active_icon.clone()
    } else {
        d.icon.clone()
    };
    norm_icon(face)
}

/// The unarmed auto-attack face (`0x84bf58`): what the reference shows in place of
/// Attack's own `Temp` art when nothing else names the weapon.
const SPELL_RESET_ICON: &str = r"Interface\Buttons\Spell-Reset";
/// `UNIT_FLAG_DISARMED`.
const UNIT_FLAG_DISARMED: u32 = 0x0020_0000;
/// The main-hand seat inside `PLAYER_FIELD_INV_SLOT_HEAD`, the space
/// [`net::inventory_rows`] reports: the cloak sits at 14 and the weapon at 15 (`0x4e6870`
/// reads the equipment array at `+0x78`), which is what `net.rs`'s own main-hand lookup
/// already assumes.
const SLOT_MAINHAND: u8 = 15;

/// The melee auto-attack icon (`0x4e6870`), first match wins: `Spell-Reset` while disarmed
/// (`0x4e68df`), the main-hand item's icon, then `Spell-Reset` for an empty hand. This is
/// why the reference never shows Attack's own spell icon.
fn attack_action_texture(
    own: Option<&ObjectFields>,
    cats: Option<&Catalogs>,
    inv: &[net::BnNetInvItem],
) -> Option<String> {
    let main = inv
        .iter()
        .find(|r| r.bag == net::BAG_EQUIPPED && r.slot == SLOT_MAINHAND);
    let class = main
        .and_then(|r| net::ui_item_slot_template(r.entry))
        .map(|t| t.class);
    if own.is_some_and(|f| f.unit_flags() & UNIT_FLAG_DISARMED != 0)
        && class == Some(ITEM_CLASS_WEAPON)
    {
        return Some(SPELL_RESET_ICON.to_string());
    }
    main.and_then(|r| {
        cats.and_then(|c| c.items.as_ref())
            .and_then(|t| t.get(r.info.display_id))
            .and_then(|d| norm_icon(d.icon.clone()))
    })
    .or_else(|| Some(SPELL_RESET_ICON.to_string()))
}

/// `SPELL_ATTR_EX2_NOT_SHAPESHIFT` (Spell.dbc `AttributesEx2` bit 1): stances and forms only,
/// the bar's membership test (`0x4f9e90`).
const ATTR_EX2_NOT_SHAPESHIFT: u32 = 0x2;
/// `SPELL_ATTR_EX2_STANCE_BAR_FORCE` (bit 4): a paladin aura, which has no shapeshift form byte
/// but still takes a stance-bar slot.
const ATTR_EX2_STANCE_BAR_FORCE: u32 = 0x10;

/// `GetNumShapeshiftForms`/`GetShapeshiftFormInfo`'s list (`0x4f9d30`): only the player's own
/// learned stance spells, ordered by `StanceBarOrder`, with the live `UNIT_FIELD_BYTES_1` byte
/// picking the checked ring. The stock `ShapeshiftBar` hides every button past the count, so a
/// level-1 warrior's one known Battle Stance is the whole bar. Membership comes from the spellbook
/// (`SMSG_INITIAL_SPELLS`), never from the level.
fn build_forms(
    spells: &[u32],
    own: Option<&ObjectFields>,
    cats: Option<&Catalogs>,
) -> Vec<ShapeshiftFormView> {
    let Some(catalog) = cats.and_then(|c| c.spells.as_ref()) else {
        return Vec::new();
    };
    let form_byte = own.map(|f| f.unit_shapeshift_form()).unwrap_or(0);
    let mut rows: Vec<(i32, u32, ShapeshiftFormView)> = Vec::new();
    for &id in spells {
        let Some(d) = catalog.get(id) else {
            continue;
        };
        if d.attributes_ex2 & ATTR_EX2_NOT_SHAPESHIFT != 0 {
            continue;
        }
        if d.shapeshift_form.is_none() && d.attributes_ex2 & ATTR_EX2_STANCE_BAR_FORCE == 0 {
            continue;
        }
        let active = match d.shapeshift_form {
            Some(form) if form != 0 => form_byte != 0 && u32::from(form_byte) == form,
            // No form byte: the reference asks whether its `ActiveIconID` aura is live.
            _ => aura_toggles(d.active_icon_id, id, own),
        };
        let texture = norm_icon(if active {
            d.active_icon.clone().or_else(|| d.icon.clone())
        } else {
            d.icon.clone()
        });
        rows.push((
            d.stance_bar_order,
            id,
            ShapeshiftFormView {
                spell_id: id,
                texture,
                name: d.name.clone(),
                active,
                castable: true,
                cooldown: None,
            },
        ));
    }
    rows.sort_by_key(|(order, id, _)| (*order, *id));
    rows.into_iter().map(|(_, _, view)| view).collect()
}

/// The coin row's text (`ui_loot`'s `format_money`): 1.12's `GOLD`, `SILVER` and `COPPER`
/// (`GlobalStrings.lua:2025`, `:3465`, `:865`), read off the player's own pack so a Chinese
/// install reads Chinese, with the enUS word only when the chain lacks the row.
fn money_text(script: &UiScript, copper: u32) -> String {
    let word = |key: &str, fallback: &str| {
        localized_label(script, key).unwrap_or_else(|| fallback.to_string())
    };
    let (g, s, c) = (copper / 10000, (copper % 10000) / 100, copper % 100);
    let mut parts: Vec<String> = Vec::new();
    if g > 0 {
        parts.push(format!("{g} {}", word("GOLD", "Gold")));
    }
    if s > 0 {
        parts.push(format!("{s} {}", word("SILVER", "Silver")));
    }
    if c > 0 || parts.is_empty() {
        parts.push(format!("{c} {}", word("COPPER", "Copper")));
    }
    parts.join(" ")
}

/// The client's quality colour escape for an item link, `0x52ad90` over the table at
/// `0x854124` (>= 7 clamps to white).
fn quality_color(quality: u32) -> &'static str {
    match quality {
        0 => "ff9d9d9d",
        2 => "ff1eff00",
        3 => "ff0070dd",
        4 => "ffa335ee",
        5 => "ffff8000",
        6 => "ffe6cc80",
        _ => "ffffffff",
    }
}

/// One item hyperlink as `0x52adb0` builds it: colour, `|Hitem:…|h[Name]|h`, reset.
pub(crate) fn item_link(item_id: u32, name: &str, quality: u32) -> String {
    format!(
        "|c{}|Hitem:{item_id}:0:0:0|h[{name}]|h|r",
        quality_color(quality)
    )
}

/// Every worn or carried item's repair cost summed (`0x4faf30` per item): the number
/// `GetRepairAllCost` answers, so the merchant's repair button enables and prices itself.
///
/// Deviation: the vendor's reputation discount (`0x612b80`) is not fed here, so the price reads
/// undiscounted. What the purse actually loses is the server's own answer.
fn repair_all_cost(cats: Option<&Catalogs>) -> u32 {
    let Some(tables) = cats.and_then(|c| c.durability.as_ref()) else {
        return 0;
    };
    net::ui_inventory()
        .into_iter()
        .filter(|it| it.guid != 0 && it.max_durability > it.durability)
        .map(|it| {
            tables.repair_cost(
                it.max_durability - it.durability,
                it.info.item_level,
                it.info.quality,
                it.info.class,
                it.info.subclass,
                0.0,
            )
        })
        .sum()
}

/// One template item's `(name, quality, icon)` off its `BnNetItemInfo` row and the display catalog;
/// the name is `None` while the item query is still out.
pub(crate) fn item_look(
    info: &net::BnNetItemInfo,
    cats: Option<&Catalogs>,
) -> (Option<String>, u32, Option<String>) {
    let name = cstr(&info.name);
    (
        (!name.is_empty()).then_some(name),
        info.quality,
        cats.and_then(|c| c.items.as_ref())
            .and_then(|t| t.get(info.display_id))
            .and_then(|d| norm_icon(d.icon.clone())),
    )
}

/// One occupied bag slot's view, off the item object and its template facts. `template` is the
/// [`net::ui_item_slot_template`] answer, `None` while the query is out.
fn container_slot(
    item: &net::BnNetInvItem,
    cats: Option<&Catalogs>,
    has_relic_slot: bool,
    template: Option<net::SlotTemplate>,
) -> ContainerSlot {
    let info = &item.info;
    let name = cstr(&info.name);
    // `UseContainerItem`'s forks (`0x4fa0e0`): an equippable template whose `StartQuest` is 0
    // auto-equips (`0x4fa3bd`), as the app's `ui_items/drain.rs` `use_fork` reads it. A template
    // still in flight is not equippable (`0x5d9ff0`).
    ContainerSlot {
        use_fork: match template {
            Some(t) if t.start_quest == 0 && info.inventory_type != 0 => UseFork::Equip,
            _ => UseFork::Plain,
        },
        item_class: template.map(|t| t.class),
        // The dispatcher's own template reads, so the gates and the action bar see the same
        // facts the reference's cached row carries.
        use_spell: template.map_or(0, |t| t.use_spell),
        bar_placeable: template.is_some_and(|t| t.bar_placeable),
        consumable: template.is_some_and(|t| t.consumable),
        spell_0: template.is_some_and(|t| t.spell_0),
        texture: cats
            .and_then(|c| c.items.as_ref())
            .and_then(|t| t.get(info.display_id))
            .and_then(|d| norm_icon(d.icon.clone())),
        count: item.count,
        // `GetContainerItemInfo` reports quality only when `inventory_type` is nonzero
        // (`0x4f9794`), else -1.
        quality: (info.inventory_type != 0).then_some(info.quality),
        inventory_type: info.inventory_type,
        equip_slots: find_equip_slot(info.inventory_type, has_relic_slot),
        item_id: item.entry,
        link: (!name.is_empty()).then(|| item_link(item.entry, &name, info.quality)),
        guid: item.guid,
        durability: (item.max_durability > 0).then_some((item.durability, item.max_durability)),
        ..Default::default()
    }
}

/// One worn slot's doll view, off the same row and template the bag containers read.
///
/// Deviation: the ffi's template cache carries no item flags, bonding, on-use spell or enchant
/// slots, so those stay at the reference's unresolved values (`None`/0) — what the app shows for a
/// template still in flight. The art, count, quality, name, link, durability and guid are complete.
fn inv_slot_view(
    item: &net::BnNetInvItem,
    cats: Option<&Catalogs>,
    has_relic_slot: bool,
) -> InvSlotView {
    let (name, quality, icon) = item_look(&item.info, cats);
    InvSlotView {
        item_id: item.entry,
        icon,
        count: item.count,
        quality: quality as i32,
        name: name.clone(),
        durability: (item.max_durability > 0).then_some((item.durability, item.max_durability)),
        link: name.map(|n| item_link(item.entry, &n, quality)),
        guid: item.guid,
        equip_slots: find_equip_slot(item.info.inventory_type, has_relic_slot),
        ..Default::default()
    }
}

/// The doll snapshot the stock `GetInventoryItem*` family reads. The live ids 1..=23 are the
/// player-array seats one below their wire index (the app's `ui_items/mod.rs:90` `EQUIPMENT_BAG`
/// arm), and the ffi's rows already carry that wire index, so this is the same addressing a
/// bag→doll drag sends. Slot 0, ammo, is `PLAYER_FIELD_AMMO_ID`'s template-only pseudo-item, which
/// the inventory rows do not carry, so it stays empty.
fn inventory_slots(
    inv: &[net::BnNetInvItem],
    cats: Option<&Catalogs>,
    has_relic_slot: bool,
) -> InventorySlots {
    let mut out: InventorySlots = Default::default();
    for (live, slot) in out.iter_mut().enumerate().skip(1) {
        *slot = inv
            .iter()
            .find(|r| r.bag == net::BAG_EQUIPPED && usize::from(r.slot) == live - 1)
            .map(|r| inv_slot_view(r, cats, has_relic_slot));
    }
    out
}

fn enchant_view(cats: Option<&Catalogs>, slot: u8, id: i32) -> Option<EnchantView> {
    let cat = cats?.enchants.as_ref()?;
    let row = id.unsigned_abs();
    let name = cat.name(row)?.to_string();
    (!cat.tooltip_hides_name(row)).then_some(EnchantView {
        slot,
        name,
        negative: id < 0,
        ..Default::default()
    })
}

fn inspect_slot(fields: &ObjectFields, cats: Option<&Catalogs>, slot0: u8) -> Option<InvSlotView> {
    let entry = fields.player_visible_item_entry(slot0)?;
    net::ask_item_template(entry);
    if net::ui_item_template(entry).is_none() {
        return Some(InvSlotView {
            item_id: entry,
            count: 1,
            ..Default::default()
        });
    }
    let (base, quality, icon) = item_look(&net::ui_item_info(entry), cats);
    let roll = fields.player_visible_item_properties(slot0) as i32;
    let name = base.map(|n| {
        cats.and_then(|c| c.random_properties.as_ref())
            .map_or_else(|| n.clone(), |p| p.suffixed_name(&n, roll))
    });
    let link = name.as_ref().map(|n| {
        format!(
            "|c{}|Hitem:{entry}:0:{roll}:0|h[{n}]|h|r",
            quality_color(quality)
        )
    });
    let mut enchants = Vec::new();
    for j in 0..7u8 {
        if let Some(id) = fields.player_visible_item_enchant(slot0, j) {
            if let Some(view) = enchant_view(cats, j, id as i32) {
                enchants.push(view);
            }
        }
    }
    Some(InvSlotView {
        item_id: entry,
        icon,
        count: 1,
        quality: quality as i32,
        name,
        link,
        enchants,
        ..Default::default()
    })
}

/// The watched seats as the last pass saw them: the backpack (`bag` 0) and the player's own array
/// (`BAG_EQUIPPED`) keyed by that field, a bag container's seats keyed by the bag item's guid — the
/// reference's two array watchers (`0x4f8db0`, `0x5ddcf0`) and its container watcher (`0x4f912c`).
type Seats = HashMap<(u64, u8), u64>;

/// The seat watchers' unlocks between two looks: a seat whose guid changed unlocks the item that
/// left it (`0x5ddd50`, `0x4f8e15`, `0x4f912c`); a seat that vanished releases only when it is the
/// player's own, since a bag's seats go with it unseen. Sorted, so the release order is
/// reproducible.
///
/// Deviation: the app watches the player's array through its descriptors, so it covers the bank
/// (39-68) and keyring (81-112) seats too; this host's rows carry only the backpack, the equipped
/// array and the equipped bags' contents, which is what a bag drag moves.
fn seat_unlocks(
    last: &mut Seats,
    bags: &[(i64, u32, u32, u64)],
    inv: &[net::BnNetInvItem],
) -> Vec<u64> {
    // The equipped bag in live slot `19..=22`, which owns the rows that name it as their `bag`.
    let owner = |bag: u8| {
        bags.iter()
            .find(|&&(id, _, _, guid)| id == i64::from(bag) - 18 && guid != 0)
            .map(|&(_, _, _, guid)| guid)
    };
    let mut now: Seats = HashMap::new();
    for r in inv {
        if r.guid == 0 {
            continue;
        }
        let key = match r.bag {
            0 | net::BAG_EQUIPPED => Some(u64::from(r.bag)),
            19..=22 => owner(r.bag),
            _ => None,
        };
        let Some(key) = key else { continue };
        now.insert((key, r.slot), r.guid);
    }
    let mut out: Vec<u64> = last
        .iter()
        .filter_map(|(&seat, &old)| match now.get(&seat) {
            Some(&new) => (new != old).then_some(old),
            None => matches!(seat.0, 0 | 255).then_some(old),
        })
        .collect();
    out.sort_unstable();
    *last = now;
    out
}

/// `ITEM_CLASS_WEAPON` and the wand subclass (`ui_char.rs:28,30`), the two template rows the stat
/// sheet's off-hand and `HasWandEquipped` gates read.
const ITEM_CLASS_WEAPON: u32 = 2;
const SUBCLASS_WAND: u32 = 19;

/// The doll's stat sheet, off our own descriptor — the app's `ui_char.rs:402` `unit_combat_stats`
/// plus the player-only avoidance rows.
///
/// Deviation: the four weapon-skill pairs (`UnitAttackBothHands`, `UnitDefense`) need
/// `PLAYER_FIELD_SKILL_LINE`, which this host does not stream, so they stay `(0, 0)`.
fn combat_stats(f: &ObjectFields, inv: &[net::BnNetInvItem]) -> UnitCombatStats {
    /// `0` counts as unstreamed, or `damage / speed` divides by zero (`ui_char.rs:398`).
    fn base_swing(ms: Option<u32>) -> u32 {
        ms.filter(|v| *v != 0).unwrap_or(2000)
    }
    let mut stats = [0i32; 5];
    let mut stat_pos = [0i32; 5];
    let mut stat_neg = [0i32; 5];
    for i in 0..5u8 {
        stats[usize::from(i)] = f.unit_stat(i).unwrap_or(0) as i32;
        stat_pos[usize::from(i)] = f.player_posstat(i).unwrap_or(0);
        stat_neg[usize::from(i)] = f.player_negstat(i).unwrap_or(0);
    }
    let mut resistances = [0i32; 7];
    let mut resistance_pos = [0i32; 7];
    let mut resistance_neg = [0i32; 7];
    for i in 0..7u8 {
        resistances[usize::from(i)] = f.unit_resistance(i).unwrap_or(0);
        resistance_pos[usize::from(i)] = f.player_resistance_buff_pos(i).unwrap_or(0);
        resistance_neg[usize::from(i)] = f.player_resistance_buff_neg(i).unwrap_or(0);
    }
    let (ap_pos, ap_neg) = f.unit_attack_power_mods();
    let (rap_pos, rap_neg) = f.unit_ranged_attack_power_mods();
    // The off hand counts only as a weapon (a shield does not swing), the ranged row's wand
    // subclass gates `HasWandEquipped`. Live 17 and 18 are the wire seats 16 and 17.
    let worn = |live: u8| {
        inv.iter()
            .find(|r| r.bag == net::BAG_EQUIPPED && r.slot == live - 1)
    };
    let weapon = |live: u8| {
        worn(live)
            .filter(|r| r.info.class == ITEM_CLASS_WEAPON)
            .is_some()
    };
    UnitCombatStats {
        stats,
        stat_pos,
        stat_neg,
        resistances,
        resistance_pos,
        resistance_neg,
        min_damage: f.unit_min_damage().unwrap_or(0.0),
        max_damage: f.unit_max_damage().unwrap_or(0.0),
        min_offhand_damage: f.unit_min_offhand_damage().unwrap_or(0.0),
        max_offhand_damage: f.unit_max_offhand_damage().unwrap_or(0.0),
        physical_bonus_pos: f.player_mod_damage_done_pos(0).unwrap_or(0),
        physical_bonus_neg: f.player_mod_damage_done_neg(0).unwrap_or(0),
        damage_percent: f.player_mod_damage_done_pct(0).unwrap_or(1.0),
        main_attack_time_ms: base_swing(f.unit_base_attack_time(0)),
        offhand_attack_time_ms: base_swing(f.unit_base_attack_time(1)),
        attack_power: f.unit_attack_power().unwrap_or(0),
        attack_power_pos: i32::from(ap_pos),
        attack_power_neg: i32::from(ap_neg),
        ranged_attack_power: f.unit_ranged_attack_power().unwrap_or(0),
        ranged_attack_power_pos: i32::from(rap_pos),
        ranged_attack_power_neg: i32::from(rap_neg),
        ranged_attack_time_ms: base_swing(f.unit_ranged_attack_time()),
        ranged_min_damage: f.unit_min_ranged_damage().unwrap_or(0.0),
        ranged_max_damage: f.unit_max_ranged_damage().unwrap_or(0.0),
        has_offhand: weapon(17),
        has_wand: worn(18)
            .is_some_and(|r| r.info.class == ITEM_CLASS_WEAPON && r.info.subclass == SUBCLASS_WAND),
        dodge_percent: f.player_dodge_percentage().unwrap_or(0.0),
        parry_percent: f.player_parry_percentage().unwrap_or(0.0),
        block_percent: f.player_block_percentage().unwrap_or(0.0),
        ..Default::default()
    }
}

/// Build one unit's snapshot from a live descriptor.
fn unit_state(
    guid: u64,
    kind: u8,
    fields: &ObjectFields,
    name: Option<String>,
    cats: Option<&Catalogs>,
    player: &ObjectFields,
    self_guid: u64,
) -> UnitState {
    let is_player = kind == 4;
    let power_type = fields.unit_power_type();
    let flags = fields.unit_flags();
    let race = is_player.then(|| fields.unit_race()).flatten();
    let class = is_player.then(|| fields.unit_class()).flatten();
    let charge = if is_player { player } else { fields };
    let template = cats
        .and_then(|c| c.factions.as_ref())
        .and_then(|f| fields.unit_faction_template().and_then(|t| f.template(t)));
    let player_template = cats
        .and_then(|c| c.factions.as_ref())
        .and_then(|f| player.unit_faction_template().and_then(|t| f.template(t)));
    let (reaction, can_attack, can_assist) = if guid == self_guid {
        // A unit's row toward itself is friendly before the comparator (`0x606200`), which
        // `UnitReaction("player", "player")` and the unit popup's own cooperation gates read.
        (5, false, true)
    } else {
        match (template, player_template) {
            // Two rows that ARE the same record are one faction — every same-race player shares
            // the player's row — and the comparator's masks answer friendly. The old pointer
            // guard read that as "no data" and left them at reaction 0, which emptied
            // `UnitCanCooperate`: the unit popup had no rows and `ToggleDropDownMenu` hid it.
            (Some(t), Some(p)) => {
                // The plate colour asks the unit's reaction toward us (`0x7cbaa0`); the attack and
                // assist tests ask ours toward it, which is the direction `0x606980`'s mixed arm
                // (`0x606b7f`, `setl` on `< 4`) and `0x6066f0` (`>= 4`) read.
                let toward = t.reaction_toward(p);
                let toward_us = p.reaction_toward(t);
                let r = match toward {
                    Reaction::Hostile => 2,
                    Reaction::Neutral => 4,
                    Reaction::Friendly => 5,
                };
                (
                    r,
                    toward_us != Reaction::Friendly,
                    toward_us == Reaction::Friendly,
                )
            }
            _ => (0, false, false),
        }
    };
    let race_names = race.and_then(|r| {
        cats.and_then(|c| c.races.as_ref())
            .and_then(|t| t.names(u32::from(r)))
    });
    let class_names = class.and_then(|c| {
        cats.and_then(|x| x.classes.as_ref())
            .and_then(|t| t.name(u32::from(c)).zip(t.file(u32::from(c))))
    });
    let creature = if is_player {
        None
    } else {
        fields
            .object_entry()
            .filter(|&e| e != 0)
            .and_then(net::ui_creature)
    };
    let creature_type = creature.as_ref().map_or(0, |c| c.creature_type);
    let group_mask = template.map_or(0, |t| t.group_mask);
    UnitState {
        exists: true,
        has_object: true,
        is_connected: true,
        guid,
        name,
        health: fields.unit_shown_health().unwrap_or(0),
        max_health: fields.unit_max_health().unwrap_or(0),
        level: fields.unit_level().unwrap_or(0),
        power_type,
        power: fields.unit_shown_power(power_type).unwrap_or(0),
        max_power: fields.unit_shown_max_power(power_type).unwrap_or(0),
        dead: fields.unit_reads_dead(),
        ghost: fields.player_is_ghost(),
        charmed: fields.unit_charmed_by().is_some(),
        tapped: fields.unit_tapped(),
        tapped_by_player: fields.unit_tapped_by_player(),
        group_leader: fields.player_is_group_leader(),
        player_flags: fields.player_flags(),
        reaction,
        can_attack,
        can_assist,
        can_assist_player: can_assist,
        race: race_names.map(|(n, _)| n.to_string()),
        race_file: race_names.map(|(_, f)| f.to_string()),
        class: class_names.map(|(n, _)| n.to_string()),
        class_file: class_names.map(|(_, f)| f.to_string()),
        has_relic_slot: is_player
            && class.is_some_and(|c| {
                cats.and_then(|x| x.classes.as_ref())
                    .is_some_and(|t| t.has_relic_slot(u32::from(c)))
            }),
        damage_bonus_stat: is_player
            .then(|| {
                class.and_then(|c| {
                    cats.and_then(|x| x.classes.as_ref())
                        .and_then(|t| t.damage_bonus_stat(u32::from(c)))
                })
            })
            .flatten(),
        sex: match fields.unit_gender() {
            Some(0) => 2,
            Some(1) => 3,
            _ => 0,
        },
        is_player,
        player_controlled: flags & 0x8 != 0,
        flags,
        dynamic_flags: fields.unit_dynamic_flags(),
        owner: fields
            .unit_summoned_by()
            .or_else(|| fields.unit_charmed_by())
            .or_else(|| fields.unit_created_by())
            .unwrap_or(0),
        subtitle: creature.as_ref().map(|c| c.subname.clone()),
        creature_type_name: cats
            .and_then(|c| c.creature_types.as_ref())
            .and_then(|t| t.name(creature_type))
            .map(str::to_string),
        creature_type,
        rank: creature.as_ref().map_or(0, |c| c.rank),
        civilian: creature.as_ref().is_some_and(|c| c.civilian),
        racial_leader: creature.as_ref().is_some_and(|c| c.racial_leader),
        pvp: flags & 0x1000 != 0,
        skinnable: flags & 0x0400_0000 != 0,
        faction_name: template
            .and_then(|t| {
                cats.and_then(|c| c.factions.as_ref())
                    .and_then(|f| f.faction_name(t.faction))
            })
            .map(str::to_string),
        is_pvp_ffa: fields.player_flags() & 0x80 != 0,
        pvp_rank: fields.player_pvp_rank().unwrap_or(0),
        pvp_medal: fields.player_pvp_medal().unwrap_or(0),
        faction_group: cats
            .and_then(|c| c.factions.as_ref())
            .and_then(|f| f.faction_group_internal_name(group_mask & 6))
            .map(str::to_string),
        faction_group_localized: cats
            .and_then(|c| c.factions.as_ref())
            .and_then(|f| f.faction_group_name(group_mask & 6))
            .map(str::to_string),
        pvp_team: if is_player {
            race.and_then(|r| cats.and_then(|c| c.race_teams.get(&r).copied()))
                .unwrap_or(-1)
        } else {
            -1
        },
        in_combat: flags & 0x0008_0000 != 0,
        quest_log: if is_player {
            charge.player_quest_log_window()
        } else {
            Default::default()
        },
        ..Default::default()
    }
}

fn auras_of(fields: &ObjectFields, cats: Option<&Catalogs>) -> Vec<AuraState> {
    let mut out = Vec::new();
    for slot in 0..48u8 {
        let Some(a) = fields.unit_aura(slot) else {
            continue;
        };
        if a.spell_id == 0 {
            continue;
        }
        let display = cats
            .and_then(|c| c.spells.as_ref())
            .and_then(|s| s.get(a.spell_id));
        out.push(AuraState {
            spell_id: a.spell_id,
            name: display.map(|d| d.name.clone()),
            icon: display.and_then(|d| norm_icon(d.icon.clone())),
            count: a.stacks.max(1),
            debuff_type: display
                .and_then(|d| {
                    cats.and_then(|c| c.spells.as_ref())
                        .and_then(|s| s.dispel_name(d))
                })
                .map(str::to_string),
            duration: 0.0,
            expiration_time: 0.0,
            helpful: a.is_helpful(),
            cancelable: a.is_cancelable(),
            until_cancelled: true,
            channeled: false,
        });
    }
    out
}

fn aura_key(auras: &[AuraState]) -> Vec<(u32, u8, bool)> {
    auras
        .iter()
        .map(|a| (a.spell_id, a.count, a.helpful))
        .collect()
}

fn power_event(power_type: u8) -> &'static str {
    match power_type {
        1 => "UNIT_RAGE",
        2 => "UNIT_FOCUS",
        3 => "UNIT_ENERGY",
        4 => "UNIT_HAPPINESS",
        _ => "UNIT_MANA",
    }
}

fn max_power_event(power_type: u8) -> &'static str {
    match power_type {
        1 => "UNIT_MAXRAGE",
        2 => "UNIT_MAXFOCUS",
        3 => "UNIT_MAXENERGY",
        4 => "UNIT_MAXHAPPINESS",
        _ => "UNIT_MAXMANA",
    }
}

fn ev_str(name: &str) -> ScriptValue {
    ScriptValue::Str(name.to_string())
}

fn fire(script: &mut UiScript, event: &str, args: Vec<ScriptValue>) {
    script.fire_event(event, args);
}

/// `ChatFrame1`'s line count, or -1 when the frame is not up yet.
fn chat_lines(script: &UiScript) -> i64 {
    script
        .eval::<i64>(
            "return (ChatFrame1 and ChatFrame1.GetNumMessages and ChatFrame1:GetNumMessages()) or -1",
        )
        .unwrap_or(-2)
}

/// Print one wire chat line the stock handler dropped, through the same `AddMessage` it calls.
fn add_chat_line(script: &UiScript, kind: &str, text: &str) {
    let lua = script.lua();
    let chunk = "local text, kind = ... \
                 if not ChatFrame1 then return false end \
                 local info = ChatTypeInfo and ChatTypeInfo[kind] \
                 if info then \
                     ChatFrame1:AddMessage(text, info.r, info.g, info.b, info.id) \
                 else \
                     ChatFrame1:AddMessage(text) \
                 end \
                 return true";
    if let Ok(f) = lua.load(chunk).into_function() {
        let _ = f.call::<bool>((text.to_string(), kind.to_string()));
    }
}

/// Temporary chat trace: stderr does not reach the host log, so append to Saved\\bnchat.log.
fn chat_debug(line: &str) {
    use std::io::Write;
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f32())
        .unwrap_or(0.0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r"D:\Unreal Projects\nezha\Saved\bnchat.log")
    {
        let _ = writeln!(f, "{at:.3} {line}");
    }
}

/// The open readable's page chain: the object being read, the pages walked (oldest first) and
/// which page the window was last told, so a turn re-fires `ITEM_TEXT_READY`.
#[derive(Clone)]
struct PageReader {
    guid: u64,
    visited: Vec<u32>,
    begun: bool,
    shown: Option<u32>,
}

thread_local! {
    static PAGE_READER: RefCell<Option<PageReader>> = const { RefCell::new(None) };
}

/// Close the reader in the VM, if one is open. True when a window was told to close.
fn close_page_reader(script: &mut UiScript) -> bool {
    let had = PAGE_READER.with(|r| r.borrow_mut().take().is_some());
    if had {
        script.set_item_text(None);
        fire(script, "ITEM_TEXT_CLOSED", Vec::new());
    }
    had
}

/// Drive the stock `ItemTextFrame` for a readable GameObject (`GAMEOBJECT_TYPE_TEXT`): the
/// right-click opens it locally from the template's `data[0]`, the page body arrives through
/// `CMSG_PAGE_TEXT_QUERY`, and the stock page buttons walk the chain. Returns whether the window
/// changed, so the host repaints.
fn sync_item_text(script: &mut UiScript) -> bool {
    use benilla_ui::script::ItemTextState;

    let mut changed = false;
    // The window's own close button / Escape, as `CloseItemText()` reports it.
    if script.take_item_text_close() {
        changed |= close_page_reader(script);
    }
    // A readable object was clicked (right-click on a plaque).
    if let Some(guid) = net::take_go_read() {
        let same = PAGE_READER.with(|r| r.borrow().as_ref().is_some_and(|p| p.guid == guid));
        changed |= close_page_reader(script);
        if !same {
            PAGE_READER.with(|r| {
                *r.borrow_mut() = Some(PageReader {
                    guid,
                    visited: Vec::new(),
                    begun: false,
                    shown: None,
                });
            });
        }
        changed = true;
    }
    let Some(mut reader) = PAGE_READER.with(|r| r.borrow().clone()) else {
        return changed;
    };
    // Page turns from the stock buttons: forward needs the cached next id, back pops.
    for turn in script.take_item_text_page_turns() {
        if turn > 0 {
            let next = reader
                .visited
                .last()
                .and_then(|&p| net::ui_page_text(p))
                .map(|(_, next)| next)
                .filter(|&next| next != 0);
            if let Some(next) = next {
                reader.visited.push(next);
                net::ask_page_text(next, reader.guid);
                reader.shown = None;
                changed = true;
            }
        } else if reader.visited.len() > 1 {
            reader.visited.pop();
            reader.shown = None;
            changed = true;
        }
    }
    // Persist the turn walk before any early return, so a missing template does not drop it.
    PAGE_READER.with(|r| *r.borrow_mut() = Some(reader.clone()));
    let Some(entry) = net::ui_unit(reader.guid).and_then(|u| u.fields.object_entry()) else {
        // The object left the stream (a session change): the window has nothing left to read.
        changed |= close_page_reader(script);
        return changed;
    };
    let Some(template) = net::ui_go_template(entry) else {
        return changed;
    };
    // Not a readable plaque (or no page at all): nothing to show.
    if template.type_id != net::GO_TYPE_TEXT || template.page_id == 0 {
        changed |= close_page_reader(script);
        return changed;
    }
    if reader.visited.is_empty() {
        reader.visited.push(template.page_id);
    }
    let current = *reader.visited.last().expect("seeded above");
    if !reader.begun {
        script.set_item_text(Some(ItemTextState {
            item: template.name.clone(),
            creator: None,
            text: String::new(),
            page: 1,
            has_next: false,
            material: None,
        }));
        fire(script, "ITEM_TEXT_BEGIN", Vec::new());
        reader.begun = true;
        changed = true;
    }
    match net::ui_page_text(current) {
        Some((text, next)) => {
            if reader.shown != Some(current) {
                let self_guid = net::ui_self_guid();
                let text = crate::npc_text::substitute_subject(&text, self_guid);
                script.set_item_text(Some(ItemTextState {
                    item: template.name.clone(),
                    creator: None,
                    text,
                    page: reader.visited.len() as u32,
                    has_next: next != 0,
                    material: None,
                }));
                fire(script, "ITEM_TEXT_READY", Vec::new());
                reader.shown = Some(current);
                changed = true;
            }
        }
        None => net::ask_page_text(current, reader.guid),
    }
    PAGE_READER.with(|r| *r.borrow_mut() = Some(reader));
    changed
}

/// One label off the player's own language pack: the `GlobalStrings` global FrameXML reads its
/// text through (`TEXT(BACKPACK_TOOLTIP)` for the bag window), `None` when the chain's Lua has no
/// such row. A middle-layer label is English in a Chinese install unless it comes from here.
pub(crate) fn localized_label(script: &UiScript, key: &str) -> Option<String> {
    script
        .lua()
        .globals()
        .get::<String>(key)
        .ok()
        .filter(|text| !text.is_empty())
}

/// `DoEmote`'s target: a named player by the canonical exact/longest-prefix/nearest rank,
/// otherwise the selection; targeting ourselves sends guid 0.
fn emote_target(
    arg: Option<&str>,
    selection: u64,
    self_guid: u64,
    names: HashMap<u64, String>,
    origin: Option<[f32; 3]>,
) -> u64 {
    let selected = match arg.filter(|a| !a.is_empty() && !a.starts_with('%')) {
        Some(query) => {
            let query = query.trim();
            let Some(origin) = origin else {
                return 0;
            };
            let mut best: Option<(bool, usize, f32, u64)> = None;
            for (guid, name) in names {
                if !benilla_protocol::guid::is_player(guid) {
                    continue;
                }
                let Some(pos) = net::ui_unit_pose(guid) else {
                    continue;
                };
                let dist2 = (pos[0] - origin[0]).powi(2)
                    + (pos[1] - origin[1]).powi(2)
                    + (pos[2] - origin[2]).powi(2);
                let prefix = query
                    .bytes()
                    .zip(name.bytes())
                    .take_while(|(q, n)| q.eq_ignore_ascii_case(n))
                    .count();
                let exact = query.eq_ignore_ascii_case(&name);
                if !exact && prefix == 0 {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((was_exact, best_prefix, best_dist, _)) => match exact.cmp(&was_exact) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Less => false,
                        std::cmp::Ordering::Equal => match prefix.cmp(&best_prefix) {
                            std::cmp::Ordering::Greater => true,
                            std::cmp::Ordering::Less => false,
                            std::cmp::Ordering::Equal => dist2 < best_dist,
                        },
                    },
                };
                if better {
                    best = Some((exact, prefix, dist2, guid));
                }
            }
            best.map_or(0, |(_, _, _, guid)| guid)
        }
        None => selection,
    };
    if selected == self_guid {
        0
    } else {
        selected
    }
}

/// The stock error line for a key: `DisplayError` (`0x4945b0`) resolves the id through
/// `GlobalStrings`, which is the player's own localized table, so read the VM's global
/// and fall back to the key only when the chain lacks the row.
pub(crate) fn fire_error(script: &mut UiScript, key: &str) {
    let text = localized_label(script, key).unwrap_or_else(|| key.to_string());
    fire(script, "UI_ERROR_MESSAGE", vec![ScriptValue::Str(text)]);
}

/// The same line for a `_S` row: the `GlobalStrings` template with its single `%s` filled from
/// `name`. The petition family's lines name a player. The surface is the message catalog's own —
/// `ERR_PETITION_SIGNED` and the `_S` rows are chat, the refusals the red line.
pub(crate) fn fire_line(script: &mut UiScript, key: &str, name: Option<&str>) {
    let text = localized_label(script, key).unwrap_or_else(|| key.to_string());
    let text = match name {
        Some(name) => text.replace("%s", name),
        None => text,
    };
    let event = match by_key(key).map_or(MsgKind::Error, |r| r.kind) {
        MsgKind::Chat => "CHAT_MSG_SYSTEM",
        MsgKind::Info => "UI_INFO_MESSAGE",
        MsgKind::Error => "UI_ERROR_MESSAGE",
    };
    fire(script, event, vec![ScriptValue::Str(text)]);
}

/// Diff one token's snapshot and fire the field events its change implies, once each.
fn fire_unit_diff(script: &mut UiScript, token: &str, old: &Watch, new: &Watch) {
    if old.health != new.health {
        fire(script, "UNIT_HEALTH", vec![ev_str(token)]);
    }
    if old.max_health != new.max_health {
        fire(script, "UNIT_MAXHEALTH", vec![ev_str(token)]);
    }
    if old.power_type != new.power_type {
        fire(script, "UNIT_DISPLAYPOWER", vec![ev_str(token)]);
    } else if old.power != new.power {
        fire(script, power_event(new.power_type), vec![ev_str(token)]);
    }
    if old.max_power != new.max_power {
        fire(script, max_power_event(new.power_type), vec![ev_str(token)]);
    }
    if old.level != new.level {
        fire(script, "UNIT_LEVEL", vec![ev_str(token)]);
    }
    if old.flags != new.flags {
        fire(script, "UNIT_FLAGS", vec![ev_str(token)]);
    }
    if old.dynamic_flags != new.dynamic_flags {
        fire(script, "UNIT_DYNAMIC_FLAGS", vec![ev_str(token)]);
    }
    if old.player_flags != new.player_flags {
        fire(script, "PLAYER_FLAGS_CHANGED", vec![ev_str(token)]);
    }
    if old.reaction != new.reaction {
        fire(script, "UNIT_FACTION", vec![ev_str(token)]);
    }
    // A name arrives after the unit: `SMSG_CREATURE_QUERY_RESPONSE` lands the
    // record (name, rank, subtitle) that the target frame reads, and the
    // reference fires both signals when it does (`names.rs`, `on_creature_name`).
    if old.name != new.name {
        fire(script, "UNIT_NAME_UPDATE", vec![ev_str(token)]);
        fire(script, "UNIT_CLASSIFICATION_CHANGED", vec![ev_str(token)]);
    }
}

impl Feed {
    /// Push one token's snapshot, firing the diff's events (unless this is the load's first pass).
    fn push_unit(&mut self, script: &mut UiScript, token: &'static str, state: Option<UnitState>) {
        let watch = state.as_ref().map_or(Watch::default(), Watch::from);
        let slot = self.units.entry(token).or_insert((None, Watch::default()));
        let existed = slot.0.is_some();
        let changed = match (slot.0.as_ref(), state.as_ref()) {
            (None, None) => false,
            (Some(a), Some(b)) => a != b,
            _ => true,
        };
        if changed {
            script.set_unit(token, state.clone());
        }
        // A token's first snapshot is news to the frames as much as a change is: the client
        // fires `UNIT_HEALTH` and its siblings when a unit's fields become known, and the stock
        // frames only learn their bar's max/value from that event (`PlayerFrame.lua:202`). The
        // load's first pass skips *changes* from before the interface existed, not arrivals.
        if state.is_some() && (!self.first || !existed) {
            fire_unit_diff(script, token, &slot.1, &watch);
        }
        slot.0 = state;
        slot.1 = watch;
    }

    /// The action bar's cooldowns, read every frame: the facts the wire parked resolve into
    /// `SpellHistory` records, each occupied slot reads its own and a change re-pushes that slot's
    /// state. The stock `ActionButton_OnEvent` turns `ACTIONBAR_UPDATE_COOLDOWN` into
    /// `GetActionCooldown` and `CooldownFrame_SetTimer` (`ActionButton.lua:321`, `:266`), which is
    /// what arms, sweeps and hides the overlay (`Cooldown.lua`).
    fn push_cooldowns(
        &mut self,
        script: &mut UiScript,
        cats: Option<&Catalogs>,
        own: &ObjectFields,
    ) {
        let now = std::time::Instant::now();
        let row = |spell: u32| {
            cats.and_then(|c| c.spells.as_ref())
                .and_then(|s| s.get(spell))
        };
        crate::cooldowns::drain(
            &mut |spell| row(spell),
            own.unit_ranged_attack_time().unwrap_or(0),
        );
        crate::cooldowns::sweep(now);
        // The clock pair the triples are anchored to: the list sampled at `now` and the VM's
        // `GetTime()` in the same frame, which are the stock display's `start` and `GetTime()`.
        let ui_now = script.now();
        let slots: Vec<(u32, u8, u32)> = self
            .actions
            .iter()
            .map(|&(slot, kind, action)| (u32::from(slot) + 1, kind, action))
            .collect();
        for (id, kind, action) in slots {
            let uses = (kind == 0x80)
                .then(|| net::ui_item_template(action))
                .flatten()
                .and_then(|t| t.use_spell);
            let (spell_id, item_entry, item_category) = match uses {
                Some(u) => (u.spell_id, action, u.category),
                None => (action, 0, 0),
            };
            let display = row(spell_id);
            let triple = crate::cooldowns::read(spell_id, item_entry, item_category, display, now)
                .ui_triple(now, ui_now);
            if self.action_cd.get(&id) == Some(&triple) {
                continue;
            }
            self.action_cd.insert(id, triple);
            // A slot whose bar state was never pushed has no button to sweep.
            if let Some(mut state) = self.action_states.get(&id).copied() {
                state.cooldown = triple;
                script.set_action_state(id, Some(state));
                self.action_states.insert(id, state);
            }
        }
        let generation = crate::cooldowns::generation();
        let epoch = crate::cooldowns::feed_epoch();
        if generation != self.cd_generation || epoch != self.cd_epoch {
            self.cd_generation = generation;
            self.cd_epoch = epoch;
            // The flush edge (`0x4b31b0`): every visible button re-reads its timer, which is how a
            // spell shared by two slots, a category sibling or an expiry reaches the other face.
            fire(script, "ACTIONBAR_UPDATE_COOLDOWN", Vec::new());
            fire(script, "SPELL_UPDATE_COOLDOWN", Vec::new());
        }
    }

    /// One Lua row for a wire trade slot: name, icon, quality and link from the template cache; a
    /// template still in flight leaves them nil, exactly the reference's unresolved row.
    fn trade_slot_row(
        item: &TradeItem,
        ours: bool,
        enchant: Option<String>,
        cats: Option<&Catalogs>,
    ) -> TradeSlotItem {
        net::ask_item_template(item.entry);
        let template = net::ui_item_template(item.entry);
        let (name, quality, inventory_type, texture) = match &template {
            Some(t) => (
                (!t.name.is_empty()).then(|| t.name.clone()),
                Some(t.quality),
                t.inventory_type,
                cats.and_then(|c| c.items.as_ref())
                    .and_then(|d| d.get(t.display_info_id))
                    .and_then(|d| norm_icon(d.icon.clone()))
                    .or_else(|| Some("Interface\\Icons\\INV_Misc_QuestionMark".to_string())),
            ),
            None => (None, None, 0, None),
        };
        let link = match (name.as_deref(), quality) {
            (Some(n), Some(q)) => Some(item_link(item.entry, n, q)),
            _ => None,
        };
        TradeSlotItem {
            item_id: item.entry,
            name,
            texture,
            count: item.count.max(1),
            quality,
            inventory_type,
            lock_id: item.lock_id,
            object_flags: ours.then_some(0),
            wrapped: item.wrapped,
            gift_creator: None,
            enchantment: enchant,
            link,
        }
    }

    /// The trade session as the VM's two offers (`benilla-app/src/ui_trade`'s `snapshot`): our
    /// window carries the spell the partner cast on our slot 7, theirs the one we cast.
    fn trade_state(&self, trade: &net::BnNetTrade, cats: Option<&Catalogs>) -> TradeState {
        let spell_name = |id: u32| -> Option<String> {
            (id != 0)
                .then(|| cats.and_then(|c| c.spells.as_ref()).and_then(|s| s.get(id)))
                .flatten()
                .map(|d| d.name.clone())
        };
        let side = |items: &[Option<TradeItem>; 7], ours: bool, enchant: Option<String>| {
            let mut slots: [Option<TradeSlotItem>; 7] = Default::default();
            for (i, slot) in items.iter().enumerate() {
                slots[i] = slot.map(|item| {
                    let e = (i == 6).then(|| enchant.clone()).flatten();
                    Feed::trade_slot_row(&item, ours, e, cats)
                });
            }
            TradeSideState {
                slots,
                gold: if ours {
                    trade.our_gold
                } else {
                    trade.their_gold
                },
            }
        };
        TradeState {
            player: side(&trade.our_slots, true, spell_name(trade.their_enchant)),
            target: side(&trade.their_slots, false, spell_name(trade.our_enchant)),
        }
    }

    /// Push the trade session into the VM and fire its events on a change. The open edge fires
    /// `TRADE_SHOW`, the close edge `TRADE_REQUEST_CANCEL` (a server cancel), the unlocks and
    /// `TRADE_CLOSED`; the per-slot events ride the offer diff (`feed_trade`).
    fn push_trade(&mut self, script: &mut UiScript, cats: Option<&Catalogs>) {
        let trade = net::ui_trade();

        // The close edge: a closing status or a session teardown left the VM's window up.
        if self.trade_open && !trade.open {
            let canceled = net::take_trade_close().unwrap_or(false);
            // The closing statuses zero both offers before their dispatch (`0x5d4884`).
            script.zero_trade_gold();
            if canceled {
                fire(script, "TRADE_REQUEST_CANCEL", Vec::new());
            }
            script.unlock_trade_items();
            script.close_trade_window();
            fire(script, "TRADE_CLOSED", Vec::new());
            self.trade_open = false;
            self.trade_last = None;
            self.trade_accept = (false, false);
            self.trade_player_gold = 0;
            self.trade_their_gold = 0;
        } else {
            // A close for a trade this VM never opened (a refused initiate) is consumed here.
            let _ = net::take_trade_close();
        }

        // `InvalidateTradeSlot` on our slots (`0x4bfbd0`): the unlock and its own
        // `TRADE_PLAYER_ITEM_CHANGED`, before the push diff.
        for slot in net::take_trade_invalidated() {
            script.invalidate_trade_slot(slot);
        }
        let enchant_changed = net::take_trade_enchant_changed();

        let open = trade.open;
        let opened = open && trade.open_seq != self.trade_open_seq;
        if opened {
            // The open clears both offers and our item table before anything is placed.
            script.open_trade_window();
            self.trade_last = None;
            self.trade_open_seq = trade.open_seq;
        }
        let fresh = open.then(|| self.trade_state(&trade, cats));
        let changed = fresh != self.trade_last;
        let held_player = script.trade_player_slots();
        let source_moved = |i: usize| {
            let new = fresh.as_ref().map(|f| &f.player.slots[i]);
            let old = self.trade_last.as_ref().map(|l| &l.player.slots[i]);
            new != old
        };
        if changed {
            let mut pushed = fresh.clone();
            // Our column as `ClickTradeButton` left it: a slot whose source has not moved keeps the
            // VM's value, so a click the session has not caught up with is not rolled back.
            if let (Some(p), Some(held), Some(_)) =
                (pushed.as_mut(), held_player.as_ref(), &self.trade_last)
            {
                for (i, slot) in p.player.slots.iter_mut().enumerate() {
                    if !source_moved(i) {
                        *slot = held[i].clone();
                    }
                }
            }
            script.set_trade(pushed);
        }
        // The per-slot repaints, arg1 the 1-based slot; an offer change signals nothing else.
        if changed && open && !opened {
            if let (Some(new), Some(old)) = (fresh.as_ref(), self.trade_last.as_ref()) {
                let record =
                    |s: &Option<TradeSlotItem>| s.as_ref().map(|s| (s.item_id, s.count, s.lock_id));
                let held = held_player.as_ref().unwrap_or(&old.player.slots);
                let item = |s: &Option<TradeSlotItem>| s.as_ref().map(|s| (s.item_id, s.count));
                for i in 0..7 {
                    if source_moved(i) && item(&new.player.slots[i]) != item(&held[i]) {
                        fire(
                            script,
                            "TRADE_PLAYER_ITEM_CHANGED",
                            vec![ScriptValue::Int(i as i64 + 1)],
                        );
                    }
                }
                for i in 0..7 {
                    if record(&new.target.slots[i]) != record(&old.target.slots[i]) {
                        fire(
                            script,
                            "TRADE_TARGET_ITEM_CHANGED",
                            vec![ScriptValue::Int(i as i64 + 1)],
                        );
                    }
                }
            }
        }
        // The enchant slot's spell, after the slots: the spell we cast repaints their slot 7, the
        // one they cast repaints ours.
        for partner_window in enchant_changed {
            let event = if partner_window {
                "TRADE_PLAYER_ITEM_CHANGED"
            } else {
                "TRADE_TARGET_ITEM_CHANGED"
            };
            fire(script, event, vec![ScriptValue::Int(7)]);
        }
        // The status arms' lines, whose `%s` waits for the name cache.
        self.trade_lines.extend(net::take_trade_lines());
        let mut waiting = Vec::new();
        for line in std::mem::take(&mut self.trade_lines) {
            let mut text =
                localized_label(script, line.key).unwrap_or_else(|| line.key.to_string());
            if line.who != 0 {
                match net::ui_name(line.who) {
                    Some(name) => text = text.replace("%s", &name),
                    None => {
                        let _ = net::send_cmd(net::Cmd::NameQuery { guid: line.who });
                        waiting.push(line);
                        continue;
                    }
                }
            }
            fire(script, "UI_ERROR_MESSAGE", vec![ScriptValue::Str(text)]);
        }
        self.trade_lines = waiting;
        if opened {
            fire(script, "TRADE_SHOW", Vec::new());
        }
        // `TRADE_ACCEPT_UPDATE(mine, theirs)` on any change while open.
        let accept = (trade.our_accept, trade.their_accept);
        if open && accept != self.trade_accept {
            fire(
                script,
                "TRADE_ACCEPT_UPDATE",
                vec![
                    ScriptValue::Int(i64::from(accept.0)),
                    ScriptValue::Int(i64::from(accept.1)),
                ],
            );
        }
        self.trade_accept = if open { accept } else { (false, false) };
        // Our gold reaches the money input through `PLAYER_TRADE_MONEY`; the partner's through
        // `TRADE_MONEY_CHANGED`.
        if open && trade.our_gold != self.trade_player_gold {
            fire(script, "PLAYER_TRADE_MONEY", Vec::new());
        }
        self.trade_player_gold = if open { trade.our_gold } else { 0 };
        if open && trade.their_gold != self.trade_their_gold {
            fire(script, "TRADE_MONEY_CHANGED", Vec::new());
        }
        self.trade_their_gold = if open { trade.their_gold } else { 0 };

        self.trade_last = fresh;
        self.trade_open = open;
    }

    /// Push the duel's lines and events (`benilla-app/src/ui_duel.rs`): the countdown and outcome
    /// lines go to the chat frame, the challenge popup waits for the challenger's name,
    /// `DUEL_FINISHED` rides the arbiter's clear, and the bounds pair rides its changes.
    fn push_duel(&mut self, script: &mut UiScript) {
        for line in net::take_duel_lines() {
            match line {
                net::DuelLine::Key(key) => {
                    let Some(text) = localized_label(script, key) else {
                        continue;
                    };
                    let event = match by_key(key).map_or(MsgKind::Error, |r| r.kind) {
                        MsgKind::Chat => "CHAT_MSG_SYSTEM",
                        MsgKind::Info => "UI_INFO_MESSAGE",
                        MsgKind::Error => "UI_ERROR_MESSAGE",
                    };
                    fire(script, event, vec![ScriptValue::Str(text)]);
                }
                net::DuelLine::Countdown(seconds) => {
                    if let Some(template) = localized_label(script, "DUEL_COUNTDOWN") {
                        let text = template.replace("%d", &seconds.to_string());
                        fire(script, "CHAT_MSG_SYSTEM", vec![ScriptValue::Str(text)]);
                    }
                }
                net::DuelLine::Winner {
                    fled,
                    winner,
                    loser,
                } => {
                    let key = if fled {
                        "DUEL_WINNER_RETREAT"
                    } else {
                        "DUEL_WINNER_KNOCKOUT"
                    };
                    if let Some(template) = localized_label(script, key) {
                        // The template's `%1$s`/`%2$s` picks the order; always winner then loser.
                        let text = template.replace("%1$s", &winner).replace("%2$s", &loser);
                        fire(script, "CHAT_MSG_SYSTEM", vec![ScriptValue::Str(text)]);
                    }
                }
            }
        }
        // `DUEL_REQUESTED(name)`, held until the name resolves.
        let challenger = net::ui_duel().challenger;
        if challenger != 0 && challenger != net::ui_self_guid() {
            if let Some(name) = net::ui_name(challenger) {
                net::clear_duel_challenger();
                fire(script, "DUEL_REQUESTED", vec![ScriptValue::Str(name)]);
            } else {
                let _ = net::send_cmd(Cmd::NameQuery { guid: challenger });
            }
        }
        while let Some(seconds) = net::take_duel_countdown_tick() {
            if let Some(template) = localized_label(script, "DUEL_COUNTDOWN") {
                let text = template.replace("%d", &seconds.to_string());
                fire(script, "CHAT_MSG_SYSTEM", vec![ScriptValue::Str(text)]);
            }
        }
        let duel = net::ui_duel();
        if self.duel_oob != duel.out_of_bounds {
            self.duel_oob = duel.out_of_bounds;
            let event = if self.duel_oob {
                "DUEL_OUTOFBOUNDS"
            } else {
                "DUEL_INBOUNDS"
            };
            fire(script, event, Vec::new());
        }
        let held = duel.arbiter != 0;
        if self.duel_held && !held {
            fire(script, "DUEL_FINISHED", Vec::new());
        }
        self.duel_held = held;
    }

    /// Fire the mirror-timer edges (`benilla-app/src/ui_mirror.rs`): the stock `MirrorTimer.lua`
    /// integrates `value + scale * elapsed`, so a START restates the bar whole. The VM's name for
    /// type 0 is `EXHAUSTION` (the server calls it FATIGUE); an unknown type has no bar and is
    /// dropped, as the reference drops it (its nil colour would error the stock handler).
    fn push_mirror_timers(&mut self, script: &mut UiScript, cats: Option<&Catalogs>) {
        for edge in net::take_mirror_edges() {
            let raw = match edge {
                net::MirrorEdge::Start(start) => start.kind,
                net::MirrorEdge::Pause { kind, .. } | net::MirrorEdge::Stop { kind } => kind,
            };
            let (name, label) = match raw {
                0 => ("EXHAUSTION", "EXHAUSTION_LABEL"),
                1 => ("BREATH", "BREATH_LABEL"),
                2 => ("FEIGNDEATH", "FEIGNDEATH_LABEL"),
                _ => continue,
            };
            match edge {
                net::MirrorEdge::Start(start) => {
                    // `0x5e7b10`: the owning spell's name first, else the `<NAME>_LABEL` global;
                    // feign death has none, which reads as the empty string.
                    let spell = (start.spell_id != 0)
                        .then(|| {
                            cats.and_then(|c| c.spells.as_ref())
                                .and_then(|s| s.get(start.spell_id))
                        })
                        .flatten()
                        .map(|d| d.name.clone())
                        .filter(|n| !n.is_empty());
                    let caption = spell
                        .or_else(|| localized_label(script, label))
                        .unwrap_or_default();
                    fire(
                        script,
                        "MIRROR_TIMER_START",
                        vec![
                            ScriptValue::Str(name.into()),
                            ScriptValue::Int(i64::from(start.remaining_ms)),
                            ScriptValue::Int(i64::from(start.duration_ms)),
                            ScriptValue::Int(i64::from(start.scale)),
                            ScriptValue::Int(if start.paused { 1 } else { 0 }),
                            ScriptValue::Str(caption),
                        ],
                    );
                }
                net::MirrorEdge::Pause { paused, .. } => fire(
                    script,
                    "MIRROR_TIMER_PAUSE",
                    vec![
                        ScriptValue::Str(name.into()),
                        ScriptValue::Int(if paused { 1 } else { 0 }),
                    ],
                ),
                net::MirrorEdge::Stop { .. } => fire(
                    script,
                    "MIRROR_TIMER_STOP",
                    vec![ScriptValue::Str(name.into())],
                ),
            }
        }
    }

    /// Feed the group loot rolls (`benilla-app/src/ui_loot_roll.rs`): tick the bars, queue the
    /// chat lines, push the open-rolls snapshot, then fire `CANCEL_LOOT_ROLL` for every closed
    /// roll before `START_LOOT_ROLL` for the ones that took a freed frame. Our own votes drain
    /// into `CMSG_LOOT_ROLL`.
    fn push_loot_rolls(&mut self, script: &mut UiScript, cats: Option<&Catalogs>) {
        let delta_ms = ((self.now - self.rolls.last_tick).max(0.0) * 1000.0) as u32;
        self.rolls.last_tick = self.now;

        for packet in net::take_loot_roll_packets() {
            match packet {
                net::LootRollPacket::Start(p) => self.rolls.start(p),
                net::LootRollPacket::Roll(p) => self.rolls.pending.push(PendingRollLine {
                    line: RollLine::Announce(p),
                    tries: 0,
                }),
                net::LootRollPacket::Won(p) => {
                    self.rolls.pending.push(PendingRollLine {
                        line: RollLine::Won(p),
                        tries: 0,
                    });
                    self.rolls.close(p.looted_target, p.item_slot);
                }
                net::LootRollPacket::AllPassed(p) => {
                    self.rolls.pending.push(PendingRollLine {
                        line: RollLine::AllPassed(p),
                        tries: 0,
                    });
                    self.rolls.close(p.looted_target, p.item_slot);
                }
            }
        }
        self.rolls.tick(delta_ms);

        // The chat lines wait on the item template and any player name.
        let self_guid = net::ui_self_guid();
        let mut still = Vec::new();
        for mut line in std::mem::take(&mut self.rolls.pending) {
            match roll_chat_text(&line.line, cats, self_guid) {
                Some(text) => fire(script, "CHAT_MSG_LOOT", vec![ScriptValue::Str(text)]),
                None => {
                    line.tries += 1;
                    if line.tries < 60 {
                        still.push(line);
                    }
                }
            }
        }
        self.rolls.pending = still;

        // A roll reaches the stock four-frame queue once its template is in. An entry the server
        // does not know, or a two-second hold, opens it anyway so it can still be voted on.
        self.rolls.reach_ready(|r| {
            if net::ui_item_template(r.item_id).is_some() || net::ui_item_unknown(r.item_id) {
                return true;
            }
            net::ask_item_template(r.item_id);
            r.held_ms >= 2_000
        });

        let fresh = roll_snapshot(&self.rolls.active, cats);
        if self.rolls.last.as_ref() != Some(&fresh) {
            script.set_loot_rolls(fresh.clone());
            self.rolls.last = Some(fresh);
        }
        // Closes first: the promoted roll's frame needs the freed slot.
        for roll_id in std::mem::take(&mut self.rolls.cancelled) {
            fire(
                script,
                "CANCEL_LOOT_ROLL",
                vec![ScriptValue::Int(i64::from(roll_id))],
            );
        }
        for r in &mut self.rolls.active {
            if r.phase != RollPhase::Starting {
                continue;
            }
            r.phase = RollPhase::Open;
            fire(
                script,
                "START_LOOT_ROLL",
                vec![
                    ScriptValue::Int(i64::from(r.roll_id)),
                    ScriptValue::Int(i64::from(r.countdown_ms)),
                ],
            );
        }
        // The VM signalled each vote's own `CANCEL_LOOT_ROLL` inside the verb.
        for (roll_id, roll_type) in script.take_loot_roll_votes() {
            if let Some((looted_target, item_slot)) = self.rolls.vote(roll_id) {
                let _ = net::send_cmd(Cmd::LootRoll {
                    looted_target,
                    item_slot,
                    roll_type,
                });
            }
        }
    }

    fn push_slow(
        &mut self,
        script: &mut UiScript,
        cats: Option<&Catalogs>,
        player: &Option<ObjectFields>,
    ) {
        let self_guid = net::ui_self_guid();
        let names = net::ui_names();
        let party = net::ui_party();
        let giver = net::ui_giver();
        let selection = net::ui_selection();
        let prev_selection = self.selection;
        self.selection = selection;

        let name_of = |guid: u64| -> Option<String> {
            names.get(&guid).cloned().or_else(|| {
                if guid == self_guid {
                    net::ui_roster_name(guid)
                } else {
                    net::ui_creature_name(guid)
                }
            })
        };
        let lookup = |guid: u64| -> Option<(u8, ObjectFields)> {
            net::ui_unit(guid).map(|u| (u.kind, u.fields))
        };

        let own = player.as_ref();
        let pet = own.and_then(|f| f.unit_charm());
        let mut party_guids = [0u64; 4];
        for (i, m) in party.members.iter().take(4).enumerate() {
            party_guids[i] = m.guid;
        }
        // The `npc` token names the conversation's creature. The trade partner wins while the
        // window is up (`TradeFrame`'s recipient is `UnitName("npc")`, and the reference registers
        // the trade in its conversation cell). The quest panel's own row wins while it is open;
        // after a merchant or bank window opens behind `SMSG_GOSSIP_COMPLETE` the giver cell is
        // empty and the reference's interaction cell (`[0xb4e2d0]`) is what
        // `MerchantFrame.lua:68`'s `SetPortraitTexture(..., "NPC")` still resolves.
        let trade_partner = {
            let trade = net::ui_trade();
            if trade.open {
                trade.partner
            } else {
                0
            }
        };
        let npc_token = if trade_partner != 0 {
            trade_partner
        } else if giver.npc != 0 {
            giver.npc
        } else {
            net::ui_interaction_npc()
        };
        self.guids = UnitGuids {
            player: self_guid,
            pet: pet.unwrap_or(0),
            target: selection,
            mouseover: 0,
            npc: npc_token,
            party: party_guids,
            party_pets: [0; 4],
            raid: Vec::new(),
            raid_pets: Vec::new(),
            held: net::ui_held_targets(),
        };
        script.set_unit_guids(&self.guids);
        script.seat_player_guid(self_guid);

        let make = |guid: u64| -> Option<UnitState> {
            if guid == 0 {
                return None;
            }
            let (kind, fields) = lookup(guid)?;
            Some(unit_state(
                guid,
                kind,
                &fields,
                name_of(guid),
                cats,
                own.unwrap_or(&fields),
                self_guid,
            ))
        };

        // A roster member we hold no object for still exists: the stock party frame draws the
        // name and bars off the roster row (the reference's out-of-range fallback). Without a
        // snapshot the token resolved to a guid but `UnitExists("partyN")` was nil, so a member
        // who left view (or was never streamed) made the frame hide entirely.
        let mut party_fallback: [Option<UnitState>; 4] = Default::default();
        for (i, fallback) in party_fallback.iter_mut().enumerate() {
            let m = &party.members[i];
            if m.guid == 0 || party.in_group == 0 || net::ui_unit(m.guid).is_some() {
                continue;
            }
            let name = cstr(&m.name);
            // The reference's record seats a new member at 1/1 (`0x4e83d0`): a full bar, not an
            // empty one, until the stats answer lands.
            let (health, max_health) = if m.online != 0 && m.max_health == 0 {
                (1, 1)
            } else {
                (m.health, m.max_health)
            };
            let (power, max_power) = if m.online != 0 && m.max_power == 0 {
                (1, 1)
            } else {
                (m.power, m.max_power)
            };
            *fallback = Some(UnitState {
                exists: true,
                has_object: false,
                name: (!name.is_empty()).then_some(name),
                health,
                max_health,
                power,
                max_power,
                power_type: m.power_type as u8,
                level: m.level,
                dead: m.dead != 0,
                is_player: true,
                player_controlled: true,
                ..Default::default()
            });
        }

        // The token aliases the stock frames read.
        let tokens: [(&'static str, u64); 7] = [
            ("player", self_guid),
            ("target", selection),
            (
                "targettarget",
                self.guids.held.get(&selection).copied().unwrap_or(0),
            ),
            ("pet", self.guids.pet),
            ("party1", party_guids[0]),
            ("party2", party_guids[1]),
            ("npc", npc_token),
        ];
        for (token, guid) in tokens {
            let slot = match token {
                "party1" => Some(0),
                "party2" => Some(1),
                _ => None,
            };
            let state = make(guid).or_else(|| slot.and_then(|i| party_fallback[i].clone()));
            self.push_unit(script, token, state);
        }
        for i in 2..4 {
            let (token, guid) = match i {
                2 => ("party3", party_guids[2]),
                _ => ("party4", party_guids[3]),
            };
            let state = make(guid).or_else(|| party_fallback[i].clone());
            self.push_unit(script, token, state);
        }

        // `SMSG_GROUP_INVITE` holds the pending invite in the net thread's party mirror; the stock
        // dialog only opens on the `PARTY_INVITE_REQUEST` edge, and closes on `PARTY_INVITE_CANCEL`
        // (accept, decline or the inviter's cancel all clear the mirror).
        let pending = if party.invite != 0 {
            let inviter = cstr(&party.inviter);
            (!inviter.is_empty()).then_some(inviter)
        } else {
            None
        };
        if pending != self.invite {
            match &pending {
                Some(inviter) => fire(
                    script,
                    "PARTY_INVITE_REQUEST",
                    vec![ScriptValue::Str(inviter.clone())],
                ),
                None => fire(script, "PARTY_INVITE_CANCEL", Vec::new()),
            }
            self.invite = pending;
        }

        // The trade window's offers and edges (`SMSG_TRADE_STATUS`/`_EXTENDED`). The partner's
        // token is `npc` in the reference; here `InitiateTrade` resolves its own token, so only the
        // window state has to reach the VM.
        self.push_trade(script, cats);
        self.push_duel(script);
        self.push_mirror_timers(script, cats);
        self.push_loot_rolls(script, cats);

        // The client signals `PLAYER_TARGET_CHANGED` from `SetSelection` (`0x4b7b02`); here the
        // server's mirrored descriptor is the only news of a selection, and this pass is where it
        // lands. Fired after the token snapshots above so the frame's handler reads the new unit
        // (`TargetFrame.lua:37-56` shows the frame, and only this event ever does).
        if selection != prev_selection {
            fire(script, "PLAYER_TARGET_CHANGED", Vec::new());
            // `0x60c270`: the reference greets on the select. Its click router is the host's, and
            // the mirrored descriptor is the news that reaches this side, so the edge is here.
            if selection != 0 {
                crate::greeting::select(cats, selection);
            }
        }

        // Units the tokens' `target` hops reach: their own snapshots let `targettargettarget`
        // and a tooltip's chain read names, health and auras.
        let mut reachable: HashSet<u64> = HashSet::new();
        let mut cursor = selection;
        for _ in 0..4 {
            let Some(&next) = self.guids.held.get(&cursor) else {
                break;
            };
            if next == 0 || !reachable.insert(next) {
                break;
            }
            cursor = next;
        }
        for guid in reachable.iter().copied() {
            if let Some(state) = make(guid) {
                script.set_unit_by_guid(guid, Some(state));
            }
            if !self.chain_guids.contains(&guid) {
                self.chain_guids.push(guid);
            }
        }
        self.chain_guids.retain(|g| {
            if reachable.contains(g) {
                true
            } else {
                script.set_unit_by_guid(*g, None);
                false
            }
        });

        // Player record, money, XP, rest, combo points.
        if let Some(fields) = own {
            let race = fields.unit_race();
            let class = fields.unit_class();
            let record = PlayerRecord {
                name: name_of(self_guid).unwrap_or_default(),
                race: race
                    .and_then(|r| {
                        cats.and_then(|c| c.races.as_ref())
                            .and_then(|t| t.names(u32::from(r)))
                    })
                    .map(|(n, f)| (n.to_string(), f.to_string())),
                class: class
                    .and_then(|c| {
                        cats.and_then(|x| x.classes.as_ref())
                            .and_then(|t| t.name(u32::from(c)).zip(t.file(u32::from(c))))
                    })
                    .map(|(n, f)| (n.to_string(), f.to_string())),
                sex: match fields.unit_gender() {
                    Some(0) => 2,
                    Some(1) => 3,
                    _ => 0,
                },
            };
            if record.name != self.name.clone().unwrap_or_default() {
                script.set_player_record(record.clone());
                self.name = Some(record.name);
            }
        }
        if let Some(p) = net::ui_player() {
            if p.money != self.money {
                script.set_money(u64::from(p.money));
                self.money = p.money;
                if !self.first {
                    fire(script, "PLAYER_MONEY", Vec::new());
                }
            }
            let xp = (p.xp, p.next_xp);
            if self.xp != Some(xp) {
                script.set_player_xp(p.xp, p.next_xp);
                // The pair's first sight is an arrival, like a unit token's first snapshot:
                // `MainMenuExpBar` paints 0/0 at OnLoad and only `PLAYER_XP_UPDATE` repaints it.
                let arrived = self.xp.is_none();
                self.xp = Some(xp);
                if arrived || !self.first {
                    fire(script, "PLAYER_XP_UPDATE", vec![ev_str("player")]);
                }
            }
            if p.level != self.level {
                if self.level != 0 && !self.first {
                    // All nine arguments, as the reference formats them (`%d` nine times) and stock's
                    // `ChatFrame_OnEvent` reads them (`ChatFrame.lua:1283-1320`). Gains the packet did
                    // not bring are zeros: `if ( argN > 0 )` raises on nil.
                    let (info, talent_points) = net::take_level_up_gains(p.level).unzip();
                    let gain = |f: fn(&benilla_protocol::messages::LevelUpInfo) -> i32| {
                        ScriptValue::Int(i64::from(info.as_ref().map_or(0, f)))
                    };
                    fire(
                        script,
                        "PLAYER_LEVEL_UP",
                        vec![
                            ScriptValue::Int(i64::from(p.level)),
                            gain(|l| l.health),
                            gain(|l| l.powers[0]),
                            ScriptValue::Int(i64::from(talent_points.unwrap_or(0))),
                            gain(|l| l.stats[0]),
                            gain(|l| l.stats[1]),
                            gain(|l| l.stats[2]),
                            gain(|l| l.stats[3]),
                            gain(|l| l.stats[4]),
                        ],
                    );
                }
                self.level = p.level;
            }
            let combo_target = net::ui_selection();
            if (p.combo, combo_target) != self.combo {
                script.set_combo_points(p.combo, combo_target);
                self.combo = (p.combo, combo_target);
                if !self.first {
                    fire(script, "PLAYER_COMBO_POINTS", Vec::new());
                }
            }
        }
        if let Some(fields) = own {
            let rest = (
                fields.player_rest_state().unwrap_or(0),
                fields.player_rest_state_experience().unwrap_or(0),
                fields.player_flags() & 0x20 != 0,
            );
            if rest != self.rest || !self.rest_pushed {
                let was_resting = self.rest.2;
                script.set_rest_state(rest.0, rest.1, rest.2);
                self.rest = rest;
                if !self.first {
                    fire(script, "UPDATE_EXHAUSTION", Vec::new());
                }
                // The stock status icons (zzz, crossed swords) start shown in
                // PlayerFrame.xml; `PlayerFrame_UpdateStatus` is what hides
                // them, and it only runs on these events. The load's own push
                // stands in for the client's login-time one.
                if !self.rest_pushed || was_resting != rest.2 {
                    self.rest_pushed = true;
                    fire(script, "PLAYER_UPDATE_RESTING", Vec::new());
                }
            }
        }

        // Action bar. The inventory snapshot is taken once: the bar's counts and the
        // bag containers below read the same rows.
        let inv = net::ui_inventory();
        let actions = net::ui_actions();
        if actions != self.actions {
            let keep: HashSet<u32> = actions
                .iter()
                .map(|(slot, _, _)| u32::from(*slot) + 1)
                .collect();
            for (slot, _, _) in &self.actions {
                let id = u32::from(*slot) + 1;
                if !keep.contains(&id) {
                    script.set_action(id, None);
                    script.set_action_state(id, None);
                    self.action_slots.remove(&id);
                    self.action_states.remove(&id);
                    self.action_cd.remove(&id);
                    if !self.first {
                        fire(
                            script,
                            "ACTIONBAR_SLOT_CHANGED",
                            vec![ScriptValue::Int(i64::from(id))],
                        );
                    }
                }
            }
            // The first pass's slot events are held until every slot and its state are pushed:
            // the stock `ActionButton_Update` they trigger asks `IsUsableAction`, and a state
            // that landed after its own event would leave that button greyed.
            let mut first_slots: Vec<u32> = Vec::new();
            for &(slot, kind, action) in &actions {
                let id = u32::from(slot) + 1;
                let texture = match kind {
                    0x00 if action == ATTACK_SPELL => attack_action_texture(own, cats, &inv),
                    0x00 => spell_action_texture(action, own, cats),
                    0x80 => {
                        let info = net::ui_item_info(action);
                        cats.and_then(|c| c.items.as_ref())
                            .and_then(|t| t.get(info.display_id))
                            .and_then(|d| norm_icon(d.icon.clone()))
                    }
                    _ => None,
                };
                let count = if kind == 0x80 {
                    inv.iter()
                        .filter(|i| i.entry == action)
                        .map(|i| i.count)
                        .sum()
                } else {
                    0
                };
                // The count gate (`IsConsumableAction`, `0x4e5250`) reads the slot's item
                // template, so it rides the same push as the icon: an item the bar holds as a
                // consumable gets its stack number, a mount or a spell never does.
                let consumable = kind == 0x80
                    && net::ui_item_slot_template(action).is_some_and(|t| t.consumable);
                let fresh = ActionSlot {
                    texture,
                    kind,
                    action,
                    count,
                    consumable,
                    use_spell: None,
                };
                if self.action_slots.get(&id) != Some(&fresh) {
                    script.set_action(id, Some(fresh.clone()));
                    self.action_slots.insert(id, fresh);
                    if self.first {
                        first_slots.push(id);
                    } else {
                        fire(
                            script,
                            "ACTIONBAR_SLOT_CHANGED",
                            vec![ScriptValue::Int(i64::from(id))],
                        );
                    }
                }
                let cast = net::ui_self_cast();
                let attack = action == ATTACK_SPELL;
                // `IsCurrentAction` (`0x4e5467`): an attack slot is current while the
                // attack lock (`+0xc48`) is set.
                let current = (attack && net::ui_attack_target() != 0)
                    || cast.is_some_and(|(s, _, _)| s == action);
                let state = ActionState {
                    usable: true,
                    not_enough_mana: false,
                    in_range: None,
                    has_range: false,
                    current,
                    auto_repeat: false,
                    is_attack: attack,
                    equipped: false,
                    // A slot dragged onto a spell already on cooldown shows it at once: the last
                    // triple read for this slot, which the per-frame pass keeps live.
                    cooldown: self.action_cd.get(&id).copied().flatten(),
                };
                if self.action_states.get(&id) != Some(&state) {
                    script.set_action_state(id, Some(state));
                    self.action_states.insert(id, state);
                    if !self.first {
                        fire(script, "ACTIONBAR_UPDATE_STATE", Vec::new());
                    }
                }
            }
            // The first pass signals its slots even though the interface has just loaded: the
            // stock `ActionButton_OnLoad` ran on a VM with no slots and `ActionButton_Update`
            // hid every button, so only these events bring the buttons back. The reference has
            // the action table before the load and its OnLoad paints; ours cannot, and the
            // app's own feed signals a new VM's slots for the same reason.
            for id in first_slots {
                fire(
                    script,
                    "ACTIONBAR_SLOT_CHANGED",
                    vec![ScriptValue::Int(i64::from(id))],
                );
            }
            self.actions = actions;
        }

        // Live icons (`0x4e6bbd`): a toggle's `ActiveIconID` follows its own aura, so a spell
        // slot's face changes with no action-table edit. Only slots naming a nonzero
        // `ActiveIconID` are asked, and only a changed face reaches the VM and its buttons.
        if own.is_some() {
            let mut fresh: Vec<(u32, Option<String>)> = Vec::new();
            // A weapon swap changes Attack's face with no action-table edit, so its slots are
            // read every frame; the rest only while their `ActiveIconID` aura can move.
            let inv = net::ui_inventory();
            for (&id, slot) in &self.action_slots {
                if slot.kind != 0x00 {
                    continue;
                }
                let texture = if slot.action == ATTACK_SPELL {
                    attack_action_texture(own, cats, &inv)
                } else {
                    let has_active = cats
                        .and_then(|c| c.spells.as_ref())
                        .and_then(|s| s.get(slot.action))
                        .is_some_and(|d| d.active_icon_id != 0);
                    if !has_active {
                        continue;
                    }
                    spell_action_texture(slot.action, own, cats)
                };
                if texture != slot.texture {
                    fresh.push((id, texture));
                }
            }
            for (id, texture) in fresh {
                if let Some(slot) = self.action_slots.get_mut(&id) {
                    slot.texture = texture.clone();
                    script.set_action(id, Some(slot.clone()));
                }
                if !self.first {
                    fire(
                        script,
                        "ACTIONBAR_SLOT_CHANGED",
                        vec![ScriptValue::Int(i64::from(id))],
                    );
                }
            }
        }

        // Spellbook: one tab per skill line, the player's race and class resolving the tab.
        let spells = net::ui_spells();
        if spells != self.spells {
            let book = build_book(&spells, cats, own);
            script.set_spellbook(book);
            self.spells = spells.clone();
            if !self.first {
                fire(script, "SPELLS_CHANGED", Vec::new());
            }
        }

        // Auras: the player's own, and the target's off its descriptor.
        if let Some(fields) = own {
            let auras = auras_of(fields, cats);
            let key = aura_key(&auras);
            if key != self.auras {
                script.set_player_auras(auras);
                self.auras = key;
                if !self.first {
                    fire(script, "UNIT_AURA", vec![ev_str("player")]);
                }
            }
        }

        // Stance bar: the stock `ShapeshiftBar` asks for the form list on load and again on
        // `UPDATE_SHAPESHIFT_FORMS`. The checked ring is part of the rows, so fire on any change
        // (a stance swap only flips `active`; the list's ids stay put).
        let forms = build_forms(&spells, own, cats);
        if forms != self.forms {
            script.set_shapeshift_forms(forms.clone());
            self.forms = forms;
            if !self.first {
                fire(script, "UPDATE_SHAPESHIFT_FORMS", Vec::new());
            }
        }
        if selection != 0 {
            if let Some((kind, fields)) = lookup(selection) {
                if kind == 3 || kind == 4 {
                    let auras = auras_of(&fields, cats);
                    let key = aura_key(&auras);
                    if self.target_auras.0 != selection || self.target_auras.1 != key {
                        script.set_unit_auras(selection, Some(auras));
                        if self.target_auras.0 != 0 && self.target_auras.0 != selection {
                            script.set_unit_auras(self.target_auras.0, None);
                        }
                        self.target_auras = (selection, key);
                        if !self.first {
                            fire(script, "UNIT_AURA", vec![ev_str("target")]);
                        }
                    }
                }
            }
        } else if self.target_auras.0 != 0 {
            script.set_unit_auras(self.target_auras.0, None);
            self.target_auras = (0, Vec::new());
        }

        self.push_loot(script, cats);
        self.push_merchant(script, cats);
        self.push_containers(script, cats, &inv, player);
        self.push_party(script, &party, self_guid, &name_of);
        self.first = false;
    }

    /// The open bank's purchase row, its events, and the bank containers/items. The containers
    /// stream at login even while `BankFrame` is closed, as the reference's item feed does.
    fn push_bank(
        &mut self,
        script: &mut UiScript,
        cats: Option<&Catalogs>,
        player: &Option<ObjectFields>,
    ) {
        use benilla_protocol::messages::bank_slot_result;
        for result in net::take_bank_errors() {
            let key = match result {
                bank_slot_result::FAILED_TOO_MANY => "ERR_BANKSLOT_FAILED_TOO_MANY",
                bank_slot_result::INSUFFICIENT_FUNDS => "ERR_BANKSLOT_INSUFFICIENT_FUNDS",
                bank_slot_result::NOTBANKER => "ERR_BANKSLOT_NOTBANKER",
                _ => continue,
            };
            fire_error(script, key);
        }
        let banker = net::ui_banker();
        let purchased = player
            .as_ref()
            .and_then(|f| f.player_bank_bag_slots_purchased())
            .unwrap_or(0);
        let fresh_bank = banker.map(|_| BankState {
            num_purchased: u32::from(purchased),
            next_cost: cats
                .and_then(|c| c.bank_prices.as_ref())
                .and_then(|p| p.next_slot_price(purchased))
                .unwrap_or(0),
        });
        let switched = self.bank_banker.is_some() && banker.is_some() && self.bank_banker != banker;
        if fresh_bank != self.bank || switched {
            let was_open = self.bank.is_some();
            script.set_bank(fresh_bank.clone());
            if switched {
                fire(script, "BANKFRAME_CLOSED", vec![]);
                fire(script, "BANKFRAME_OPENED", vec![]);
                let _ = script.take_bank_close();
            } else {
                match (was_open, fresh_bank.is_some()) {
                    (false, true) => fire(script, "BANKFRAME_OPENED", vec![]),
                    (true, true) => fire(script, "PLAYERBANKBAGSLOTS_CHANGED", vec![]),
                    (true, false) => fire(script, "BANKFRAME_CLOSED", vec![]),
                    (false, false) => {}
                }
            }
            self.bank = fresh_bank;
            self.bank_banker = banker;
        }

        let inv = net::ui_bank_inventory();
        let bags = net::ui_bank_bags();
        let bank_bag_guids: [u64; 6] = std::array::from_fn(|i| {
            inv.iter()
                .find(|r| r.bag == net::BAG_EQUIPPED && usize::from(r.slot) == 63 + i)
                .map_or(0, |r| r.guid)
        });
        let vault_guids: [u64; 24] = std::array::from_fn(|i| {
            inv.iter()
                .find(|r| {
                    r.bag == benilla_protocol::messages::BAG_PLAYER_INVENTORY
                        && usize::from(r.slot) == 39 + i
                })
                .map_or(0, |r| r.guid)
        });
        let has_relic_slot = player.as_ref().is_some_and(|f| {
            f.unit_class().is_some_and(|c| {
                cats.and_then(|x| x.classes.as_ref())
                    .is_some_and(|t| t.has_relic_slot(u32::from(c)))
            })
        });
        let mut fresh_bags: BankBagSlots = Default::default();
        for (i, bag) in fresh_bags.iter_mut().enumerate() {
            if let Some(row) = inv
                .iter()
                .find(|r| r.bag == net::BAG_EQUIPPED && usize::from(r.slot) == 63 + i)
            {
                net::ask_item_template(row.entry);
                *bag = Some(inv_slot_view(row, cats, has_relic_slot));
            }
        }
        let repainted: Vec<usize> = (0..fresh_bags.len())
            .filter(|&i| {
                bank_bag_guids[i] != self.last_bank_bag_guids[i]
                    || self.last_bank_bags.as_ref().and_then(|b| b[i].as_ref())
                        != fresh_bags[i].as_ref()
            })
            .collect();
        let old_bank_bag_guids = self.last_bank_bag_guids;
        self.last_bank_bag_guids = bank_bag_guids;
        if self.last_bank_bags.as_ref() != Some(&fresh_bags) {
            script.set_bank_bag_slots(fresh_bags.clone());
            if !self.first {
                fire(script, "UNIT_INVENTORY_CHANGED", vec![ev_str("player")]);
            }
            self.last_bank_bags = Some(fresh_bags);
        }
        if !self.first {
            for i in repainted {
                let args = if old_bank_bag_guids[i] != self.last_bank_bag_guids[i] {
                    Vec::new()
                } else {
                    vec![ev_str("player")]
                };
                fire(script, "PLAYERBANKSLOTS_CHANGED", args);
            }
        }

        let mut fresh: HashMap<i64, ContainerState> = HashMap::new();
        for &(id, num_slots, entry, _guid) in &bags {
            let row_bag = if id == -1 {
                benilla_protocol::messages::BAG_PLAYER_INVENTORY
            } else {
                u8::try_from(id + 58).unwrap_or(0)
            };
            let mut slots = HashMap::new();
            for item in &inv {
                if item.bag != row_bag {
                    continue;
                }
                let slot = if id == -1 {
                    let wire = u32::from(item.slot);
                    if !(39..=62).contains(&wire) {
                        continue;
                    }
                    wire - 38
                } else {
                    u32::from(item.slot) + 1
                };
                if slot == 0 || slot > num_slots {
                    continue;
                }
                net::ask_item_template(item.entry);
                let template = net::ui_item_slot_template(item.entry);
                slots.insert(slot, container_slot(item, cats, has_relic_slot, template));
            }
            let name = if id == -1 {
                Some(localized_label(script, "BANK").unwrap_or_else(|| "Bank".to_string()))
            } else if entry != 0 {
                let n = cstr(&net::ui_item_info(entry).name);
                (!n.is_empty()).then_some(n)
            } else {
                None
            };
            fresh.insert(
                id,
                ContainerState {
                    name,
                    num_slots,
                    slots,
                },
            );
        }
        let changed: Vec<i64> = fresh
            .keys()
            .chain(self.containers.keys())
            .copied()
            .filter(|&id| id == -1 || (5..=10).contains(&id))
            .collect::<HashSet<_>>()
            .into_iter()
            .filter(|id| fresh.get(id) != self.containers.get(id))
            .collect();
        let mut closed: Vec<i64> = changed
            .iter()
            .copied()
            .filter(|&id| id >= 5 && !fresh.contains_key(&id))
            .collect();
        // A bag swap closes its window even when both pushed bag views compare equal.
        for (i, &was) in old_bank_bag_guids.iter().enumerate() {
            let id = i as i64 + 5;
            if was != 0 && was != self.last_bank_bag_guids[i] && !closed.contains(&id) {
                closed.push(id);
            }
        }
        for &id in &changed {
            script.set_container(id, fresh.get(&id).cloned());
        }
        for &id in &closed {
            fire(script, "BAG_CLOSED", vec![ScriptValue::Int(id)]);
        }
        let old_vault_guids = self.last_vault_guids;
        let vault_repainted: Vec<bool> = (0..24)
            .filter_map(|i| {
                if vault_guids[i] != old_vault_guids[i] {
                    Some(false)
                } else {
                    let slot = i as u32 + 1;
                    (fresh.get(&-1).and_then(|c| c.slots.get(&slot))
                        != self.containers.get(&-1).and_then(|c| c.slots.get(&slot)))
                    .then_some(true)
                }
            })
            .collect();
        self.last_vault_guids = vault_guids;
        if !self.first {
            for &id in &changed {
                if id >= 5 && fresh.contains_key(&id) {
                    fire(script, "BAG_UPDATE", vec![ScriptValue::Int(id)]);
                }
            }
            for same_item in vault_repainted {
                let args = if same_item {
                    vec![ev_str("player")]
                } else {
                    Vec::new()
                };
                fire(script, "PLAYERBANKSLOTS_CHANGED", args);
            }
        }
        for &id in &closed {
            self.containers.remove(&id);
        }
        self.containers.extend(fresh);
    }

    /// Push the player's bag containers: the backpack (0) and each equipped bag (1..=4), the
    /// snapshots `GetContainerNumSlots`/`GetContainerItemInfo`/`GetBagName` read. A bag with no
    /// item in its slot is absent from the map, as the reference leaves it (`GetContainerNumSlots`
    /// then answers 0), and a bag item leaving a slot closes its window and fires no `BAG_UPDATE`
    /// (`0x4f92cc`).
    fn push_containers(
        &mut self,
        script: &mut UiScript,
        cats: Option<&Catalogs>,
        inv: &[net::BnNetInvItem],
        player: &Option<ObjectFields>,
    ) {
        // The stat sheet rides the same pass, so the doll's rows and its numbers repaint together.
        // Deviation: the reference fires one event per changed field id
        // (`ui_unit/field_events.rs:185-204`); this host fires the sheet's whole set on any change
        // of the snapshot, which repaints the same frames and costs one pass per real change.
        if let Some(f) = player.as_ref() {
            let stats = combat_stats(f, inv);
            if self.last_stats.as_ref() != Some(&stats) {
                self.last_stats = Some(stats.clone());
                script.set_player_combat_stats(Some(stats));
                if !self.first {
                    for event in [
                        "UNIT_STATS",
                        "UNIT_RESISTANCES",
                        "UNIT_DAMAGE",
                        "UNIT_ATTACK_POWER",
                        "UNIT_RANGED_ATTACK_POWER",
                        "UNIT_ATTACK_SPEED",
                        "UNIT_RANGEDDAMAGE",
                        "PLAYER_DAMAGE_DONE_MODS",
                    ] {
                        fire(script, event, vec![ev_str("player")]);
                    }
                }
            }
        }
        let bags = net::ui_bags();
        // The class's relic flag: the RANGED seat is a relic seat for Paladin, Shaman and Druid,
        // which decides which inventory types name it (`ui_items/mod.rs:869`).
        let has_relic_slot = player.as_ref().is_some_and(|f| {
            f.unit_class().is_some_and(|c| {
                cats.and_then(|x| x.classes.as_ref())
                    .is_some_and(|t| t.has_relic_slot(u32::from(c)))
            })
        });
        // The equip command picks its destination slot off the wire thread, where this catalog
        // is not loaded: hand it the one bit of class data the mask reads.
        net::set_relic_slot(has_relic_slot);
        self.push_bank(script, cats, player);
        // The server's half of the item lock, ahead of every feed: the reference compares the
        // incoming guid with the one still in the descriptor (`0x5ddd42`), so a handler reads the
        // slot as it was. The cursor verbs lock what they move and only the server lifts it; with
        // no drain here a swapped item stays locked and can never be picked up again.
        for guid in seat_unlocks(&mut self.last_seats, &bags, inv) {
            script.unlock_item(guid);
        }
        // The doll first: its getters read the snapshot, and the container pass below can return
        // early on an unchanged bag. The app pushes the same pair under one `UNIT_INVENTORY_CHANGED`
        // (`ui_char.rs:910-918`).
        let inv_slots = inventory_slots(inv, cats, has_relic_slot);
        if self.last_inv.as_ref() != Some(&inv_slots) {
            self.last_inv = Some(inv_slots.clone());
            script.set_inventory_slots(inv_slots);
            if !self.first {
                fire(
                    script,
                    "UNIT_INVENTORY_CHANGED",
                    vec![ScriptValue::Str("player".to_string())],
                );
            }
        }
        let mut fresh: HashMap<i64, ContainerState> = HashMap::new();
        let mut guids = [0u64; 4];
        for &(id, num_slots, entry, guid) in &bags {
            if (1..=4).contains(&id) {
                guids[id as usize - 1] = guid;
            }
            let mut slots = HashMap::new();
            for item in inv {
                let row_bag = match item.bag {
                    0 => 0,
                    19..=22 => i64::from(item.bag) - 18,
                    _ => continue,
                };
                if row_bag == id {
                    // A loot landing in an equipped bag rewrites that bag's item object, never
                    // the player's own fields, so the login-time self scan never asks for the
                    // new entry: the slot would answer its count but no icon forever. Ask here,
                    // as the bank path already does; the answer flips the slot's texture and the
                    // diff fires `BAG_UPDATE` into the visible frame.
                    net::ask_item_template(item.entry);
                    let template = net::ui_item_slot_template(item.entry);
                    slots.insert(
                        u32::from(item.slot) + 1,
                        container_slot(item, cats, has_relic_slot, template),
                    );
                }
            }
            let name = if id == 0 {
                // "Backpack" is the enUS pack's own `BACKPACK_TOOLTIP` value, so it is the
                // fallback only when the chain's Lua has no row.
                Some(
                    localized_label(script, "BACKPACK_TOOLTIP")
                        .unwrap_or_else(|| "Backpack".to_string()),
                )
            } else if entry != 0 {
                let n = cstr(&net::ui_item_info(entry).name);
                (!n.is_empty()).then_some(n)
            } else {
                None
            };
            fresh.insert(
                id,
                ContainerState {
                    name,
                    num_slots,
                    slots,
                },
            );
        }
        let emptied: Vec<i64> = (0..4)
            .filter(|&i| self.bag_guids[i] != 0 && guids[i] != self.bag_guids[i])
            .map(|i| i as i64 + 1)
            .collect();
        self.bag_guids = guids;
        for &id in &emptied {
            fire(script, "BAG_CLOSED", vec![ScriptValue::Int(id)]);
        }
        // `push_bank` already installed its containers; carry them through this normal-bag diff.
        for (&id, state) in &self.containers {
            if id == -1 || (5..=10).contains(&id) {
                fresh.insert(id, state.clone());
            }
        }
        let changed: Vec<i64> = fresh
            .keys()
            .chain(self.containers.keys())
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter(|id| fresh.get(id) != self.containers.get(id))
            .collect();
        if changed.is_empty() {
            return;
        }
        for &id in &changed {
            script.set_container(id, fresh.get(&id).cloned());
        }
        self.containers = fresh;
        if !self.first {
            for &id in &changed {
                if !emptied.contains(&id) {
                    fire(script, "BAG_UPDATE", vec![ScriptValue::Int(id)]);
                }
            }
        }
    }

    fn push_loot(&mut self, script: &mut UiScript, cats: Option<&Catalogs>) {
        let wire = net::ui_loot();
        if wire.guid == 0 {
            if self.loot.take().is_some() {
                script.set_loot(None);
                fire(script, "LOOT_CLOSED", Vec::new());
            }
            return;
        }
        // A response for another source replaces the window: its layout is fixed at open, so each
        // window keeps its own guid and row order (`0x5ebc35` tears the old one down first).
        let fresh = self.loot.as_ref().is_none_or(|w| w.guid != wire.guid);
        if fresh {
            let replaced = self.loot.replace(LootWindow {
                guid: wire.guid,
                coin: wire.gold > 0,
                slots: wire
                    .items
                    .iter()
                    .take(wire.count as usize)
                    .map(|i| i.slot)
                    .collect(),
                picks: Vec::new(),
                last: None,
                opened: false,
                released: false,
            });
            if replaced.is_some() {
                script.set_loot(None);
                fire(script, "LOOT_CLOSED", Vec::new());
            }
        }
        let window = self.loot.as_mut().expect("the window was just ensured");
        let items: Vec<&net::BnNetLootItem> = wire.items.iter().take(wire.count as usize).collect();
        let mut rows: Vec<Option<LootRow>> = Vec::with_capacity(window.slots.len() + 1);
        let picks = loot_picks(window, &wire);
        window.picks = picks;
        if window.coin {
            // The coin row's own guard (`0x4c22e0`): taken, it is a gap like any other row.
            let live = wire.gold > 0;
            rows.push(live.then(|| LootRow {
                name: Some(money_text(script, wire.gold)),
                texture: Some(benilla_ui::script::coin_icon(i64::from(wire.gold)).to_string()),
                // `0x4c22e0` returns before the record read (`0x4c22fd`).
                quantity: 0,
                quality: Some(0),
                is_coin: true,
                item_id: 0,
                link: None,
                random_property_id: 0,
            }));
        }
        for &slot in &window.slots {
            let Some(item) = items.iter().find(|i| i.slot == slot) else {
                // Taken: the row keeps its place and answers the cleared sentinel (`0x4c2435`),
                // which the stock `LootFrame_Update` hides in place (`LootFrame.lua:80`).
                rows.push(None);
                continue;
            };
            let info = net::ui_item_info(item.item_id);
            let name: String = cstr(&info.name);
            // The loot packet's display id can be 0 where the server has not
            // resolved it yet; the template carries the same field, so fall
            // back to it once the query lands instead of leaving the row's
            // icon blank for the life of the window.
            let display_id = if item.display_info_id != 0 {
                item.display_info_id
            } else {
                info.display_id
            };
            let texture = cats
                .and_then(|c| c.items.as_ref())
                .and_then(|t| t.get(display_id))
                .and_then(|d| norm_icon(d.icon.clone()));
            rows.push(Some(LootRow {
                name: (!name.is_empty()).then_some(name),
                texture,
                quantity: item.count.max(1),
                quality: Some(info.quality),
                is_coin: false,
                item_id: item.item_id,
                link: None,
                random_property_id: 0,
            }));
        }
        // The copier fires nothing while a query is pending (`0x4c1e9f`); the cache callback
        // `0x4c2ac0` fires `LOOT_OPENED` at the last answer. Deviation: an entry the server
        // answered with no record releases its row, where the reference's callback returns and
        // the window never opens.
        let pending = rows.iter().flatten().any(|r| {
            !r.is_coin && r.item_id != 0 && r.name.is_none() && !net::ui_item_unknown(r.item_id)
        });
        let before = window.last.clone();
        if window.last.as_ref() != Some(&rows) {
            script.set_loot(Some(LootState {
                rows: rows.clone(),
                fishing: false,
                master_candidates: Vec::new(),
                source_unit: net::ui_unit(wire.guid).is_some_and(|u| u.kind == 7),
            }));
            window.last = Some(rows.clone());
        }
        // An emptied window releases itself (`0x4c2a70` → `0x48f200`); vmangos does not, so the
        // server's answer to this release closes the window. Empty at open stays open.
        let emptied = !rows.is_empty()
            && rows.iter().all(Option::is_none)
            && before
                .as_ref()
                .is_some_and(|b| b.iter().any(Option::is_some));
        if emptied && !window.released {
            window.released = true;
            let _ = net::send_cmd(Cmd::LootRelease(window.guid));
        }
        if !window.opened {
            if !pending {
                window.opened = true;
                fire(script, "LOOT_OPENED", Vec::new());
            }
        } else if let Some(was) = &before {
            // One `LOOT_SLOT_CLEARED` per row that went, with its 1-based row: the stock handler
            // hides that button and pages down when the page empties (`LootFrame.lua:22-50`).
            for (i, old) in was.iter().enumerate() {
                if old.is_some() && rows.get(i).is_none_or(Option::is_none) {
                    fire(
                        script,
                        "LOOT_SLOT_CLEARED",
                        vec![ScriptValue::Int(i as i64 + 1)],
                    );
                }
            }
        }
    }

    /// Feed the open vendor into the VM so its stock `MerchantFrame` shows the list — the same
    /// shape [`Feed::push_loot`] runs: the middle layer owns the stock, the frame reads it, and a
    /// row click queues `BuyMerchantItem`, which the drain turns into `CMSG_BUY_ITEM`.
    ///
    /// Rows stay positional: the drain resolves Lua's 1-based row against the wire list, so a row
    /// whose template has not answered still holds its place rather than shifting its neighbours.
    fn push_merchant(&mut self, script: &mut UiScript, cats: Option<&Catalogs>) {
        let vendor = net::ui_vendor();
        // The stock frame reads `GetRepairAllCost` on its own update, so the price rides every
        // pass: a fight wears the gear without the vendor's list changing.
        let can_repair = vendor.guid != 0
            && net::ui_unit(vendor.guid)
                .is_some_and(|u| u.fields.unit_npc_flags() & NPC_FLAG_REPAIR != 0);
        if can_repair {
            script.set_repair_all_cost(repair_all_cost(cats));
        }
        let n = (vendor.count as usize).min(vendor.rows.len());
        let key: Vec<(u32, u32, u32, u32, u32)> = vendor
            .rows
            .iter()
            .take(n)
            // The template's display id is 0 until `SMSG_ITEM_QUERY_SINGLE` answers, so its
            // landing moves the key and the frame re-reads the row it could not name.
            .map(|r| {
                (
                    r.entry,
                    r.price,
                    r.count,
                    r.buy_count,
                    net::ui_item_info(r.entry).display_id,
                )
            })
            .collect();
        let key = (vendor.guid != 0).then(|| (vendor.guid, key));
        if key == self.merchant_key {
            return;
        }
        let was_open = self.merchant_key.is_some();
        let Some((_guid, _)) = key else {
            self.merchant_key = None;
            if was_open {
                script.set_merchant(None);
                fire(script, "MERCHANT_CLOSED", Vec::new());
            }
            return;
        };
        let items: Vec<MerchantItem> = vendor
            .rows
            .iter()
            .take(n)
            .map(|r| {
                let info = net::ui_item_info(r.entry);
                let (name, quality, icon) = item_look(&info, cats);
                // A vendor row whose item template carries no display id still has the one
                // `SMSG_LIST_INVENTORY` sent for it.
                let icon = icon.or_else(|| {
                    cats.and_then(|c| c.items.as_ref())
                        .and_then(|t| t.get(r.display_id))
                        .and_then(|d| norm_icon(d.icon.clone()))
                });
                MerchantItem {
                    name: name.clone(),
                    texture: icon,
                    price: r.price,
                    quantity: r.buy_count.max(1),
                    num_available: if r.count == u32::MAX {
                        -1
                    } else {
                        r.count as i32
                    },
                    item_id: r.entry,
                    stats: None,
                    link: name.as_ref().map(|n| item_link(r.entry, n, quality)),
                    max_stack: (info.stackable > 0).then_some(info.stackable),
                }
            })
            .collect();
        script.ask_item_templates(items.iter().map(|item| item.item_id));
        // Opening before the template answers makes the first hover name-only; the stock
        // merchant reads those same templates synchronously.
        if items.iter().any(|item| {
            net::ui_item_template(item.item_id).is_none() && !net::ui_item_unknown(item.item_id)
        }) {
            return;
        }
        self.merchant_key = key;
        script.set_merchant(Some(MerchantState {
            items,
            buyback: Vec::new(),
            can_repair,
        }));
        fire(
            script,
            if was_open {
                "MERCHANT_UPDATE"
            } else {
                "MERCHANT_SHOW"
            },
            Vec::new(),
        );
    }

    fn push_party(
        &mut self,
        script: &mut UiScript,
        party: &net::BnNetParty,
        self_guid: u64,
        name_of: &dyn Fn(u64) -> Option<String>,
    ) {
        let members: Vec<PartyMemberInfo> = party
            .members
            .iter()
            .take(party.count as usize)
            .map(|m| PartyMemberInfo {
                name: {
                    let n = cstr(&m.name);
                    if n.is_empty() {
                        name_of(m.guid).unwrap_or_default()
                    } else {
                        n
                    }
                },
                guid: m.guid,
            })
            .collect();
        let key: (u32, Vec<(u64, String, u32, u32, u32)>) = (
            party.group_type,
            members
                .iter()
                .zip(party.members.iter())
                .map(|(m, r)| (m.guid, m.name.clone(), r.online, r.dead, r.leader))
                .collect(),
        );
        if self.party_key.as_ref() == Some(&key) {
            return;
        }
        let was_grouped = self.party_key.as_ref().is_some_and(|k| !k.1.is_empty());
        let leader = party
            .members
            .iter()
            .take(party.count as usize)
            .find(|m| m.leader != 0);
        let leader_index = leader
            .and_then(|l| members.iter().position(|m| m.guid == l.guid))
            .map_or(0, |i| i as u32 + 1);
        let state = PartyState {
            members,
            leader_index,
            leader_guid: leader.map_or(0, |l| l.guid),
            own_guid: self_guid,
            raid: Vec::new(),
            loot_method: String::new(),
            master_looter: None,
            loot_threshold: 2,
        };
        script.set_party(state);
        self.party_key = Some(key);
        if !self.first {
            fire(script, "PARTY_MEMBERS_CHANGED", Vec::new());
            if leader_index != 0 || was_grouped {
                fire(script, "PARTY_LEADER_CHANGED", Vec::new());
            }
            if !was_grouped && !party.members.is_empty() {
                fire(script, "PARTY_MEMBERS_CHANGED", Vec::new());
            }
        }
    }

    /// Push the death snapshot and the per-frame scalar edges.
    fn push_frame(
        &mut self,
        script: &mut UiScript,
        cats: Option<&Catalogs>,
        player: &Option<ObjectFields>,
        dt: f32,
    ) {
        let dead = net::ui_player().is_some_and(|p| p.dead != 0);
        let ghost = player.as_ref().is_some_and(|f| f.player_is_ghost());
        if dead && self.died_at.is_none() {
            self.died_at = Some(self.now);
            fire(script, "PLAYER_DEAD", Vec::new());
        } else if !dead {
            if self.dead {
                fire(script, "PLAYER_ALIVE", Vec::new());
            }
            self.died_at = None;
        }
        if ghost != self.ghost {
            if ghost {
                fire(script, "PLAYER_GHOST", Vec::new());
            } else if self.ghost {
                fire(script, "PLAYER_UNGHOST", Vec::new());
            }
            self.ghost = ghost;
        }
        self.dead = dead;

        let corpse_ms = net::ui_corpse_delay_ms();
        if corpse_ms != self.corpse_ms {
            self.corpse_ms = corpse_ms;
            self.corpse_at = (corpse_ms > 0).then(|| self.now + f64::from(corpse_ms) / 1000.0);
            // The delay handler re-signals whatever range the latch holds, so the popup's button
            // refreshes the moment the wait ends (`ui/deathui.md:21-28`).
            self.corpse_range = None;
        }
        // The corpse ask: `0x491f50` runs at world entry and off the ghost-bit watcher
        // (`0x5eeac1`), never as a poll, and the cache dies with the ghost bit (`0x5ee990`).
        if ghost {
            if !self.corpse_asked {
                self.corpse_asked = true;
                let _ = net::send_cmd(Cmd::CorpseQuery);
            }
        } else if self.corpse_asked {
            self.corpse_asked = false;
            net::clear_corpse();
        }
        let range = self.corpse_asked.then(net::ui_corpse).flatten().map(|c| {
            let player = net::ui_player();
            let on_display_map = player
                .as_ref()
                .is_some_and(|p| u32::try_from(c.display_map) == Ok(p.map));
            let near = on_display_map
                && player.is_some_and(|p| {
                    let (dx, dy) = (c.position[0] - p.pos[0], c.position[1] - p.pos[1]);
                    dx * dx + dy * dy <= CORPSE_RANGE_SQ
                });
            match (near, u32::try_from(c.display_map) == Ok(c.corpse_map)) {
                (false, _) => CorpseRange::Out,
                (true, true) => CorpseRange::In,
                (true, false) => CorpseRange::InInstance,
            }
        });
        if range != self.corpse_range {
            let was_latched = self.corpse_range.is_some();
            self.corpse_range = range;
            match range {
                Some(CorpseRange::In) => fire(script, "CORPSE_IN_RANGE", Vec::new()),
                Some(CorpseRange::InInstance) => fire(script, "CORPSE_IN_INSTANCE", Vec::new()),
                // Leaving the radius and leaving the ghost state share the one hide event.
                _ if was_latched => fire(script, "CORPSE_OUT_OF_RANGE", Vec::new()),
                _ => {}
            }
        }
        let resurrect = net::ui_resurrect()
            .map(|r| (r.caster, r.sickness, r.has_timer))
            .unwrap_or((0, false, false));
        let resurrect_edge = resurrect.0 != 0 && resurrect != self.resurrect;
        self.resurrect = resurrect;

        let release_remaining = if dead
            && player
                .as_ref()
                .is_some_and(|f| f.player_release_timer_running())
        {
            self.died_at
                .map(|t| ((t + RELEASE_WINDOW - self.now).max(0.0)) as f32)
        } else {
            None
        };
        let recovery_delay = self
            .corpse_at
            .map_or(0.0, |at| (at - self.now).max(0.0) as f32);
        let self_res_label = player
            .as_ref()
            .and_then(|f| f.player_self_res_spell())
            .filter(|&s| s != 0)
            .and_then(|s| cats.and_then(|c| c.spells.as_ref()).and_then(|t| t.get(s)))
            .map(|d| d.name.clone());
        let spirit_healer = net::ui_spirit_healer();
        let spirit_confirm = net::ui_spirit_confirm();
        let (self_level, xp_cost) = net::ui_player().map_or((0, 0), |p| {
            // The dialog's `CONFIRM_XP_LOSS` argument is 5% of the next level's experience
            // (`0x5df81e`'s `__ftol(PLAYER_NEXT_LEVEL_XP · 0.05)`), 0 with no player.
            (p.level, (f64::from(p.next_xp) * 0.05) as i64)
        });
        // Read before the push: the string lookup borrows the VM `set_death` needs mutably.
        let sickness = spirit_sickness_duration(script, self_level);
        script.set_death(DeathUiState {
            release_remaining,
            recovery_delay,
            resurrect_sickness: resurrect.1,
            resurrect_has_timer: resurrect.2,
            spirit_healer_in_range: spirit_healer != 0,
            sickness_duration: sickness,
            self_res_label,
        });
        if resurrect_edge {
            fire(script, "RESURRECT_REQUEST", vec![ev_str("player")]);
        }
        if spirit_confirm != self.spirit_confirm {
            self.spirit_confirm = spirit_confirm;
            if spirit_healer != 0 {
                // `SMSG_SPIRIT_HEALER_CONFIRM` (0x222) is what opens the healer's dialog
                // (`0x5ed420` into `SpiritHealerDialog` `0x5df730`); only the accept's
                // `AcceptXPLoss()` sends 0x21c.
                fire(script, "CONFIRM_XP_LOSS", vec![ScriptValue::Int(xp_cost)]);
            }
        }

        let cast = net::ui_self_cast();
        let cast_id = cast.map(|(s, _, _)| s);
        if cast_id != self.cast {
            if let Some((id, _, duration)) = cast {
                let name = cats
                    .and_then(|c| c.spells.as_ref())
                    .and_then(|t| t.get(id))
                    .filter(|d| !d.no_casting_bar_text())
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                fire(
                    script,
                    "SPELLCAST_START",
                    vec![
                        ScriptValue::Str(name),
                        ScriptValue::Int((duration * 1000.0) as i64),
                    ],
                );
            } else if self.cast.is_some() {
                fire(script, "SPELLCAST_STOP", Vec::new());
            }
            self.cast = cast_id;
        }
        script.set_casting(cast.is_some());

        let combat = net::ui_self_fields().is_some_and(|f| f.unit_flags() & 0x0008_0000 != 0);
        if combat != self.combat {
            fire(
                script,
                if combat {
                    "PLAYER_REGEN_DISABLED"
                } else {
                    "PLAYER_REGEN_ENABLED"
                },
                Vec::new(),
            );
            self.combat = combat;
        }

        // Auto-attack's own edges (`SMSG_ATTACKSTART`/`ATTACKSTOP`): the stock
        // `PlayerFrame_UpdateStatus` shows the red ring and the swords on
        // `PLAYER_ENTER_COMBAT`, which the combat flag above never fires.
        let engaged = net::ui_self_attacking();
        if engaged != self.engaged {
            self.engaged = engaged;
            fire(
                script,
                if engaged {
                    "PLAYER_ENTER_COMBAT"
                } else {
                    "PLAYER_LEAVE_COMBAT"
                },
                Vec::new(),
            );
        }

        // The melee refusal line, the reference's per-player tick `0x5ec950`:
        // shown only while an attack target stands (`[+0xc48]`), latched, and
        // repeated every four seconds by the latch itself. `DisplayError(0xd8)`/
        // `(0xd7)` land on the stock error frame through `UI_ERROR_MESSAGE`.
        if net::ui_attack_target() != 0 {
            if let Some(code) = net::take_due_swing_refusal() {
                let key = if code == 1 {
                    "ERR_BADATTACKPOS"
                } else {
                    "ERR_BADATTACKFACING"
                };
                fire_error(script, key);
            }
        }

        // The refused click: past the service range, or the spirit healer talking to
        // a corpse. The reference walks up or hides the NPC, so it needs no line.
        if let Some(code) = net::take_due_click_refusal() {
            let key = if code == 1 {
                "ERR_USE_TOO_FAR"
            } else {
                "ERR_PLAYER_DEAD"
            };
            fire_error(script, key);
        }

        let _ = dt;
    }

    fn apply_binding_input(&mut self, world: *mut BnWorld, inputs: Vec<BindingInput>) {
        for input in inputs {
            match input {
                BindingInput::Start(HeldInput::MoveForward) => {
                    self.held.forward = true;
                }
                BindingInput::Stop(HeldInput::MoveForward) => self.held.forward = false,
                BindingInput::Start(HeldInput::MoveBackward) => {
                    self.held.backward = true;
                }
                BindingInput::Stop(HeldInput::MoveBackward) => self.held.backward = false,
                BindingInput::Start(HeldInput::StrafeLeft) => {
                    self.held.strafe_left = true;
                }
                BindingInput::Stop(HeldInput::StrafeLeft) => self.held.strafe_left = false,
                BindingInput::Start(HeldInput::StrafeRight) => {
                    self.held.strafe_right = true;
                }
                BindingInput::Stop(HeldInput::StrafeRight) => self.held.strafe_right = false,
                BindingInput::Start(HeldInput::TurnLeft) => {
                    self.held.turn_left = true;
                }
                BindingInput::Stop(HeldInput::TurnLeft) => self.held.turn_left = false,
                BindingInput::Start(HeldInput::TurnRight) => {
                    self.held.turn_right = true;
                }
                BindingInput::Stop(HeldInput::TurnRight) => self.held.turn_right = false,
                BindingInput::Start(HeldInput::TurnOrAction) => {
                    player::ui_turn_held(true);
                }
                BindingInput::Stop(HeldInput::TurnOrAction) => {
                    player::ui_turn_held(false);
                }
                // `CameraOrSelectOrMove` is the left button's bit (`0x514190`): KVM's move-to
                // point, which the click gestures already cover. Nothing holds it here.
                BindingInput::Start(HeldInput::CameraOrSelectOrMove)
                | BindingInput::Stop(HeldInput::CameraOrSelectOrMove) => {}
                BindingInput::Start(HeldInput::Ascend) => self.held.ascend = true,
                BindingInput::Stop(HeldInput::Ascend) => self.held.ascend = false,
                BindingInput::Fire(FiredInput::Jump) => player::ui_jump(world),
                BindingInput::Fire(FiredInput::ToggleRun) => player::ui_toggle_walk(world),
                BindingInput::Fire(FiredInput::SitOrStand) => player::ui_sit_or_stand(world),
                BindingInput::Fire(FiredInput::CameraZoomIn(n)) => player::ui_zoom(world, n),
                BindingInput::Fire(FiredInput::CameraZoomOut(n)) => player::ui_zoom(world, -n),
                BindingInput::Fire(FiredInput::ToggleAutoRun)
                | BindingInput::Fire(FiredInput::ToggleSheath) => {}
            }
        }
        // The bindings own the mover outright, as the reference's `BindingsState`
        // does: this frame's axes are the held bits, and no raw key state mixes in.
        // The look channel is the right button's (`IsMouselooking`), read after the
        // edges above so a same-frame press and A/D already strafe.
        let (f, s, t) = self.held.axes(player::look_turn());
        player::ui_move(world, f, s, t, true);
        player::ui_vertical(world, f32::from(self.held.ascend));
        // The heartbeat's turn axis reads right-positive, the body's left-positive.
        net::ui_set_move(f, s, -t, true);
    }
}

/// Group the known spells into skill-line tabs and one flat slot list.
fn build_book(
    spells: &[u32],
    cats: Option<&Catalogs>,
    own: Option<&ObjectFields>,
) -> SpellBookState {
    let Some(catalog) = cats.and_then(|c| c.spells.as_ref()) else {
        return SpellBookState::default();
    };
    let race = own.and_then(|f| f.unit_race()).unwrap_or(0);
    let class = own.and_then(|f| f.unit_class()).unwrap_or(0);
    let mut by_line: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for &id in spells {
        if !catalog.get(id).is_some_and(|d| d.in_spellbook()) {
            continue;
        }
        let tab = cats
            .and_then(|c| c.skills.as_ref())
            .map_or(0, |t| t.spell_tab(id, race, class));
        by_line.entry(tab).or_default().push(id);
    }
    let mut lines: Vec<(u32, String, Option<String>, Vec<u32>)> = by_line
        .into_iter()
        .map(|(line, ids)| {
            let (name, texture) = if line == 0 {
                (GENERAL_TAB.to_string(), Some(GENERAL_TAB_ICON.to_string()))
            } else {
                match cats
                    .and_then(|c| c.skills.as_ref())
                    .and_then(|t| t.line(line))
                {
                    Some(info) => (info.name.clone(), info.icon.clone()),
                    None => (GENERAL_TAB.to_string(), None),
                }
            };
            (line, name, texture, ids)
        })
        .collect();
    lines.sort_by(|a, b| (a.0 != 0).cmp(&(b.0 != 0)).then(a.1.cmp(&b.1)));
    let mut tabs = Vec::with_capacity(lines.len());
    let mut slots = Vec::new();
    for (_, name, texture, mut ids) in lines {
        ids.sort_by_key(|&id| {
            let d = catalog.get(id);
            (
                d.map(|d| d.name.clone()).unwrap_or_default(),
                d.and_then(|d| d.rank.clone()).unwrap_or_default(),
            )
        });
        let offset = slots.len() as u32;
        let num_spells = ids.len() as u32;
        for id in ids {
            let d = catalog.get(id);
            slots.push(SpellSlotView {
                spell_id: id,
                name: d.map(|d| d.name.clone()).unwrap_or_default(),
                rank: d.and_then(|d| d.rank.clone()),
                texture: d.and_then(|d| norm_icon(d.icon.clone())),
                passive: d.is_some_and(|d| d.passive),
                current: false,
                cooldown: None,
                autocast: None,
                packed: 0,
                bar_texture: None,
            });
        }
        tabs.push(SpellTabView {
            name,
            texture,
            offset,
            num_spells,
        });
    }
    SpellBookState { tabs, slots }
}

/// Push the live session into the interface. `dt` is seconds since the last tick. Returns
/// whether this tick changed UI state the host must draw now (a frame opened or closed).
pub(crate) fn sync(script: &mut UiScript, dt: f32) -> bool {
    let social_changed = CATS.with(|c| crate::social::sync(script, c.borrow().as_ref()));
    if script.vm_kind() != VmKind::InGame {
        return social_changed;
    }
    if net::ui_self_guid() == 0 {
        return social_changed;
    }
    let Some(own) = net::ui_self_fields() else {
        return social_changed;
    };
    // Before any wire line below composes: `ChatFrame.lua:1442` reads this VM's
    // `GetDefaultLanguage()` to decide whether the `[Common]`/`[Orcish]` header shows.
    crate::chat_vm::feed_default_language(script, &own);
    let mut ui_changed = social_changed;
    // The model files the interface's panes named with no facts yet. The stock UI's only such
    // ask is the bag buttons' `ItemAnimTemplate` card: its pane sizes from the file's box and
    // seeds its Stand arm once the facts land, and the HUD poses the icon from the same file.
    let wanted = script.model_facts_wanted();
    if !wanted.is_empty() {
        if let Some(world) = unsafe { world_ptr().as_ref() } {
            for key in wanted {
                if let Some(facts) = crate::ui_cards::facts_for(world, &key) {
                    script.set_model_facts(&key, facts);
                }
            }
        }
    }
    // The wire chat lines the network thread queued: fired here, where the VM lives, so the stock
    // `ChatFrame_OnEvent` composes and prints them.
    crate::chat_vm::flush_text_emotes();
    for (event, args) in net::take_chat_events() {
        // Temporary: proves the event reached the VM (the frame may still drop it).
        chat_debug(&format!("fire {event} args={}", args.len()));
        let before = chat_lines(script);
        let text = match args.first() {
            Some(ScriptValue::Str(s)) => s.clone(),
            _ => String::new(),
        };
        let kind = event.strip_prefix("CHAT_MSG_").unwrap_or("").to_string();
        script.fire_event(&event, args);
        let after = chat_lines(script);
        // Temporary: the ring's last line tells the host-render diagnosis apart from a VM-side
        // compose. `message_line_rows` is the same call the host paints from.
        let last = script
            .message_line_rows("ChatFrame1")
            .last()
            .map(|r| r.text.clone())
            .unwrap_or_default();
        chat_debug(&format!("after {event}: {before}->{after} last={last:?}"));
        // The stock handler drops a line whose group the frame never registered (or one whose
        // handler raised); print it through the same `AddMessage` the handler would call, so the
        // wire line is never silently lost.
        if after <= before && !text.is_empty() && !kind.is_empty() {
            chat_debug(&format!("fallback add {kind}: {text}"));
            add_chat_line(script, &kind, &text);
        }
    }
    // A refused equip/use the wire carried: the reference's `DisplayError` line (`0x496720`),
    // whose text is the player's own `GlobalStrings` row for the reason.
    for reason in net::take_inv_fails() {
        fire_error(script, crate::equip_error::equip_error_key(reason));
    }
    // The server's refusal of our own cast: the same `DisplayError` lane, its text the app's
    // reason table (`cast_fail_text`) resolved through the player's own `GlobalStrings`.
    for (spell_id, reason, arg) in net::take_cast_fails() {
        let text = CATS.with(|c| {
            let cats = c.borrow();
            let cats = cats.as_ref();
            let display = cats
                .and_then(|k| k.spells.as_ref())
                .and_then(|s| s.get(spell_id));
            let forms = cats.map(|k| &k.forms);
            let lua = script.lua();
            let get = |key: &str| {
                lua.globals()
                    .get::<String>(key)
                    .ok()
                    .filter(|t| !t.is_empty())
            };
            benilla_app::cast_failure_line(display, reason, arg, forms, &get)
                .map(|(_, text)| text)
                // A reason past the table, or a key the chain lacks: the code, named.
                .unwrap_or_else(|| format!("Spell {spell_id} failed ({reason:#04x})"))
        });
        fire(script, "UI_ERROR_MESSAGE", vec![ScriptValue::Str(text)]);
    }
    // Arrival-time impacts: instant spells reach this queue at GO, missiles at their hand-off.
    // The wound reaction remains the same `0x60ea70` clip a landed swing uses.
    for (spell_id, victim) in net::take_spell_hits() {
        let harmful = CATS.with(|c| {
            let cats = c.borrow();
            cats.as_ref()
                .and_then(|k| k.spells.as_ref())
                .and_then(|s| s.get(spell_id))
                .is_some_and(|d| d.is_harmful())
        });
        if let Some((anim, full)) = harmful.then(|| net::ui_spell_wound(victim)).flatten() {
            net::push_event(format!("react|{victim}|{anim}|{}", u8::from(full)));
        }
    }
    // Walking out of the NPC's interaction range (`0xc4c28c`) closes the menu the way the
    // client's own close core does; the owed GOSSIP_CLOSED then fires below on this tick.
    if crate::gossip_vm::close_out_of_range() {
        ui_changed = true;
    }
    // The gossip menu likewise shows itself here: the latch holds it until its greeting lands, so
    // the stock `GossipFrame` opens with its greeting, options and quest rows in one go.
    if crate::gossip_vm::feed(script) {
        ui_changed = true;
    }
    let maps = unsafe { world_ptr().as_ref() }.and_then(|world| world.maps.as_ref());
    if crate::battlefield_vm::feed(script, maps, net::ui_player().map(|player| player.pos)) {
        ui_changed = true;
    }
    // The mailbox: its rows resolve against the catalogs and the caches here, on the tick that has
    // the VM, and the arrival countdown steps with the frame's `dt`.
    if CATS.with(|c| crate::mail::feed(script, c.borrow().as_ref(), dt)) {
        ui_changed = true;
    }
    // The registrar, the charter window and the tabard designer, on the same tick. The close
    // latches drain first: both passes take the session lock, which is not reentrant.
    if crate::guild::feed_close(script) | crate::guild::feed(script) {
        ui_changed = true;
    }
    CATS.with(|c| {
        let cats = c.borrow();
        // The bag buttons' item animation: `ITEM_PUSH` fires once the pushed item's template has
        // landed, as `OnItemPush` defers from its item cache.
        crate::ui_cards::drain_item_pushes(script, cats.as_ref());
        // The item tooltip builds from the VM's own template cache, so the entries the network
        // answered go in here, on the tick the builder can run.
        if let Some(cats) = cats.as_ref() {
            FEED.with(|f| {
                let mut feed = f.borrow_mut();
                feed.item_vm.feed(script, cats, &own);
                // The talent window reads the same catalogs; its pages rebuild when the known
                // spells, points, race or class change.
                feed.talent_vm.feed(script, cats, &own);
                // The spell and talent tooltips answer their asks here, once the catalogs and the
                // item templates they name are in.
                feed.spell_vm.feed(script, cats, &own);
                // The trainer window reads the same catalogs: its rows resolve the wire list, and
                // a tradeskill row's icon waits on the product item's template like a vendor row's.
                crate::trainer_vm::feed(script, cats, &own);
            });
        }
        // The quest log likewise lists what this pushes: our slots whose template has landed.
        crate::quest_log_vm::feed(script, cats.as_ref());
        // The questgiver marker sweep rides the UI tick, where the catalog and our own
        // descriptor meet (`crates/benilla-app/src/quest_markers`).
        crate::quest_markers::sweep(&own, cats.as_ref().and_then(|c| c.factions.as_ref()));
        FEED.with(|f| {
            let mut feed = f.borrow_mut();
            feed.now += f64::from(dt);
            feed.push_cooldowns(script, cats.as_ref(), &own);
            feed.push_frame(script, cats.as_ref(), &Some(own.clone()), dt);
            feed.until_slow -= dt;
            if feed.until_slow <= 0.0 || feed.first {
                feed.until_slow = 0.1;
                feed.push_slow(script, cats.as_ref(), &Some(own));
            }
        });
    });
    if CATS.with(|c| feed_inspect(script, c.borrow().as_ref())) {
        ui_changed = true;
    }
    // The questgiver list has no host panel of its own: the stock `QuestFrame`'s greeting
    // is pushed here, after the feed latched `guids.npc`, so its `UnitName("npc")` reads
    // the giver. Row clicks then land in `giver_intents` against the same `BnNetGiver`.
    if feed_quest_greeting(script) {
        ui_changed = true;
    }
    // A reward panel the host pushed names its choices only once their templates answer: the
    // repaint happens here, on the tick that has the VM.
    if crate::quest_log_vm::refresh_reward(script) {
        ui_changed = true;
    }
    // The world map's per-frame feed: the explored bits, the player's zone and the blips the
    // stock `WorldMapFrame` projects (`crates/benilla-app/src/ui_world_map.rs`, across the
    // boundary).
    crate::world_map::sync(script);
    // The zone texts and the `ZONE_CHANGED` family, the same `AreaTable` read on the same chunk
    // edge: the stock `ZoneText.xml` splash puts the new zone's name on the screen (`area.rs`).
    // The indoor arm reads the room under the body, so it needs the world's placements and chain.
    crate::zone_text::sync(WORLD.with(|w| w.get()), script);
    // The tutorial banks and the `TUTORIAL_TRIGGER` events they owe, on the same tick: the stock
    // `TutorialFrame`'s pulsing `?` and its popup card (`crates/benilla-app/src/tutorial.rs`).
    crate::tutorial::sync(script);
    // The stock reader window (letters, books, readable plaques) on the same tick: the page body
    // arrives from `CMSG_PAGE_TEXT_QUERY` and the stock frame paints it.
    if sync_item_text(script) {
        ui_changed = true;
    }
    // The plates seat on this frame's world and the stock `NAMEPLATES_ON` verbs, so they ride the
    // same tick the feed does (`crates/benilla-app/src/vplates.rs`, across the boundary).
    crate::nameplates::drive(WORLD.with(|w| w.get()), script);
    ui_changed
}

/// The OS window deactivate, the reference's `0x514490` (`and eax,0xfffff00f`, sole caller
/// `0x493058` off the root's WM_ACTIVATE slot): the direction bits are cleared while the mouse
/// pair and autorun survive. The host reports it when its viewport loses focus, so a movement
/// key held across an alt-tab does not keep the body walking or turning.
pub(crate) fn focus_lost() {
    let world = WORLD.with(|w| w.get());
    FEED.with(|f| {
        let mut feed = f.borrow_mut();
        if !feed.held.any() {
            return;
        }
        // The mask keeps the mouse pair and autorun: only the direction bits die.
        feed.held.forward = false;
        feed.held.backward = false;
        feed.held.strafe_left = false;
        feed.held.strafe_right = false;
        feed.held.turn_left = false;
        feed.held.turn_right = false;
        // Both channels a held axis feeds: the body's local input and the
        // movement the net layer reports to the server.
        player::ui_move(world, 0.0, 0.0, 0.0, true);
        net::ui_set_move(0.0, 0.0, 0.0, true);
    });
}

/// Drain the interface's verbs into net commands and the middle layer's movement.
/// What the Lua verbs said next, before any of it reaches the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// Send `CMSG_LOGOUT_REQUEST` (or the forced flavour), with the latches as updated.
    Send,
    /// `0x5ab000`'s silent bail: a request is out and unanswered, so nothing happens at all.
    AlreadyPending,
    /// A quit with no world session: the process ends, as the glue screen's `Quit()` does.
    QuitNow,
    /// A logout with no world session, which the reference drops.
    Drop,
}

/// `ui_logout::drain_logout`'s decision, over the reference's two latches: the pending byte
/// (`[session+0x1b1d]`) and the quit byte (`0x5ab053`), both mirrored here because the worker
/// thread answers them. `asked_quit` is the verb's own flavour — a quit is the same packet — and
/// `force` is `ForceLogout` (`0x5aaff0`), which skips the bail and does not set the latch.
fn logout_gate(
    force: bool,
    asked_quit: bool,
    pending: &mut bool,
    quitting: &mut bool,
    in_world: bool,
    link_up: bool,
) -> Gate {
    if force {
        // The ask `0x5aaff0` makes touches neither latch, and the reference has no world
        // session to force without.
        return if in_world && link_up {
            Gate::Send
        } else {
            Gate::Drop
        };
    }
    if *pending {
        return Gate::AlreadyPending;
    }
    // `0x5ab053`: the byte is stored before the ask, and it is the wire's one gap — a quit is
    // also `CMSG_LOGOUT_REQUEST`.
    *quitting = asked_quit;
    if !in_world || !link_up {
        // No world session and no link are the same shape: a quit exits as the glue screen's
        // `Quit()` does, a logout is dropped.
        if *quitting {
            *quitting = false;
            return Gate::QuitNow;
        }
        return Gate::Drop;
    }
    // `0x5ab05b` sets the pending byte inside the request call.
    *pending = true;
    Gate::Send
}

pub(crate) fn intents(script: &mut UiScript) {
    if script.vm_kind() != VmKind::InGame {
        return;
    }
    // The look channel the VM's `MouselookStart`/`Stop` calls just moved, read back
    // into `IsMouselooking` before the frame's world input engages.
    player::drive_mouselook(script);
    let world = WORLD.with(|w| w.get());

    let inputs = script.take_binding_input();
    FEED.with(|f| f.borrow_mut().apply_binding_input(world, inputs));

    let selection = net::ui_selection();

    let actions = net::ui_actions();
    for use_ in script.take_action_uses() {
        let Some(&(_, kind, action)) = actions
            .iter()
            .find(|(slot, _, _)| u32::from(*slot) + 1 == use_.action)
        else {
            continue;
        };
        match kind {
            0x00 if action == ATTACK_SPELL => {
                // `UseAction`'s Attack is TryCast's, so its gate came first and
                // passes to the validator's pick (`0x6e4c90` → `0x6131a0`).
                if use_.may_cast {
                    attack_press(script, true);
                }
            }
            0x00 => {
                // A live `ActiveIconID` spell re-pressed cancels its aura (`0x4e55f0`, cancel
                // `0x4e60c1`): the mount button's second press is the dismount.
                if self_toggles(action) {
                    let _ = net::send_cmd(Cmd::CancelAura(action));
                    continue;
                }
                let _ = net::send_cmd(Cmd::Cast {
                    spell: action,
                    target: if use_.on_self { 0 } else { selection },
                });
            }
            0x80 => {
                let Some(item) = net::ui_inventory().into_iter().find(|i| i.entry == action) else {
                    continue;
                };
                // `0x4e607b` → `0x5d8d32`: a copy locked when the press was made is refused
                // silently.
                if use_.item_was_locked(item.guid) {
                    continue;
                }
                let Some(template) = net::ui_item_template(item.entry) else {
                    continue;
                };
                // The same charter rung the bag click takes (`0x5d8f95`): a charter on the bar opens
                // the signature panel, it casts nothing.
                if crate::guild::is_charter(&template) {
                    crate::guild::use_charter(item.guid);
                    continue;
                }
                // The toggle-cancel arm (`0x5d9234`-`0x5d9246`): the item's ON_USE spell is live
                // as a cancelable active-icon aura, so the press sends `CMSG_CANCEL_AURA` and
                // casts nothing — a mount item clicked while mounted dismounts.
                if let Some(spell) = template
                    .use_spell
                    .as_ref()
                    .filter(|s| self_toggles(s.spell_id))
                {
                    let _ = net::send_cmd(Cmd::CancelAura(spell.spell_id));
                    continue;
                }
                // The bar's item runs `CGItem::Use`'s whole fork (`0x4e607b` → `0x5d8d00`), not a
                // bare `CMSG_USE_ITEM`: the third byte is the template's ON_USE block ordinal and
                // an item with no ON_USE block sends nothing (TryCast's null-record bail), where
                // a zero third byte would have the server refuse it as ITEM_NOT_FOUND.
                let Some(spell) = template.use_spell_index() else {
                    continue;
                };
                let (bag, slot) = wire_pos(item.bag, item.slot);
                let _ = net::send_cmd(Cmd::UseItem {
                    bag,
                    slot,
                    spell,
                    target: 0,
                });
                if let Some(uses) = template.use_spell {
                    crate::cooldowns::note(crate::cooldowns::Fact::Gcd {
                        spell: uses.spell_id,
                    });
                }
            }
            _ => {}
        }
    }

    for (action, packed) in script.take_action_sets() {
        if action == 0 {
            continue;
        }
        let _ = net::send_cmd(Cmd::SetAction {
            slot: (action - 1) as u8,
            packed,
        });
    }

    for (spell, on_self) in script.take_spell_casts() {
        // `CastSpell`'s dispatcher (`0x4b3300`) runs the same active-action toggle (cancel
        // `0x4b3466`), so a spellbook click while the aura is live dismounts too.
        if self_toggles(spell) {
            let _ = net::send_cmd(Cmd::CancelAura(spell));
            continue;
        }
        let _ = net::send_cmd(Cmd::Cast {
            spell,
            target: if on_self { 0 } else { selection },
        });
    }
    // `CastShapeshiftForm` (`0x4f9b10`): a stance-bar click casts the form spell, except the
    // already-active one, which the reference makes a silent no-op for the warrior stances
    // (`SpellShapeshiftForm` flags1 0x2). The stock bar queues these separately from spell casts.
    for spell in script.take_shapeshift_casts() {
        let active = FEED.with(|f| {
            f.borrow()
                .forms
                .iter()
                .any(|v| v.spell_id == spell && v.active)
        });
        if active {
            net::note(format!("stance: cast {spell} skipped, already active"));
            continue;
        }
        let sent = net::send_cmd(Cmd::Cast { spell, target: 0 });
        net::note(format!("stance: cast {spell} sent={sent}"));
    }
    if script.take_spell_stop() {
        if let Some((spell, _, _)) = net::ui_self_cast() {
            let _ = net::send_cmd(Cmd::CancelCast(spell));
        }
    }
    for spell in script.take_cancel_aura_requests() {
        let _ = net::send_cmd(Cmd::CancelAura(spell));
    }
    // `LearnTalent(tab, index)` clicks: the talent row's learn is a `CMSG_LEARN_TALENT`.
    crate::talent_vm::drain(script);

    // The trainer window's verbs: Learn sends `CMSG_TRAINER_BUY_SPELL`, `OpenTrainer` on a player
    // closes and re-asks, and `CloseTrainer` sends nothing.
    crate::trainer_vm::drain_buys(script);
    crate::trainer_vm::drain_open_own(script);
    crate::trainer_vm::drain_close(script);

    // The vendor window. `BuyMerchantItem(index)` names the 1-based row of the stock this feed
    // pushed from [`net::ui_vendor`], so the wire wants the entry that row carries and the guid of
    // the vendor still open.
    let vendor = net::ui_vendor();
    for (index, quantity) in script.take_merchant_buys() {
        if vendor.guid == 0 {
            continue;
        }
        let Some(row) = vendor
            .rows
            .iter()
            .take(vendor.count.min(128) as usize)
            // Lua's row is its place in `SMSG_LIST_INVENTORY`'s order, so the row is taken by
            // position; the wire buy then names that row's entry, never a slot.
            .skip((index as usize).saturating_sub(1))
            .next()
            .filter(|r| index > 0 && r.entry != 0)
        else {
            net::note(format!("vendor: no row {index} to buy"));
            continue;
        };
        // The stack count is a u8 on the wire.
        let count = quantity.clamp(1, u32::from(u8::MAX)) as u8;
        let _ = net::send_cmd(Cmd::VendorBuy {
            vendor: vendor.guid,
            entry: row.entry,
            count,
        });
    }

    // `PickupMerchantItem`'s sell arm (`0x4fb760`): our item dropped on the vendor window sells the
    // whole stack, by item guid, so a drop on a seat that has since emptied sells nothing.
    for (bag, slot) in script.take_merchant_cursor_sells() {
        if vendor.guid == 0 {
            continue;
        }
        let Some(row) = lua_wire_pos(bag, slot).and_then(inv_row_at) else {
            net::note(format!(
                "vendor: cursor sell on an empty slot ({bag}, {slot})"
            ));
            continue;
        };
        net::note(format!(
            "vendor: sell lua ({bag}, {slot}) item {:x}",
            row.guid
        ));
        let _ = net::send_cmd(Cmd::VendorSell {
            vendor: vendor.guid,
            item_guid: row.guid,
            count: 0,
        });
    }
    // A held vendor row dropped into a seat is `CMSG_BUY_ITEM_IN_SLOT` (`0x4c78fd`), count 1 as on
    // all three of the reference's drop sites. The wire names the container: the player for a seat
    // of their own array, the bag item for a real bag.
    for (bag, slot, entry) in script.take_merchant_slot_buys() {
        if vendor.guid == 0 {
            continue;
        }
        let Some((bag_index, bag_slot)) = lua_wire_pos(bag, slot) else {
            net::note(format!(
                "vendor: slot buy into an unaddressable seat ({bag}, {slot})"
            ));
            continue;
        };
        let bag_guid = if bag_index == BAG_PLAYER_INVENTORY {
            net::ui_self_guid()
        } else {
            net::ui_bags()
                .into_iter()
                .find(|&(id, _, _, _)| id == i64::from(bag_index) - 18)
                .map(|(_, _, _, guid)| guid)
                .unwrap_or(0)
        };
        if bag_guid == 0 {
            net::note(format!(
                "vendor: slot buy entry {entry} has no container for bag {bag}"
            ));
            continue;
        }
        net::note(format!(
            "vendor: buy entry {entry} into lua ({bag}, {slot})"
        ));
        let _ = net::send_cmd(Cmd::VendorBuyInSlot {
            vendor: vendor.guid,
            entry,
            bag_guid,
            bag_slot,
            count: 1,
        });
    }

    // `PurchaseSlot` sends the server's implicit next-slot buy; closing is local only.
    if script.take_bank_purchase() {
        if let Some(banker) = net::ui_banker() {
            let _ = net::send_cmd(Cmd::BuyBankSlot(banker));
        }
    }
    if script.take_bank_close() {
        net::close_bank();
        script.set_bank(None);
        FEED.with(|f| {
            let mut feed = f.borrow_mut();
            feed.bank = None;
            feed.bank_banker = None;
        });
        fire(script, "BANKFRAME_CLOSED", vec![]);
    }

    // `CloseMerchant()` (`0x4fadf0`) sends no packet — but the open vendor is what makes a bag
    // right-click a *sale*, so the close has to clear the middle layer's stock window as well as
    // the VM's, or the window would be re-pushed from it on the next pass.
    if script.take_merchant_close() {
        net::ui_vendor_closed();
        script.set_merchant(None);
        fire(script, "MERCHANT_CLOSED", vec![]);
    }

    // `RepairAllItems` (`0x4fbff0`) only arms behind the vendor's repair bit, so the drain needs no
    // second test; a zero item guid is `CMSG_REPAIR_ITEM`'s repair-everything form, whose price and
    // purse the server owns.
    if script.take_repair_all() {
        let vendor = net::ui_vendor().guid;
        if vendor != 0 {
            let _ = net::send_cmd(Cmd::VendorRepair {
                vendor,
                item_guid: 0,
            });
        }
    }

    // Selections: tokens, by name, nearest, and the clear.
    let guids = FEED.with(|f| f.borrow().guids.clone());
    for request in script.take_selection_requests() {
        match request {
            SelectionRequest::Unit(token) => {
                if let Some(guid) = resolve_token(&token, &guids) {
                    net::select(guid);
                }
            }
            SelectionRequest::Assist(token) => {
                if let Some(guid) = resolve_token(&token, &guids) {
                    let target = guids.held.get(&guid).copied().unwrap_or(0);
                    net::select(target);
                }
            }
            SelectionRequest::AssistByName(name) => {
                if let Some(member) = net::ui_party()
                    .members
                    .iter()
                    .take(4)
                    .find(|m| cstr(&m.name).eq_ignore_ascii_case(&name))
                {
                    let target = guids.held.get(&member.guid).copied().unwrap_or(0);
                    net::select(target);
                }
            }
            SelectionRequest::LastEnemy => {}
        }
    }
    for (name, _reverse) in script.take_target_by_name_requests() {
        let names = net::ui_names();
        let player_pos = net::ui_player().map(|p| p.pos);
        let mut best: Option<(f32, u64)> = None;
        for (guid, n) in names.iter() {
            if !n.eq_ignore_ascii_case(&name) {
                continue;
            }
            let Some(unit) = net::ui_unit(*guid) else {
                continue;
            };
            let d = match player_pos {
                Some(p) => {
                    let dx = unit.pos[0] - p[0];
                    let dy = unit.pos[1] - p[1];
                    let dz = unit.pos[2] - p[2];
                    dx * dx + dy * dy + dz * dz
                }
                None => 0.0,
            };
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, *guid));
            }
        }
        if let Some((_, guid)) = best {
            net::select(guid);
        }
    }
    for (mode, reverse) in script.take_target_nearest_requests() {
        if let Some(guid) = nearest_candidate(mode, reverse, selection) {
            net::select(guid);
        }
    }
    if script.take_target_clear() {
        net::select(0);
    }

    // `AttackTarget()` (`0x489b50`), the attack key and the target frame's attack
    // button: the verb queues a call no other drain here takes, so the stock key
    // did nothing. Applied after this frame's selections, so a `TargetUnit(…)`
    // earlier in the same script is already the selection.
    let mut keep = Vec::new();
    for queued in script.take_queued_calls() {
        match queued.call {
            ScriptCall::AttackTarget { may_pick, .. } => attack_press(script, may_pick),
            // A bag-slot click. The VM has already run `0x4fa0e0`'s forks and locked the slot, so
            // the arm it took picks the packet; the item is looked up by guid because the wire's
            // (bag, slot) is not the Lua argument.
            ScriptCall::UseContainerItem(use_) => container_use(&use_),
            _ => keep.push(queued),
        }
    }
    script.requeue_calls(keep);

    container_moves(script);

    giver_intents(script);
    // The mail verbs the stock `MailFrame` just queued, drained as the mail `CMSG`s.
    crate::mail::intents(script);
    // The charter and tabard verbs the stock `PetitionFrame`/`TabardFrame` just queued.
    crate::guild::intents(script);
    let maps = unsafe { world_ptr().as_ref() }.and_then(|world| world.maps.as_ref());
    crate::battlefield_vm::drain(script, maps);

    // Death dialog.
    for action in script.take_death_actions() {
        match action {
            DeathAction::Repop => {
                let _ = net::send_cmd(Cmd::Repop);
            }
            DeathAction::RetrieveCorpse => {
                let _ = net::send_cmd(Cmd::ReclaimCorpse(net::ui_self_guid()));
            }
            DeathAction::AcceptResurrect => {
                let _ = net::send_cmd(Cmd::ResurrectResponse {
                    caster: net::ui_resurrect().map_or(0, |r| r.caster),
                    accept: true,
                });
            }
            DeathAction::DeclineResurrect => {
                let _ = net::send_cmd(Cmd::ResurrectResponse {
                    caster: net::ui_resurrect().map_or(0, |r| r.caster),
                    accept: false,
                });
            }
            DeathAction::AcceptXpLoss => {
                let _ = net::send_cmd(Cmd::SpiritHealer(net::ui_spirit_healer()));
            }
            DeathAction::UseSoulstone { .. } => {
                let _ = net::send_cmd(Cmd::SelfRes);
            }
        }
    }

    // Loot: picks map to the coin pile or a wire slot, through the layout the push built; a
    // taken row's gap carries no pick, so a click on it sends nothing.
    let picks = FEED.with(|f| {
        f.borrow()
            .loot
            .as_ref()
            .map(|w| w.picks.clone())
            .unwrap_or_default()
    });
    for slot in script.take_loot_picks() {
        match slot
            .checked_sub(1)
            .and_then(|i| picks.get(i as usize).copied().flatten())
        {
            Some(LootPick::Coin) => {
                let _ = net::send_cmd(Cmd::LootMoney);
            }
            Some(LootPick::Item(wire)) => {
                let _ = net::send_cmd(Cmd::LootItem(wire));
            }
            None => {}
        }
    }
    for _ in script.take_loot_confirms() {
        // The bind confirmation's take is a plain take of the row the dialog named; the VM
        // queues it through the same pick path, so there is nothing extra to send here.
    }
    if script.take_loot_close().is_some() {
        let guid = net::ui_loot().guid;
        let _ = net::send_cmd(Cmd::LootRelease(guid));
    }

    // Party.
    for request in script.take_party_requests() {
        match request {
            PartyRequest::Accept => {
                let _ = net::send_cmd(Cmd::GroupAccept);
            }
            PartyRequest::Decline => {
                let _ = net::send_cmd(Cmd::GroupDecline);
            }
            PartyRequest::Leave => {
                let _ = net::send_cmd(Cmd::GroupDisband);
            }
            PartyRequest::InviteName(name) => {
                let _ = net::send_cmd(Cmd::GroupInvite(name));
            }
            PartyRequest::InviteUnit(token) => {
                if let Some(guid) = resolve_token(&token, &guids) {
                    let name = net::ui_names()
                        .get(&guid)
                        .cloned()
                        .or_else(|| net::ui_roster_name(guid));
                    if let Some(name) = name {
                        let _ = net::send_cmd(Cmd::GroupInvite(name));
                    }
                }
            }
            PartyRequest::PromoteUnit(token) => {
                if let Some(guid) = resolve_token(&token, &guids) {
                    let _ = net::send_cmd(Cmd::GroupSetLeader(guid));
                }
            }
            _ => {}
        }
    }

    // Trade: the incoming request's automatic answer, the unit menu's Trade row and the window's
    // verbs (`drain_trade`). A placement's echo never comes back to the placer, so our own offer
    // is filled here from the bag row the cursor named.
    if let Some(answer) = net::take_trade_request() {
        let cmd = match answer {
            net::TradeAnswer::Begin => Cmd::TradeBegin,
            net::TradeAnswer::Ignore => Cmd::TradeIgnore,
        };
        let _ = net::send_cmd(cmd);
    }
    for token in script.take_trade_initiates() {
        let guid = token_guid(&token);
        if guid != 0 && benilla_protocol::guid::is_player(guid) {
            net::note_trade_initiate(guid);
            let _ = net::send_cmd(Cmd::TradeInitiate(guid));
        }
    }
    let trade_open = net::ui_trade().open;
    if trade_open && script.take_trade_accept() {
        net::note_trade_accept();
        let _ = net::send_cmd(Cmd::TradeAccept);
    }
    if trade_open && script.take_trade_unaccept() {
        net::note_trade_unaccept();
        let _ = net::send_cmd(Cmd::TradeUnaccept);
    }
    if net::take_trade_unaccept_owed() {
        let _ = net::send_cmd(Cmd::TradeUnaccept);
    }
    for copper in script.take_trade_money() {
        net::note_trade_gold(copper);
        let _ = net::send_cmd(Cmd::TradeSetGold { copper });
    }
    for (id, bag, slot) in script.take_trade_set_items() {
        let Some((wire_bag, wire_slot)) = lua_wire_pos(bag, slot) else {
            script.return_unsent_trade_item(id);
            continue;
        };
        if let Some(row) = inv_row_at((wire_bag, wire_slot)) {
            net::note_trade_own_item(id, &row);
        }
        if let Some(trade_slot) = id.checked_sub(1).and_then(|n| u8::try_from(n).ok()) {
            let _ = net::send_cmd(Cmd::TradeSetItem {
                trade_slot,
                bag: wire_bag,
                slot: wire_slot,
            });
        }
    }
    for id in script.take_trade_clear_items() {
        net::note_trade_own_clear(id);
        if let Some(trade_slot) = id.checked_sub(1).and_then(|n| u8::try_from(n).ok()) {
            let _ = net::send_cmd(Cmd::TradeClearItem { trade_slot });
        }
    }
    if script.take_trade_close() {
        // `CloseTrade` after a server close (the stock `TRADE_CLOSED` handler hides the frame,
        // whose OnHide calls `CloseTrade`) must not put a cancel on the wire: vmangos would
        // answer the stale cancel with `CANCELED`, and its line would print after every trade.
        if net::ui_trade().open {
            net::close_trade_local();
            let _ = net::send_cmd(Cmd::TradeCancel);
        }
    }
    if script.take_trade_begin() {
        let _ = net::send_cmd(Cmd::TradeBegin);
    }
    if script.take_trade_cancel() {
        let _ = net::send_cmd(Cmd::TradeCancel);
    }

    // Duel (`benilla-app/src/ui_duel.rs`): the server-owed accept/refusal, the popup's two verbs
    // and the unit menu's/`/duel`'s challenge, which is a plain cast of the duel spell (7266).
    if let Some(answer) = net::take_duel_answer() {
        let cmd = match answer {
            net::DuelAnswer::Accept(a) => Cmd::DuelAccept { arbiter: a },
            net::DuelAnswer::Cancel(a) => Cmd::DuelCancel { arbiter: a },
        };
        let _ = net::send_cmd(cmd);
    }
    let own = net::ui_self_guid();
    for request in script.take_duel_requests() {
        match request {
            DuelRequest::Accept => {
                let arbiter = net::ui_duel().arbiter;
                if arbiter != 0 {
                    let _ = net::send_cmd(Cmd::DuelAccept { arbiter });
                }
            }
            DuelRequest::Cancel => {
                let arbiter = net::ui_duel().arbiter;
                if arbiter != 0 {
                    let _ = net::send_cmd(Cmd::DuelCancel { arbiter });
                }
            }
            DuelRequest::StartByUnit(token) => {
                let guid = token_guid(&token);
                if guid != 0 && guid != own && benilla_protocol::guid::is_player(guid) {
                    let _ = net::send_cmd(Cmd::Cast {
                        spell: 7266,
                        target: guid,
                    });
                }
            }
            DuelRequest::StartByName(name) => {
                let guid = net::ui_names().into_iter().find_map(|(g, n)| {
                    (benilla_protocol::guid::is_player(g) && n.eq_ignore_ascii_case(&name))
                        .then_some(g)
                });
                if let Some(guid) = guid.filter(|g| *g != own) {
                    let _ = net::send_cmd(Cmd::Cast {
                        spell: 7266,
                        target: guid,
                    });
                }
            }
        }
    }

    // Channel verbs, emotes and `/random`, in the stock handlers' call order.
    for request in script.take_emote_requests() {
        let Some(emotes) = net::ui_emotes() else {
            continue;
        };
        let Some(text_id) = emotes.text_id(&request.token) else {
            continue;
        };
        let emote_id = emotes.text_emote(text_id);
        let posture = emote_id.and_then(|id| emotes.posture_state(id));
        let Some((stand_state, move_flags)) = player::ui_emote_state(world) else {
            continue;
        };
        let unit_flags = net::ui_self_fields().map_or(0, |f| f.unit_flags());
        let swimming = move_flags & benilla_app::move_flags::SWIMMING != 0;
        let row_flags = emotes.emote_flags(emote_id.unwrap_or(0));
        let moving = row_flags.is_some_and(|flags| {
            flags & 0x4000 != 0 && move_flags & benilla_app::move_flags::INTEGRATED != 0
        });
        let suppressed = unit_flags & 0x0100_0000 != 0
            || row_flags.is_none()
            || row_flags.is_some_and(|flags| {
                flags & 0x0400 != 0
                    || (flags & 0x0001 != 0 && stand_state != 0)
                    || (flags & 0x0080 != 0 && swimming)
                    || (flags & 0x0200 == 0 && matches!(stand_state, 3 | 7))
            });
        if moving && !suppressed && unit_flags & 0x00c0_0004 == 0 {
            fire_error(script, "ERR_NOEMOTEWHILERUNNING");
            continue;
        }
        if suppressed || (stand_state == 3 && posture.is_none()) {
            continue;
        }
        let self_guid = net::ui_self_guid();
        let target = emote_target(
            request.target.as_deref(),
            net::ui_selection(),
            self_guid,
            net::ui_names(),
            player::ui_pos(world),
        );
        if let Some(state) = posture {
            let _ = net::send_cmd(Cmd::StandStateChange {
                state: u32::from(state),
            });
        }
        let _ = net::send_cmd(Cmd::TextEmote { text_id, target });
    }
    for (min, max) in script.take_roll_requests() {
        let _ = net::send_cmd(Cmd::RandomRoll { min, max });
    }
    for command in script.take_channel_commands() {
        use benilla_ui::script::ChannelCommand as C;
        if matches!(command, C::ListAll) {
            let mut roster = Vec::new();
            for slot in 1..=10 {
                if let Ok(Some(name)) = script.eval::<Option<String>>(&format!(
                    "local _, n = GetChannelName({slot}) return n"
                )) {
                    roster.push(format!("{slot}. {name}"));
                }
            }
            let text = if roster.is_empty() {
                "You are not in any channels.".to_string()
            } else {
                format!("Channels: {}", roster.join(", "))
            };
            crate::chat_vm::push_system_line(text);
            continue;
        }
        let _ = net::send_cmd(Cmd::Channel(command));
    }

    // Chat, session, display toggles.
    for ChatSend {
        text,
        chat_type,
        target,
        ..
    } in script.take_chat_sends()
    {
        let kind = match chat_type.as_str() {
            "SAY" => 0x0,
            "PARTY" => 0x1,
            "RAID" => 0x2,
            "GUILD" => 0x3,
            "OFFICER" => 0x4,
            "YELL" => 0x5,
            "WHISPER" => 0x6,
            "EMOTE" => 0x8,
            "CHANNEL" => 0xE,
            "AFK" => 0x14,
            "DND" => 0x15,
            "RAID_WARNING" => 0x58,
            "BATTLEGROUND" => 0x5C,
            _ => continue,
        };
        let _ = net::send_cmd(Cmd::ChatKind {
            kind,
            target,
            msg: text,
        });
    }
    // Leaving: the game menu's Logout, Quit Game and the CAMP/QUIT dialogs' Cancel, as
    // `benilla-app`'s `ui_logout::drain_logout` decides it. The latches are the reference's: the
    // pending byte is `0x5ab000`'s silent bail, the quit byte says which dialog the answer opens.
    for request in script.take_session_requests() {
        let quitting = matches!(request, SessionRequest::Quit);
        let force = matches!(request, SessionRequest::ForceLogout);
        let cancel = matches!(request, SessionRequest::CancelLogout);
        if cancel {
            // The stock dialogs' `OnHide` sends this on every early close, so a stray cancel is
            // normal. The latch clears at the ask, not the ack (`0x5aaf80`).
            net::set_logout_pending(false);
            net::set_logout_quitting(false);
            let _ = net::send_cmd(Cmd::LogoutCancel);
            continue;
        }
        // The QUIT dialog's "Exit now": the process ends, no packet.
        if matches!(request, SessionRequest::ForceQuit) {
            net::push_event("quit|app".to_string());
            continue;
        }
        let ask = matches!(request, SessionRequest::Logout | SessionRequest::Quit) || force;
        if !ask {
            continue;
        }
        let mut pending = net::logout_pending();
        let mut quit = net::logout_quitting();
        match logout_gate(
            force,
            quitting,
            &mut pending,
            &mut quit,
            net::ui_self_guid() != 0,
            net::menu_active(),
        ) {
            Gate::AlreadyPending | Gate::Drop => {}
            Gate::QuitNow => net::push_event("quit|app".to_string()),
            Gate::Send => {
                let cmd = if force { Cmd::ForceLogout } else { Cmd::Logout };
                if !net::send_cmd(cmd) {
                    // The ask never reached the worker: disarm both, as the reference's
                    // failed-send arm does, so a lost packet cannot strand the player.
                    net::set_logout_pending(false);
                    net::set_logout_quitting(false);
                    continue;
                }
                if !force {
                    net::set_logout_pending(pending);
                    net::set_logout_quitting(quit);
                }
            }
        }
    }
    // The worker's answers, in wire order: the events the stock CAMP and QUIT dialogs hang off,
    // and the refusal line.
    for signal in net::take_logout_signals() {
        match signal {
            net::LogoutSignal::Camping => fire(script, "PLAYER_CAMPING", Vec::new()),
            net::LogoutSignal::Quiting => fire(script, "PLAYER_QUITING", Vec::new()),
            net::LogoutSignal::Cancelled => fire(script, "LOGOUT_CANCEL", Vec::new()),
            // Message `0x180` of the `DisplayError` at `0x5aaf26`: one line for every reason.
            net::LogoutSignal::Refused => fire_error(script, "ERR_LOGOUT_FAILED"),
        }
    }
    for _ in 0..script.take_pvp_toggles() {
        let _ = net::send_cmd(Cmd::TogglePvp);
    }
    for worn in script.take_worn_display_toggles() {
        match worn {
            WornDisplay::Helm => {
                let _ = net::send_cmd(Cmd::ToggleHelm);
            }
            WornDisplay::Cloak => {
                let _ = net::send_cmd(Cmd::ToggleCloak);
            }
        }
    }
    for toggles in script.take_action_bar_toggle_sends() {
        let _ = net::send_cmd(Cmd::ActionBarToggles(toggles));
    }

    // Engine refusals surface as the stock error frame's event.
    for key in script.take_ui_errors() {
        fire_error(script, key);
    }
    crate::social::drain(script);
    // The tutorial verbs the popup's OK button just called, and the `CMSG_TUTORIAL_*` they owe.
    crate::tutorial::drain(script);
}

/// One quest row's packet: an active row (`SelectActiveQuest`, `0x501320`) is
/// always a turn-in, and so is an available one flagged one-click (`0x5dbc13`
/// stores the icon-0 flag, `0x5012db` reads it); anything else queries the panel.
fn quest_row_cmd(npc: u64, quest: u32, icon: u32) -> Cmd {
    if matches!(icon, 3 | 4) || icon == 0 {
        Cmd::QuestComplete { npc, quest }
    } else {
        Cmd::GossipQuest { npc, quest }
    }
}

fn feed_inspect(script: &mut UiScript, cats: Option<&Catalogs>) -> bool {
    let mut changed = false;
    let guids = FEED.with(|f| f.borrow().guids.clone());
    if let Some(player) = net::ui_player() {
        let mut ids = script.held_unit_guids();
        ids.push(player.guid);
        ids.sort_unstable();
        ids.dedup();
        let mut reach = HashMap::new();
        for guid in ids {
            let Some(unit) = net::ui_unit(guid) else {
                continue;
            };
            let d = [
                unit.pos[0] - player.pos[0],
                unit.pos[1] - player.pos[1],
                unit.pos[2] - player.pos[2],
            ];
            reach.insert(
                guid,
                UnitReach {
                    dist_sq: f64::from(d[0] * d[0] + d[1] * d[1] + d[2] * d[2]),
                    inspectable: unit.kind == 4 && !attackable(guid),
                },
            );
        }
        script.set_unit_reach(reach);

        for token in script.take_inspect_notifies() {
            if let Some(guid) = resolve_token(&token, &guids) {
                if net::ui_unit(guid).is_some_and(|u| u.kind == 4) {
                    let _ = net::send_cmd(Cmd::Inspect(guid));
                    INSPECT.with(|i| i.borrow_mut().token = Some(token));
                }
            }
        }
        if script.take_inspect_clear() {
            INSPECT.with(|i| i.borrow_mut().token = None);
        }
    } else {
        script.set_unit_reach(HashMap::new());
        INSPECT.with(|i| i.borrow_mut().token = None);
    }

    let resolved = INSPECT
        .with(|i| i.borrow().token.clone())
        .and_then(|token| {
            let guid = resolve_token(&token, &guids)?;
            let unit = net::ui_unit(guid)?;
            (unit.kind == 4).then_some((token, guid, unit.fields))
        });
    let Some((token, guid, fields)) = resolved else {
        let cleared = FEED.with(|f| {
            let mut feed = f.borrow_mut();
            if feed.last_inspect.take().is_some() {
                changed = true;
                true
            } else {
                false
            }
        });
        if cleared {
            script.set_inspect(None);
        }
        return changed;
    };
    let mut slots = InventorySlots::default();
    for slot in 1..=19u8 {
        slots[usize::from(slot)] = inspect_slot(&fields, cats, slot - 1);
    }
    let view = InspectView {
        unit: token.clone(),
        guid,
        slots,
    };
    let different = FEED.with(|f| f.borrow().last_inspect.as_ref() != Some(&view));
    if different {
        FEED.with(|f| f.borrow_mut().last_inspect = Some(view.clone()));
        script.set_inspect(Some(view));
        script.fire_event("UNIT_INVENTORY_CHANGED", vec![ScriptValue::Str(token)]);
        changed = true;
    }
    changed
}

/// `SMSG_QUESTGIVER_QUEST_LIST` → the stock `QuestFrame`'s greeting panel, the port
/// of `crates/benilla-app/src/ui_quest::feed_quest`'s `QuestView::Greeting` leg. A
/// questgiver with no gossip menu (the trial valley's foreman is one) reaches the
/// client by this packet alone, so without this pass the marker shows but no frame
/// opens. The host pushes the detail, progress and reward panels from the same
/// latch, so this pass owns only mode 1. Returns whether this tick changed the panel.
fn feed_quest_greeting(script: &mut UiScript) -> bool {
    let giver = net::ui_giver();
    // `SMSG_GOSSIP_MESSAGE` latches this npc and its rows too, with `mode` 0: its menu -
    // options and quest rows - belongs to the stock `GossipFrame`, which `gossip_vm` owns
    // and shows, and the greeting panel is not the quest-list packet's to hand out. So a
    // `QuestFrame` greeting needs a mode-1 latch and no gossip menu open for the same NPC.
    let gossip_owns = crate::gossip_vm::npc() == giver.npc;
    if giver.npc == 0 || giver.mode != 1 || gossip_owns {
        // Nothing to show, or the host's panel is live: drop the memo so a return
        // to the list fires `QUEST_GREETING` again instead of reading as unchanged.
        FEED.with(|f| {
            let mut feed = f.borrow_mut();
            feed.quest_shown = None;
            feed.quest_shown_name = None;
        });
        return false;
    }
    let mut active_titles = Vec::new();
    let mut available_titles = Vec::new();
    let mut active_levels = Vec::new();
    let mut available_levels = Vec::new();
    for q in giver.quests.iter().take(giver.quest_count as usize) {
        // The reference's `row_is_active` (`0x5012db`): incomplete and reward rows
        // are the turn-ins, everything else is the offer list.
        if matches!(q.icon, 3 | 4) {
            active_titles.push(cstr(&q.title));
            active_levels.push(q.level);
        } else {
            available_titles.push(cstr(&q.title));
            available_levels.push(q.level);
        }
    }
    // The client expands the wire text's `$` macros (the reference's `0x506f70`).
    let greeting = crate::npc_text::substitute(&cstr(&giver.body));
    let fresh = QuestState {
        panel: QuestPanel::Greeting,
        greeting,
        active_titles,
        available_titles,
        active_levels,
        available_levels,
        ..Default::default()
    };
    let npc_name = net::ui_creature_name(giver.npc);
    let unchanged = FEED.with(|f| {
        let feed = f.borrow();
        feed.quest_shown.as_ref() == Some(&fresh) && feed.quest_shown_name == npc_name
    });
    if unchanged {
        return false;
    }
    let same_panel = FEED.with(|f| {
        f.borrow()
            .quest_shown
            .as_ref()
            .is_some_and(|s| s.panel == QuestPanel::Greeting)
    });
    FEED.with(|f| {
        let mut feed = f.borrow_mut();
        feed.quest_shown = Some(fresh.clone());
        feed.quest_shown_name = npc_name;
    });
    script.set_quest(Some(fresh));
    // The events carry no argument: `QuestFrame` names the NPC with `UnitName("npc")`.
    script.fire_event(
        if same_panel {
            "QUEST_ITEM_UPDATE"
        } else {
            "QUEST_GREETING"
        },
        Vec::new(),
    );
    true
}

/// The sickness a spirit-healer res applies at `level`, per vmangos `Player::ResurrectPlayer`:
/// none below 11, `level - 10` minutes through 19, 10 minutes from 20. Worded with `GENERIC_MIN`,
/// the minute arm of the reference's formatter (`0x51a3a0` into `0x52fa50`), because
/// `UIParent.lua:399` asks `GetResSicknessDuration()` for the dialog's text.
///
/// Deviation: the minutes come from the server's rule, not from spell 15007's `Spell.dbc`
/// duration, because the aura the server applies is what the dialog must warn about.
fn spirit_sickness_duration(script: &UiScript, level: u32) -> Option<String> {
    let minutes = match level {
        0..=10 => return None,
        11..=19 => level - 10,
        _ => 10,
    };
    let lua = script.lua();
    let template = benilla_ui::strings::plural("GENERIC_MIN", Some(minutes), &|key| {
        benilla_ui::strings::global(lua, key)
    })?;
    Some(benilla_ui::strings::fill(
        &template,
        &[benilla_ui::strings::Arg::D(i64::from(minutes))],
    ))
}

/// The questgiver chain's Lua intents. The stock `GossipFrame` and `QuestFrame`
/// queue one wire intent per click; the app's own systems drain them, and nothing
/// on this path did, so a row click and the Accept/Continue/Complete buttons did
/// nothing at all.
fn giver_intents(script: &mut UiScript) {
    // `CloseGossip` (`0x4e2b20`) is the close core with a zero guid and sends no packet.
    crate::gossip_vm::drain_close(script);
    // A packet whose own handler ends with the quest teardown (`0x501130`) latched it and already
    // cleared the cell; the frame answers here, in the pass that has the VM.
    if net::take_quest_finish_owed() {
        close_quest_panel(script);
    }
    let giver = net::ui_giver();
    let npc = giver.npc;
    if npc == 0 {
        // No window open: take the queues so they do not grow, send nothing.
        script.take_gossip_selects();
        script.take_gossip_quest_selects();
        script.take_quest_selects();
        script.take_quest_actions();
        return;
    }
    let rows: Vec<(u32, u32)> = giver
        .quests
        .iter()
        .take(giver.quest_count as usize)
        .map(|q| (q.quest_id, q.icon))
        .collect();
    // `SelectGossipOption` (`0x4e2320`): the 1-based row's wire index, refused while the
    // greeting's query is still in flight (the latch at `[0xbbb670]`). A coded option is greyed,
    // as its prompt (`GOSSIP_ENTER_CODE`, `0x4e237e`) is not built.
    let gossip_npc = crate::gossip_vm::npc();
    let pending = crate::gossip_vm::text_pending();
    for pos in script.take_gossip_selects() {
        if gossip_npc == 0 || pending {
            continue;
        }
        if let Some(opt) = crate::gossip_vm::option_at(pos) {
            if !opt.coded {
                net::note(format!("giver|select|{gossip_npc:#x}|{}", opt.index));
                let _ = net::send_cmd(Cmd::GossipSelect {
                    npc: gossip_npc,
                    index: opt.index,
                });
            }
        }
    }
    // The gossip menu's quest rows are the whole list, in wire order.
    for pos in script.take_gossip_quest_selects() {
        if gossip_npc == 0 || pending {
            continue;
        }
        if let Some(q) = crate::gossip_vm::quest_at(pos) {
            net::note(format!(
                "giver|quest-row|{gossip_npc:#x}|{}|{}",
                q.quest_id, q.icon
            ));
            let _ = net::send_cmd(quest_row_cmd(gossip_npc, q.quest_id, q.icon));
        }
    }
    // The greeting panel shows the two pools apart, so its row index counts
    // within the pool the click came from.
    for sel in script.take_quest_selects() {
        let pool: Vec<(u32, u32)> = rows
            .iter()
            .copied()
            .filter(|&(_, icon)| matches!(icon, 3 | 4) == sel.active)
            .collect();
        if let Some(&(quest, icon)) = sel.index.checked_sub(1).and_then(|i| pool.get(i as usize)) {
            net::note(format!("giver|quest-pick|{npc:#x}|{quest}|{icon}"));
            let _ = net::send_cmd(quest_row_cmd(npc, quest, icon));
        }
    }
    // The buttons read the panel's quest (`0xbe081c`), which only a details, progress or reward
    // packet writes — the greeting (`0xbe0818` kind 0) has none.
    let panel_quest = (giver.mode >= 2).then_some(giver.quest_id);
    for action in script.take_quest_actions() {
        // A close ends the drain: the reference's verbs after it find no panel (`0x501130` zeroes
        // the cell, and every later verb tests it).
        match action {
            QuestAction::Close => {
                close_quest_panel(script);
                return;
            }
            QuestAction::Decline => {
                // `DeclineQuest`'s fork (`0x5013f0`): the already-acted latch (`0xbe0844`) is not
                // ported, because a click after this core finds no cell.
                if benilla_protocol::guid::is_player(npc) || benilla_protocol::guid::is_item(npc) {
                    close_quest_panel(script);
                    return;
                }
                let Some(flags) = net::ui_unit(npc).map(|u| u.fields.unit_npc_flags()) else {
                    continue;
                };
                let unit = benilla_protocol::guid::is_creature_or_pet(npc);
                if unit && flags & NPC_FLAG_GOSSIP != 0 {
                    net::note(format!("giver|decline|{npc:#x}"));
                    let _ = net::send_cmd(Cmd::GossipHello(npc));
                } else if !unit || net::quest_close_on_cancel() != 0 {
                    close_quest_panel(script);
                    return;
                } else {
                    net::note(format!("giver|decline|{npc:#x}"));
                    let _ = net::send_cmd(Cmd::GiverHello(npc));
                }
            }
            QuestAction::Accept => {
                if let Some(quest) = panel_quest {
                    net::note(format!("giver|action|{npc:#x}"));
                    let _ = net::send_cmd(Cmd::QuestAccept { npc, quest });
                    // `AcceptQuest`'s tail (`0x5013df`) is the teardown: the reference closes on the
                    // click, not on an answer.
                    close_quest_panel(script);
                    return;
                }
            }
            QuestAction::Continue => {
                if let Some(quest) = panel_quest {
                    net::note(format!("giver|action|{npc:#x}"));
                    let _ = net::send_cmd(Cmd::QuestRequestReward { npc, quest });
                }
            }
            QuestAction::Reward(choice) => {
                if let Some(quest) = panel_quest {
                    net::note(format!("giver|action|{npc:#x}"));
                    let _ = net::send_cmd(Cmd::QuestReward {
                        npc,
                        quest,
                        reward: choice,
                    });
                }
            }
        }
    }
}

/// The quest panel's one teardown (`0x501130(0, report)`): the giver cell is cleared before the
/// release, so the core never re-enters, and `QUEST_FINISHED` fires once — the stock `QuestFrame`
/// hides on it and its `OnHide` answers with a `CloseQuest()` the next drain finds no cell for.
/// The `report` leg (`0x501159`, a DECLINE push to a sharing player) has no state in this layer.
fn close_quest_panel(script: &mut UiScript) {
    net::ui_giver_closed();
    crate::quest_log_vm::forget_reward();
    script.set_quest(None);
    fire(script, "QUEST_FINISHED", Vec::new());
}

/// Resolve a unit token to a guid through the pushed resolver state, following `target` hops.
fn resolve_token(token: &str, guids: &UnitGuids) -> Option<u64> {
    let UnitTokenParse::Unit { base, hops } = benilla_ui::script::parse_unit_token(token) else {
        return None;
    };
    let mut guid = match base {
        UnitBase::Player => guids.player,
        UnitBase::Pet => guids.pet,
        UnitBase::Target => guids.target,
        UnitBase::Mouseover => guids.mouseover,
        UnitBase::Npc => guids.npc,
        UnitBase::Party(i) => guids.party.get(i as usize).copied().unwrap_or(0),
        UnitBase::PartyPet(i) => guids.party_pets.get(i as usize).copied().unwrap_or(0),
        UnitBase::Raid(i) => guids.raid.get(i as usize).copied().unwrap_or(0),
        UnitBase::RaidPet(i) => guids.raid_pets.get(i as usize).copied().unwrap_or(0),
    };
    for _ in 0..hops {
        guid = guids.held.get(&guid).copied().unwrap_or(0);
    }
    (guid != 0).then_some(guid)
}

/// The guid a unit token names right now, 0 when it names no live unit: the same resolver state
/// the VM's own `UnitGUID` reads.
pub(crate) fn token_guid(token: &str) -> u64 {
    FEED.with(|f| resolve_token(token, &f.borrow().guids).unwrap_or(0))
}

/// The descriptor's `(bag, slot)` is the client's own addressing; the wire wants
/// `Player::GetItemByPos`'s, where the backpack is not bag 0 but the player's array at
/// 255/`SLOT_PACK_FIRST`..38. A worn item (255) and an item inside an equipped bag (that bag's
/// player-array slot 19..22, with its inner slot) already carry the wire address.
fn wire_pos(bag: u8, slot: u8) -> (u8, u8) {
    if bag == 0 {
        (BAG_PLAYER_INVENTORY, SLOT_PACK_FIRST + slot)
    } else {
        (bag, slot)
    }
}

/// The Lua container id a cursor verb queued is the client's own addressing; the wire wants
/// `Player::GetItemByPos`'s. Ported with the reference's ranges
/// (`benilla-app/src/ui_items/mod.rs:90`), bank and keyring sentinels included.
pub(crate) fn lua_wire_pos(bag: i64, slot1: u32) -> Option<(u8, u8)> {
    const PACK_SLOTS: u8 = 16;
    const BANK_SLOTS: u8 = 24;
    const KEYRING_SLOTS: u8 = 16;
    const BANK_SLOT_FIRST: u8 = 39;
    const BANK_BAG_SLOT_FIRST: u8 = 63;
    const KEYRING_SLOT_FIRST: u8 = 81;
    const BANK_CONTAINER: i64 = -1;
    const BANK_BAG_ID_FIRST: i64 = 5;
    const KEYRING_CONTAINER: i64 = -2;
    let slot0 = u8::try_from(slot1.checked_sub(1)?).ok()?;
    match bag {
        0 if slot0 < PACK_SLOTS => Some((BAG_PLAYER_INVENTORY, SLOT_PACK_FIRST + slot0)),
        1..=4 if slot0 < 36 => Some((SLOT_BAG_FIRST + (bag as u8 - 1), slot0)),
        BANK_CONTAINER if slot0 < BANK_SLOTS => {
            Some((BAG_PLAYER_INVENTORY, BANK_SLOT_FIRST + slot0))
        }
        5..=10 if slot0 < 36 => {
            Some((BANK_BAG_SLOT_FIRST + (bag - BANK_BAG_ID_FIRST) as u8, slot0))
        }
        KEYRING_CONTAINER if slot0 < KEYRING_SLOTS => {
            Some((BAG_PLAYER_INVENTORY, KEYRING_SLOT_FIRST + slot0))
        }
        EQUIPMENT_BAG if (1..=23).contains(&slot1) || (64..=69).contains(&slot1) => {
            Some((BAG_PLAYER_INVENTORY, slot0))
        }
        _ => None,
    }
}

/// The inventory row at a wire position: the rows carry their own addressing, 255 (`BAG_EQUIPPED`)
/// for worn equipment and 0 for the backpack, whose wire seats are `SLOT_PACK_FIRST`..
pub(crate) fn inv_row_at(wire: (u8, u8)) -> Option<net::BnNetInvItem> {
    net::ui_container_inventory().into_iter().find(|r| {
        if wire.0 == BAG_PLAYER_INVENTORY {
            if r.bag == BAG_PLAYER_INVENTORY || r.bag == net::BAG_EQUIPPED {
                r.slot == wire.1
            } else {
                r.bag == 0 && wire.1 >= SLOT_PACK_FIRST && r.slot == wire.1 - SLOT_PACK_FIRST
            }
        } else {
            r.bag == wire.0 && r.slot == wire.1
        }
    })
}

/// `ITEM_CLASS_PROJECTILE` (`benilla-app/src/ui_items/mod.rs:859`), the template class the
/// auto-equip sender loads by entry instead of moving (`0x5e16ff`).
const ITEM_CLASS_PROJECTILE: u32 = 6;

/// The container drains the reference runs every frame (`ui_items/drain.rs`): the cursor verbs queue
/// the intent and the drain only sends. A whole stack with both ends in the player's own array is
/// `CMSG_SWAP_INV_ITEM`, anything crossing into a bag is `CMSG_SWAP_ITEM` (destination first,
/// `Server/Packets/Item.cpp:30-36`), a split is `CMSG_SPLIT_ITEM` and `PutItemInBag` is
/// `CMSG_AUTOSTORE_BAG_ITEM` with no seat, which the server picks.
///
/// The bind-on-equip deferral (`0x5e0c40`) is not ported: this host raises no `EQUIP_BIND_CONFIRM`
/// popup, so a move into an equipment position equips straight away.
fn container_moves(script: &mut UiScript) {
    for mv in script.take_container_moves() {
        let (Some(src), Some(dst)) = (
            lua_wire_pos(mv.src_bag, mv.src_slot),
            lua_wire_pos(mv.dst_bag, mv.dst_slot),
        ) else {
            net::note(format!("container move {mv:?} is not a wire position"));
            continue;
        };
        match mv.count {
            None if src.0 == BAG_PLAYER_INVENTORY && dst.0 == BAG_PLAYER_INVENTORY => {
                net::note(format!(
                    "ui_items: swap backpack lua {}→{} (wire 255 slot {}↔{})",
                    mv.src_slot, mv.dst_slot, src.1, dst.1
                ));
                let _ = net::send_cmd(Cmd::SwapInv {
                    src: src.1,
                    dst: dst.1,
                });
            }
            None => {
                net::note(format!(
                    "ui_items: swap whole-space lua {}/{}→{}/{} (wire {}/{})→({}/{})",
                    mv.src_bag, mv.src_slot, mv.dst_bag, mv.dst_slot, src.0, src.1, dst.0, dst.1
                ));
                let _ = net::send_cmd(Cmd::SwapItem {
                    dst_bag: dst.0,
                    dst_slot: dst.1,
                    src_bag: src.0,
                    src_slot: src.1,
                });
            }
            Some(n) => {
                let count = n.min(u32::from(u8::MAX)) as u8;
                net::note(format!(
                    "ui_items: split lua {}/{}→{}/{} × {count} (wire {}/{})→({}/{})",
                    mv.src_bag, mv.src_slot, mv.dst_bag, mv.dst_slot, src.0, src.1, dst.0, dst.1
                ));
                let _ = net::send_cmd(Cmd::SplitItem {
                    src_bag: src.0,
                    src_slot: src.1,
                    dst_bag: dst.0,
                    dst_slot: dst.1,
                    count,
                });
            }
        }
    }
    for a in script.take_bag_autostores() {
        let (Some((src_bag, src_slot)), Some((dst_bag, _))) = (
            lua_wire_pos(a.src_bag, a.src_slot),
            lua_wire_pos(a.dst_bag, 1),
        ) else {
            net::note(format!("ui_items: bag autostore {a:?} out of range"));
            continue;
        };
        match a.count {
            None => {
                net::note(format!(
                    "ui_items: autostore lua {}/{} → bag {} (wire {src_bag}/{src_slot} → {dst_bag})",
                    a.src_bag, a.src_slot, a.dst_bag
                ));
                let _ = net::send_cmd(Cmd::AutoStore {
                    src_bag,
                    src_slot,
                    dst_bag,
                });
            }
            Some(n) => {
                let count = n.min(u32::from(u8::MAX)) as u8;
                net::note(format!(
                    "ui_items: autostore split lua {}/{} → bag {} × {count} (wire {src_bag}/{src_slot} → {dst_bag})",
                    a.src_bag, a.src_slot, a.dst_bag
                ));
                let _ = net::send_cmd(Cmd::SplitItem {
                    src_bag,
                    src_slot,
                    dst_bag,
                    // The reference's literal for no destination slot.
                    dst_slot: 0xFF,
                    count,
                });
            }
        }
    }
    for (bag, slot) in script.take_container_autoequips() {
        let Some(wire) = lua_wire_pos(bag, slot) else {
            continue;
        };
        match inv_row_at(wire).filter(|r| r.info.class == ITEM_CLASS_PROJECTILE) {
            Some(ammo) => {
                net::note(format!(
                    "ui_items: autoequip lua {bag}/{slot} is ammo entry {} — loaded",
                    ammo.entry
                ));
                let _ = net::send_cmd(Cmd::SetAmmo(ammo.entry));
            }
            None => {
                net::note(format!(
                    "ui_items: autoequip lua {bag}/{slot} (wire {}/{})",
                    wire.0, wire.1
                ));
                let _ = net::send_cmd(Cmd::AutoEquip {
                    bag: wire.0,
                    slot: wire.1,
                });
            }
        }
    }
    // `DeleteCursorItem` (`0x4897b0`) queues the item it dropped and relocks it (`0x4898bc`) with
    // no reply; the verb's Lua container resolves to the wire position and a 0 count is the whole
    // stack (`ui_items/drain.rs:741`).
    for (bag, slot, count) in script.take_container_destroys() {
        let Some((bag_index, wire_slot)) = lua_wire_pos(bag, slot) else {
            net::note(format!(
                "ui_items: destroy lua {bag}/{slot} is not a wire position"
            ));
            continue;
        };
        let count = count.min(u32::from(u8::MAX)) as u8;
        net::note(format!(
            "ui_items: destroy lua {bag}/{slot} × {count} (wire {bag_index}/{wire_slot})"
        ));
        let _ = net::send_cmd(Cmd::DestroyItem {
            bag: bag_index,
            slot: wire_slot,
            count,
        });
    }
    // A bind-on-equip question keeps the item on the cursor and sends nothing; taking the queue keeps
    // it from growing while the popup is unimplemented.
    let _ = script.take_container_equip_asks();
    // `UseInventoryItem(id, onSelf)` — the doll's right-click — reaches the same `CGItem::Use` a bag
    // click does (`0x4c7af0`), so it is the same `CMSG_USE_ITEM` at wire 255/(id-1). The app refuses
    // ids outside 1..=19, the equipped-bag band and ammo having no use path (`ui_items/drain.rs:171`).
    for id in script.take_inventory_uses() {
        if !(1..=19).contains(&id) {
            net::note(format!(
                "ui_items: UseInventoryItem({id}) out of range — ignored"
            ));
            continue;
        }
        let slot = (id - 1) as u8;
        // The doll click is the same `CGItem::Use` (`0x4c7af0` → `0x5d8d00`), so its
        // toggle-cancel arm applies here too.
        if let Some(spell) = net::ui_inventory()
            .iter()
            .find(|i| i.bag == crate::net::BAG_EQUIPPED && i.slot == slot)
            .and_then(|i| net::ui_item_template(i.entry))
            .and_then(|t| t.use_spell)
            .filter(|s| self_toggles(s.spell_id))
        {
            let _ = net::send_cmd(Cmd::CancelAura(spell.spell_id));
            continue;
        }
        net::note(format!(
            "ui_items: use equipped item, lua slot {id} (wire 255/{slot})"
        ));
        let _ = net::send_cmd(Cmd::UseItem {
            bag: BAG_PLAYER_INVENTORY,
            slot,
            spell: 0,
            target: 0,
        });
    }
}

/// `UseContainerItem` past its gates (`0x4fa0e0`): the arm the VM took chooses the packet, so the
/// click behaves as the reference client's does — an equippable template auto-equips, a usable one
/// fires its item spell, and a click on a vendor-open slot sells the stack.
fn container_use(use_: &ContainerUse) {
    if use_.asks {
        // Bind-on-equip question: the item stays on the cursor under the popup, nothing sent.
        return;
    }
    let Some(item) = net::ui_container_inventory()
        .into_iter()
        .find(|i| i.guid == use_.guid)
    else {
        net::note(format!(
            "container: slot ({}, {}) has no item {} to send",
            use_.bag, use_.slot, use_.guid
        ));
        return;
    };
    let (bag, slot) = wire_pos(item.bag, item.slot);
    match use_.arm {
        UseArm::Item(UseFork::Equip) => {
            // The auto-equip intent at the wire position the reference client uses; the command
            // turns it into the swap this server accepts (the packet is refused, `net::Cmd::AutoEquip`).
            let _ = net::send_cmd(Cmd::AutoEquip { bag, slot });
        }
        UseArm::Item(_) if use_.may_cast => {
            let Some(template) = net::ui_item_template(item.entry) else {
                return;
            };
            // The charter rung of `CGItem::Use` (`0x5d8f95`): a guild charter is not cast, it is
            // opened, so the click sends `CMSG_PETITION_SHOW_SIGNATURES` for the item instead.
            if crate::guild::is_charter(&template) {
                crate::guild::use_charter(use_.guid);
                return;
            }
            // The toggle-cancel arm (`0x5d9234`-`0x5d9246`): the ON_USE spell live as a
            // cancelable active-icon aura turns the click into `CMSG_CANCEL_AURA`, so the bag's
            // mount item clicked while mounted dismounts instead of re-casting.
            if let Some(spell) = template
                .use_spell
                .as_ref()
                .filter(|s| self_toggles(s.spell_id))
            {
                let _ = net::send_cmd(Cmd::CancelAura(spell.spell_id));
                return;
            }
            // The reference's `0x5d8d00` bails inside `TryCast` when the template names no ON_USE
            // block (`ItemUseRoute::Nothing`, `benilla-app/src/ui_items/mod.rs:796`): nothing is
            // sent, so the server is never asked and no refusal line is drawn either. The third
            // byte of `CMSG_USE_ITEM` is that block's ordinal, not always 0 — an item whose block 0
            // is empty or ON_EQUIP has its use spell later (`ItemInfo::use_spell_index`).
            let Some(spell) = template.use_spell_index() else {
                return;
            };
            let _ = net::send_cmd(Cmd::UseItem {
                bag,
                slot,
                spell,
                target: 0,
            });
        }
        UseArm::Sell => {
            let vendor = net::ui_vendor();
            if vendor.guid != 0 {
                let _ = net::send_cmd(Cmd::VendorSell {
                    vendor: vendor.guid,
                    item_guid: use_.guid,
                    count: 0,
                });
            }
        }
        arm => net::note(format!("container: {arm:?} has no wire path yet")),
    }
}

/// `AttackTarget`'s toggle, `0x489b50` → `0x6131a0`, also the attack button's
/// `UseAction` slot (`0x6e4c90`). The validator picks first: the selection is kept
/// unless it is empty or friendly toward us (`0x6130a3`), and only then, with the
/// gate's tag 4, does the cycle commit a nearest enemy (`0x6130bc`). Then the
/// toggle: swinging (`0x60ecb0`) stops, else the kept unit is swung at.
fn attack_press(script: &mut UiScript, may_pick: bool) {
    let mut target = net::ui_selection();
    if may_pick && (target == 0 || !attack_keeps(target)) {
        if let Some(guid) = nearest_candidate(NearestMode::Enemy, false, 0) {
            target = guid;
            net::select(guid);
        }
    }
    if target == 0 {
        // `0x6130d9`: the empty selection is the validator's one worded refusal.
        fire_error(script, "ERR_NO_ATTACK_TARGET");
        return;
    }
    if net::ui_attack_target() != 0 {
        // `0x60ecb0` tests the attack lock (`+0xc48`), which the stop leaves held:
        // a press before the `SMSG_ATTACKSTOP` echo is another stop, so hammering
        // the key never re-sends the swing.
        net::stop_attack();
    } else if attack_keeps(target) {
        let _ = net::send_cmd(Cmd::Attack(target));
    } else {
        // The final gate's own reaction test (`0x61312e`): a friendly unit is
        // refused with a line, and no swing goes out.
        fire_error(script, "ERR_INVALID_ATTACK_TARGET");
    }
}

/// `0x6130a3`: the actor's reaction to the held unit alone — friendly (4) is not
/// kept, so the cycle runs instead; a unit that does not resolve is kept for the
/// second resolve to refuse.
fn attack_keeps(guid: u64) -> bool {
    let Some(unit) = net::ui_unit(guid) else {
        return true;
    };
    let (Some(t), Some(p)) = (
        faction_template(&unit.fields),
        net::ui_self_fields().as_ref().and_then(player_template),
    ) else {
        return true;
    };
    t.reaction_toward(&p) != Reaction::Friendly
}

/// The right click's attack fork (`cursor_mode.rs`'s `can_attack`, asked at `0x482680`): the
/// reference's `CanAttack` (`0x606980`) selects its terminal arm by the two bit-3 flags, and a
/// player-controlled attacker against an ordinary unit ends at `0x606b7f` with `setl` on the
/// player's own reaction `< 4`. So a neutral unit is attackable and only a friendly one is not,
/// which is why a yellow-barred wolf takes a swing. The `<= 1` both-ways test belongs to the arm
/// for two uncontrolled units (`0x606aab`, `0x606ab8`), not to this one.
///
/// A faction that does not resolve is read as hostile, as the reference reads a data gap: no
/// missing DBC row may cost the player their swing.
pub(crate) fn attackable(guid: u64) -> bool {
    let Some(unit) = net::ui_unit(guid) else {
        return false;
    };
    let (Some(t), Some(p)) = (
        faction_template(&unit.fields),
        net::ui_self_fields().as_ref().and_then(player_template),
    ) else {
        return true;
    };
    p.reaction_toward(&t) != Reaction::Friendly
}

/// `TargetNearest*`: the next (or, reversed, previous) candidate in distance order from the body.
fn nearest_candidate(mode: NearestMode, reverse: bool, current: u64) -> Option<u64> {
    let player = net::ui_player()?;
    let party = net::ui_party();
    let party_guids: Vec<u64> = party.members.iter().take(4).map(|m| m.guid).collect();
    let names = net::ui_names();
    let mut rows: Vec<(f32, u64)> = Vec::new();
    for guid in net::ui_unit_guids() {
        if guid == player.guid {
            continue;
        }
        let Some(unit) = net::ui_unit(guid) else {
            continue;
        };
        let eligible = match mode {
            NearestMode::Enemy => {
                let Some(t) = faction_template(&unit.fields) else {
                    continue;
                };
                let Some(p) = net::ui_self_fields().as_ref().and_then(faction_template) else {
                    continue;
                };
                // The cycle's own gate (`0x6130a3`): our reaction to the held unit at friendly is
                // not kept, so every worse rank is a candidate, the same arm `CanAttack` uses.
                p.reaction_toward(&t) != Reaction::Friendly
            }
            NearestMode::Friend => {
                let Some(t) = faction_template(&unit.fields) else {
                    continue;
                };
                let Some(p) = net::ui_self_fields().as_ref().and_then(faction_template) else {
                    continue;
                };
                t.reaction_toward(&p) == Reaction::Friendly
            }
            NearestMode::PartyMember | NearestMode::RaidMember => party_guids.contains(&guid),
        };
        if !eligible || !names.contains_key(&guid) && mode == NearestMode::PartyMember {
            // Party rows still resolve through the roster even with no name cache entry.
            if !eligible {
                continue;
            }
        }
        let dx = unit.pos[0] - player.pos[0];
        let dy = unit.pos[1] - player.pos[1];
        let dz = unit.pos[2] - player.pos[2];
        rows.push((dx * dx + dy * dy + dz * dz, guid));
    }
    if rows.is_empty() {
        return None;
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let index = rows.iter().position(|(_, g)| *g == current);
    let next = match (index, reverse) {
        (Some(0), true) => rows.len() - 1,
        (Some(i), true) => i - 1,
        (Some(i), false) => (i + 1) % rows.len(),
        (None, true) => rows.len() - 1,
        (None, false) => 0,
    };
    Some(rows[next].1)
}

/// The faction template behind a descriptor, off the handle's own loaded catalog.
pub(crate) fn faction_template(fields: &ObjectFields) -> Option<FactionTemplate> {
    let id = fields.unit_faction_template()?;
    faction_row(id)
}

/// One `FactionTemplate.dbc` row by id, for the arms that name a faction directly - a GameObject's
/// `GAMEOBJECT_FACTION_ID` - rather than through a unit descriptor.
pub(crate) fn faction_row(id: u32) -> Option<FactionTemplate> {
    CATS.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|c| c.factions.as_ref())
            .and_then(|f| f.template(id))
            .cloned()
    })
}

/// The local player's template with the character's race team folded in, the way the client masks
/// a player (`selection_ring::own_template`). Every 1.12 player carries template 35 "Friendly"
/// (group 0, enemy 0), so the bare comparator reads a friendly civilian as Neutral - and
/// `CanAttack` (`< 4` on our reaction) then passes, which gave a plain Stormwind NPC the sword
/// cursor and a right-click swing.
pub(crate) fn player_template(own: &ObjectFields) -> Option<FactionTemplate> {
    CATS.with(|c| {
        let c = c.borrow();
        let factions = c.as_ref()?.factions.as_ref()?;
        crate::selection_ring::own_template(Some(factions), own)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        aura_toggles, container_slot, logout_gate, loot_picks, money_text, Gate, HeldAxes,
        LootPick, LootWindow,
    };
    use crate::net::{BnNetInvItem, BnNetLoot, SlotTemplate};
    use benilla_ui::script::{UiScript, UseFork};

    /// `ui_logout::drain_logout`'s latches, driven the way the reference drives them: a second
    /// ask while the first is unanswered is silent, `ForceLogout` bypasses the bail and leaves
    /// it clear, and every terminal edge rearms.
    #[test]
    fn the_logout_ask_bails_while_one_is_pending_and_every_edge_rearms_it() {
        let mut pending = false;
        let mut quitting = false;
        // The first Logout goes out and latches, without the quit byte.
        assert_eq!(
            logout_gate(false, false, &mut pending, &mut quitting, true, true),
            Gate::Send
        );
        assert!(pending && !quitting);

        // A second ask while the first is unanswered, as a double-clicked rung makes: not one
        // more packet, no error line, and a double-clicked Quit cannot turn a camp into a quit
        // because `0x5ab000` returns before `0x5ab053` stores the byte.
        for _ in 0..60 {
            assert_eq!(
                logout_gate(false, true, &mut pending, &mut quitting, true, true),
                Gate::AlreadyPending
            );
        }
        assert!(pending && !quitting, "the bail touches neither latch");

        // The forced flavour is the escape hatch: it sends and does not move the camp's latch.
        assert_eq!(
            logout_gate(true, false, &mut pending, &mut quitting, true, true),
            Gate::Send
        );
        assert!(pending, "ForceLogout does not set the pending byte");

        // A cancel (`0x5aaf80`, at the ask) disarms, and the next ask is heard again.
        pending = false;
        quitting = false;
        assert_eq!(
            logout_gate(false, false, &mut pending, &mut quitting, true, true),
            Gate::Send
        );
        assert!(pending);

        // A quit stores its byte, which is what makes the answer open the QUIT dialog.
        pending = false;
        assert_eq!(
            logout_gate(false, true, &mut pending, &mut quitting, true, true),
            Gate::Send
        );
        assert!(pending && quitting);

        // No world session, and a dead link: a quit exits with the byte disarmed, a logout is
        // dropped with nothing latched. The bail comes first, so these asks are the ones that
        // got through.
        pending = false;
        assert_eq!(
            logout_gate(false, true, &mut pending, &mut quitting, false, true),
            Gate::QuitNow
        );
        assert!(!quitting, "a quit with nothing to ask does not stay armed");
        pending = false;
        assert_eq!(
            logout_gate(false, false, &mut pending, &mut quitting, false, true),
            Gate::Drop
        );
        assert!(!pending);
        assert_eq!(
            logout_gate(false, true, &mut pending, &mut quitting, true, false),
            Gate::QuitNow
        );
        // A forced logout needs the world session the ask targets.
        assert_eq!(
            logout_gate(true, false, &mut pending, &mut quitting, false, true),
            Gate::Drop
        );
    }

    /// `LogoutState::apply_response`: the server's answer decides which dialog, if any, and a
    /// refusal disarms a pending quit.
    #[test]
    fn the_logout_response_decides_which_dialog_if_any() {
        let mut pending = true;
        let mut quitting = false;
        assert_eq!(
            crate::net::apply_logout_response(0, true, &mut pending, &mut quitting),
            None,
            "an instant logout shows no dialog — the completion follows at once"
        );
        assert!(pending && !quitting);
        assert_eq!(
            crate::net::apply_logout_response(0, false, &mut pending, &mut quitting),
            Some(crate::net::LogoutSignal::Camping)
        );
        assert_eq!(
            crate::net::apply_logout_response(0, false, &mut pending, &mut quitting),
            Some(crate::net::LogoutSignal::Camping),
            "the answer does not consume the latch"
        );

        quitting = true;
        assert_eq!(
            crate::net::apply_logout_response(0, false, &mut pending, &mut quitting),
            Some(crate::net::LogoutSignal::Quiting),
            "a quit says so"
        );

        // In combat: the error line, and the quit is disarmed so a later logout cannot exit.
        assert_eq!(
            crate::net::apply_logout_response(1, false, &mut pending, &mut quitting),
            Some(crate::net::LogoutSignal::Refused)
        );
        assert!(!quitting);
        assert!(
            !pending,
            "the refusal arm clears the pending byte — otherwise a logout refused in combat \
             would never be retryable"
        );
    }

    /// The active-action predicate (`0x4e55f0`): only a spell that names an `ActiveIconID` and
    /// whose own aura is live with the cancelable bit toggles — the mount's second press.
    #[test]
    fn only_a_live_cancelable_active_icon_spell_cancels_on_repress() {
        use benilla_protocol::messages::ObjectFields;
        // Raw indices: `UNIT_FIELD_AURA` 47, `UNIT_FIELD_AURAFLAGS` 95 (a nibble per slot).
        let mounted = ObjectFields::from_pairs(&[(47u16, 458), (95, 0xf)]);
        let uncancelable = ObjectFields::from_pairs(&[(47u16, 458), (95, 0xe)]);
        let another = ObjectFields::from_pairs(&[(47u16, 470), (95, 0xf)]);
        assert!(
            aura_toggles(122, 458, Some(&mounted)),
            "the mount's own live cancelable aura"
        );
        assert!(!aura_toggles(0, 458, Some(&mounted)), "no ActiveIconID");
        assert!(
            !aura_toggles(122, 458, Some(&uncancelable)),
            "live but not cancelable"
        );
        assert!(
            !aura_toggles(122, 458, Some(&another)),
            "another spell's aura"
        );
        assert!(!aura_toggles(122, 458, None));
    }

    #[test]
    fn a_and_d_turn_until_the_look_channel_is_held() {
        let mut held = HeldAxes::default();
        held.turn_left = true;
        held.turn_right = true;
        assert_eq!(held.axes(false), (0.0, 0.0, 0.0), "A+D cancel");
        held.turn_right = false;
        assert_eq!(held.axes(false), (0.0, 0.0, 1.0), "A turns left");
        // `0x7c5360`: with the right button's channel held the same key strafes
        // left and no keyboard turn runs.
        assert_eq!(held.axes(true), (0.0, -1.0, 0.0), "A strafes left");
        held.turn_left = false;
        held.strafe_right = true;
        assert_eq!(held.axes(true), (0.0, 1.0, 0.0), "D strafes right");
        assert_eq!(held.axes(false), (0.0, 1.0, 0.0), "Q/E strafe either way");
    }

    fn window() -> LootWindow {
        LootWindow {
            guid: 7,
            coin: true,
            slots: vec![0, 1, 2],
            picks: Vec::new(),
            last: None,
            opened: false,
            released: false,
        }
    }

    fn wire(gold: u32, slots: &[u8]) -> BnNetLoot {
        let mut wire = BnNetLoot {
            guid: 7,
            gold,
            ..Default::default()
        };
        for &slot in slots {
            wire.items[wire.count as usize].slot = slot;
            wire.items[wire.count as usize].item_id = 100 + u32::from(slot);
            wire.count += 1;
        }
        wire
    }

    /// The window's rows hold still: a taken row is a gap at its own place, so the rows below it
    /// keep their indices and `GetNumLootItems` (`LootFrame.lua:132`) never moves.
    #[test]
    fn a_taken_row_keeps_its_place_in_the_layout() {
        let w = window();
        assert_eq!(
            loot_picks(&w, &wire(45, &[0, 1, 2])),
            vec![
                Some(LootPick::Coin),
                Some(LootPick::Item(0)),
                Some(LootPick::Item(1)),
                Some(LootPick::Item(2))
            ]
        );
        // The middle row taken: its slot is gone from the response, the layout is not.
        assert_eq!(
            loot_picks(&w, &wire(45, &[0, 2])),
            vec![
                Some(LootPick::Coin),
                Some(LootPick::Item(0)),
                None,
                Some(LootPick::Item(2))
            ]
        );
        // Coin taken last, every item gone: four gaps, not a shorter list.
        assert_eq!(loot_picks(&w, &wire(0, &[])), vec![None, None, None, None]);
        let mut no_coin = window();
        no_coin.coin = false;
        assert_eq!(
            loot_picks(&no_coin, &wire(45, &[])),
            vec![None, None, None],
            "a window opened without gold has no coin row"
        );
    }

    /// The coin row's words come off the player's own `GlobalStrings`; a bare VM has none, so the
    /// enUS words stand in (`ui_loot`'s `format_money`).
    #[test]
    fn the_coin_row_reads_money_words() {
        let script = UiScript::new().unwrap();
        assert_eq!(money_text(&script, 0), "0 Copper");
        assert_eq!(money_text(&script, 45), "45 Copper");
        assert_eq!(money_text(&script, 12345), "1 Gold 23 Silver 45 Copper");
        assert_eq!(money_text(&script, 20000), "2 Gold");
    }

    /// A bag slot's right-click takes the equip arm only for a cached template that names an
    /// inventory type and no `StartQuest` (`0x4fa3bd`); a template still in flight is the plain
    /// arm, which is what made the bag's right-click send a use instead of an equip.
    #[test]
    fn a_bag_slot_equips_by_its_cached_template() {
        let mut item = BnNetInvItem {
            entry: 4825,
            ..Default::default()
        };
        item.info.inventory_type = 17;
        let template = |start_quest| {
            Some(SlotTemplate {
                class: 2,
                start_quest,
                use_spell: 0,
                bar_placeable: true,
                consumable: false,
                spell_0: false,
            })
        };
        assert_eq!(
            container_slot(&item, None, false, template(0)).use_fork,
            UseFork::Equip,
            "a two-handed weapon with no quest starter"
        );
        assert_eq!(
            container_slot(&item, None, false, template(7)).use_fork,
            UseFork::Plain,
            "an equippable quest starter offers its quest instead"
        );
        assert_eq!(
            container_slot(&item, None, false, None).use_fork,
            UseFork::Plain,
            "the template has not answered"
        );
        item.info.inventory_type = 0;
        assert_eq!(
            container_slot(&item, None, false, template(0)).use_fork,
            UseFork::Plain,
            "no inventory type: not equippable"
        );
        // The class rides with the fork for the use gates and the projectile arm (`0x5e1704`).
        assert_eq!(
            container_slot(&item, None, false, template(0)).item_class,
            Some(2)
        );
        assert_eq!(container_slot(&item, None, false, None).item_class, None);
        // The template's use facts ride with the slot, as the reference's cached row carries them:
        // `PlaceAction` reads `bar_placeable` (`0x4e6571`) and the bar's count `IsConsumableAction`
        // (`0x4e5250`), and the dispatcher's gates read the ON_USE spell.
        let potion = container_slot(
            &item,
            None,
            false,
            Some(SlotTemplate {
                class: 0,
                start_quest: 0,
                use_spell: 440,
                bar_placeable: true,
                consumable: true,
                spell_0: true,
            }),
        );
        assert_eq!(potion.use_spell, 440);
        assert!(potion.bar_placeable);
        assert!(potion.consumable);
        assert!(potion.spell_0);
    }
}
