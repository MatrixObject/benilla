//! Network middle layer: realmd logon + world session on a worker thread.
//!
//! The client's networking lives in the app crate; this
//! module carries the same `benilla-protocol` session over a plain TCP socket
//! so the UE host can log in, list characters and enter the world without
//! linking the app. Everything below is blocking socket work on its own
//! thread: the game thread only reads the shared status / event queue, which
//! keeps frame times flat.
//!
//! The UE side declares these as `extern "C"`:
//! bn_net_connect(host, user, pass) -> 1 when the worker started
//! bn_net_status -> stage code (see ST_*)
//! bn_net_char_count / bn_net_char(i, out)
//! bn_net_enter(guid)
//! bn_net_send(kind, a, b, text)
//! bn_net_group(out) -> 1 while in a group / invite pending
//! bn_net_event(buf, cap) -> bytes popped (0 = empty)
//! bn_net_disconnect

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use benilla_protocol::messages::opcode as MOVE_OP;
use benilla_protocol::messages::{
    AttackSwingError, AttackerState, CastOutcome, CharCreateReq, ItemInfo, JumpInfo, LevelUpInfo,
    LootAllPassed, LootRoll, LootRollWon, LootStartRoll, MirrorTimerStart, MonsterMoveFacing,
    Object, ObjectFields, ObjectType, ServerPacket, TradeItem, TradeStatus, TradeStatusExtended,
    WhoRequest, BAG_PLAYER_INVENTORY, CHAR_CREATE_SUCCESS, CHAR_DELETE_SUCCESS, SLOT_PACK_FIRST,
    TRADE_SLOT_COUNT,
};
// The client's own glue laws, read rather than re-typed: which dialog a realmd answer opens, which
// address a logon dials, how long a realm-list query waits, and the status codes a failure names.
use benilla_app::{
    logon_disconnect_dialog, logon_refusal_dialog, realmlist_address, REALM_REFRESH_TIMEOUT,
    STATUS_CHAR_LIST_FAILED, STATUS_FAILED_TO_CONNECT, STATUS_REALM_LIST_FAILED,
    STATUS_REALM_LIST_REALM_NOT_FOUND,
};
// The server-authored path walk: benilla's own sampler, shared with the Bevy client.
use benilla_protocol::motion::{monster_move_spline, Spline};
use benilla_protocol::{Character, RealmInfo, SessionEvent, WorldConnectEvent, WorldSession};
use benilla_ui::script::ScriptValue;

#[path = "go_interact.rs"]
mod go_interact;

/// Stage codes returned by `bn_net_status`.
pub const ST_IDLE: u32 = 0;
pub const ST_CONNECTING: u32 = 1;
pub const ST_LOGON_OK: u32 = 2;
pub const ST_WORLD_CONNECTING: u32 = 3;
/// Authenticated world link; the roster has been read (`bn_net_char_*`).
pub const ST_CHARS: u32 = 4;
pub const ST_ENTERING: u32 = 5;
pub const ST_IN_WORLD: u32 = 6;
/// Terminal failure; the last event line says why.
pub const ST_FAILED: u32 = 100;

/// A menu failure, in the reference's own terms: the status dialog's button set (`which`) with
/// either its stock `L*` key — `CGlueMgr`'s `LOGIN_*` table (`0x836b78`) or its `ClientServices`
/// status table (`0x85cae8`) — or the words a server itself wrote, which the reference quotes raw.
#[derive(Clone)]
pub(crate) enum MenuFailure {
    Key(&'static str, &'static str),
    Raw(&'static str, String),
    /// The link died rather than being refused: `DISCONNECTED_FROM_SERVER`, which the stock
    /// `GlueParent.lua` answers by returning to the login screen and showing its `DISCONNECTED`
    /// dialog.
    Disconnected,
}

/// `CGlueMgr`'s failure arm (`0x46bea7`): the `OKAY` dialog with the status's stock key.
pub(crate) fn status_failure(status: u8) -> MenuFailure {
    MenuFailure::Key(
        "OKAY",
        benilla_ui::script::glue_status_key(i32::from(status)),
    )
}

/// The protocol error of type `E` anywhere in an `anyhow` chain: `benilla-protocol` wraps each
/// reply in `.context(...)`, so a plain downcast of the outermost error never sees the refusal.
fn cause<'a, E>(err: &'a anyhow::Error) -> Option<&'a E>
where
    E: std::error::Error + 'static,
{
    err.chain().find_map(|c| c.downcast_ref::<E>())
}

/// `0x46b140` over a realmd refusal, through benilla-app's `logon_refusal_dialog`: the stock
/// `LOGIN_*` key, or `None` for the proof's 0x0A, which the reference reports nowhere (`0x5bada2`)
/// and whose dialog therefore stands.
fn logon_failure(err: &anyhow::Error) -> Option<MenuFailure> {
    match cause::<benilla_protocol::AuthReject>(err) {
        Some(r) => {
            logon_refusal_dialog(r.code, r.reply).map(|(which, key)| MenuFailure::Key(which, key))
        }
        // No realmd byte at all: the link died, which is `on_failed`'s other arm. Read the dialog
        // from that law rather than naming a key here.
        None => logon_disconnect_dialog().map(|(which, key)| MenuFailure::Key(which, key)),
    }
}

/// `SMSG_CHARACTER_LOGIN_FAILED`'s byte as the reference's status (`0x5aad70`, jump table
/// `0x5aae08`): a 1-based index onto `0x3e 0x3f 0x40 0x42 0x43 0x44`, every other byte the default
/// arm's `CHAR_LOGIN_FAILED` (`0x5aadf7`).
fn char_login_status(result: u8) -> u8 {
    match result {
        1..=3 => 0x3d + result,
        4..=6 => 0x3e + result,
        _ => 0x41,
    }
}

/// The world server's answer: its `SMSG_AUTH_RESPONSE` byte as a status key, its own Warden words
/// (`fail_terminal`, no reference status), else a dial that got no reply.
fn world_failure(err: &anyhow::Error) -> MenuFailure {
    if let Some(r) = cause::<benilla_protocol::WorldAuthReject>(err) {
        return status_failure(r.code);
    }
    if let Some(w) = cause::<benilla_protocol::WardenRequired>(err) {
        return MenuFailure::Raw("OKAY", w.to_string());
    }
    status_failure(STATUS_FAILED_TO_CONNECT)
}

/// The roster's failure: the server's Warden words, else the query failing (`0x5ab300`).
fn roster_failure(err: &anyhow::Error) -> MenuFailure {
    if let Some(w) = cause::<benilla_protocol::WardenRequired>(err) {
        return MenuFailure::Raw("OKAY", w.to_string());
    }
    status_failure(STATUS_CHAR_LIST_FAILED)
}

/// The failure the glue screen turns into its next status dialog.
fn report(sh: &Shared, f: MenuFailure) {
    *sh.menu_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// The stream died with no server answer behind it: `DISCONNECTED_FROM_SERVER`.
fn disconnected(sh: &Shared) {
    report(sh, MenuFailure::Disconnected);
}

/// One `SMSG_CHAR_ENUM` entry as the host renders it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetChar {
    pub guid: u64,
    /// NUL-terminated UTF-8 (the client's own roster names are ASCII).
    pub name: [c_char; 32],
    pub race: u8,
    pub class: u8,
    pub gender: u8,
    pub level: u8,
    /// `AreaTable.dbc` zone id and the map id the character logged out on.
    pub map: u32,
    pub zone: u32,
    /// `ItemDisplayInfo.dbc` ids in the enum's equipment order (head.. tabard);
    /// 0 = empty slot. This is what the dress-up pass needs to show the gear
    /// on the character-select model.
    pub equip_display: [u32; 19],
    /// `InventoryType` per slot, same order.
    pub equip_inv: [u8; 19],
    /// `PLAYER_FLAGS`-style character flags (`CHARACTER_FLAG_*`): the select
    /// build drops slot 0 under `HIDE_HELM` (0x400) and slot 14 under
    /// `HIDE_CLOAK` (0x800) (`0x472c15`, `0x472c25`).
    pub flags: u32,
    /// `PLAYER_BYTES`/`PLAYER_BYTES_2` customization: the CharSections
    /// compositor's input, so a character-select preview can dress the body.
    pub skin: u8,
    pub face: u8,
    pub hair_style: u8,
    pub hair_color: u8,
    pub facial_hair: u8,
}

impl Default for BnNetChar {
    fn default() -> Self {
        Self {
            guid: 0,
            name: [0; 32],
            race: 0,
            class: 0,
            gender: 0,
            level: 0,
            map: 0,
            zone: 0,
            equip_display: [0; 19],
            equip_inv: [0; 19],
            flags: 0,
            skin: 0,
            face: 0,
            hair_style: 0,
            hair_color: 0,
            facial_hair: 0,
        }
    }
}

/// The logged-in player's own descriptor state, rebuilt from the object stream.
///
/// Positions are raw WoW yards (X east, Y north, Z up); the host converts to
/// its own axes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetPlayer {
    pub guid: u64,
    /// The character's `SMSG_CHAR_ENUM` map id (0 Eastern Kingdoms, 1 Kalimdor,
    /// other values are instanced maps the host cannot stream).
    pub map: u32,
    pub level: u32,
    pub health: u32,
    pub max_health: u32,
    pub mana: u32,
    pub max_mana: u32,
    pub xp: u32,
    pub next_xp: u32,
    pub money: u32,
    pub target: u64,
    pub mount: u32,
    pub combo: u8,
    pub dead: u8,
    /// `PLAYER_FLAGS & 0x10`: released as a spirit. The reference's FFXDeath gate and the
    /// body's CharProc nodes; `dead` alone also covers a corpse that has not released.
    pub ghost: u8,
    /// Number of non-empty `PLAYER_QUEST_LOG` slots, and the slots themselves
    /// (`quest_state` is `QUEST_STATE_COMPLETE`/`FAIL`, 0 in progress).
    pub quest_count: u32,
    pub quest_id: [u32; 20],
    pub quest_state: [u8; 20],
    /// Live `UNIT_FIELD_AURA` slots (buffs 0-31, debuffs 32-47), ascending
    /// slot: spell id, stack count and the descriptor slot the aura sits in.
    pub aura_count: u32,
    pub aura_slot: [u8; 48],
    pub aura_spell: [u32; 48],
    pub aura_stacks: [u8; 48],
    /// Primary stats after buffs, 0 Str, 1 Agi, 2 Sta, 3 Int, 4 Spi; plus the
    /// melee numbers the character sheet shows.
    pub stat: [u32; 5],
    pub armor: i32,
    pub attack_power: i32,
    pub damage_min: f32,
    pub damage_max: f32,
    pub attack_time: u32,
    pub pos: [f32; 3],
    pub facing: f32,
}

/// One `CMD_REALM_LIST` row as the host draws the server picker.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetRealm {
    /// `host:port` of the world server, as the client would dial it.
    pub address: [c_char; 128],
    /// NUL-terminated UTF-8 realm name.
    pub name: [c_char; 64],
    /// This account's character count there, shown as `"(3)"`.
    pub characters: u8,
    /// The realm type (a `Cfg_Configs.dbc` row index, not a fixed enum).
    pub realm_type: u32,
    /// The realm flags the client holds (0x01 invalid, 0x02 offline, 0x04,
    /// plus the 0x20/0x40/0x80 Recommended/New/Full bits).
    pub flags: u8,
}

impl Default for BnNetRealm {
    fn default() -> Self {
        Self {
            address: [0; 128],
            name: [0; 64],
            characters: 0,
            realm_type: 0,
            flags: 0,
        }
    }
}

impl Default for BnNetPlayer {
    fn default() -> Self {
        Self {
            guid: 0,
            map: 0,
            level: 0,
            health: 0,
            max_health: 0,
            mana: 0,
            max_mana: 0,
            xp: 0,
            next_xp: 0,
            money: 0,
            target: 0,
            mount: 0,
            combo: 0,
            dead: 0,
            ghost: 0,
            quest_count: 0,
            quest_id: [0; 20],
            quest_state: [0; 20],
            aura_count: 0,
            aura_slot: [0; 48],
            aura_spell: [0; 48],
            aura_stacks: [0; 48],
            stat: [0; 5],
            armor: 0,
            attack_power: 0,
            damage_min: 0.0,
            damage_max: 0.0,
            attack_time: 0,
            pos: [0.0; 3],
            facing: 0.0,
        }
    }
}

/// One object from the world stream, as the host may want to draw it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetUnit {
    pub guid: u64,
    /// [`ObjectType`] as a byte: 1 item, 2 container, 3 unit, 4 player,
    /// 5 gameobject, 6 dynamicobject, 7 corpse, 0 plain object.
    pub kind: u8,
    pub level: u32,
    pub display_id: i32,
    pub health: u32,
    pub max_health: u32,
    pub target: u64,
    pub mount: u32,
    pub dead: u8,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub facing: f32,
    /// Player appearance (kind 4 only; zero for creatures): `UNIT_FIELD_BYTES_0`
    /// race/gender and the `PLAYER_BYTES` skin/face/hair/color plus `PLAYER_BYTES_2`
    /// facial hair, which drive the CharSections atlas.
    pub race: u8,
    pub sex: u8,
    pub skin: u8,
    pub face: u8,
    pub hair: u8,
    pub hair_color: u8,
    pub facial: u8,
    /// Public worn equipment resolved to `ItemDisplayInfo` ids in
    /// `SMSG_CHAR_ENUM` equipment order (head..tabard); 0 = empty / unknown
    /// (`Item.dbc` maps `PLAYER_VISIBLE_ITEM_<slot>_0` entries to displays).
    pub visible_display: [u32; 19],
    /// `OBJECT_FIELD_ENTRY`: the item entry or the creature template entry.
    pub entry: u32,
    /// Creature template rank: 0 normal, 1 elite, 2 rare-elite, 3 world boss,
    /// 4 rare. Filled from the creature-query cache (0 until it answers).
    pub rank: u32,
    /// `CreatureType.dbc` id (0 until the template answers).
    pub creature_type: u32,
    /// NUL-terminated UTF-8 creature name; empty until the query answers.
    pub name: [c_char; 64],
    /// The unit's own gait, as the native client picks it from the server's
    /// `SMSG_MONSTER_MOVE`: AnimationData id 0 Stand, 4 Walk, 5 Run. `run_mode`
    /// is `SPLINEFLAG_RUNMODE` (clear = `MOVEFLAG_WALK_MODE`), and only the
    /// spline's live window plays a gait; once it ends the unit stands.
    pub anim: u32,
    /// `UNIT_NPC_FLAGS`: the services this unit offers, in the 1.12 numbering
    /// (`crates/benilla-app/src/target/cursor_mode.rs`): 0x1 gossip, 0x2 quest
    /// giver, 0x4 vendor, 0x8 flightmaster, 0x80 innkeeper, 0x4000 repair. The
    /// client gates `CanMerchantRepair` (`0x4fadb0`) on the repair bit and the
    /// merchant window on the vendor bit. Past NPC-service range the server
    /// refuses `CMSG_LIST_INVENTORY` with `SMSG_SELL_ITEM`/`CANT_FIND_VENDOR`
    /// (vmangos "not found or you can't interact with him", 3D distance).
    pub npc_flags: u32,
    /// A dead unit whose `UNIT_DYNAMIC_FLAGS` bit 0 is set: the corpse still holds
    /// loot, so the reference's corpse sparkle is armed (`0x5d6e30`/`0x600640`,
    /// "HARDCODED Loot Art" at attach `0x13`) until the server clears the bit.
    pub lootable: u8,
    /// A GameObject's placement quaternion (`GAMEOBJECT_ROTATION`, x/y/z/w). The model is
    /// authored upright and only this rotation lays a wall plaque flat; the movement block's
    /// facing cannot express that tilt. Zero for every other kind.
    pub quat: [f32; 4],
    /// `OBJECT_FIELD_SCALE_X`, the render scale the reference multiplies the model by (a
    /// GameObject's template `size` lands here). 1.0 for every other kind.
    pub scale: f32,
}

impl Default for BnNetUnit {
    fn default() -> Self {
        Self {
            guid: 0,
            kind: 0,
            level: 0,
            display_id: 0,
            health: 0,
            max_health: 0,
            target: 0,
            mount: 0,
            dead: 0,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            facing: 0.0,
            race: 0,
            sex: 0,
            skin: 0,
            face: 0,
            hair: 0,
            hair_color: 0,
            facial: 0,
            visible_display: [0; 19],
            entry: 0,
            rank: 0,
            creature_type: 0,
            name: [0; 64],
            anim: 0,
            npc_flags: 0,
            lootable: 0,
            quat: [0.0; 4],
            scale: 1.0,
        }
    }
}

/// `GAMEOBJECT_TYPE_TEXT`: the readable plaque/book type whose page chain the stock
/// `ItemTextFrame` paints.
pub(crate) const GO_TYPE_TEXT: u32 = 9;

/// `GAMEOBJECT_TYPE_MAILBOX`: the use handler (`0x5f6820`) opens the window locally and sends no
/// `CMSG_GAMEOBJ_USE`; the list comes from `CheckInbox`'s `CMSG_GET_MAIL_LIST`.
pub(crate) const GO_TYPE_MAILBOX: u32 = 19;

/// A GameObject template's read-only facts: the lock slot plus the type and first page a
/// readable plaque opens from (the reference reads `data[0]` for `GAMEOBJECT_TYPE_TEXT`).
#[derive(Clone, Default)]
pub(crate) struct GoTemplate {
    pub lock_id: u32,
    pub type_id: u32,
    pub page_id: u32,
    /// The template's highlight column, which `0x621b00(type, semantic 0x12)` resolves: `data[1]`
    /// for GENERIC(5) and `data[19]` for CAPTURE_POINT(29). It is that type's mouseover-eligibility
    /// answer (`0x5f4830`, `0x5f6d80`), so a signpost with it clear is never hovered at all.
    pub highlight: bool,
    pub name: String,
}

/// One item template, cached from `SMSG_ITEM_QUERY_SINGLE_RESPONSE` (1.12 ships
/// no Item.dbc, so the server response is the only source of names/quality).
struct ItemTemplate {
    name: String,
    display_id: u32,
    quality: u32,
    inventory_type: u32,
    item_level: u32,
    required_level: u32,
    sell_price: u32,
    buy_price: u32,
    stackable: u32,
    class: u32,
    subclass: u32,
    bag_family: u32,
    max_durability: u32,
    /// `item_template.startquest`: a quest starter takes the quest arm of `UseContainerItem`
    /// ahead of the equip one (`0x4fa3bd`), so an equippable quest item never auto-equips.
    start_quest: u32,
    /// `item_template.material`: the swing and draw sound's key.
    material: u32,
    /// `item_template.sheath`: where a stowed version of this item hangs.
    sheath: u32,
    /// The whole response row: what the VM's item-tooltip builder reads beyond the
    /// fields above (stats, damage, spells, bonding, requirements), as the
    /// reference keeps one item cache for every consumer (`0x5d8b00`).
    info: Box<ItemInfo>,
}

/// `Bag` sentinel of an equipped-slot row: inventory slot 0..18 is the player's
/// own equipment array, the same 0xFF the client passes to `CMSG_USE_ITEM`.
pub const BAG_EQUIPPED: u8 = 0xFF;

/// One item template as the host reads it (`bn_net_item_info`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetItemInfo {
    pub entry: u32,
    pub display_id: u32,
    pub quality: u32,
    pub inventory_type: u32,
    pub item_level: u32,
    pub required_level: u32,
    pub sell_price: u32,
    pub buy_price: u32,
    pub stackable: u32,
    pub class: u32,
    pub subclass: u32,
    pub bag_family: u32,
    pub max_durability: u32,
    /// NUL-terminated UTF-8 template name; empty until the query answers.
    pub name: [c_char; 96],
}

impl Default for BnNetItemInfo {
    fn default() -> Self {
        Self {
            entry: 0,
            display_id: 0,
            quality: 0,
            inventory_type: 0,
            item_level: 0,
            required_level: 0,
            sell_price: 0,
            buy_price: 0,
            stackable: 0,
            class: 0,
            subclass: 0,
            bag_family: 0,
            max_durability: 0,
            name: [0; 96],
        }
    }
}

/// One occupied inventory slot: where it sits, which item object fills it, and
/// the template fields the host draws with.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetInvItem {
    pub guid: u64,
    pub entry: u32,
    /// [`BAG_EQUIPPED`], 0 (backpack) or an equipped-bag slot 19..22. Feed this
    /// straight back to `bn_net_send` kinds 11/12.
    pub bag: u8,
    /// Equipment index (0..18) or slot inside the bag.
    pub slot: u8,
    pub count: u32,
    pub durability: u32,
    pub max_durability: u32,
    pub info: BnNetItemInfo,
}

impl Default for BnNetInvItem {
    fn default() -> Self {
        Self {
            guid: 0,
            entry: 0,
            bag: 0,
            slot: 0,
            count: 0,
            durability: 0,
            max_durability: 0,
            info: BnNetItemInfo::default(),
        }
    }
}

/// One creature template from `SMSG_CREATURE_QUERY_RESPONSE`: the name and rank
/// the target frame needs (elite/boss styling), plus the type word.
#[derive(Clone)]
pub(crate) struct CreatureTemplateLite {
    pub(crate) name: String,
    pub(crate) subname: String,
    pub(crate) creature_type: u32,
    pub(crate) rank: u32,
    pub(crate) civilian: bool,
    pub(crate) racial_leader: bool,
    /// `CreatureTemplate` `type_flags`; bit 0x8 is `DO_NOT_PLAY_WOUND_ANIM`, which refuses the
    /// wound flinch and the parry (`0x60ea9f`, `0x60ec1f`).
    pub(crate) type_flags: u32,
}

/// One quest objective from `SMSG_QUEST_QUERY_RESPONSE`: the template arrays the
/// quest log's leaderboard reads.
#[derive(Clone, Default)]
pub(crate) struct QuestObjectiveLite {
    /// A creature entry, else a GameObject entry with bit `0x8000_0000`.
    pub creature_or_go: u32,
    pub required_count: u32,
    pub item_id: u32,
    pub item_count: u32,
    /// The objective's override text (empty when the name comes from the cache).
    pub text: String,
}

/// One quest template from `SMSG_QUEST_QUERY_RESPONSE` (the quest log's detail
/// view: the descriptors only carry ids and counters).
#[derive(Clone)]
pub(crate) struct QuestTemplateLite {
    pub level: u32,
    pub zone: i32,
    /// `QuestInfo.dbc`'s row id, which the quest log's tag name resolves through.
    pub quest_type: u32,
    pub money: i32,
    pub flags: u32,
    pub title: String,
    pub objectives: String,
    pub details: String,
    pub end_text: String,
    pub src_item_id: u32,
    pub reward_spell: u32,
    pub objective_rows: Vec<QuestObjectiveLite>,
    pub rewards: [(u32, u32); 4],
    pub choices: [(u32, u32); 6],
}

/// One quest template as the host reads it (`bn_net_quest_info`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetQuestInfo {
    pub quest_id: u32,
    pub level: u32,
    pub zone: i32,
    pub money: i32,
    pub flags: u32,
    /// NUL-terminated UTF-8; pipe characters are flattened to '/' on the event
    /// line, the struct itself keeps the original text.
    pub title: [c_char; 96],
    pub objectives: [c_char; 512],
    pub details: [c_char; 512],
}

impl Default for BnNetQuestInfo {
    fn default() -> Self {
        Self {
            quest_id: 0,
            level: 0,
            zone: 0,
            money: 0,
            flags: 0,
            title: [0; 96],
            objectives: [0; 512],
            details: [0; 512],
        }
    }
}

/// One occupied action-bar slot (`SMSG_ACTION_BUTTONS`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetAction {
    pub slot: u8,
    /// `ActionButtonType`: 0x00 spell, 0x40 macro, 0x80 item.
    pub kind: u8,
    pub action: u32,
}

impl Default for BnNetAction {
    fn default() -> Self {
        Self {
            slot: 0,
            kind: 0,
            action: 0,
        }
    }
}

/// One loot-window row (`SMSG_LOOT_RESPONSE` items).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetLootItem {
    pub slot: u8,
    /// `LootSlotType`: 0 lootable, 1 rolling, 2 master, 3 locked, 4 owner.
    pub slot_type: u8,
    pub item_id: u32,
    pub count: u32,
    /// `item_template.display_id`; the host resolves the icon through
    /// `ItemDisplayInfo.dbc`.
    pub display_info_id: u32,
}

impl Default for BnNetLootItem {
    fn default() -> Self {
        Self {
            slot: 0,
            slot_type: 0,
            item_id: 0,
            count: 0,
            display_info_id: 0,
        }
    }
}

/// The open loot window (0 rows / guid 0 = closed).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetLoot {
    pub guid: u64,
    pub gold: u32,
    pub count: u32,
    pub items: [BnNetLootItem; 16],
}

impl Default for BnNetLoot {
    fn default() -> Self {
        Self {
            guid: 0,
            gold: 0,
            count: 0,
            items: [BnNetLootItem::default(); 16],
        }
    }
}

/// One questgiver menu row (`SMSG_GOSSIP_MESSAGE` quests / `SMSG_QUESTGIVER_QUEST_LIST`);
/// `icon` is a `dialog_status` value (5 available, 3 incomplete, 4/6/7 reward).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetGiverQuest {
    pub quest_id: u32,
    pub icon: u32,
    pub level: u32,
    pub title: [c_char; 96],
}

impl Default for BnNetGiverQuest {
    fn default() -> Self {
        Self {
            quest_id: 0,
            icon: 0,
            level: 0,
            title: [0; 96],
        }
    }
}

/// One row of a vendor's stock as the host draws it (`SMSG_LIST_INVENTORY`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetVendorRow {
    /// 1-based list position on the wire (not a `CMSG_BUY_ITEM` argument).
    pub slot: u32,
    /// `item_template` entry; resolve the icon through `bn_net_item_info`.
    pub entry: u32,
    /// `item_template.display_id` as the server reports it (0 = unknown).
    pub display_id: u32,
    /// Remaining stock (0 = sold out); `u32::MAX` = unlimited.
    pub count: u32,
    /// Buy price in copper, reputation-discounted by the server.
    pub price: u32,
    /// Max durability of the item on purchase (0 = no durability).
    pub max_durability: u32,
    /// Copies one purchase grants (`item_template.buy_count`).
    pub buy_count: u32,
}

impl Default for BnNetVendorRow {
    fn default() -> Self {
        Self {
            slot: 0,
            entry: 0,
            display_id: 0,
            count: 0,
            price: 0,
            max_durability: 0,
            buy_count: 0,
        }
    }
}

/// The open vendor/shop window (0 rows / guid 0 = closed).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetVendor {
    /// `guid != 0` = a stock list is showing for this vendor.
    pub guid: u64,
    pub count: u32,
    pub rows: [BnNetVendorRow; 128],
}

impl Default for BnNetVendor {
    fn default() -> Self {
        Self {
            guid: 0,
            count: 0,
            rows: [BnNetVendorRow::default(); 128],
        }
    }
}

/// The open trainer's list, as `SMSG_TRAINER_LIST` (`0x01B1`) left it: the reference keeps the
/// reply in the client's trainer cache and the UI reads it through the verbs, so the window's
/// state is exactly the answer — guid 0 is closed. Only the DLL's own feed reads it, so the rows
/// stay the protocol's `Vec` rather than a fixed host-facing record.
#[derive(Clone, Debug, Default)]
pub(crate) struct BnNetTrainer {
    /// The trainer's guid, 0 when no list is showing.
    pub(crate) guid: u64,
    /// `TrainerType`: 0 class, 1 mount, 2 tradeskill, 3 pet.
    pub(crate) trainer_type: u32,
    /// The answer's greeting line.
    pub(crate) greeting: String,
    /// The wire rows, in the answer's order.
    pub(crate) services: Vec<benilla_protocol::messages::TrainerSpell>,
    /// A list arrived and the feed has not yet run its per-list reset.
    pub(crate) fresh_list: bool,
}

/// One selectable reward on a questgiver panel (`ItemDisplayInfo` id included
/// so the host can paint the icon).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetGiverReward {
    pub item_id: u32,
    pub count: u32,
    pub display_id: u32,
}

impl Default for BnNetGiverReward {
    fn default() -> Self {
        Self {
            item_id: 0,
            count: 0,
            display_id: 0,
        }
    }
}

/// The open questgiver window: mode 0 closed, 1 quest menu, 2 accept panel,
/// 3 progress panel, 4 reward panel.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetGiver {
    pub npc: u64,
    pub mode: u32,
    pub quest_id: u32,
    pub auto_finish: u32,
    /// Signed: negative when the quest costs money.
    pub money: i32,
    /// `SMSG_QUESTGIVER_REQUEST_ITEMS.is_complete`: the reward panel may be used.
    pub can_complete: u32,
    pub quest_count: u32,
    pub quests: [BnNetGiverQuest; 24],
    /// The reward choices (`QuestGiverChoices` / `QUEST_REWARD_CHOICES_COUNT` 6).
    pub choice_count: u32,
    pub choices: [BnNetGiverReward; 6],
    pub title: [c_char; 96],
    pub body: [c_char; 1024],
    pub objectives: [c_char; 512],
}

impl Default for BnNetGiver {
    fn default() -> Self {
        Self {
            npc: 0,
            mode: 0,
            quest_id: 0,
            auto_finish: 0,
            money: 0,
            can_complete: 0,
            quest_count: 0,
            quests: [BnNetGiverQuest::default(); 24],
            choice_count: 0,
            choices: [BnNetGiverReward::default(); 6],
            title: [0; 96],
            body: [0; 1024],
            objectives: [0; 512],
        }
    }
}

/// Copy `src` into a NUL-terminated fixed buffer (truncating on a char boundary).
fn put_str<const N: usize>(dst: &mut [c_char; N], src: &str) {
    let mut cut = src.len().min(N - 1);
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    for (i, b) in src.as_bytes()[..cut].iter().enumerate() {
        dst[i] = *b as c_char;
    }
}

/// An observed cast in progress (`SMSG_SPELL_START`.. `SMSG_SPELL_GO`).
struct CastState {
    spell_id: u32,
    started: Instant,
    duration_ms: u32,
    target: u64,
}

/// One active cast bar as the host draws it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetCast {
    pub caster: u64,
    pub spell_id: u32,
    pub duration_ms: u32,
    /// Time already spent, clamped to `duration_ms`.
    pub elapsed_ms: u32,
    pub target: u64,
}

impl Default for BnNetCast {
    fn default() -> Self {
        Self {
            caster: 0,
            spell_id: 0,
            duration_ms: 0,
            elapsed_ms: 0,
            target: 0,
        }
    }
}

/// Party roster width the host lays out (self excluded: the HUD already draws
/// the player's own frame).
pub const BN_PARTY_SLOTS: usize = 4;

/// One `SMSG_GROUP_LIST` row as the host draws it (`SMSG_PARTY_MEMBER_STATS`
/// patches the live fields in place).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetPartyMember {
    pub guid: u64,
    /// NUL-terminated UTF-8; the client's roster names are ASCII.
    pub name: [c_char; 64],
    pub level: u32,
    /// `AreaTable.dbc` zone id from the last full stats update.
    pub zone: u32,
    /// 0/1: the list row says the member is present (`listed_online`).
    pub online: u32,
    pub leader: u32,
    pub dead: u32,
    pub health: u32,
    pub max_health: u32,
    pub power: u32,
    pub max_power: u32,
    /// 0 mana, 1 rage, 2 focus, 3 energy.
    pub power_type: u32,
}

impl Default for BnNetPartyMember {
    fn default() -> Self {
        Self {
            guid: 0,
            name: [0; 64],
            level: 0,
            zone: 0,
            online: 0,
            leader: 0,
            dead: 0,
            health: 0,
            max_health: 0,
            power: 0,
            max_power: 0,
            power_type: 0,
        }
    }
}

/// The live group: roster plus the pending-invite popup state.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BnNetParty {
    /// Listed members, self excluded (0..=4).
    pub count: u32,
    pub in_group: u32,
    /// 0 none, 1 party, 2 raid (the wire's 0/1 plus one).
    pub group_type: u32,
    /// 1 while an invite popup is waiting for accept/decline.
    pub invite: u32,
    pub inviter: [c_char; 64],
    pub members: [BnNetPartyMember; BN_PARTY_SLOTS],
}

impl Default for BnNetParty {
    fn default() -> Self {
        Self {
            count: 0,
            in_group: 0,
            group_type: 0,
            invite: 0,
            inviter: [0; 64],
            members: [BnNetPartyMember::default(); BN_PARTY_SLOTS],
        }
    }
}

/// One owed trade line: a `GlobalStrings` key, and the player its `%s` names (0 for none).
#[derive(Clone, Copy)]
pub(crate) struct TradeLine {
    pub key: &'static str,
    pub who: u64,
}

/// The player trade's session, folded from `SMSG_TRADE_STATUS`/`_EXTENDED` on the network thread
/// and read whole by the UI feed (`benilla-app/src/ui_trade`'s `TradeSession`, minus the bevy).
#[derive(Clone, Default)]
pub(crate) struct BnNetTrade {
    /// The trade partner, set at our initiate or the accepted request.
    pub partner: u64,
    /// An unanswered incoming `BEGIN_TRADE`, the initiator's guid; not yet a trade.
    pub request: u64,
    /// Our `CMSG_INITIATE_TRADE` is live (the reference's `[0xc4bec8]`).
    pub initiated: bool,
    pub open: bool,
    pub our_slots: [Option<TradeItem>; TRADE_SLOT_COUNT],
    pub their_slots: [Option<TradeItem>; TRADE_SLOT_COUNT],
    pub our_gold: u32,
    pub their_gold: u32,
    pub our_enchant: u32,
    pub their_enchant: u32,
    pub our_accept: bool,
    pub their_accept: bool,
    /// Incremented by each `OPEN_WINDOW`: the feed shows the window on every change, even if a
    /// previous session's stale `trade_open` flag never fell, so a window cannot be missed.
    pub open_seq: u64,
    /// The own-edit counter `[0xc4bea8]`: an own-side status below it is stale.
    own_edits: u32,
    /// Each side's spell as `0x4bf2b0` last compared it, indexed by the header's side byte.
    spell_seen: [u32; 2],
    /// Our 0-based slots `InvalidateTradeSlot` runs on, owed to the feed.
    invalidated: Vec<u8>,
    /// The enchant slot's change signals owed, by side byte.
    enchant_changed: Vec<bool>,
    /// A closing status's canceled bit, owed to the feed, which runs the close sequence.
    pending_close: Option<bool>,
    /// The lines the status arms raise, owed to the UI tick.
    lines: VecDeque<TradeLine>,
    /// A `BACK_TO_TRADE` the server wants un-accepted: the feed sends `CMSG_UNACCEPT_TRADE`.
    unaccept_owed: bool,
}

impl BnNetTrade {
    /// The status handler's tail: clear the initiate latch and the pending guid.
    fn clear_pending(&mut self) {
        self.initiated = false;
        self.request = 0;
        if !self.open {
            self.partner = 0;
        }
    }

    /// Any change to our offer drops both accepts, as vmangos does.
    fn own_offer_changed(&mut self) {
        self.our_accept = false;
        self.their_accept = false;
    }
}

/// One owed duel line: a `GlobalStrings` key, or a line the client composes itself.
#[derive(Clone)]
pub(crate) enum DuelLine {
    /// A message-catalog key (`ERR_DUEL_REQUESTED`, `ERR_DUEL_CANCELLED`).
    Key(&'static str),
    /// `DUEL_COUNTDOWN` ("Duel starting: %d").
    Countdown(u32),
    /// `DUEL_WINNER_RETREAT`/`DUEL_WINNER_KNOCKOUT`, always filled winner then loser.
    Winner {
        fled: bool,
        winner: String,
        loser: String,
    },
}

/// The duel session (`SMSG_DUEL_*`), read by the UI feed which fires the events on its edges.
#[derive(Clone, Default)]
pub(crate) struct BnNetDuel {
    /// The duel flag's guid, `0` when no duel.
    pub arbiter: u64,
    /// The challenger whose `DUEL_REQUESTED` popup is still owed a name.
    pub challenger: u64,
    pub out_of_bounds: bool,
    /// The countdown's remaining seconds and its next tick; `None` outside a countdown.
    countdown: Option<(u32, std::time::Instant)>,
    /// The lines the handlers owe the UI tick.
    lines: VecDeque<DuelLine>,
    /// Our own challenge's inline accept (`0x4d4830`), owed as `CMSG_DUEL_ACCEPTED`.
    pub accept_owed: bool,
    /// An ignored challenger's refusal, owed as `CMSG_DUEL_CANCELLED`.
    pub cancel_owed: bool,
}

/// What the feed answers the challenge with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuelAnswer {
    Accept(u64),
    Cancel(u64),
}

/// The duel session, cloned.
pub(crate) fn ui_duel() -> BnNetDuel {
    shared()
        .duel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The lines the duel handlers raised.
pub(crate) fn take_duel_lines() -> Vec<DuelLine> {
    shared()
        .duel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lines
        .drain(..)
        .collect()
}

/// The one accept or refusal owed to the wire, taken once.
pub(crate) fn take_duel_answer() -> Option<DuelAnswer> {
    let mut d = shared().duel.lock().unwrap_or_else(|e| e.into_inner());
    if d.accept_owed {
        d.accept_owed = false;
        return Some(DuelAnswer::Accept(d.arbiter));
    }
    if d.cancel_owed {
        d.cancel_owed = false;
        return Some(DuelAnswer::Cancel(d.arbiter));
    }
    None
}

/// Clear the challenger once its name has resolved and `DUEL_REQUESTED` has fired.
pub(crate) fn clear_duel_challenger() {
    shared()
        .duel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .challenger = 0;
}

/// A countdown tick that has come due, one second apart after the arrival line.
pub(crate) fn take_duel_countdown_tick() -> Option<u32> {
    let mut d = shared().duel.lock().unwrap_or_else(|e| e.into_inner());
    let (remaining, next) = d.countdown.as_mut()?;
    if *remaining == 0 {
        d.countdown = None;
        return None;
    }
    if std::time::Instant::now() < *next {
        return None;
    }
    let seconds = *remaining;
    *remaining -= 1;
    *next += std::time::Duration::from_secs(1);
    if *remaining == 0 {
        d.countdown = None;
    }
    Some(seconds)
}

/// The duel dies with the world session, silently (`Player::DuelComplete(DUEL_FLED)` on logout).
fn clear_duel(sh: &Shared) {
    *sh.duel.lock().unwrap_or_else(|e| e.into_inner()) = BnNetDuel::default();
}

/// `SMSG_DUEL_REQUESTED`: ours auto-accepts and shows the "you requested" line; anyone else's
/// holds the popup, or is refused outright when ignored.
fn on_duel_requested(arbiter: u64, challenger: u64, sh: &Shared) {
    let own = sh.self_guid.load(Ordering::SeqCst);
    let ignored = sh
        .ignored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&challenger);
    let mut d = sh.duel.lock().unwrap_or_else(|e| e.into_inner());
    d.arbiter = arbiter;
    if ignored {
        d.cancel_owed = true;
        return;
    }
    if challenger == own {
        d.lines.push_back(DuelLine::Key("ERR_DUEL_REQUESTED"));
        d.accept_owed = true;
    } else {
        d.challenger = challenger;
    }
}

/// `SMSG_DUEL_COMPLETE`: the arbiter clears; an unstarted end owes "Duel cancelled.".
fn on_duel_complete(started: bool, sh: &Shared) {
    let mut d = sh.duel.lock().unwrap_or_else(|e| e.into_inner());
    d.countdown = None;
    if d.arbiter == 0 {
        return;
    }
    d.arbiter = 0;
    d.challenger = 0;
    d.out_of_bounds = false;
    if !started {
        d.lines.push_back(DuelLine::Key("ERR_DUEL_CANCELLED"));
    }
}

/// `SMSG_DUEL_COUNTDOWN`: the arrival line, then one a second in the feed.
fn on_duel_countdown(seconds: u32, sh: &Shared) {
    let mut d = sh.duel.lock().unwrap_or_else(|e| e.into_inner());
    if seconds == 0 {
        d.countdown = None;
        return;
    }
    d.lines.push_back(DuelLine::Countdown(seconds));
    d.countdown = Some((
        seconds.saturating_sub(1),
        std::time::Instant::now() + std::time::Duration::from_secs(1),
    ));
}

/// One tracked object: its descriptor snapshot plus the last known position.
struct UnitRec {
    kind: u8,
    fields: ObjectFields,
    pos: [f32; 3],
    facing: f32,
    /// The live `SMSG_MONSTER_MOVE` spline this unit is walking, evaluated by benilla's own
    /// [`Spline`] (the same sampler the Bevy client uses); `None` at rest.
    spline: Option<Spline>,
    /// The display facing [`bn_net_units_pump`] turns toward its goal, and the turn ring that
    /// smooths it; `None` while the wire owns the pose, so a body re-seeds from the pose it
    /// stops at when it starts walking again.
    disp: Option<DispFacing>,
    /// The last relayed player `MOVEMENTFLAGS` word from a `MSG_MOVE_*` (`0` for creatures,
    /// which the server moves with `SMSG_MONSTER_MOVE`). Free players have no spline, so this
    /// word is the only gait source the reference's picker (`0x5fd100`) reads for them.
    move_flags: u32,
    /// The airborne arc a relayed jump launched: sampled between the ~2 Hz `MSG_MOVE_*`
    /// packets so a remote body rises and falls on screen instead of stepping through the
    /// two or three poses the server sends (`MovementInfo`'s jump tail is what the client
    /// extrapolates with).
    jump_arc: Option<JumpArc>,
}

/// A remote player's take-off state for the arc between relays: `z(t) = z0 + vz·t − ½g·t²`.
#[derive(Clone, Copy)]
struct JumpArc {
    /// The launch instant, back-dated by the relay's `fall_time` so a body first seen mid-air
    /// starts at the phase its packet says it is in.
    t0: std::time::Instant,
    /// The launch height (yd).
    z0: f32,
    /// Upward launch speed (yd/s), the wire's down-positive `zspeed` negated.
    vz: f32,
}

/// `MOVEFLAG_FALLING` (`MovementInfo.h`, the 1.12 client's JUMPING/FALLING bit): set for the
/// whole airborne arc, and the flag whose arriving/clearing edges are the jump and the landing.
const MOVE_FLAG_FALLING: u32 = 0x2000;
/// `MOVEFLAG_FALLINGFAR`: a jump latches it 1/9 yd under its launch height, a step-off after
/// 500 ms; the reference swaps the Jump hang for the Fall loop when it is set.
const MOVE_FLAG_FALLING_FAR: u32 = 0x4000;
/// `MOVEFLAG_WALK_MODE`: it scales the gait's rate, never the clip choice here.
const MOVE_FLAG_WALK_MODE: u32 = 0x100;
/// The horizontal direction bits: forward, back, strafe left, strafe right.
const MOVE_FLAG_ANY_MOVE: u32 = 0x1 | 0x2 | 0x4 | 0x8;
/// `MOVEFLAG_ONTRANSPORT`: the pose (and any arc) is deck-local.
const MOVE_FLAG_ON_TRANSPORT: u32 = 0x0200_0000;
/// The jump's gravity (vmangos `ExtrapolateMovement`), yd/s².
const GRAVITY: f32 = 19.291_105;
/// JumpStart's (37) authored length, the hand-over to the Jump hang (38); every shipped player
/// M2 authors 833 ms (`player::JUMP_ENTER_MS`).
const JUMP_START_CLIP_MS: u32 = 833;

/// A stationary body's display-facing state: benilla-app's `DisplayFacing`
/// (`net/motion/facing.rs`), the client's `CGUnit+0xc94` yaw and `+0xc9c..+0xca8` delta ring.
struct DispFacing {
    /// The yaw drawn, which the goal-chain pump turns every frame.
    cur: f32,
    /// A zero head means the next pump takes the ring-fill leg.
    hist: [f32; 4],
}

/// The unit's present pose: benilla's spline sample while one exists, else the
/// last streamed position.
///
/// Sampling even after the walk's duration has run is deliberate: `sample` clamps
/// its fraction to 1.0, so a finished spline reports its ENDPOINT and the unit
/// stays there. Gating on `running` instead fell back to `rec.pos`, which
/// `apply_monster_move` had set to the spline's START - so every creature snapped
/// back to where it began the moment it stopped (the "回到原点"/stutter report).
fn effective_pose(rec: &UnitRec) -> ([f32; 3], f32) {
    let now = std::time::Instant::now();
    let mut wire = match &rec.spline {
        Some(s) => {
            let (pos, facing, _pitch) = s.sample(now);
            (pos, facing.unwrap_or(rec.facing))
        }
        None => (rec.pos, rec.facing),
    };
    // Airborne between relayed poses: replay the take-off arc so a remote jump is a curve,
    // not the two or three stepped heights the ~2 Hz `MSG_MOVE_*` stream carries.
    if let Some(arc) = rec.jump_arc {
        if rec.move_flags & MOVE_FLAG_FALLING != 0 && rec.move_flags & MOVE_FLAG_ON_TRANSPORT == 0 {
            let t = now.saturating_duration_since(arc.t0).as_secs_f32().min(4.0);
            wire.0[2] = arc.z0 + arc.vz * t - 0.5 * GRAVITY * t * t;
        }
    }
    // What the client shows is the display facing, not the raw wire one: the Bevy client writes
    // `Transform.rotation` from the goal-chain pump and keeps the wire yaw only as its fallback
    // goal (`benilla-app/src/net/motion/facing.rs`).
    (wire.0, rec.disp.as_ref().map(|d| d.cur).unwrap_or(wire.1))
}

/// The arc a relayed jump launches, anchored on the pose the packet carries and back-dated by
/// its `fall_time` so a body first seen mid-air starts at the phase the wire says. `None` for a
/// step-off (no upward launch) or a relay without the jump tail.
fn start_jump_arc(jump: Option<&JumpInfo>, fall_time_ms: u32, pos: [f32; 3]) -> Option<JumpArc> {
    let j = jump?;
    // The wire's zspeed is down-positive; a step-off sends 0.
    let vz = -j.zspeed;
    if !(vz > 1.0) {
        return None;
    }
    let t = (fall_time_ms as f32 / 1000.0).min(4.0);
    Some(JumpArc {
        t0: Instant::now() - Duration::from_secs_f32(t),
        z0: pos[2] - (vz * t - 0.5 * GRAVITY * t * t),
        vz,
    })
}

/// `[0x8029d0]`, inclusive on the unfolded goal-minus-current delta: inside it the goal is taken
/// verbatim and the ring resets.
const TURN_DEAD_BAND: f32 = 0.01;
/// `[0x8029b0]`: a plain mean over the 4-sample ring.
const TURN_RING_AVG: f32 = 0.25;
/// `[0x7ffa24]`: with the overshoot clamp binding, the error halves every pump.
const TURN_STEP_FRACTION: f32 = 0.5;
/// `UNIT_FLAG_STUNNED`, goal-chain row 4.
const UNIT_FLAG_STUNNED: u32 = 0x0004_0000;

/// The shortest signed arc to `angle`, so a turn never takes the long way round the circle.
fn wrap_pi(angle: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    PI - (PI - angle).rem_euclid(TAU)
}

/// One pump of the client's `+0xc98` box filter (`0x600cd0`, `600ea8`-`600fd5`), verbatim from
/// benilla-app's `filter_step`. It has no `dt`: the reference halves the error per frame.
fn facing_filter_step(cur: f32, goal: f32, hist: &mut [f32; 4]) -> f32 {
    use std::f32::consts::TAU;
    let raw_delta = goal - cur;
    if raw_delta.abs() <= TURN_DEAD_BAND {
        *hist = [0.0; 4];
        return goal.rem_euclid(TAU);
    }
    let delta = wrap_pi(raw_delta);
    // A reversal empties the ring (`600f12`-`600f3b`).
    if delta * hist[0] < 0.0 {
        hist[0] = 0.0;
    }
    let step = if hist[0] == 0.0 {
        *hist = [delta; 4]; // the ring-fill leg, no averaging (`600f50`-`600f6a`)
        delta
    } else {
        hist.copy_within(0..3, 1); // `600f76 memmove(+0xca0, +0xc9c, 12)`
        hist[0] = delta;
        let avg = hist.iter().sum::<f32>() * TURN_RING_AVG;
        // Never overshoot the goal (`600f9e`-`600fc9`).
        if avg.abs() > delta.abs() {
            delta
        } else {
            avg
        }
    };
    (cur + step * TURN_STEP_FRACTION).rem_euclid(TAU)
}

/// The horizontal bearing from `from` to `to`, `None` when they coincide - the goal chain's own
/// guard, so a mob standing on your head keeps its wire facing instead of spinning on noise.
fn facing_bearing(from: [f32; 3], to: [f32; 3]) -> Option<f32> {
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    (dx * dx + dy * dy >= 1.0e-4).then(|| dy.atan2(dx))
}

/// One frame of the client's facing goal chain (`0x600cd0`), benilla-app's `drive_display_facing`.
///
/// The server does not report a creature turning to face its victim while both stand in melee: it
/// sends the walk, then nothing. The 1.12 client owns that turn, and its chain in branch order is
///
/// | row | test | goal |
/// |---|---|---|
/// | 0 | the body we steer | excluded |
/// | 1 | walking a spline | the wire owns the pose |
/// | 2 | `UNIT_STANDSTATE != 0` | raw |
/// | 4 | `UNIT_FLAG_STUNNED` | raw |
/// | 6 | another player | the relay's own facing, excluded |
/// | 7 | `UNIT_FIELD_TARGET` resolves | the bearing to that unit |
/// | - | none of the above | the raw wire facing |
///
/// Row 3 (a state emote whose `Emotes.dbc` flags lack `EMOTE_FLAG_INTERACTION`) is not built here:
/// the middle layer loads no emote catalog, so no emote can pin a body. No range, line-of-sight,
/// faction or alive test is on this path.
#[no_mangle]
pub extern "C" fn bn_net_units_pump() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    use std::f32::consts::TAU;
    let sh = shared();
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let mut units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();

    // Goals first, then apply: no transform is mutated while another's pose is read.
    let mut goals: Vec<(u64, Option<f32>)> = Vec::new();
    let mut ungoverned: Vec<u64> = Vec::new();
    for (guid, rec) in units.iter() {
        // Rows 0 and 6, and only creatures are governed: a gameobject sits at its authored facing.
        if *guid == self_guid || rec.kind != 3 {
            continue;
        }
        // Row 1: walking. Drop the state so the next seed reads the pose it stops at.
        if matches!(rec.spline.as_ref(), Some(s) if s.running(now)) {
            ungoverned.push(*guid);
            continue;
        }
        // Rows 2 and 4: a stand state or a stun pins the body to the wire's facing.
        if rec.fields.unit_stand_state() != 0 || rec.fields.unit_flags() & UNIT_FLAG_STUNNED != 0 {
            goals.push((*guid, None));
            continue;
        }
        // Row 7.
        let goal = rec
            .fields
            .unit_target()
            .and_then(|t| units.get(&t))
            .and_then(|t| facing_bearing(effective_pose(rec).0, effective_pose(t).0));
        goals.push((*guid, goal));
    }
    for guid in &ungoverned {
        if let Some(rec) = units.get_mut(guid) {
            rec.disp = None;
        }
    }

    let mut turned = 0;
    for (guid, goal) in goals {
        let Some(rec) = units.get_mut(&guid) else {
            continue;
        };
        // The seed leg: the pose still comes from the wire, so nothing is written this frame
        // (`0x601020`).
        let Some(disp) = rec.disp.as_mut() else {
            rec.disp = Some(DispFacing {
                cur: effective_pose(rec).1.rem_euclid(TAU),
                hist: [0.0; 4],
            });
            continue;
        };
        // The raw facing is a goal, not a freeze: it swings a body back when its target dies.
        let new = facing_filter_step(
            disp.cur,
            goal.unwrap_or(rec.facing).rem_euclid(TAU),
            &mut disp.hist,
        );
        if new != disp.cur {
            disp.cur = new;
            turned += 1;
        }
    }
    turned
}

/// Begin a [`Spline`] on `guid` from a `SMSG_MONSTER_MOVE`, through benilla's own
/// [`monster_move_spline`]; a stop or a degenerate path settles the unit on `start`.
#[allow(clippy::too_many_arguments)]
fn apply_monster_move(
    guid: u64,
    start: [f32; 3],
    path: &[[f32; 3]],
    facing: &MonsterMoveFacing,
    stop: bool,
    spline_id: u32,
    duration_ms: u32,
    flying: bool,
    run_mode: bool,
    sh: &Shared,
) {
    let mut units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    // Resolve the final facing first (immutable borrows end before get_mut).
    let face = match facing {
        MonsterMoveFacing::Angle(a) => Some(*a),
        MonsterMoveFacing::Spot(p) => Some((p[1] - start[1]).atan2(p[0] - start[0])),
        MonsterMoveFacing::Target(g) => units.get(g).map(|t| {
            let (tp, _) = effective_pose(t);
            (tp[1] - start[1]).atan2(tp[0] - start[0])
        }),
        MonsterMoveFacing::None => None,
    };
    let Some(rec) = units.get_mut(&guid) else {
        return;
    };
    let path: Vec<[f32; 3]> = if path.is_empty() {
        vec![start]
    } else {
        path.to_vec()
    };
    match monster_move_spline(path, spline_id, stop, duration_ms, flying, run_mode, None) {
        Some(spline) => {
            rec.pos = spline.points[0];
            if let Some(f) = face {
                rec.facing = f;
            }
            // `BN_SPLINE_TRACE=1` reports the server's gait inputs for every spline it installs,
            // because the reference's moving-clip picker `0x5fd100` uses the *speed* (against
            // twice the walk speed, `0x5fd224`) and this code decides on `run_mode` alone.
            if std::env::var("BN_SPLINE_TRACE").is_ok() {
                crate::mem_count::log(&format!(
                    "bn_spline: guid={guid:#x} run={} fly={} dur={}ms n={} spd={:.2} gait={}\n",
                    spline.run_mode,
                    !spline.grounded,
                    spline.duration.as_millis(),
                    spline.points.len(),
                    spline.speed(),
                    if spline.speed() > 2.0 * VANILLA_WALK_SPEED {
                        5
                    } else {
                        4
                    },
                ));
            }
            rec.spline = Some(spline);
            // A wire pose overrides the local facing turn: the smoother re-seeds from it.
            rec.disp = None;
        }
        None => {
            // A stop / zero duration / one-point path: no walk. Keep where the last
            // walk ENDED - a stop normally carries the final point, but a zeroed
            // `start` (seen on stop packets) used to slam the unit to the world
            // origin, which read as "creatures teleport back the moment they halt".
            let ended = rec.spline.as_ref().and_then(|s| s.points.last().copied());
            rec.pos = if start == [0.0, 0.0, 0.0] {
                ended.unwrap_or(rec.pos)
            } else {
                start
            };
            rec.spline = None;
            if let Some(f) = face {
                rec.facing = f;
            }
            rec.disp = None;
        }
    }
}

/// A `SMSG_MONSTER_MOVE` naming our own guid: the server has taken over our body, so the path
/// latches as the ride that `player.rs` samples every tick, and a stop owes its ack. The self
/// record keeps the host's pose, so nothing here writes a unit.
#[allow(clippy::too_many_arguments)]
fn apply_self_monster_move(
    path: &[[f32; 3]],
    stop: bool,
    spline_id: u32,
    duration_ms: u32,
    flying: bool,
    run_mode: bool,
    sh: &Shared,
) {
    let ride = monster_move_spline(
        path.to_vec(),
        spline_id,
        stop,
        duration_ms,
        flying,
        run_mode,
        None,
    );
    let mut g = sh.self_ride.lock().unwrap_or_else(|e| e.into_inner());
    *g = ride;
    if stop {
        // benilla-app's `SplineStopped`: the path is over, the body keeps the pose it holds and
        // the ack for this id is owed.
        *sh.ride_ack_owed.lock().unwrap_or_else(|e| e.into_inner()) = Some(spline_id);
    }
}

/// One tick of a server-authored ride over our own body.
pub(crate) struct SelfRide {
    pub pos: [f32; 3],
    /// The path tangent; `None` on a vertical segment, where the body keeps its heading.
    pub facing: Option<f32>,
    pub speed: f32,
    /// The `FLYING` bit was clear: take Z from the surface, not the path.
    pub grounded: bool,
    /// Without `SPLINEFLAG_RUNMODE` the ride is a walk (`0x7c6ac2` → `SetRunMode`).
    pub run_mode: bool,
    /// The last report of a spline that ran out: the body lands on the endpoint and the ride ends.
    pub finished: bool,
    pub id: u32,
}

/// Sample the latched ride, `None` when our body is not on one. A finished spline leaves the
/// latch and owes its `CMSG_MOVE_SPLINE_DONE`.
pub(crate) fn sample_self_ride() -> Option<SelfRide> {
    let sh = shared();
    let mut g = sh.self_ride.lock().unwrap_or_else(|e| e.into_inner());
    let spline = g.as_ref()?;
    let now = std::time::Instant::now();
    let (pos, facing, _) = spline.sample(now);
    let finished = !spline.running(now);
    let ride = SelfRide {
        pos,
        facing,
        speed: spline.speed(),
        grounded: spline.grounded,
        run_mode: spline.run_mode,
        finished,
        id: spline.id,
    };
    if finished {
        let id = spline.id;
        *g = None;
        *sh.ride_ack_owed.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
    }
    Some(ride)
}

/// With no ride under the body (a logout, a map change, the teleport that lands us elsewhere):
/// neither the path nor an owed ack may follow into the next session.
pub(crate) fn clear_self_ride() {
    let sh = shared();
    *sh.self_ride.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *sh.ride_ack_owed.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The spline id whose `CMSG_MOVE_SPLINE_DONE` the session thread owes.
fn take_ride_ack(sh: &Shared) -> Option<u32> {
    let mut g = sh.ride_ack_owed.lock().unwrap_or_else(|e| e.into_inner());
    g.take()
}

/// Commands the game thread hands to the session thread.
pub(crate) enum Cmd {
    Enter(u64),
    Chat(String),
    Attack(u64),
    /// `CMSG_QUESTGIVER_STATUS_QUERY` (`0x182`): the NPC's overhead `!`/`?`, asked by
    /// `quest_markers::sweep` off the client's own rules.
    QuestgiverStatusQuery(u64),
    /// `CMSG_TAXINODE_STATUS_QUERY` (`0x1aa`): whether we know a flight master's node; the
    /// green `!` follows an unknown one. Sent only from the per-unit re-gate (`0x6073e8`).
    TaxiNodeStatusQuery(u64),
    /// `CMSG_ATTACKSTOP`: the auto-attack toggle's off arm (`0x6131a0`).
    StopAttack,
    Target(u64),
    Loot(u64),
    /// `CMSG_AUTOSTORE_LOOT_ITEM`: take one loot-window row by slot.
    LootItem(u8),
    /// `CMSG_LOOT_MONEY`: take the corpse's coin pile.
    LootMoney,
    /// `CMSG_LOOT_RELEASE`: close the open loot window.
    LootRelease(u64),
    /// `CMSG_LOOT_ROLL`: one `RollOnLoot` vote, addressed by the wire's `(looted_target, slot)`.
    LootRoll {
        looted_target: u64,
        item_slot: u32,
        roll_type: u8,
    },
    /// `CMSG_REPOP_REQUEST`: release the spirit after death.
    Repop,
    /// `CMSG_RECLAIM_CORPSE`: come back at the corpse (the corpse guid is ignored).
    ReclaimCorpse(u64),
    /// `CMSG_CORPSE_QUERY`: ask where our corpse lies (`0x491f50`), answered by the same opcode.
    CorpseQuery,
    /// `CMSG_RESURRECT_RESPONSE`: answer a resurrection offer.
    ResurrectResponse {
        caster: u64,
        accept: bool,
    },
    /// `CMSG_SPIRIT_HEALER_ACTIVATE`: take the spirit healer's resurrection.
    SpiritHealer(u64),
    /// `CMSG_SELF_RES`: spend `PLAYER_SELF_RES_SPELL` (a soulstone, reincarnation).
    SelfRes,
    /// `CMSG_GOSSIP_SELECT_OPTION`: take gossip option `index` (0-based wire order).
    GossipSelect {
        npc: u64,
        index: u32,
    },
    BattlefieldList {
        map_id: u32,
    },
    BattlemasterJoin {
        battlemaster: u64,
        map_id: u32,
        instance_id: u32,
        as_group: bool,
    },
    BattlefieldJoin {
        map_id: u32,
        instance_id: u32,
        as_group: bool,
    },
    BattlefieldStatusRequest,
    BattlefieldPort {
        map_id: u32,
        accept: bool,
    },
    /// `CMSG_BANKER_ACTIVATE`: ask the banker for the vault window.
    BankerActivate(u64),
    /// `CMSG_BUY_BANK_SLOT`: buy one more bag slot at the open banker.
    BuyBankSlot(u64),
    /// `CMSG_NPC_TEXT_QUERY`: the greeting a gossip menu's `text_id` was latched on.
    NpcTextQuery {
        text_id: u32,
        npc: u64,
    },
    /// `CMSG_QUESTGIVER_QUERY_QUEST` from a gossip quest row.
    GossipQuest {
        npc: u64,
        quest: u32,
    },
    /// `CMSG_QUESTLOG_REMOVE_QUEST`: abandon the quest in log slot `slot` (0-based).
    QuestAbandon {
        slot: u8,
    },
    /// `CMSG_SET_ACTION_BUTTON`: write (or clear, `packed == 0`) one bar slot.
    SetAction {
        slot: u8,
        packed: u32,
    },
    /// `CMSG_SET_ACTIONBAR_TOGGLES`.
    ActionBarToggles(u8),
    /// `CMSG_STANDSTATECHANGE`: the posture the body volunteered (`0x5ed430`'s send at
    /// `0x5ed501`) — 0 stand, 1 sit, 3 sleep, 8 kneel.
    StandStateChange {
        state: u32,
    },
    /// `CMSG_TOGGLE_PVP`.
    TogglePvp,
    /// `CMSG_TOGGLE_HELM`.
    ToggleHelm,
    /// `CMSG_TOGGLE_CLOAK`.
    ToggleCloak,
    /// `CMSG_ITEM_QUERY_SINGLE` for a template the UI asked about.
    ItemQuery(u32),
    /// `CMSG_LEARN_TALENT`: a `Talent.dbc` row and the 0-based rank to learn up to.
    LearnTalent {
        talent_id: u32,
        rank: u32,
    },
    /// A chat line on any lane; `target` is the whisper target or channel name.
    ChatKind {
        kind: u32,
        target: Option<String>,
        msg: String,
    },
    Channel(benilla_ui::script::ChannelCommand),
    RandomRoll {
        min: u32,
        max: u32,
    },
    TextEmote {
        text_id: u32,
        target: u64,
    },
    /// `CMSG_QUESTGIVER_HELLO`: the quest menu of a unit flagged QUESTGIVER.
    GiverHello(u64),
    /// `CMSG_GOSSIP_HELLO`: the gossip menu, which vmangos answers for any unit
    /// carrying `UNIT_NPC_FLAGS` gossip (`QuestHandler.cpp:104`).
    GossipHello(u64),
    /// `CMSG_QUESTGIVER_QUERY_QUEST`: the accept panel for one quest.
    QuestQueryGiver {
        npc: u64,
        quest: u32,
    },
    /// `CMSG_QUESTGIVER_REQUEST_REWARD`: the progress panel's Continue, opens the
    /// offer-reward panel.
    QuestRequestReward {
        npc: u64,
        quest: u32,
    },
    /// `CMSG_QUESTGIVER_CHOOSE_REWARD`: hand in and take reward `reward`.
    QuestReward {
        npc: u64,
        quest: u32,
        reward: u32,
    },
    GameObjUse(u64),
    /// `CMSG_PAGE_TEXT_QUERY`: one page of a readable item or `GAMEOBJECT_TYPE_TEXT` object.
    PageTextQuery {
        page_id: u32,
        guid: u64,
    },
    /// `CMSG_AREATRIGGER`: the client entered an `AreaTrigger.dbc` volume.
    AreaTrigger(u32),
    QuestAccept {
        npc: u64,
        quest: u32,
    },
    QuestComplete {
        npc: u64,
        quest: u32,
    },
    QuestQuery(u32),
    /// Cast `spell` at `target` (0 = self), answered by `SMSG_CAST_RESULT`.
    Cast {
        spell: u32,
        target: u64,
    },
    /// `CMSG_CANCEL_CAST`: stop the spell being cast (the id is informational).
    CancelCast(u32),
    /// `CMSG_CANCEL_AURA`: cancel one of our own buffs by spell id.
    CancelAura(u32),
    /// `CMSG_USE_ITEM`: bag 0xFF = equipped slot; `spell` is the item spell slot.
    UseItem {
        bag: u8,
        slot: u8,
        spell: u8,
        target: u64,
    },
    /// Auto-equip the item at this wire position. Sent as `CMSG_AUTOEQUIP_ITEM`'s equivalent swap
    /// (see the dispatch arm): this server refuses that packet, so the destination is picked here.
    /// The bag byte is the wire's: 0xFF for the player's own array (equipment 0..18, pack 23..38),
    /// 19..22 for a worn bag's contents.
    AutoEquip {
        bag: u8,
        slot: u8,
    },
    /// `CMSG_SWAP_INV_ITEM`: two slots of the player's own equipment/pack array.
    SwapInv {
        src: u8,
        dst: u8,
    },
    /// `CMSG_SWAP_ITEM`: one item between two wire positions. The wire takes the destination
    /// first (`Server/Packets/Item.cpp:30-36`), which is why the fields are ordered so.
    SwapItem {
        dst_bag: u8,
        dst_slot: u8,
        src_bag: u8,
        src_slot: u8,
    },
    /// `CMSG_SPLIT_ITEM`: `count` of the source stack into the destination slot.
    SplitItem {
        src_bag: u8,
        src_slot: u8,
        dst_bag: u8,
        dst_slot: u8,
        count: u8,
    },
    /// `CMSG_AUTOSTORE_BAG_ITEM`: put the item in a container, the server picking the seat.
    AutoStore {
        src_bag: u8,
        src_slot: u8,
        dst_bag: u8,
    },
    /// `CMSG_DESTROYITEM`: `DeleteCursorItem`'s item at a wire position; `count` 0 is the whole
    /// stack and the server sends no reply.
    DestroyItem {
        bag: u8,
        slot: u8,
        count: u8,
    },
    /// `CMSG_SET_AMMO`: load the ranged attack's ammo by template entry; it stays in its bag.
    SetAmmo(u32),
    /// `CMSG_GROUP_INVITE`: invite a player by name.
    GroupInvite(String),
    /// `CMSG_GROUP_ACCEPT`: take the pending invite.
    GroupAccept,
    /// `CMSG_GROUP_DECLINE`: refuse the pending invite (the host only closes
    /// its popup; the server also notifies the inviter).
    GroupDecline,
    /// `CMSG_GROUP_DISBAND`: leave or disband our group.
    GroupDisband,
    /// `CMSG_GROUP_SET_LEADER`: hand leadership to a roster member.
    GroupSetLeader(u64),
    /// `CMSG_REQUEST_PARTY_MEMBER_STATS`: ask for a roster member whose object we do not hold
    /// (`0x4e83f1`), the call that gives an out-of-range party frame its bars.
    PartyMemberStatsRequest(u64),
    /// `CMSG_INITIATE_TRADE`: ask `target` to trade.
    TradeInitiate(u64),
    /// `CMSG_ACCEPT_TRADE`.
    TradeAccept,
    /// `CMSG_UNACCEPT_TRADE`.
    TradeUnaccept,
    /// `CMSG_BEGIN_TRADE`, the answer to an incoming request.
    TradeBegin,
    /// `CMSG_CANCEL_TRADE`.
    TradeCancel,
    /// `CMSG_IGNORE_TRADE`, the ignored initiator's refusal.
    TradeIgnore,
    /// `CMSG_SET_TRADE_ITEM`: a bag position into a 0-based trade slot.
    TradeSetItem {
        trade_slot: u8,
        bag: u8,
        slot: u8,
    },
    /// `CMSG_CLEAR_TRADE_ITEM`.
    TradeClearItem {
        trade_slot: u8,
    },
    /// `CMSG_SET_TRADE_GOLD`, in copper.
    TradeSetGold {
        copper: u32,
    },
    /// `CMSG_DUEL_ACCEPTED`, echoing the arbiter guid.
    DuelAccept {
        arbiter: u64,
    },
    /// `CMSG_DUEL_CANCELLED`, echoing the arbiter guid (decline, cancel or forfeit).
    DuelCancel {
        arbiter: u64,
    },
    /// `CMSG_INSPECT`: inspect a player's public equipment view.
    Inspect(u64),
    FriendListRequest,
    AddFriend {
        name: String,
    },
    SetLookingForGroup {
        slots: [u32; 3],
        comment: String,
    },
    LfgQuery {
        criterion: u32,
        class: u32,
    },
    DelFriend {
        guid: u64,
    },
    AddIgnore {
        name: String,
    },
    DelIgnore {
        guid: u64,
    },
    ChatIgnored {
        guid: u64,
    },
    Who {
        request: Box<WhoRequest>,
    },
    NameQuery {
        guid: u64,
    },
    /// `CMSG_TRAINER_LIST`: refresh a trainer's service list. The window itself opens off the
    /// gossip option, so the only verbs are the list and the buy.
    TrainerList(u64),
    /// `CMSG_TRAINER_BUY_SPELL`: learn the wire service spell from the trainer.
    TrainerBuySpell {
        trainer: u64,
        spell_id: u32,
    },
    /// `CMSG_LIST_INVENTORY`: open a vendor's stock list.
    VendorList(u64),
    /// `CMSG_BUY_ITEM`: buy `count` stacks of the template entry from the vendor.
    VendorBuy {
        vendor: u64,
        entry: u32,
        count: u8,
    },
    /// `CMSG_SELL_ITEM`: sell `count` (0 = whole stack) of our item to the vendor.
    VendorSell {
        vendor: u64,
        item_guid: u64,
        count: u8,
    },
    /// `CMSG_BUY_ITEM_IN_SLOT`: the merchant cursor's drop into a named seat — `bag_guid` is the
    /// container's, or the player's own for the backpack and the equipment slots (`0x4c78fd`).
    VendorBuyInSlot {
        vendor: u64,
        entry: u32,
        bag_guid: u64,
        bag_slot: u8,
        count: u8,
    },
    /// `CMSG_BUYBACK_ITEM`: buy back a previously sold item from the vendor.
    VendorBuyback {
        vendor: u64,
        slot: u32,
    },
    /// `CMSG_REPAIR_ITEM`: repair `item_guid` (0 = everything) at the vendor.
    VendorRepair {
        vendor: u64,
        item_guid: u64,
    },
    /// `CMSG_GET_MAIL_LIST`: refresh the inbox; answered by `SMSG_MAIL_LIST_RESULT`.
    MailList {
        mailbox: u64,
    },
    /// `CMSG_MAIL_TAKE_MONEY`: the coin of one mail (`0x4ad6b0`'s ask).
    MailTakeMoney {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_MAIL_TAKE_ITEM`: the enclosed item of one mail.
    MailTakeItem {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_MAIL_MARK_AS_READ`: no reply, so the read bit is set locally.
    MailMarkRead {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_MAIL_RETURN_TO_SENDER`.
    MailReturn {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_MAIL_DELETE`.
    MailDelete {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_MAIL_CREATE_TEXT_ITEM`: a permanent copy of the letter.
    MailCreateTextItem {
        mailbox: u64,
        mail_id: u32,
    },
    /// `CMSG_ITEM_TEXT_QUERY`: a letter's body, asked once per `item_text_id`.
    MailItemTextQuery {
        text_id: u32,
        mail_id: u32,
    },
    /// `MSG_QUERY_NEXT_MAIL_TIME` (empty): the reply seeds `HasNewMail()`.
    QueryNextMailTime,
    /// `CMSG_SEND_MAIL`.
    SendMail {
        mailbox: u64,
        receiver: String,
        subject: String,
        body: String,
        stationery: u32,
        package: u32,
        item_guid: u64,
        money: u32,
        cod: u32,
    },
    /// `CMSG_PETITION_SHOWLIST` (`0x1BB`, client `0x5f0130`'s petitioner arm): the registrar's
    /// answer (`SMSG_PETITION_SHOWLIST`) is what opens `GuildRegistrarFrame`.
    PetitionShowList(u64),
    /// `CMSG_PETITION_BUY` (`0x1BD`, `BuyGuildCharter` `0x4f4f30`): the registrar latched at
    /// `[0xbdceb0]`, not the target, plus the validated charter name.
    PetitionBuy {
        npc: u64,
        name: String,
    },
    /// `CMSG_PETITION_SHOW_SIGNATURES` (`0x1BE`): open a charter's signature list.
    PetitionShowSignatures(u64),
    /// `CMSG_PETITION_SIGN` (`0x1C0`, `SignPetition` `0x4f46d9`): the wire byte defaults to 1.
    PetitionSign {
        item: u64,
        byte: i8,
    },
    /// `CMSG_PETITION_QUERY` (`0x1C6`): a charter's record, asked once per petition id.
    PetitionQuery {
        petition_id: u32,
        item: u64,
    },
    /// `CMSG_PETITION_RENAME` (`0x2C1`, `RenamePetition` `0x4f48d0`).
    PetitionRename {
        item: u64,
        name: String,
    },
    /// `MSG_PETITION_DECLINE` outbound (`0x1C2`, `ClosePetition` `0x4f3f60`'s leg at `0x4f3fb5`).
    PetitionDecline(u64),
    /// `CMSG_OFFER_PETITION` (`0x1C3`, `OfferPetition` `0x4f4839`).
    OfferPetition {
        item: u64,
        player: u64,
    },
    /// `CMSG_TURN_IN_PETITION` (`0x1C4`, `TurnInGuildCharter` `0x5ef2b0`'s scan then send).
    TurnInPetition(u64),
    /// `MSG_TABARDVENDOR_ACTIVATE` outbound (`0x1F2`, `GetTabardInfo`'s send leg `0x5e00e0`).
    TabardVendorActivate(u64),
    /// `MSG_SAVE_GUILD_EMBLEM` outbound (`0x1F1`, `Save` `0x5e03f0`): the vendor then the five design
    /// slots in `TABARD_COUNTS` order.
    SaveGuildEmblem {
        vendor: u64,
        design: [u32; 5],
    },
    /// `CMSG_GUILD_QUERY` (`0x054`): our guild's record, which carries the designed tabard's five
    /// slots (`-1` each until one is saved).
    GuildQuery(u32),
    /// `CMSG_CREATURE_QUERY` for a mail sender no live creature names.
    CreatureTemplateQuery(u32),
    /// `CMSG_GAMEOBJECT_QUERY` for a mail sender no live object names.
    GoTemplateQuery {
        entry: u32,
        guid: u64,
    },
    /// `CMSG_CHAR_CREATE` at the character park; the roster is re-asked on
    /// success (the server streams a fresh `SMSG_CHAR_ENUM` first).
    CharCreateReq(CharCreateReq),
    /// `CMSG_CHAR_DELETE` at the character park.
    CharDelete(u64),
    /// `CMSG_CHAR_RENAME` for a character the server flagged for it.
    CharRename {
        guid: u64,
        name: String,
    },
    /// Re-ask the roster (after a create/delete/rename, or on re-entry).
    RefreshRoster,
    /// `CMD_REALM_LIST` over the realmd link: `RequestRealmList`'s (`0x5ab840`) own query, which
    /// `RealmList.lua` re-asks every 5 s while its screen stands. Answered by a fresh list and a
    /// bumped `realms_epoch`, or by the realm-list-failed status.
    RealmRefresh,
    /// Pick realm `index` and world-connect on its address, replacing the
    /// default auto-pick; answers with a fresh roster at `ST_CHARS`.
    RealmPick(u32),
    /// Log out to the character park on the same link (`SMSG_LOGOUT_COMPLETE`);
    /// the socket stays authenticated, so a roster ask re-enters without
    /// re-authenticating.
    LogoutToRoster,
    /// `CMSG_LOGOUT_REQUEST`, the game menu's Logout rung. The answer is
    /// `SMSG_LOGOUT_RESPONSE {reason, instant}` (a refusal, an exit at once, or the
    /// server's own 20 s timer) and then `SMSG_LOGOUT_COMPLETE`, which puts the link
    /// back at the character park. A second ask is dropped while one is pending.
    Logout,
    /// `CMSG_LOGOUT_CANCEL`: stops the server's timer and roots nothing; answers
    /// `SMSG_LOGOUT_CANCEL_ACK`. The stock CAMP/QUIT dialogs' `OnHide` sends it on
    /// every early close, so a stray cancel is normal.
    LogoutCancel,
    /// `CMSG_PLAYER_LOGOUT`: `ForceLogout()`'s ask, which skips the pending latch and
    /// does not set it.
    ForceLogout,
    /// End the worker and drop the link: the host's world teardown and a
    /// re-authentication need the session gone, which is what a park `Logout` does.
    CloseLink,
    /// `CMSG_TUTORIAL_FLAG` (`0xFE`): the id the stock tutorial popup's OK button acknowledged.
    TutorialFlag {
        id: u32,
    },
    /// `CMSG_TUTORIAL_CLEAR` (`0xFF`): `ClearTutorials()`, the box left unchecked.
    TutorialClear,
    /// `CMSG_TUTORIAL_RESET` (`0x100`): `ResetTutorials()`.
    TutorialReset,
}

/// What a world loop ended with, so the park knows whether to keep the link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorldExit {
    /// The link broke or the host closed it: the worker is done.
    Closed,
    /// `SMSG_LOGOUT_COMPLETE`: back at the character park on the same socket.
    LoggedOut,
    /// `SMSG_CHARACTER_LOGIN_FAILED`: the server rejected entering this character.
    LoginRefused(u8),
}

/// The logout answers owed to the UI tick, in wire order. A cancel can land in its
/// response's frame, so they are queued rather than fired from the read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogoutSignal {
    /// A timed logout started: `PLAYER_CAMPING`, which the stock CAMP dialog counts
    /// down and its Cancel button calls off.
    Camping,
    /// The same for a quit: `PLAYER_QUITING`.
    Quiting,
    /// The logout was cancelled: `LOGOUT_CANCEL`.
    Cancelled,
    /// Refused for any non-zero reason: the one line the reference shows,
    /// `ERR_LOGOUT_FAILED` (message `0x180` of `DisplayError` `0x5aaf26`).
    Refused,
}

/// `ITEM_PUSH`'s bag selector: the reference's `bag` byte is the 1.12 wire bag (255 = the backpack,
/// 19..=22 an equipped bag), and `ITEM_PUSH` numbers the bar buttons 0..=23 (`0x491bb5`).
const ITEM_PUSH_KEYRING: i64 = -2;
/// The wire slots `OnItemPush` treats as the keyring (`0x491bc3`/`0x491bc8`, 0x51..=0x70), the
/// descriptor's full 32 positions (`ui_loot`'s `PUSH_KEYRING_SLOTS`).
const PUSH_KEYRING_SLOTS: std::ops::RangeInclusive<u32> = 81..=112;

/// `ITEM_PUSH`'s `arg1`, as `ui_loot::push_container` builds it: a wire bag other than 255 gives
/// `bag + 1` (20..=23, the ids the bar buttons carry), a keyring slot `-2`, anything else 0, the
/// backpack.
fn push_container(bag: u8, slot: u32) -> i64 {
    if bag != BAG_PLAYER_INVENTORY {
        return i64::from(bag) + 1;
    }
    if PUSH_KEYRING_SLOTS.contains(&slot) {
        return ITEM_PUSH_KEYRING;
    }
    0
}

/// A `SMSG_ITEM_PUSH_RESULT` for our own character waiting on its item template, so the UI tick
/// can fire `ITEM_PUSH` with the icon path. `OnItemPush 0x491a60` defers the event the same way: on
/// a cache miss (`0x491a93`) it re-enters from the item-cache callback (`0x491ee0`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingItemPush {
    pub entry: u32,
    /// `ITEM_PUSH`'s `arg1`, see [`push_container`].
    pub container: i64,
    /// Frames the UI tick has waited for the template, the reference's callback with no timeout.
    pub tries: u16,
}

/// `SMSG_LOGIN_SETTIMESPEED`: the realm clock advancing at `timescale` game-minutes per real
/// second (vmangos about `0.01667`, real time), the same model as the app's `GameTime`.
struct GameClock {
    /// Minute of the game day (`0..1440`) when the packet arrived.
    base_minute: u32,
    timescale: f32,
    received: Instant,
}

impl GameClock {
    /// The current time in half-minutes (`0..2880`, 1440 = noon), the unit the light samples take.
    fn half_minutes(&self) -> u32 {
        let elapsed = self.received.elapsed().as_secs_f32() * self.timescale;
        let minute = (self.base_minute as f32 + elapsed).rem_euclid(1440.0);
        ((minute * 2.0) as u32).min(2879)
    }
}

struct Shared {
    status: AtomicU32,
    /// The guid handed to `player_login`; `UpdateObject` entries for it feed
    /// `player`.
    self_guid: AtomicU64,
    /// Server map id from the login/worldport packet; `u32::MAX` means no world yet.
    map_id: AtomicU32,
    /// The conversation's NPC: the reference's interaction cell `[0xb4e2d0]`, which the `npc`
    /// token reads and a portrait-bound frame therefore paints. Every window that talks to a
    /// creature writes it — the gossip menu, the quest panels, a vendor's list — and the gossip's
    /// own close does not clear it, because the merchant window opens behind that close and still
    /// calls `SetPortraitTexture(..., "NPC")`.
    interaction_npc: AtomicU64,
    /// 0 = mover claim still pending, 1 = set_active_mover + worldport_ack sent.
    /// Only flips to 1 once the server has streamed our own UpdateObject
    /// (apply_object checks); claiming before that is discarded by vmangos.
    mover_ready: AtomicU32,
    events: Mutex<VecDeque<String>>,
    chars: Mutex<Vec<BnNetChar>>,
    /// The same roster as the protocol's records. The C ABI reads `chars`; the stock VM's rows are
    /// built from these by benilla-app's `roster_record`, the law the client's own enum applies.
    char_records: Mutex<Vec<Character>>,
    /// Every tracked object in the stream window (the client's own object
    /// manager, reduced to what the FFI exposes).
    units: Mutex<HashMap<u64, UnitRec>>,
    /// Units auto-attacking, from `SMSG_ATTACKSTART` to `SMSG_ATTACKSTOP`: the reference's
    /// `[unit+0xc48]`, which picks the victim's CombatWound over StandWound (`0x60ea70`).
    engaged: Mutex<HashSet<u64>>,
    player: Mutex<Option<BnNetPlayer>>,
    /// Worn-item entry -> `ItemDisplayInfo` id, filled from the server's
    /// `SMSG_ITEM_QUERY_SINGLE_RESPONSE` (1.12 ships no Item.dbc, so this
    /// template cache is the only entry->display mapping the client has).
    item_displays: Mutex<HashMap<u32, u32>>,
    /// Entries already asked for, so a stream of updates never re-queries.
    item_asked: Mutex<HashSet<u32>>,
    /// Entries seen on a player but not yet sent as a query.
    item_queue: Mutex<Vec<u32>>,
    /// Full templates from the query answers, keyed by entry.
    item_templates: Mutex<HashMap<u32, ItemTemplate>>,
    /// Entries the server answered with no record, so a row can stop waiting on its template.
    item_unknown: Mutex<HashSet<u32>>,
    /// `ChrClasses`' relic-slot flag for our class (`UnitHasRelicSlot`, `0x519e50`): the RANGED
    /// seat takes a relic for Paladin, Shaman and Druid and a ranged weapon otherwise. Written by
    /// the UI pass that loads the catalog, read by the equip command's slot pick.
    relic_slot: AtomicBool,
    /// Quest log templates, keyed by quest id.
    quests: Mutex<HashMap<u32, QuestTemplateLite>>,
    /// Quest ids already asked for (the log re-sends descriptors constantly).
    quest_asked: Mutex<HashSet<u32>>,
    /// The spell book (learned ids, in `SMSG_INITIAL_SPELLS` order).
    spells: Mutex<Vec<u32>>,
    /// GameObject templates, keyed by entry: the lock slot plus the type and first page a
    /// readable plaque opens from.
    go_templates: Mutex<HashMap<u32, GoTemplate>>,
    go_asked: Mutex<std::collections::HashSet<u32>>,
    /// The readable GameObject whose window the next UI tick should open; drained once.
    go_read: Mutex<Option<u64>>,
    /// `PageText.wdb` chain answers by page id: `(text, next page id)`.
    page_text: Mutex<HashMap<u32, (String, u32)>>,
    /// Occupied action-bar slots: (slot, kind, action).
    actions: Mutex<Vec<(u8, u8, u32)>>,
    /// Casts in flight by caster guid (self included), from SPELL_START until
    /// SPELL_GO / SPELL_FAILED_OTHER.
    casts: Mutex<HashMap<u64, CastState>>,
    /// Our own cast's spell id at its GO, taken once by the player tick: the GO
    /// plays the spell's cast kit as a one-shot (`0x60f34c`,
    /// `creature_anim::route_cast_visuals`), which releasing the hold cannot.
    self_cast_release: Mutex<Option<u32>>,
    /// Our own spell at its START, whatever its cast time: the kit is armed by the
    /// wire, not by the cast bar, because `0x6e7700` plays a kit for an instant
    /// cast too. Taken once by the player tick.
    self_cast_arm: Mutex<Option<u32>>,
    /// Creature templates from `SMSG_CREATURE_QUERY_RESPONSE`, keyed by entry:
    /// name, rank (elite/boss) and creature type - the target frame's data.
    creatures: Mutex<HashMap<u32, CreatureTemplateLite>>,
    /// Creature entries already asked for.
    creature_asked: Mutex<HashSet<u32>>,
    /// The open loot window (`SMSG_LOOT_RESPONSE`.. release/error).
    loot: Mutex<BnNetLoot>,
    /// The open questgiver window (gossip menu / details / reward).
    giver: Mutex<BnNetGiver>,
    /// The live group roster plus the pending-invite popup state.
    party: Mutex<BnNetParty>,
    /// The player trade's session (`SMSG_TRADE_STATUS`/`_EXTENDED`), read by the UI feed.
    trade: Mutex<BnNetTrade>,
    /// The duel session (`SMSG_DUEL_*`).
    duel: Mutex<BnNetDuel>,
    /// The mirror-timer edges (`SMSG_START/PAUSE/STOP_MIRROR_TIMER`) awaiting the UI feed.
    mirror: Mutex<VecDeque<MirrorEdge>>,
    /// The group loot roll packets (`SMSG_LOOT_START_ROLL`..`ALL_PASSED`) awaiting the UI feed.
    loot_rolls: Mutex<VecDeque<LootRollPacket>>,
    /// The open vendor/shop window (`SMSG_LIST_INVENTORY`.. closed).
    vendor: Mutex<BnNetVendor>,
    /// `SMSG_SHOW_BANK`'s banker, cleared when the stock bank frame closes.
    banker: Mutex<Option<u64>>,
    /// `SMSG_BUY_BANK_SLOT_RESULT` codes awaiting the UI message pass.
    bank_errors: Mutex<VecDeque<u32>>,
    /// The open trainer's list (`SMSG_TRAINER_LIST`.. closed), read only by the DLL's own feed.
    trainer: Mutex<BnNetTrainer>,
    /// The account's `CMD_REALM_LIST` rows; the host's server picker reads
    /// these, and `bn_net_realm_pick` world-connects on the chosen one.
    realms: Mutex<Vec<RealmInfo>>,
    /// Bumped whenever `realms` is replaced, so the glue host knows to re-read
    /// its list (the rows themselves are fetched by index).
    realms_epoch: AtomicU64,
    /// Bumped whenever the roster in `chars` is replaced.
    chars_epoch: AtomicU64,
    /// The last menu-mode failure the glue host turns into a status dialog.
    menu_error: Mutex<Option<MenuFailure>>,
    /// The last `CMSG_CHAR_CREATE` reply `(name, code)` for the glue host.
    create_reply: Mutex<Option<(String, u8)>>,
    /// The last `CMSG_CHAR_DELETE` reply `(guid, code)` for the glue host.
    delete_reply: Mutex<Option<(u64, u8)>>,
    /// The last `CMSG_CHAR_RENAME` reply `(guid, name, code)` for the glue host.
    rename_reply: Mutex<Option<(u64, String, u8)>>,
    /// The logon credentials `bn_net_connect` started with, kept so
    /// `bn_net_reconnect` can re-log on without the host re-passing them.
    creds: Mutex<Option<(String, String, String)>>,
    /// The last logon's SRP6 session key, so `RealmPick`'s world connect
    /// re-authenticates on the same key. All-zero when no logon completed.
    session_key: Mutex<[u8; 40]>,
    /// Every `SMSG_AUTH_RESPONSE(AUTH_WAIT_QUEUE)` the world dial reported, as position and the
    /// client tick it landed on — the two `QueueEstimate::sample` takes. The UI tick drains these
    /// into the ring, because the dialog's text is read from the VM's own `GlueStrings`.
    queue_packets: Mutex<VecDeque<(Option<u32>, u32)>>,
    /// The realm being queued for, for the queue text's `%s`; the reference reads it from the
    /// `realmName` CVar it wrote on the way in.
    queue_realm: Mutex<Option<String>>,
    /// Whether the world dial is sitting in a queue right now: the frame that shows it re-texts the
    /// dialog every tick (`0x46bc49`'s queue arm), so the estimate counts down between packets.
    queued: AtomicBool,
    /// Bumped as a dial starts, so the UI tick starts a fresh ring for it (`0x5aab20` zeroes the
    /// ring and the estimate together before the connect).
    connect_gen: AtomicU64,
    /// The queue's abandon latch: the dialog's button sets it and the dial stops waiting, because
    /// a queue can last minutes and would otherwise take its place after the player left.
    connect_cancel: AtomicBool,
    /// The unit the local player picked (`CMSG_SET_SELECTION`). The server never
    /// echoes a selection back, so without this the UI cannot show a target.
    selection: AtomicU64,
    /// Player names from `SMSG_NAME_QUERY_RESPONSE`, keyed by guid.
    names: Mutex<HashMap<u64, String>>,
    /// Player guids a `CMSG_NAME_QUERY` was already sent for.
    names_asked: Mutex<HashSet<u64>>,
    social_events: Mutex<VecDeque<SessionEvent>>,
    ignored: Mutex<HashSet<u64>>,
    emotes: Mutex<Option<std::sync::Arc<benilla_formats::EmoteSoundCatalog>>>,
    emote_texts: Mutex<Option<std::sync::Arc<benilla_formats::EmoteTextCatalog>>>,
    text_emotes: Mutex<VecDeque<crate::chat_vm::PendingTextEmote>>,
    /// A wire event waiting to be fired on the UI tick: a `CHAT_MSG_*` line, or one of the
    /// error-frame messages, which are the same shape — an event name and its arguments.
    chat_events: Mutex<VecDeque<(String, Vec<ScriptValue>)>>,
    /// `SMSG_INVENTORY_CHANGE_FAILURE` reasons waiting for the UI tick, which turns each into the
    /// stock `UI_ERROR_MESSAGE` line (`DisplayError` `0x496720`). Queued because the Lua VM lives
    /// on the UI thread and the string is read from the player's own `GlobalStrings`.
    inv_fails: Mutex<VecDeque<u8>>,
    /// `SMSG_CAST_FAILED` refusals waiting for the UI tick, which resolves the reason through the
    /// app's cast-failure table (`benilla-app/src/ui_action/cast_fail.rs`) and fires the stock
    /// `UI_ERROR_MESSAGE` line. Queued for the same reason as `inv_fails`.
    cast_fails: Mutex<VecDeque<(u32, u8, Option<u32>)>>,
    /// `SMSG_SPELL_GO` hits awaiting the impact leg, which reads `Spell.dbc` on the UI tick.
    spell_hits: Mutex<VecDeque<(u32, u64)>>,
    /// `SMSG_SPELL_START` for a caster that is not us, awaiting its precast kit: `0x6e7700` hands
    /// every caster to `0x6ec220`, so a boss's wind-up shows the same effect models we do.
    precast_kits: Mutex<VecDeque<(u64, u32)>>,
    /// `SMSG_SPELL_GO` for a caster that is not us, awaiting its cast kit (`0x6e807b`): the clip
    /// the caster plays and the effect models that kit spawns.
    release_kits: Mutex<VecDeque<(u64, u32)>>,
    /// `SMSG_SPELL_GO`'s hit list awaiting each victim's impact kit (`0x6e8bf0`). `Spell.dbc`
    /// gates it: an instant spell impacts now, a missile's impact waits for the missile.
    /// The logout answers waiting for the UI tick, which owns the Lua VM: the events the
    /// stock CAMP and QUIT dialogs hang off and the refusal line, whose text comes from the
    /// player's own `GlobalStrings`.
    logout_signals: Mutex<VecDeque<LogoutSignal>>,
    /// The reference's `LogoutState`: the pending byte (`[session+0x1b1d]`, `0x5ab000`
    /// drops a second ask while it is set) and the quit byte (`0x5ab053`), the one bit the
    /// wire lacks because a quit is also a `CMSG_LOGOUT_REQUEST`.
    logout_pending: AtomicBool,
    logout_quitting: AtomicBool,
    /// Our own pushes waiting on their item templates, in wire order: `ITEM_PUSH` fires once the
    /// icon is resolvable, so the stock bag buttons animate when the server says the item landed.
    item_pushes: Mutex<VecDeque<PendingItemPush>>,
    /// The pending resurrection offer's caster and its popup flags
    /// (`SMSG_RESURRECT_REQUEST`), 0 when none.
    resurrect_from: AtomicU64,
    resurrect_sickness: AtomicU32,
    resurrect_has_timer: AtomicU32,
    /// The spirit healer asking to confirm the XP loss
    /// (`SMSG_SPIRIT_HEALER_CONFIRM`), 0 when none.
    spirit_healer: AtomicU64,
    /// Bumped per `SMSG_SPIRIT_HEALER_CONFIRM`: the confirm announces per message, so a
    /// cancelled dialog returns on the next one (`0x5ed420` into `SpiritHealerDialog` `0x5df730`).
    spirit_confirm: AtomicU32,
    /// `SMSG_CORPSE_RECLAIM_DELAY` in ms, 0 until the server sends one.
    corpse_delay_ms: AtomicU32,
    /// The `MSG_CORPSE_QUERY` answer, held only while a ghost (`0xb4e284`-`0xb4e320`).
    corpse: Mutex<Option<UiCorpse>>,
    /// Whether our own guid is in melee auto-attack, from
    /// `SMSG_ATTACKSTART`/`SMSG_ATTACKSTOP`.
    self_attacking: AtomicU32,
    /// The attack lock (`+0xc48`): the unit our auto-attack was started on, 0 when
    /// none. Stored when `CMSG_ATTACKSWING` goes out, cleared only by the
    /// `SMSG_ATTACKSTOP` echo (`0x624e40`); `StopAttack` leaves it held, so a press
    /// that follows a stop is another stop, not a fresh swing.
    attack_target: AtomicU64,
    /// The stop-in-flight flag (`+0xc54`, `0x624370`): set when `CMSG_ATTACKSTOP`
    /// goes out, cleared by its echo. `0x5ecb70` sends the swing while it is set even
    /// with the lock held, the target switch's stop-then-re-swing.
    stop_in_flight: AtomicU32,
    /// The latched melee refusal (`0x5ecdb0`): code 1 out of range, 2 bad facing,
    /// with the time its next line is due. A landed swing clears it (`0x5ea800`);
    /// each shown line re-arms it four seconds later (`0x5ec9b6`).
    swing_refusal: Mutex<Option<(u8, std::time::Instant)>>,
    /// The latched click refusal: code 1 past the service range, 2 the healer
    /// refusing a corpse, with the time its next line is due and the lines left.
    /// The reference stays silent here because it walks up first
    /// (`CanAutoInteract 0x60f900`); that walk runs only with `AutoInteract` on, so past it without
    /// the option the stock line says what the walk would have done. A click that reaches a service
    /// clears it.
    click_refusal: Mutex<Option<(u8, std::time::Instant, u8)>>,
    /// The talk walk `bn_net_unit_click` asked the mover for: `StartAutoMoveToObject(&guid, 5)`
    /// (`0x611130`), one cell like the reference's mode `0xc4d888`, so a newer click replaces it.
    /// The mover takes it on its next tick and owes the service at the stop (`0x60fa20`).
    talk_walk: Mutex<u64>,
    /// Our body's main-hand swing clip ([`swing_anim_main`]), resolved when the
    /// server starts our attack and again on a local swing press. The reference
    /// re-reads the armed main hand at each swing; the weapon cannot change
    /// without an equip, which stops and restarts the attack latch.
    self_swing_anim: AtomicU32,
    /// `SMSG_STANDSTATE_UPDATE`'s byte, held for the body thread to apply as the
    /// reference's `0x603e50` does: 0 is no update, else the stand state plus one.
    stand_state_update: AtomicU32,
    /// The `SMSG_LEVELUP_INFO` gains, parked by the level they reached and taken by the
    /// `UNIT_FIELD_LEVEL` edge that fires `PLAYER_LEVEL_UP`: the packet and the descriptor update
    /// are separate sends, in either order (`0x5e38c0`). The talent-point argument is not on the
    /// wire, it is `(level >= 10)` (`0x5e407c`), as benilla-app's `combat_log::text::level_up` reads it.
    level_up_gains: Mutex<Vec<(LevelUpInfo, u32)>>,
    /// The last `SMSG_QUESTGIVER_STATUS` per NPC guid: the overhead `!`/`?` the marker lane
    /// draws. The server only ever answers a query (`QuestHandler.cpp:36-77`), so this holds the
    /// answer to the client's own ask, mirroring benilla's `QuestGiver` store.
    quest_status: Mutex<HashMap<u64, u32>>,
    /// The last `SMSG_TAXINODE_STATUS` per flight master guid: `false` draws the green `!`.
    taxi_known: Mutex<HashMap<u64, bool>>,
    /// The realm clock from `SMSG_LOGIN_SETTIMESPEED`, advanced by its timescale; `None`
    /// until the server sends one (the lighting keeps noon until then).
    game_time: Mutex<Option<GameClock>>,
    /// `SMSG_INIT_WORLD_STATES`' zone table plus every `SMSG_UPDATE_WORLD_STATE` write, and a
    /// generation that moves on each so the world map's landmark pass rebuilds only on change
    /// (`0x48fa0d`).
    world_states: Mutex<(u64, HashMap<u32, u32>)>,
    /// Bumped by the packets whose answers can move a marker without touching our descriptor
    /// block (`SMSG_SET_FACTION_STANDING`, the quest-update packets, `SMSG_GROUP_LIST`); the
    /// sweep re-asks every giver when it moves, the app's `QuestGiver::bump_reask`.
    quest_epoch: AtomicU64,
    /// The quest panel's teardown latch (`0x501130`'s cell zero), set by the packets whose own
    /// handler ends with it: the UI pass answers it with the one `QUEST_FINISHED` the stock
    /// `QuestFrame` hides on.
    quest_finish_owed: AtomicBool,
    /// `0xbe0824` (`closeOnCancel`), written by the details, request and reward publishers and read
    /// by `DeclineQuest`'s fork (`0x5013f0`).
    quest_close_on_cancel: AtomicU32,
    /// Latest player pose fed by the host (UE pawn) so the world worker can
    /// echo it back to the server on every heartbeat. None before the host
    /// starts its tick, (pos, yaw) afterward.
    last_pose: Mutex<Option<([f32; 3], f32)>>,
    /// A same-map teleport the server sent for our own guid (`MSG_MOVE_TELEPORT_ACK`),
    /// waiting for the game thread's next `bn_player_tick` to snap the body. Taken
    /// once; `None` on an ordinary frame.
    self_teleport: Mutex<Option<([f32; 3], f32)>>,
    /// A `SMSG_MONSTER_MOVE` naming our own guid: the server drives our body along its path
    /// (Charge, a taxi landing, fear). benilla-app `player/server_ride.rs` gives that spline the
    /// pose until it ends; `bn_player_tick` samples it every frame.
    self_ride: Mutex<Option<Spline>>,
    /// The `CMSG_MOVE_SPLINE_DONE` owed for the ride that just ended. vmangos drops every
    /// movement packet until the ack carries its newest spline id (`MovementHandler.cpp:295`),
    /// so an un-acked ride is what leaves the two coordinates disagreeing.
    ride_ack_owed: Mutex<Option<u32>>,
    /// The server has told us where this session's character stands (its own
    /// create). Until then `last_pose` is the host's placeholder - after a
    /// character switch it still holds the previous body's feet - and must not
    /// replace the self record the host reads as the login pose.
    self_pose_from_server: AtomicBool,
    /// Host's latest directional input: (forward, strafe, turn) each -1..1.
    /// Positive forward = W, negative = S. Positive strafe = D, negative = A.
    /// Positive turn = right, negative = left.
    last_input: Mutex<(f32, f32, f32)>,
}

impl Shared {
    fn set(&self, status: u32) {
        self.status.store(status, Ordering::SeqCst);
    }

    fn status(&self) -> u32 {
        self.status.load(Ordering::SeqCst)
    }

    fn event(&self, line: impl Into<String>) {
        let line = line.into();
        let mut q = self.events.lock().unwrap_or_else(|e| e.into_inner());
        // The host drains this every frame; the cap only guards a host that
        // stopped polling while the server keeps talking.
        if q.len() >= 1024 {
            q.pop_front();
        }
        q.push_back(line);
    }

    fn drain_events(&self, cap: usize) -> String {
        let mut q = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        while let Some(line) = q.pop_front() {
            if out.len() + line.len() + 1 > cap {
                break;
            }
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

/// Read the shared roster under its lock: `f` maps the rows to its own shape.
/// The shared state is created lazily, so this always yields `Some`.
pub(crate) fn with_chars<R>(f: impl FnOnce(&[BnNetChar]) -> R) -> Option<R> {
    let sh = shared();
    let rows = sh.chars.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&rows))
}

/// The server's current map id, or `None` before the first login/worldport packet.
pub(crate) fn current_map_id() -> Option<u32> {
    let id = shared().map_id.load(Ordering::SeqCst);
    (id != u32::MAX).then_some(id)
}

/// The world-state table's generation: bumped by every `SMSG_INIT_WORLD_STATES` and
/// `SMSG_UPDATE_WORLD_STATE`, the edge the world map's landmark sources rebuild on.
pub(crate) fn world_state_epoch() -> u64 {
    shared()
        .world_states
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .0
}

/// The world-state table, cloned for a landmark rebuild.
pub(crate) fn ui_world_states() -> HashMap<u32, u32> {
    shared()
        .world_states
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .1
        .clone()
}

/// Drop the table with the world session that filled it, so the next login's landmark pass
/// starts from nothing rather than the previous zone's holds.
fn clear_world_states(sh: &Shared) {
    let mut states = sh.world_states.lock().unwrap_or_else(|e| e.into_inner());
    *states = (states.0.wrapping_add(1), HashMap::new());
}

/// The realm's time of day in half-minutes (`0..2880`, 1440 = noon), advanced from
/// `SMSG_LOGIN_SETTIMESPEED`; `None` until that packet arrives.
pub(crate) fn world_time_half_minutes() -> Option<u32> {
    shared()
        .game_time
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(GameClock::half_minutes)
}

fn shared() -> &'static Shared {
    static SHARED: OnceLock<Shared> = OnceLock::new();
    SHARED.get_or_init(|| Shared {
        status: AtomicU32::new(ST_IDLE),
        self_guid: AtomicU64::new(0),
        map_id: AtomicU32::new(u32::MAX),
        interaction_npc: AtomicU64::new(0),
        mover_ready: AtomicU32::new(0),
        events: Mutex::new(VecDeque::new()),
        chars: Mutex::new(Vec::new()),
        char_records: Mutex::new(Vec::new()),
        units: Mutex::new(HashMap::new()),
        engaged: Mutex::new(HashSet::new()),
        player: Mutex::new(None),
        item_displays: Mutex::new(HashMap::new()),
        item_asked: Mutex::new(HashSet::new()),
        item_queue: Mutex::new(Vec::new()),
        item_templates: Mutex::new(HashMap::new()),
        item_unknown: Mutex::new(HashSet::new()),
        relic_slot: AtomicBool::new(false),
        quests: Mutex::new(HashMap::new()),
        quest_asked: Mutex::new(HashSet::new()),
        spells: Mutex::new(Vec::new()),
        go_templates: Mutex::new(HashMap::new()),
        go_asked: Mutex::new(std::collections::HashSet::new()),
        go_read: Mutex::new(None),
        page_text: Mutex::new(HashMap::new()),
        actions: Mutex::new(Vec::new()),
        casts: Mutex::new(HashMap::new()),
        self_cast_release: Mutex::new(None),
        self_cast_arm: Mutex::new(None),
        creatures: Mutex::new(HashMap::new()),
        creature_asked: Mutex::new(HashSet::new()),
        loot: Mutex::new(BnNetLoot::default()),
        giver: Mutex::new(BnNetGiver::default()),
        party: Mutex::new(BnNetParty::default()),
        trade: Mutex::new(BnNetTrade::default()),
        duel: Mutex::new(BnNetDuel::default()),
        mirror: Mutex::new(VecDeque::new()),
        loot_rolls: Mutex::new(VecDeque::new()),
        vendor: Mutex::new(BnNetVendor::default()),
        banker: Mutex::new(None),
        bank_errors: Mutex::new(VecDeque::new()),
        trainer: Mutex::new(BnNetTrainer::default()),
        realms: Mutex::new(Vec::new()),
        realms_epoch: AtomicU64::new(0),
        chars_epoch: AtomicU64::new(0),
        menu_error: Mutex::new(None),
        create_reply: Mutex::new(None),
        delete_reply: Mutex::new(None),
        rename_reply: Mutex::new(None),
        creds: Mutex::new(None),
        session_key: Mutex::new([0u8; 40]),
        queue_packets: Mutex::new(VecDeque::new()),
        queue_realm: Mutex::new(None),
        queued: AtomicBool::new(false),
        connect_gen: AtomicU64::new(0),
        connect_cancel: AtomicBool::new(false),
        selection: AtomicU64::new(0),
        names: Mutex::new(HashMap::new()),
        names_asked: Mutex::new(HashSet::new()),
        chat_events: Mutex::new(VecDeque::new()),
        social_events: Mutex::new(VecDeque::new()),
        ignored: Mutex::new(HashSet::new()),
        emotes: Mutex::new(None),
        emote_texts: Mutex::new(None),
        text_emotes: Mutex::new(VecDeque::new()),
        inv_fails: Mutex::new(VecDeque::new()),
        cast_fails: Mutex::new(VecDeque::new()),
        spell_hits: Mutex::new(VecDeque::new()),
        precast_kits: Mutex::new(VecDeque::new()),
        release_kits: Mutex::new(VecDeque::new()),
        logout_signals: Mutex::new(VecDeque::new()),
        logout_pending: AtomicBool::new(false),
        logout_quitting: AtomicBool::new(false),
        item_pushes: Mutex::new(VecDeque::new()),
        resurrect_from: AtomicU64::new(0),
        resurrect_sickness: AtomicU32::new(0),
        resurrect_has_timer: AtomicU32::new(0),
        spirit_healer: AtomicU64::new(0),
        spirit_confirm: AtomicU32::new(0),
        corpse_delay_ms: AtomicU32::new(0),
        corpse: Mutex::new(None),
        self_attacking: AtomicU32::new(0),
        attack_target: AtomicU64::new(0),
        stop_in_flight: AtomicU32::new(0),
        swing_refusal: Mutex::new(None),
        click_refusal: Mutex::new(None),
        talk_walk: Mutex::new(0),
        self_swing_anim: AtomicU32::new(16),
        stand_state_update: AtomicU32::new(0),
        level_up_gains: Mutex::new(Vec::new()),
        quest_status: Mutex::new(HashMap::new()),
        taxi_known: Mutex::new(HashMap::new()),
        game_time: Mutex::new(None),
        world_states: Mutex::new((0, HashMap::new())),
        quest_epoch: AtomicU64::new(0),
        quest_finish_owed: AtomicBool::new(false),
        quest_close_on_cancel: AtomicU32::new(0),
        last_pose: Mutex::new(None),
        self_teleport: Mutex::new(None),
        self_ride: Mutex::new(None),
        ride_ack_owed: Mutex::new(None),
        self_pose_from_server: AtomicBool::new(false),
        last_input: Mutex::new((0.0f32, 0.0f32, 0.0f32)),
    })
}

fn commands() -> &'static Mutex<Option<Sender<Cmd>>> {
    static CMD: OnceLock<Mutex<Option<Sender<Cmd>>>> = OnceLock::new();
    CMD.get_or_init(|| Mutex::new(None))
}

pub(crate) fn send_cmd(cmd: Cmd) -> bool {
    let guard = commands().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(tx) => tx.send(cmd).is_ok(),
        None => false,
    }
}

// ---- snapshots for the UI feed ----
//
// The UI feed runs on the game thread while the session thread keeps writing the
// shared state, so every accessor clones what it needs under its own lock and
// returns; no lock is held while the Lua VM runs.

/// One tracked object as the unit frames need it.
pub(crate) struct UiUnitRec {
    pub kind: u8,
    pub fields: ObjectFields,
    pub pos: [f32; 3],
    pub facing: f32,
}

/// One tracked object's rendered feet: the same pose `bn_net_unit` answers, the live spline
/// included. The dll's own per-frame world readers (the selection ring, the nameplates) seat on it
/// so they never disagree with what the host is drawing.
pub(crate) fn ui_unit_pose(guid: u64) -> Option<[f32; 3]> {
    if guid == 0 {
        return None;
    }
    let sh = shared();
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let rec = units.get(&guid)?;
    Some(effective_pose(rec).0)
}

/// One tracked object by guid, cloned.
pub(crate) fn ui_unit(guid: u64) -> Option<UiUnitRec> {
    if guid == 0 {
        return None;
    }
    let sh = shared();
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let rec = units.get(&guid)?;
    Some(UiUnitRec {
        kind: rec.kind,
        fields: rec.fields.clone(),
        pos: rec.pos,
        facing: rec.facing,
    })
}

pub(crate) fn ui_self_guid() -> u64 {
    shared().self_guid.load(Ordering::SeqCst)
}

/// The conversation's NPC: the guid the `npc` unit token names (`[0xb4e2d0]`).
pub(crate) fn ui_interaction_npc() -> u64 {
    shared().interaction_npc.load(Ordering::SeqCst)
}

/// The cell a window that talks to a creature writes. A zero names nobody and keeps what the
/// player is already talking to.
fn note_interaction_npc(guid: u64, sh: &Shared) {
    if guid != 0 {
        sh.interaction_npc.store(guid, Ordering::SeqCst);
    }
}

/// Our own cast's spell id at its GO, taken once: the player tick plays that
/// spell's cast kit as a one-shot (`SpellVisual` stage `cast`,
/// `creature_anim::route_cast_visuals`).
pub(crate) fn take_self_cast_release() -> Option<u32> {
    shared()
        .self_cast_release
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// Our own spell at its START, whatever its cast time, taken once by the player
/// tick: `0x6e7700` plays a kit for an instant cast too, so the kit is armed by
/// the wire and not by the cast bar.
pub(crate) fn take_self_cast_arm() -> Option<u32> {
    shared()
        .self_cast_arm
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// The server's same-map teleport for our own body, taken once by the player
/// tick: benilla-app's `SessionEvent::Teleport` snap in this middle layer.
pub(crate) fn take_self_teleport() -> Option<([f32; 3], f32)> {
    shared()
        .self_teleport
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

#[cfg(test)]
mod self_teleport_tests {
    use super::*;
    use benilla_protocol::wire::Vector3d;

    /// Both tests mutate the process-wide `Shared`.
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn own_teleport_is_queued_once() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sh = shared();
        let old = sh.self_guid.swap(0x5E1F_0000_0000_0001, Ordering::SeqCst);
        *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) = None;
        handle_packet(
            &ServerPacket::Teleport {
                guid: 0x5E1F_0000_0000_0001,
                counter: 7,
                position: Vector3d {
                    x: 1.5,
                    y: -2.25,
                    z: 3.0,
                },
                orientation: 1.25,
            },
            sh,
        );
        assert_eq!(take_self_teleport(), Some(([1.5, -2.25, 3.0], 1.25)));
        assert_eq!(take_self_teleport(), None);
        sh.self_guid.store(old, Ordering::SeqCst);
    }

    #[test]
    fn other_guid_is_ignored() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sh = shared();
        let old = sh.self_guid.swap(0x5E1F_0000_0000_0002, Ordering::SeqCst);
        *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) = None;
        handle_packet(
            &ServerPacket::Teleport {
                guid: 9,
                counter: 1,
                position: Vector3d {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                },
                orientation: 0.0,
            },
            sh,
        );
        assert_eq!(take_self_teleport(), None);
        sh.self_guid.store(old, Ordering::SeqCst);
    }
}

/// Queue one `|`-joined line for the host's net-event reader.
pub(crate) fn push_event(line: String) {
    shared().event(line);
}

pub(crate) fn ui_selection() -> u64 {
    shared().selection.load(Ordering::SeqCst)
}

/// The axes the stock bindings last held, `(forward, strafe, turn)`: the same input the session
/// thread turns into `MSG_MOVE_START_*` edges, which is what the tutorial's movement site reads.
pub(crate) fn ui_input() -> (f32, f32, f32) {
    *shared()
        .last_input
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn ui_player() -> Option<BnNetPlayer> {
    *shared().player.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn ui_names() -> HashMap<u64, String> {
    shared()
        .names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn ui_player_name(guid: u64) -> Option<String> {
    shared()
        .names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&guid)
        .cloned()
}

pub(crate) fn ask_player_name(guid: u64) {
    if guid != 0 {
        let _ = send_cmd(Cmd::NameQuery { guid });
    }
}

pub(crate) fn push_social_event(event: SessionEvent) {
    let sh = shared();
    let mut q = sh.social_events.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 128 {
        q.pop_front();
    }
    q.push_back(event);
}

pub(crate) fn take_social_events() -> Vec<SessionEvent> {
    let sh = shared();
    let mut q = sh.social_events.lock().unwrap_or_else(|e| e.into_inner());
    q.drain(..).collect()
}

pub(crate) fn set_ignored(guids: HashSet<u64>) {
    *shared().ignored.lock().unwrap_or_else(|e| e.into_inner()) = guids;
}

pub(crate) fn is_ignored(guid: u64) -> bool {
    shared()
        .ignored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&guid)
}

pub(crate) fn ui_unit_female(guid: u64) -> bool {
    let sh = shared();
    sh.units
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&guid)
        .is_some_and(|rec| (rec.fields.unit_bytes_0().unwrap_or(0) >> 16) & 0xff == 1)
}

pub(crate) fn seat_emotes(emotes: Option<std::sync::Arc<benilla_formats::EmoteSoundCatalog>>) {
    *shared().emotes.lock().unwrap_or_else(|e| e.into_inner()) = emotes;
}

pub(crate) fn ui_emotes() -> Option<std::sync::Arc<benilla_formats::EmoteSoundCatalog>> {
    shared()
        .emotes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn seat_emote_texts(texts: Option<std::sync::Arc<benilla_formats::EmoteTextCatalog>>) {
    *shared()
        .emote_texts
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = texts;
}

pub(crate) fn ui_emote_texts() -> Option<std::sync::Arc<benilla_formats::EmoteTextCatalog>> {
    shared()
        .emote_texts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn push_text_emote(guid: u64, text_id: u32, target: String) {
    let sh = shared();
    let mut q = sh.text_emotes.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 256 {
        q.pop_front();
    }
    q.push_back(crate::chat_vm::PendingTextEmote {
        performer: guid,
        text_id,
        target,
        tries: 0,
    });
}

pub(crate) fn drain_text_emotes() -> Vec<crate::chat_vm::PendingTextEmote> {
    let sh = shared();
    let mut q = sh.text_emotes.lock().unwrap_or_else(|e| e.into_inner());
    q.drain(..).collect()
}

pub(crate) fn requeue_text_emotes(pending: Vec<crate::chat_vm::PendingTextEmote>) {
    let sh = shared();
    let mut q = sh.text_emotes.lock().unwrap_or_else(|e| e.into_inner());
    for p in pending.into_iter().rev() {
        if q.len() >= 256 {
            q.pop_back();
        }
        q.push_front(p);
    }
}

/// Push one line onto the host's event queue (`bn_net_event`), for the middle layer's
/// own signals: the drained UI intents, the errors the VM cannot show by itself.
pub(crate) fn note(line: impl Into<String>) {
    shared().event(line);
}

/// Queue an event the network thread read off the wire — a `CHAT_MSG_*` line or an error-frame
/// message — for [`take_chat_events`] to fire on the UI tick. Bounded: a UI that is not draining
/// cannot grow the queue without limit.
pub(crate) fn push_chat_event(name: &'static str, args: Vec<ScriptValue>) {
    let sh = shared();
    let mut q = sh.chat_events.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 256 {
        q.pop_front();
    }
    q.push_back((name.to_string(), args));
}

/// Drain every queued chat event; called from the UI tick, which owns the Lua VM.
pub(crate) fn take_chat_events() -> Vec<(String, Vec<ScriptValue>)> {
    let sh = shared();
    let mut q = sh.chat_events.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// Hand a refused equip/use to the UI tick, which fires `UI_ERROR_MESSAGE` for it.
pub(crate) fn push_inv_fail(reason: u8) {
    let sh = shared();
    let mut q = sh.inv_fails.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 8 {
        q.pop_front();
    }
    q.push_back(reason);
}

/// Drain the refusal reasons the UI tick has to show, in wire order.
pub(crate) fn take_inv_fails() -> Vec<u8> {
    let sh = shared();
    let mut q = sh.inv_fails.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// Hand the server's refusal of our own cast to the UI tick, which shows the client's own error
/// line for the reason. Capped like [`push_inv_fail`]: a held key that spams casts shows the
/// newest refusals, not the oldest.
pub(crate) fn push_cast_fail(spell_id: u32, reason: u8, arg: Option<u32>) {
    let sh = shared();
    let mut q = sh.cast_fails.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 8 {
        q.pop_front();
    }
    q.push_back((spell_id, reason, arg));
}

#[derive(Clone, Debug)]
pub(crate) enum VisualEvent {
    Start {
        caster: u64,
        spell: u32,
        cast_time_ms: u32,
    },
    Go {
        caster: u64,
        spell: u32,
        hits: Vec<u64>,
        misses: Vec<(u64, u8)>,
        dest: Option<[f32; 3]>,
        ammo_display_id: Option<u32>,
    },
    Fail {
        caster: u64,
        spell: u32,
    },
    ProjectilePosition {
        caster: u64,
        cast_id: u8,
        position: [f32; 3],
    },
    PreResurrect {
        guid: u64,
    },
    /// A landed or whiffed melee swing: the resolver rings the attacker's weapon kit
    /// (`WeaponSwingSounds2` by weight and crit, the miss whoosh by handedness).
    Swing {
        attacker: u64,
        victim: u64,
        hit_info: u32,
    },
}

fn visual_events() -> &'static Mutex<VecDeque<VisualEvent>> {
    static EVENTS: OnceLock<Mutex<VecDeque<VisualEvent>>> = OnceLock::new();
    EVENTS.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub(crate) fn push_visual_event(event: VisualEvent) {
    let mut queue = visual_events().lock().unwrap_or_else(|e| e.into_inner());
    if queue.len() >= 128 {
        queue.pop_front();
    }
    queue.push_back(event);
}

pub(crate) fn take_visual_events() -> Vec<VisualEvent> {
    let mut queue = visual_events().lock().unwrap_or_else(|e| e.into_inner());
    queue.drain(..).collect()
}

pub(crate) fn clear_visual_events() {
    visual_events()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Queue one `(spell, hit guid)` of a `SMSG_SPELL_GO` for the UI tick, which owns the `Spell.dbc`
/// catalogs the impact leg reads (Speed and the hostility tables, [`spell_wound`]).
pub(crate) fn push_spell_hit(spell_id: u32, victim: u64) {
    let sh = shared();
    let mut q = sh.spell_hits.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 32 {
        q.pop_front();
    }
    q.push_back((spell_id, victim));
}

/// Drain the spell impacts the UI tick has to react to, in wire order.
pub(crate) fn take_spell_hits() -> Vec<(u32, u64)> {
    let sh = shared();
    let mut q = sh.spell_hits.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// The three kit queues, drained in wire order and capped like [`push_spell_hit`]: the tick that
/// reads `SpellVisual.dbc` takes them.
fn drain_kits(queue: &Mutex<VecDeque<(u64, u32)>>) -> Vec<(u64, u32)> {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// A caster that is not us, at `SMSG_SPELL_START`: its precast kit.
pub(crate) fn take_precast_kits() -> Vec<(u64, u32)> {
    drain_kits(&shared().precast_kits)
}

/// A caster that is not us, at `SMSG_SPELL_GO`: its cast kit.
pub(crate) fn take_release_kits() -> Vec<(u64, u32)> {
    drain_kits(&shared().release_kits)
}

/// Whether the kit lane prints its own chain, for a probe run (`BN_CAST_TRACE=1`).
pub(crate) fn cast_trace() -> bool {
    env_var("BN_CAST_TRACE").is_some()
}

/// Queue one `(guid, spell)` of a kit the UI tick has to resolve on a unit that is not us.
fn push_kit(queue: &Mutex<VecDeque<(u64, u32)>>, stage: &str, unit: u64, spell: u32) {
    if cast_trace() {
        eprintln!("BnCastLane: wire {stage} unit={unit} spell={spell}");
    }
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 32 {
        q.pop_front();
    }
    q.push_back((unit, spell));
}

/// [`spell_wound`] for the UI tick, which holds the `Spell.dbc` row the impact gates read.
pub(crate) fn ui_spell_wound(victim: u64) -> Option<(u16, bool)> {
    spell_wound(shared(), victim)
}

/// Drain the cast refusals the UI tick has to show, in wire order.
pub(crate) fn take_cast_fails() -> Vec<(u32, u8, Option<u32>)> {
    let sh = shared();
    let mut q = sh.cast_fails.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// `LogoutState::apply_response` (`benilla-app/src/ui_logout.rs`): what the server's answer means.
/// A non-zero reason refuses with the one error line and disarms both latches, so a logout
/// refused in combat is retryable and a quit refused there cannot exit later; an instant answer
/// says nothing, as the completion follows at once; a timed one opens the dialog the stored quit
/// byte picks.
pub(crate) fn apply_logout_response(
    reason: u32,
    instant: bool,
    pending: &mut bool,
    quitting: &mut bool,
) -> Option<LogoutSignal> {
    if reason != 0 {
        *quitting = false;
        *pending = false;
        return Some(LogoutSignal::Refused);
    }
    if instant {
        return None;
    }
    Some(if *quitting {
        LogoutSignal::Quiting
    } else {
        LogoutSignal::Camping
    })
}

/// Queue one logout answer for the UI tick, which owns the VM and fires it. Bounded like
/// the chat queue, so a UI that stops draining cannot grow it.
pub(crate) fn push_logout_signal(signal: LogoutSignal) {
    let sh = shared();
    let mut q = sh.logout_signals.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 16 {
        q.pop_front();
    }
    q.push_back(signal);
}

/// Drain the logout answers in wire order.
pub(crate) fn take_logout_signals() -> Vec<LogoutSignal> {
    let sh = shared();
    let mut q = sh.logout_signals.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// The reference's `LogoutState` latches, read and written from either thread: the UI tick
/// sets them when it turns the Lua verbs into packets, the worker clears them on the answers.
pub(crate) fn logout_pending() -> bool {
    shared().logout_pending.load(Ordering::SeqCst)
}

pub(crate) fn set_logout_pending(on: bool) {
    shared().logout_pending.store(on, Ordering::SeqCst);
}

pub(crate) fn logout_quitting() -> bool {
    shared().logout_quitting.load(Ordering::SeqCst)
}

pub(crate) fn set_logout_quitting(on: bool) {
    shared().logout_quitting.store(on, Ordering::SeqCst);
}

/// Drain the pushes waiting on their item templates, in wire order.
pub(crate) fn take_item_pushes() -> Vec<PendingItemPush> {
    let sh = shared();
    let mut q = sh.item_pushes.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    q.drain(..).collect()
}

/// Put back the pushes still waiting, in front of anything queued since, keeping wire order.
pub(crate) fn keep_item_pushes(mut still: Vec<PendingItemPush>) {
    if still.is_empty() {
        return;
    }
    still.reverse();
    let sh = shared();
    let mut q = sh.item_pushes.lock().unwrap_or_else(|e| e.into_inner());
    for p in still {
        q.push_front(p);
    }
}

/// A server-created GameObject the swept solver has to walk against: the model its
/// `GameObjectDisplayInfo` row names, plus the pose the reference places it with.
pub(crate) struct GoCollider {
    pub guid: u64,
    pub pos: [f32; 3],
    pub quat: [f32; 4],
    pub scale: f32,
    pub display_id: u32,
}

/// Every GameObject within `max_yd` of `from`, nearest first, at most `cap` rows.
pub(crate) fn go_colliders(from: [f32; 3], max_yd: f32, cap: usize) -> Vec<GoCollider> {
    let sh = shared();
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(f32, GoCollider)> = units
        .iter()
        .filter(|(_, rec)| rec.kind == 5)
        .map(|(guid, rec)| {
            let (pos, facing) = effective_pose(rec);
            let wire = rec.fields.gameobject_rotation();
            let quat = match wire {
                Some(q) if q.iter().map(|c| c * c).sum::<f32>() > 0.5 => q,
                _ => crate::q_rot_z(facing),
            };
            let d = {
                let (dx, dy, dz) = (pos[0] - from[0], pos[1] - from[1], pos[2] - from[2]);
                (dx * dx + dy * dy + dz * dz).sqrt()
            };
            (
                d,
                GoCollider {
                    guid: *guid,
                    pos,
                    quat,
                    scale: rec.fields.object_scale_x().unwrap_or(1.0),
                    display_id: rec.fields.gameobject_displayid().unwrap_or(0).max(0) as u32,
                },
            )
        })
        .filter(|(d, _)| *d <= max_yd)
        .collect();
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    rows.truncate(cap);
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The roster row's name for `guid` (our own character's name arrives this way).
pub(crate) fn ui_roster_name(guid: u64) -> Option<String> {
    with_chars(|rows| {
        rows.iter().find(|c| c.guid == guid).map(|c| {
            unsafe { CStr::from_ptr(c.name.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        })
    })
    .flatten()
}

pub(crate) fn ui_creature(entry: u32) -> Option<CreatureTemplateLite> {
    shared()
        .creatures
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .cloned()
}

/// A creature's name resolved through its guid's template entry: the client
/// keeps creature names in a record cache keyed by entry, not a guid table
/// (`NameCache::resolve_unit`), so `UnitName("target")` reads it as soon as
/// `SMSG_CREATURE_QUERY_RESPONSE` answers - `UNKNOWNOBJECT` until then.
pub(crate) fn ui_creature_name(guid: u64) -> Option<String> {
    let entry = ui_unit(guid)?.fields.object_entry().filter(|&e| e != 0)?;
    ui_creature(entry)
        .map(|c| c.name)
        .filter(|name| !name.is_empty())
}

pub(crate) fn ui_quests() -> HashMap<u32, QuestTemplateLite> {
    shared()
        .quests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(id, q)| (*id, q.clone()))
        .collect()
}

pub(crate) fn ui_item_info(entry: u32) -> BnNetItemInfo {
    let templates = shared()
        .item_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    item_info_row(entry, &templates)
}

/// The template facts a bag slot's view reads, `None` while the query is out — the reference's
/// uncached template, which `0x5d9ff0` reads as not equippable and the dispatcher's gates end
/// silently.
#[derive(Clone, Copy)]
pub(crate) struct SlotTemplate {
    /// The class (`[rec+0x0]`), read by the use gates and the projectile arm (`0x5e1704`).
    pub class: u32,
    /// `StartQuest`: a quest starter offers its quest instead of equipping (`0x5d8dd2`).
    pub start_quest: u32,
    /// The first block with `SpellTrigger` ON_USE (`0x5d8c80`), 0 for none.
    pub use_spell: u32,
    /// `PlaceAction`'s only item filter (`0x4e6571`): an on-use spell or an equip slot.
    pub bar_placeable: bool,
    /// The action bar's count gate (`IsConsumableAction`, `0x4e5250`).
    pub consumable: bool,
    /// Block 0 names a spell of any trigger (`+0x11c`), the cooldown getter's gate.
    pub spell_0: bool,
}

pub(crate) fn ui_item_slot_template(entry: u32) -> Option<SlotTemplate> {
    shared()
        .item_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .map(|t| SlotTemplate {
            class: t.class,
            start_quest: t.start_quest,
            use_spell: t.info.use_spell.map_or(0, |u| u.spell_id),
            bar_placeable: t.info.placeable_on_action_bar(),
            consumable: t.info.is_consumable(),
            spell_0: t.info.has_spell_0(),
        })
}

/// The cached GameObject template (lock, type, first page, name), `None` until the query answers.
pub(crate) fn ui_go_template(entry: u32) -> Option<GoTemplate> {
    shared()
        .go_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .cloned()
}

/// The readable GameObject the next UI tick should open; drained once.
pub(crate) fn take_go_read() -> Option<u64> {
    shared()
        .go_read
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// A `PageText.wdb` page's `(text, next page id)` from the cache.
pub(crate) fn ui_page_text(page: u32) -> Option<(String, u32)> {
    shared()
        .page_text
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&page)
        .cloned()
}

/// Ask for one page (`CMSG_PAGE_TEXT_QUERY`), once per page id.
pub(crate) fn ask_page_text(page: u32, guid: u64) {
    if page == 0 || ui_page_text(page).is_some() {
        return;
    }
    let _ = send_cmd(Cmd::PageTextQuery {
        page_id: page,
        guid,
    });
}

/// Ask once for a template the UI needs to name or draw, the way the vendor list asks for the
/// entries it listed: the row reads `None` until the answer lands, exactly as the reference's
/// uncached spell-icon path does until its cache callback re-fires the update (`0x4d9140`).
pub(crate) fn ask_item_template(entry: u32) {
    if entry == 0 {
        return;
    }
    let sh = shared();
    let mut asked = sh.item_asked.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
    if asked.insert(entry) {
        queue.push(entry);
    }
}

/// One cached template's whole row, the item-tooltip builder's source (`0x5d8b00`'s cache
/// lookup); `None` while the query is out.
pub(crate) fn ui_item_template(entry: u32) -> Option<ItemInfo> {
    shared()
        .item_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .map(|t| (*t.info).clone())
}

/// Every cached template's entry id: the UI feed's priming pass pushes all of them into a fresh
/// VM, as the reference's cache is complete from the moment the client holds it.
pub(crate) fn ui_cached_template_ids() -> Vec<u32> {
    shared()
        .item_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .copied()
        .collect()
}

/// Whether the server answered an item query for this entry with no record; such a row stops
/// waiting on its template (`ui_loot`'s failed-query deviation).
pub(crate) fn ui_item_unknown(entry: u32) -> bool {
    shared()
        .item_unknown
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&entry)
}

/// Record whether our class's RANGED seat is a relic slot, from the `ChrClasses` catalog the UI
/// pass loads; the equip command reads it to pick a destination slot.
pub(crate) fn set_relic_slot(on: bool) {
    shared().relic_slot.store(on, Ordering::Relaxed);
}

pub(crate) fn ui_spells() -> Vec<u32> {
    shared()
        .spells
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn ui_actions() -> Vec<(u8, u8, u32)> {
    shared()
        .actions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn ui_loot() -> BnNetLoot {
    *shared().loot.lock().unwrap_or_else(|e| e.into_inner())
}

/// `GAMEOBJECT_TYPE_ID` 17, `FISHINGNODE`: the one GameObject a looting player
/// does not kneel at (`0x612772`).
const GO_TYPE_FISHINGNODE: i32 = 17;
/// `UNIT_FLAG_LOOTING` (`0x400`): a remote unit's loot kneel (`0x6126db`).
pub(crate) const UNIT_FLAG_LOOTING: u32 = 0x400;
/// `UNIT_FIELD_FLAGS` bit `0x1000_0000`, which refuses a remote loot kneel
/// (`0x612710`).
pub(crate) const UNIT_FLAG_LOOT_SUPPRESS: u32 = 0x1000_0000;

/// Whether the open loot window's target is one the body kneels at
/// (`0x612710`): a corpse (its health reads 0), or any GameObject but a
/// fishing bobber. An item, a live unit or an unresolved guid never kneels.
pub(crate) fn self_loot_kneel() -> bool {
    let guid = ui_loot().guid;
    if guid == 0 {
        return false;
    }
    let sh = shared();
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = units.get(&guid) else {
        return false;
    };
    match rec.kind {
        5 => rec.fields.gameobject_type_id() != GO_TYPE_FISHINGNODE,
        // The descriptor's health, not `unit_is_dead`: an unsent field is 0 too,
        // as the reference's `0x61278c` reads it.
        3 | 4 => rec.fields.unit_health().unwrap_or(0) == 0,
        _ => false,
    }
}

pub(crate) fn ui_giver() -> BnNetGiver {
    *shared().giver.lock().unwrap_or_else(|e| e.into_inner())
}

/// The banker currently owning `BankFrame`; both `UnitName("npc")` and slot purchases use it.
pub(crate) fn ui_banker() -> Option<u64> {
    *shared().banker.lock().unwrap_or_else(|e| e.into_inner())
}

/// Close the local bank latch without waiting for another server packet.
pub(crate) fn close_bank() {
    clear_bank(shared());
}

/// Drain the server's bank-slot answers in arrival order.
pub(crate) fn take_bank_errors() -> Vec<u32> {
    shared()
        .bank_errors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

fn clear_bank(sh: &Shared) {
    *sh.banker.lock().unwrap_or_else(|e| e.into_inner()) = None;
    sh.bank_errors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// The quest panel's one teardown (`0x501130(0, report)`): the giver cell is cleared here, before
/// the UI pass answers with `QUEST_FINISHED`, so the core never re-enters; the latch is only owed
/// when a `QuestFrame` panel (kind 1..3, the reference's `0xbe0818` 2..4) was open. The `report`
/// leg (`0x501159`, a DECLINE push to a sharing player) has no state in this layer.
pub(crate) fn ui_giver_closed() {
    let sh = shared();
    let mut giver = sh.giver.lock().unwrap_or_else(|e| e.into_inner());
    let was_panel = giver.mode >= 2;
    *giver = BnNetGiver::default();
    drop(giver);
    if was_panel {
        sh.quest_finish_owed.store(true, Ordering::SeqCst);
    }
}

/// Take the latched teardown, once.
pub(crate) fn take_quest_finish_owed() -> bool {
    shared().quest_finish_owed.swap(false, Ordering::SeqCst)
}

/// `0xbe0824`: whether the panel's Cancel/Decline tears the window down instead of re-asking.
pub(crate) fn quest_close_on_cancel() -> u32 {
    shared().quest_close_on_cancel.load(Ordering::SeqCst)
}

/// The publisher's `closeOnCancel` write (`0x50101a` / `0x50111a`), kept out of the ABI struct.
pub(crate) fn note_quest_close_on_cancel(value: u32) {
    shared()
        .quest_close_on_cancel
        .store(value, Ordering::SeqCst);
}

pub(crate) fn ui_vendor() -> BnNetVendor {
    *shared().vendor.lock().unwrap_or_else(|e| e.into_inner())
}

/// `CloseMerchant()` (`0x4fadf0`) sends no packet, but the open vendor is what makes a bag
/// right-click a *sale* — so the close has to clear the middle layer's stock window too, or the
/// host would keep re-pushing its rows into a window the UI thinks is shut.
pub(crate) fn ui_vendor_closed() {
    let mut win = shared().vendor.lock().unwrap_or_else(|e| e.into_inner());
    win.guid = 0;
    win.count = 0;
}

/// The open trainer's list, read by the feed's own thread on the UI tick.
pub(crate) fn with_trainer<R>(f: impl FnOnce(&BnNetTrainer) -> R) -> R {
    f(&shared().trainer.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Take the fresh-list flag: 1 the first time after a list lands, when the feed resets the VM's
/// filter, collapse set and selection as the reference's builder does per list (`0x4d7560`).
pub(crate) fn take_trainer_fresh() -> bool {
    let mut win = shared().trainer.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut win.fresh_list)
}

/// `CloseTrainer()` (`0x4fb350`) sends no packet, and the window's state is only the list, so the
/// close has to drop it or a re-open at the same trainer would show the old rows.
pub(crate) fn ui_trainer_closed() {
    let mut win = shared().trainer.lock().unwrap_or_else(|e| e.into_inner());
    win.guid = 0;
    win.services.clear();
    win.greeting.clear();
    win.trainer_type = 0;
    win.fresh_list = false;
}

/// The pending resurrection offer, as the death dialog's state.
pub(crate) struct UiResurrect {
    pub caster: u64,
    pub sickness: bool,
    pub has_timer: bool,
}

pub(crate) fn ui_resurrect() -> Option<UiResurrect> {
    let sh = shared();
    let caster = sh.resurrect_from.load(Ordering::SeqCst);
    (caster != 0).then(|| UiResurrect {
        caster,
        sickness: sh.resurrect_sickness.load(Ordering::SeqCst) != 0,
        has_timer: sh.resurrect_has_timer.load(Ordering::SeqCst) != 0,
    })
}

pub(crate) fn ui_spirit_healer() -> u64 {
    shared().spirit_healer.load(Ordering::SeqCst)
}

/// How many `SMSG_SPIRIT_HEALER_CONFIRM`s are unanswered: the feed fires `CONFIRM_XP_LOSS` once
/// per bump, the way the reference's confirm handler opens the dialog per message.
pub(crate) fn ui_spirit_confirm() -> u32 {
    shared().spirit_confirm.load(Ordering::SeqCst)
}

/// A ghost's click on its healer (`0x5f03bc` into `SpiritHealerDialog` `0x5df730`): remember the
/// npc and announce it, exactly the pair the confirm handler does. The click sends nothing; only
/// the dialog's accept (`AcceptXPLoss()`, `0x48d0c0`) queues 0x21c.
pub(crate) fn ask_spirit_healer(npc: u64) {
    let sh = shared();
    sh.spirit_healer.store(npc, Ordering::SeqCst);
    sh.spirit_confirm.fetch_add(1, Ordering::SeqCst);
}

/// The cached `MSG_CORPSE_QUERY` answer: where to walk, and the map the corpse really lies on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UiCorpse {
    /// The map to draw on: the entrance's for a corpse inside a dungeon.
    pub display_map: i32,
    /// Raw WoW coordinates of the corpse, or of its entrance.
    pub position: [f32; 3],
    pub corpse_map: u32,
}

pub(crate) fn ui_corpse() -> Option<UiCorpse> {
    *shared().corpse.lock().unwrap_or_else(|e| e.into_inner())
}

/// The reference drops the cache with the ghost bit (`0x5ee990`), so leaving the ghost state
/// ends the marker and the range events without waiting for an answer.
pub(crate) fn clear_corpse() {
    *shared().corpse.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub(crate) fn ui_corpse_delay_ms() -> u32 {
    shared().corpse_delay_ms.load(Ordering::SeqCst)
}

/// Whether our own guid is in melee auto-attack (`SMSG_ATTACKSTART`).
pub(crate) fn ui_self_attacking() -> bool {
    shared().self_attacking.load(Ordering::SeqCst) != 0
}

/// The guid we last started auto-attack on, 0 when none.
pub(crate) fn ui_attack_target() -> u64 {
    shared().attack_target.load(Ordering::SeqCst)
}

/// `SelectTarget` (`0x493540`): the selection is client memory, and `CMSG_SET_SELECTION`
/// is only its wire echo, so record it at the call — a script's `TargetUnit(…)` followed by
/// `AttackTarget()` then reads the new selection in the same frame.
pub(crate) fn select(guid: u64) {
    shared().selection.store(guid, Ordering::SeqCst);
    let _ = send_cmd(Cmd::Target(guid));
}

/// `StopAttack` (`0x5ecac0`): send `CMSG_ATTACKSTOP` while the attack lock (`+0xc48`)
/// is held. The lock stays — `0x5ecac0` and `0x624370` clear nothing — so it is only
/// the `SMSG_ATTACKSTOP` echo (`0x624e40`) that ends the attack, and a press that
/// follows a stop is another stop (a no-op on the wire), never a fresh swing.
pub(crate) fn stop_attack() {
    let sh = shared();
    if sh.attack_target.load(Ordering::SeqCst) != 0 {
        let _ = send_cmd(Cmd::StopAttack);
    }
}

/// `0x5ecb70`'s send condition: the swing goes out while no attack lock (`+0xc48`) is
/// held, or while a stop is in flight (`+0xc54`) — the target switch's stop-then-swing,
/// and the only case a locked player re-arms.
fn attack_sends_swing(lock: u64, stop_in_flight: bool) -> bool {
    stop_in_flight || lock == 0
}

/// Latch a melee refusal (`0x5ecdb0`): due now, so the next tick shows it.
pub(crate) fn latch_swing_refusal(code: u8) {
    let sh = shared();
    *sh.swing_refusal.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((code, std::time::Instant::now()));
}

/// `0x5ecdb0(0)`: a landed swing clears the latch.
pub(crate) fn clear_swing_refusal() {
    let sh = shared();
    *sh.swing_refusal.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The refusal line due now, re-armed four seconds later (`0x5ec950`/`0x5ec9b6`).
pub(crate) fn take_due_swing_refusal() -> Option<u8> {
    let sh = shared();
    let mut latch = sh.swing_refusal.lock().unwrap_or_else(|e| e.into_inner());
    let (code, due) = latch.as_mut()?;
    let now = std::time::Instant::now();
    if now < *due {
        return None;
    }
    *due = now + std::time::Duration::from_millis(0xfa0);
    Some(*code)
}

/// Latch a refused click (`1` past the service range, `2` the healer and a corpse),
/// due now with two lines to spend.
pub(crate) fn latch_click_refusal(code: u8) {
    let sh = shared();
    *sh.click_refusal.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((code, std::time::Instant::now(), 2));
}

/// A click that reached a service ends the refusal: the player is talking to the NPC.
pub(crate) fn clear_click_refusal() {
    let sh = shared();
    *sh.click_refusal.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The refused-click line due now, re-armed four seconds later and spent after two
/// lines, so a held button nags once rather than on every click.
pub(crate) fn take_due_click_refusal() -> Option<u8> {
    let sh = shared();
    let mut latch = sh.click_refusal.lock().unwrap_or_else(|e| e.into_inner());
    let (code, due, left) = latch.as_mut()?;
    if *left == 0 {
        *latch = None;
        return None;
    }
    let now = std::time::Instant::now();
    if now < *due {
        return None;
    }
    *left -= 1;
    *due = now + std::time::Duration::from_millis(0xfa0);
    Some(*code)
}

/// Our body's main-hand swing clip, resolved at the last attack start.
pub(crate) fn self_swing_anim() -> u32 {
    shared().self_swing_anim.load(Ordering::SeqCst)
}

/// Re-resolve [`self_swing_anim`] from the equipped main hand (the local swing
/// press asks for it too, so a training swing is the equipped weapon's clip).
pub(crate) fn refresh_self_swing_anim() {
    let sh = shared();
    store_self_swing_anim(sh, self_main_swing(sh));
}

/// Store the resolved clip; a change is announced with the inputs that decided
/// it, so a swing that drops to unarmed under a drawn weapon names its own
/// cause in the host log (`swing|self|<clip>|<entry>|<class>|<subclass>`).
fn store_self_swing_anim(sh: &Shared, clip: u16) {
    let clip = u32::from(clip);
    if sh.self_swing_anim.swap(clip, Ordering::SeqCst) == clip {
        return;
    }
    let hand = self_main_hand(sh);
    sh.event(format!(
        "swing|self|{}|{}|{}|{}",
        clip, hand.worn, hand.class, hand.subclass
    ));
}

/// Our own descriptor as the update carried it.
pub(crate) fn ui_self_fields() -> Option<ObjectFields> {
    let guid = ui_self_guid();
    ui_unit(guid).map(|u| u.fields)
}

/// The stand state the server set for us (`SMSG_STANDSTATE_UPDATE`), taken once so the
/// body thread applies it on the frame it lands. The reference (`0x603e50`) applies it to
/// the local player whatever unit the server meant, with no refusal gate and no packet
/// back; the field echo is what every other body reads.
pub(crate) fn take_stand_state_update() -> Option<u8> {
    match shared().stand_state_update.swap(0, Ordering::SeqCst) {
        0 => None,
        held => Some((held - 1) as u8),
    }
}

/// The gains `SMSG_LEVELUP_INFO` carried for a level, taken once when that level's descriptor edge
/// fires `PLAYER_LEVEL_UP`. A miss is the reference's missing row: the stock `ChatFrame_OnEvent`
/// reads nine `%d`s, so the feed sends zeros rather than nils.
pub(crate) fn take_level_up_gains(level: u32) -> Option<(LevelUpInfo, u32)> {
    let mut gains = shared()
        .level_up_gains
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let at = gains.iter().position(|(l, _)| l.level == level)?;
    Some(gains.remove(at))
}

/// The creature visual the server rides us on (`UNIT_FIELD_MOUNTDISPLAYID`),
/// 0 standing.
pub(crate) fn ui_self_mount_display() -> u32 {
    ui_self_fields().map_or(0, |f| f.unit_mount_display_id())
}

/// Our own cast in flight: `(spell id, elapsed seconds, duration seconds)`,
/// straight off the `SMSG_SPELL_START` the server sent.
pub(crate) fn ui_self_cast() -> Option<(u32, f32, f32)> {
    let guid = ui_self_guid();
    if guid == 0 {
        return None;
    }
    let sh = shared();
    let casts = sh.casts.lock().unwrap_or_else(|e| e.into_inner());
    let cast = casts.get(&guid)?;
    Some((
        cast.spell_id,
        cast.started.elapsed().as_secs_f32(),
        cast.duration_ms as f32 / 1000.0,
    ))
}

/// The live group roster, cloned.
pub(crate) fn ui_party() -> BnNetParty {
    *shared().party.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- the group loot rolls ----

/// One `SMSG_LOOT_*` roll packet, drained by the UI feed which owns the open-roll state and the
/// stock `GroupLootFrame` events (`benilla-app/src/ui_loot_roll.rs`).
#[derive(Clone, Copy)]
pub(crate) enum LootRollPacket {
    Start(LootStartRoll),
    Roll(LootRoll),
    Won(LootRollWon),
    AllPassed(LootAllPassed),
}

/// The roll packets since the last drain.
pub(crate) fn take_loot_roll_packets() -> Vec<LootRollPacket> {
    shared()
        .loot_rolls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

/// A session teardown drops the queued rolls silently, as the UI goes down with it.
fn clear_loot_rolls(sh: &Shared) {
    sh.loot_rolls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

// ---- the mirror timers ----

/// One `SMSG_*_MIRROR_TIMER` edge, drained by the UI feed which fires the VM's three events
/// (`benilla-app/src/ui_mirror.rs`). The server owns the countdown; the stock bar integrates
/// `value + scale * elapsed` between packets.
#[derive(Clone)]
pub(crate) enum MirrorEdge {
    Start(MirrorTimerStart),
    Pause { kind: u32, paused: bool },
    Stop { kind: u32 },
}

/// The mirror-timer edges since the last drain.
pub(crate) fn take_mirror_edges() -> Vec<MirrorEdge> {
    shared()
        .mirror
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

// ---- the player trade ----

/// The trade session, cloned.
pub(crate) fn ui_trade() -> BnNetTrade {
    shared()
        .trade
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The closing status's canceled bit, taken once by the feed's close sequence.
pub(crate) fn take_trade_close() -> Option<bool> {
    shared()
        .trade
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_close
        .take()
}

/// The own-side slots a status emptied, for `InvalidateTradeSlot`.
pub(crate) fn take_trade_invalidated() -> Vec<u8> {
    std::mem::take(
        &mut shared()
            .trade
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidated,
    )
}

/// The enchant slot's change signals, by side byte (`true` = the partner's window).
pub(crate) fn take_trade_enchant_changed() -> Vec<bool> {
    std::mem::take(
        &mut shared()
            .trade
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enchant_changed,
    )
}

/// The status lines owed to the UI tick.
pub(crate) fn take_trade_lines() -> Vec<TradeLine> {
    shared()
        .trade
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lines
        .drain(..)
        .collect()
}

/// A `BACK_TO_TRADE` that drops our accept owes `CMSG_UNACCEPT_TRADE`.
pub(crate) fn take_trade_unaccept_owed() -> bool {
    std::mem::take(
        &mut shared()
            .trade
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unaccept_owed,
    )
}

/// What the ladder answers an incoming `BEGIN_TRADE` with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TradeAnswer {
    /// `CMSG_BEGIN_TRADE`: the server then opens both windows.
    Begin,
    /// `CMSG_IGNORE_TRADE`: the initiator hears `IGNORE_YOU`.
    Ignore,
}

/// Take the pending `BEGIN_TRADE`, answering the reference's ladder's two wire legs here: our own
/// initiate drops it, an ignored initiator is refused, anything else becomes a fresh session.
pub(crate) fn take_trade_request() -> Option<TradeAnswer> {
    let sh = shared();
    let mut t = sh.trade.lock().unwrap_or_else(|e| e.into_inner());
    let partner = t.request;
    t.request = 0;
    if partner == 0 {
        return None;
    }
    if t.initiated {
        return None;
    }
    let ignored = sh
        .ignored
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&partner);
    if ignored {
        return Some(TradeAnswer::Ignore);
    }
    let lines = std::mem::take(&mut t.lines);
    let open_seq = t.open_seq;
    *t = BnNetTrade {
        partner,
        lines,
        open_seq,
        ..Default::default()
    };
    Some(TradeAnswer::Begin)
}

/// Our `CMSG_INITIATE_TRADE` goes out: a fresh session with the target as partner, and the
/// `ERR_INITIATE_TRADE_S` line the reference parks in its name cache.
pub(crate) fn note_trade_initiate(target: u64) {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    let lines = std::mem::take(&mut t.lines);
    let open_seq = t.open_seq;
    *t = BnNetTrade {
        partner: target,
        initiated: true,
        lines,
        open_seq,
        ..Default::default()
    };
    t.lines.push_back(TradeLine {
        key: "ERR_INITIATE_TRADE_S",
        who: target,
    });
}

/// We pressed Trade: the optimistic local accept beside `CMSG_ACCEPT_TRADE`.
pub(crate) fn note_trade_accept() {
    shared()
        .trade
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .our_accept = true;
}

/// `CancelTradeAccept`'s local half.
pub(crate) fn note_trade_unaccept() {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    t.our_accept = false;
    t.own_edits = t.own_edits.wrapping_add(1);
}

/// Our gold offer, set client-side: vmangos sends it to the partner only.
pub(crate) fn note_trade_gold(copper: u32) {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    if !t.open {
        return;
    }
    t.our_gold = copper;
    t.own_edits = t.own_edits.wrapping_add(1);
    t.own_offer_changed();
}

/// Our item in trade slot `id_1based`, taken from the bag row it was placed from.
pub(crate) fn note_trade_own_item(id: u32, row: &BnNetInvItem) {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cell) = id
        .checked_sub(1)
        .map(|i| i as usize)
        .filter(|&i| i < TRADE_SLOT_COUNT)
    else {
        return;
    };
    if !t.open {
        return;
    }
    t.our_slots[cell] = Some(TradeItem {
        entry: row.entry,
        display_id: row.info.display_id,
        count: row.count.max(1),
        wrapped: false,
        gift_creator: 0,
        perm_enchant: 0,
        creator: 0,
        charges: 0,
        suffix_factor: 0,
        random_prop_id: 0,
        lock_id: 0,
        max_durability: row.max_durability,
        durability: row.durability,
    });
    t.own_edits = t.own_edits.wrapping_add(1);
    t.own_offer_changed();
}

/// Our trade slot `id_1based` cleared client-side.
pub(crate) fn note_trade_own_clear(id: u32) {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cell) = id
        .checked_sub(1)
        .map(|i| i as usize)
        .filter(|&i| i < TRADE_SLOT_COUNT)
    else {
        return;
    };
    if !t.open {
        return;
    }
    t.our_slots[cell] = None;
    t.own_edits = t.own_edits.wrapping_add(1);
    t.own_offer_changed();
}

/// `CloseTrade`'s close core: the window shuts, and the feed fires `TRADE_CLOSED` on the edge.
pub(crate) fn close_trade_local() {
    let mut t = shared().trade.lock().unwrap_or_else(|e| e.into_inner());
    if !t.open {
        return;
    }
    let lines = std::mem::take(&mut t.lines);
    let open_seq = t.open_seq;
    *t = BnNetTrade {
        pending_close: Some(false),
        lines,
        open_seq,
        ..Default::default()
    };
}

/// A session teardown is not a trade event: the session is dropped with the link, and the feed
/// closes whatever window its edge left open.
fn clear_trade(sh: &Shared) {
    *sh.trade.lock().unwrap_or_else(|e| e.into_inner()) = BnNetTrade::default();
}

/// One player name, if the server has answered its query.
pub(crate) fn ui_name(guid: u64) -> Option<String> {
    shared()
        .names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&guid)
        .cloned()
}

/// A status arm's line: a plain key, or one whose `%s` waits for a player's name.
enum TradeMsg {
    Plain(&'static str),
    Naming(&'static str),
}

/// `SMSG_TRADE_STATUS`'s line table (`0x4bf720`'s arms), as `benilla-app`'s `status_message`.
fn trade_status_msg(status: TradeStatus) -> Option<TradeMsg> {
    Some(match status {
        TradeStatus::Busy | TradeStatus::Busy2 => TradeMsg::Naming("ERR_PLAYER_BUSY_S"),
        TradeStatus::IgnoreYou => TradeMsg::Naming("ERR_IGNORING_YOU_S"),
        TradeStatus::Canceled => TradeMsg::Plain("ERR_TRADE_CANCELLED"),
        TradeStatus::NoTarget => TradeMsg::Plain("ERR_GENERIC_NO_TARGET"),
        TradeStatus::Complete => TradeMsg::Plain("ERR_TRADE_COMPLETE"),
        TradeStatus::TargetTooFar => TradeMsg::Plain("ERR_TRADE_TOO_FAR"),
        TradeStatus::WrongFaction => TradeMsg::Plain("ERR_PLAYER_WRONG_FACTION"),
        TradeStatus::YouStunned => TradeMsg::Plain("ERR_GENERIC_STUNNED"),
        TradeStatus::TargetStunned => TradeMsg::Plain("ERR_TARGET_STUNNED"),
        TradeStatus::YouDead => TradeMsg::Plain("ERR_PLAYER_DEAD"),
        TradeStatus::TargetDead => TradeMsg::Plain("ERR_TRADE_TARGET_DEAD"),
        TradeStatus::YouLogout => TradeMsg::Plain("ERR_LOGGING_OUT"),
        TradeStatus::TargetLogout => TradeMsg::Plain("ERR_TARGET_LOGGING_OUT"),
        TradeStatus::TrialAccount => TradeMsg::Plain("ERR_RESTRICTED_ACCOUNT"),
        TradeStatus::OnlyConjured { .. } => TradeMsg::Plain("ERR_TRADE_WRONG_REALM"),
        _ => return None,
    })
}

/// `SMSG_TRADE_STATUS`, arm for arm the reference's dispatcher: the line first, then the arm, then
/// the tail's clear on the codes that do not skip it.
fn on_trade_status(status: TradeStatus, sh: &Shared) {
    let mut t = sh.trade.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(msg) = trade_status_msg(status) {
        match msg {
            TradeMsg::Plain(key) => t.lines.push_back(TradeLine { key, who: 0 }),
            TradeMsg::Naming(key) => {
                if t.initiated && t.partner != 0 {
                    let who = t.partner;
                    t.lines.push_back(TradeLine { key, who });
                }
            }
        }
    }
    let closing = matches!(
        status,
        TradeStatus::Canceled
            | TradeStatus::Complete
            | TradeStatus::CloseWindow { .. }
            | TradeStatus::Unknown13
    );
    if closing {
        t.our_gold = 0;
        t.their_gold = 0;
    }
    match status {
        TradeStatus::BeginTrade { partner } => t.request = partner,
        TradeStatus::OpenWindow => {
            t.open = true;
            t.open_seq = t.open_seq.wrapping_add(1);
            t.own_edits = 1;
        }
        TradeStatus::Accept => t.their_accept = true,
        TradeStatus::Rejected => t.their_accept = false,
        TradeStatus::BackToTrade => {
            if t.our_accept {
                t.unaccept_owed = true;
            }
            t.our_accept = false;
            t.their_accept = false;
        }
        TradeStatus::Canceled | TradeStatus::Complete | TradeStatus::CloseWindow { .. } => {
            let canceled = status == TradeStatus::Canceled;
            let lines = std::mem::take(&mut t.lines);
            let open_seq = t.open_seq;
            *t = BnNetTrade {
                pending_close: Some(canceled),
                lines,
                open_seq,
                ..Default::default()
            };
        }
        TradeStatus::OnlyConjured { slot } => {
            const MONEY: u8 = 0xff;
            if slot == MONEY {
                t.our_gold = 0;
            } else if let Some(cell) = t.our_slots.get_mut(usize::from(slot)) {
                if cell.take().is_some() {
                    t.invalidated.push(slot);
                }
            }
        }
        TradeStatus::Busy
        | TradeStatus::Busy2
        | TradeStatus::NoTarget
        | TradeStatus::TargetTooFar
        | TradeStatus::WrongFaction
        | TradeStatus::Unknown13
        | TradeStatus::IgnoreYou
        | TradeStatus::YouStunned
        | TradeStatus::TargetStunned
        | TradeStatus::YouDead
        | TradeStatus::TargetDead
        | TradeStatus::YouLogout
        | TradeStatus::TargetLogout
        | TradeStatus::TrialAccount => t.clear_pending(),
        TradeStatus::Unknown(_) => {}
    }
}

/// `SMSG_TRADE_STATUS_EXTENDED`: replace one side's offer, dropping both accepts, with a stale
/// own-side status dropped whole.
fn on_trade_extended(ext: &TradeStatusExtended, sh: &Shared) {
    let mut t = sh.trade.lock().unwrap_or_else(|e| e.into_inner());
    if !ext.their_window && ext.sequence < t.own_edits {
        return;
    }
    if !ext.their_window {
        let mut emptied = Vec::new();
        for (i, (old, new)) in t.our_slots.iter().zip(ext.slots.iter()).enumerate() {
            if old.is_some() && new.is_none() {
                emptied.push(i as u8);
            }
        }
        t.invalidated.extend(emptied);
    }
    let index = usize::from(ext.their_window);
    if t.spell_seen[index] != ext.enchant_spell_id {
        t.spell_seen[index] = ext.enchant_spell_id;
        t.enchant_changed.push(ext.their_window);
    }
    if ext.their_window {
        t.their_slots = ext.slots;
        t.their_gold = ext.gold;
        t.their_enchant = ext.enchant_spell_id;
    } else {
        t.our_slots = ext.slots;
        t.our_gold = ext.gold;
        t.our_enchant = ext.enchant_spell_id;
    }
    t.own_offer_changed();
}

/// Every occupied inventory slot, in client order.
pub(crate) fn ui_inventory() -> Vec<BnNetInvItem> {
    inventory_rows(shared())
}

pub(crate) fn ui_bank_inventory() -> Vec<BnNetInvItem> {
    bank_inventory_rows(shared())
}

/// Normal and bank rows for Lua container verbs only; never exposed through `bn_net_inv`.
pub(crate) fn ui_container_inventory() -> Vec<BnNetInvItem> {
    container_inventory_rows(shared())
}

fn container_inventory_rows(sh: &Shared) -> Vec<BnNetInvItem> {
    let mut rows = inventory_rows(sh);
    rows.extend(bank_inventory_rows(sh));
    rows
}

/// The player's own bag containers: the backpack (id 0, 16 slots, no bag item)
/// then each equipped bag slot 19..=22 as containers 1..=4. `entry` is the bag
/// item's template entry (0 for the backpack) and `guid` its item object, which
/// the reference's watcher diffs to fire `BAG_CLOSED` (`0x4f923d`).
pub(crate) fn ui_bags() -> Vec<(i64, u32, u32, u64)> {
    let sh = shared();
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<(i64, u32, u32, u64)> = Vec::new();
    if self_guid == 0 {
        return out;
    }
    let Some(player) = units.get(&self_guid) else {
        return out;
    };
    let f = &player.fields;
    out.push((0, 16, 0, 0));
    for bag_slot in 19..23u8 {
        let Some(guid) = f.player_inv_slot(bag_slot) else {
            continue;
        };
        if guid == 0 {
            continue;
        }
        let Some(rec) = units.get(&guid) else {
            continue;
        };
        let n = rec.fields.container_num_slots().unwrap_or(0).min(36);
        out.push((
            i64::from(bag_slot) - 18,
            n,
            rec.fields.object_entry().unwrap_or(0),
            guid,
        ));
    }
    out
}

/// The bank's containers (`-1` vault, then equipped bank bags as `5..=10`), independent of
/// whether `BankFrame` is open. The tuple is `(id, num_slots, bag_entry, bag_guid)`.
pub(crate) fn ui_bank_bags() -> Vec<(i64, u32, u32, u64)> {
    let sh = shared();
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(player) = (self_guid != 0).then(|| units.get(&self_guid)).flatten() else {
        return Vec::new();
    };
    let f = &player.fields;
    let mut out = vec![(-1, 24, 0, 0)];
    for i in 0..6u8 {
        let Some(guid) = f.player_bank_bag_slot(i).filter(|&guid| guid != 0) else {
            continue;
        };
        let Some(rec) = units.get(&guid) else {
            continue;
        };
        out.push((
            i64::from(i) + 5,
            rec.fields.container_num_slots().unwrap_or(0).min(36),
            rec.fields.object_entry().unwrap_or(0),
            guid,
        ));
    }
    out
}

/// Every tracked object's guid, sorted.
pub(crate) fn ui_unit_guids() -> Vec<u64> {
    let units = shared().units.lock().unwrap_or_else(|e| e.into_inner());
    let mut guids: Vec<u64> = units.keys().copied().collect();
    guids.sort_unstable();
    guids
}

/// Every tracked unit's `UNIT_FIELD_TARGET`, for the token resolver's chains.
pub(crate) fn ui_held_targets() -> HashMap<u64, u64> {
    let units = shared().units.lock().unwrap_or_else(|e| e.into_inner());
    units
        .iter()
        .filter_map(|(guid, rec)| rec.fields.unit_target().map(|t| (*guid, t)))
        .collect()
}

/// [`Shared::quest_status`]'s current answer for one guid.
pub(crate) fn ui_quest_status(guid: u64) -> Option<u32> {
    let statuses = shared()
        .quest_status
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    statuses.get(&guid).copied()
}

/// [`Shared::taxi_known`]'s current answer for one guid (absent = no answer yet).
pub(crate) fn ui_taxi_known(guid: u64) -> Option<bool> {
    let known = shared()
        .taxi_known
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    known.get(&guid).copied()
}

/// The re-ask counter [`Shared::quest_epoch`].
pub(crate) fn ui_quest_epoch() -> u64 {
    shared().quest_epoch.load(Ordering::SeqCst)
}

/// Drop every cached `SMSG_QUESTGIVER_STATUS` / `SMSG_TAXINODE_STATUS` answer whose object has
/// left the stream window, as the app's `QuestGiver::retain_statuses` does on its guid index.
pub(crate) fn retain_quest_statuses(alive: &HashSet<u64>) {
    let sh = shared();
    sh.quest_status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|guid, _| alive.contains(guid));
    sh.taxi_known
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|guid, _| alive.contains(guid));
}

/// Drop one guid's cached marker answers, the reference's teardown (`0x6073f0`): the quest status
/// and the flight master's green share the one overhead slot, so both go together.
pub(crate) fn clear_quest_status(guid: u64) {
    let sh = shared();
    sh.quest_status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&guid);
    sh.taxi_known
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&guid);
}

/// Queue the two overhead-marker asks (`0x182` / `0x1aa`) for `npc`.
pub(crate) fn send_quest_query(npc: u64) {
    let _ = send_cmd(Cmd::QuestgiverStatusQuery(npc));
}

pub(crate) fn send_taxi_query(npc: u64) {
    let _ = send_cmd(Cmd::TaxiNodeStatusQuery(npc));
}

fn copy_name<const N: usize>(dst: &mut [c_char; N], name: &str) {
    let bytes = name.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    for (i, b) in bytes[..n].iter().enumerate() {
        dst[i] = *b as c_char;
    }
    dst[n] = 0;
}

/// Read a fixed NUL-terminated name buffer back into a `String`.
fn name_of<const N: usize>(src: &[c_char; N]) -> String {
    let bytes: Vec<u8> = src
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---- worker ----

/// How the worker treats the realm list. `Auto` is the headless host path: it
/// world-connects the first realm with characters and stops at the roster.
/// `Glue` is the in-game menu path: it publishes the realm list and waits for
/// the UI's `RealmPick`, keeping the realmd link for refreshes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Auto,
    Glue,
}

/// The locale tag the logon challenge carries, the client's `[0xc2a2a4]` read from the install's
/// `Wow.ini` (`0x4024c2`-`0x402562`): realmd stores it on the account, and the world server picks
/// its `mangos_string` column from it, so every system message it sends is in that language. 0
/// (enUS) until `bn_init` opens the chain, and for an install whose `Wow.ini` names no locale.
static LOGIN_LOCALE: AtomicU32 = AtomicU32::new(0);

/// Record the install's locale tag for the next logon (`bn_init`).
pub(crate) fn set_login_locale(tag: u32) {
    LOGIN_LOCALE.store(tag, Ordering::Relaxed);
}

/// The world dial with its queue reported: the connect goes through
/// [`WorldSession::connect_queued`], every `SMSG_AUTH_RESPONSE(AUTH_WAIT_QUEUE)` lands in
/// [`Shared`]'s queue cells, and the UI thread turns those into the stock dialog's text with
/// benilla-app's own `QueueEstimate`. The latch is tested per packet, not after the dial, because a
/// queue can last minutes and a player who left must not keep the place and enter anyway — the
/// reference's `0x5ab280` re-arms the connect as the queue's and `CLoginMgr::Cancel` (`0x5b3320`)
/// drops it.
fn world_connect(
    sh: &Shared,
    addr: &str,
    user: &str,
    session_key: [u8; 40],
    realm_name: &str,
) -> anyhow::Result<WorldSession> {
    sh.connect_gen.fetch_add(1, Ordering::SeqCst);
    *sh.queue_packets.lock().unwrap_or_else(|e| e.into_inner()) = VecDeque::new();
    *sh.queue_realm.lock().unwrap_or_else(|e| e.into_inner()) = realm_name.to_string().into();
    sh.queued.store(false, Ordering::SeqCst);
    sh.connect_cancel.store(false, Ordering::SeqCst);
    let mut on_event = |event| {
        match event {
            WorldConnectEvent::Connected => sh.queued.store(false, Ordering::SeqCst),
            WorldConnectEvent::Queued(position) => {
                sh.queued.store(true, Ordering::SeqCst);
                sh.queue_packets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back((position, benilla_protocol::client_uptime_ms()));
            }
        }
        !sh.connect_cancel.load(Ordering::SeqCst)
    };
    let dialed = WorldSession::connect_queued(addr, user, session_key, &mut on_event);
    sh.queued.store(false, Ordering::SeqCst);
    dialed
}

/// Whether the last world dial ended because the player left, in which case the reference names no
/// status: `CLoginMgr::Cancel` drops the link and the screen keeps its realm list.
fn connect_canceled(sh: &Shared) -> bool {
    sh.connect_cancel.load(Ordering::SeqCst)
}

/// `RequestRealmList`'s query (`0x5ab840`), the app's `net::io::query` law read rather than
/// re-typed: ask the held realmd link and, when that fails for any reason — realmd closed the idle
/// socket after `MaxSessionDuration`, the 5 s timeout passed, the reply did not parse — dial realmd
/// again from this session's credentials and take its list. The re-dial's session key is stored, so
/// the next world connect authenticates on it as the reference's reconnect challenge would. The
/// list is published either way; `false` means neither answer arrived and the held rows stand.
fn refresh_realms(sh: &Shared, logon: &mut benilla_protocol::Logon) -> bool {
    let mut ok = logon.refresh_realms(REALM_REFRESH_TIMEOUT);
    if !ok {
        let creds = sh.creds.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((host, user, pass)) = creds {
            let locale = LOGIN_LOCALE.load(Ordering::Relaxed);
            match benilla_protocol::logon(&host, &user, &pass, locale) {
                Ok(fresh) => {
                    sh.event(format!("realms|re-dial|{} realms", fresh.realms.len()));
                    *sh.session_key.lock().unwrap_or_else(|e| e.into_inner()) = fresh.session_key;
                    *logon = fresh;
                    ok = true;
                }
                Err(e) => sh.event(format!("error|realms|re-dial|{e:#}")),
            }
        }
    }
    *sh.realms.lock().unwrap_or_else(|e| e.into_inner()) = logon.realms.clone();
    sh.realms_epoch.fetch_add(1, Ordering::SeqCst);
    ok
}

fn worker(
    host: String,
    user: String,
    pass: String,
    rx: std::sync::mpsc::Receiver<Cmd>,
    mode: RunMode,
) {
    // The census bills the session thread: the socket buffers, the packet decode and
    // the world state this thread builds.
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);

    let sh = shared();
    sh.set(ST_CONNECTING);
    sh.event(format!("connect|{host}"));
    *sh.creds.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((host.clone(), user.clone(), pass.clone()));

    let locale = LOGIN_LOCALE.load(Ordering::Relaxed);
    let mut logon = match benilla_protocol::logon(&host, &user, &pass, locale) {
        Ok(l) => l,
        Err(e) => {
            sh.event(format!("error|logon|{e}"));
            // `0x46b140`: the refusal's own `LOGIN_*` words. The proof's 0x0A reports nothing, so
            // the logon's dialog stands and the screen waits on its Cancel button (`0x5bada2`).
            if let Some(f) = logon_failure(&e) {
                report(sh, f);
                sh.set(ST_FAILED);
            }
            return;
        }
    };
    sh.set(ST_LOGON_OK);
    sh.event(format!("logon|ok|{} realms", logon.realms.len()));
    *sh.realms.lock().unwrap_or_else(|e| e.into_inner()) = logon.realms.clone();
    sh.realms_epoch.fetch_add(1, Ordering::SeqCst);
    *sh.session_key.lock().unwrap_or_else(|e| e.into_inner()) = logon.session_key;

    let mut session: Option<WorldSession> = None;
    if mode == RunMode::Auto {
        // Pick the realm the player most likely means: the first with characters,
        // else the first listed (the client's own RealmList picks by name).
        let Some(realm) = logon
            .realms
            .iter()
            .find(|r| r.characters > 0)
            .or_else(|| logon.realms.first())
            .cloned()
        else {
            sh.event("error|realms|no realms on this account");
            // Nothing to connect to is the reference's realm-not-found answer: a run with no realm
            // named fails `REALM_LIST_REALM_NOT_FOUND` into the list, as `connect_realm` does.
            report(sh, status_failure(STATUS_REALM_LIST_REALM_NOT_FOUND));
            sh.set(ST_FAILED);
            return;
        };
        sh.event(format!(
            "realm|{}|{}|{} chars",
            realm.name, realm.address, realm.characters
        ));

        sh.set(ST_WORLD_CONNECTING);
        match world_connect(sh, &realm.address, &user, logon.session_key, &realm.name) {
            Ok(s) => {
                session = Some(s);
                // The held realmd socket is only needed for realm-list refreshes; free it.
                logon.close();
            }
            Err(e) => {
                sh.event(format!("error|world|{e}"));
                report(sh, world_failure(&e));
                sh.set(ST_FAILED);
                return;
            }
        }
        match roster(session.as_mut().expect("session"), sh) {
            Ok(n) => sh.event(format!("chars|{n}")),
            Err(e) => {
                sh.event(format!("error|char_enum|{e}"));
                report(sh, roster_failure(&e));
                sh.set(ST_FAILED);
                return;
            }
        }
    } else {
        // Glue: the UI's realm list reads `sh.realms`; hold the logon so a
        // refresh stays possible, and wait for the picked realm.
        sh.event("realms|ready");
        loop {
            match rx.recv() {
                Ok(Cmd::RealmPick(index)) => {
                    let realm = {
                        let realms = sh.realms.lock().unwrap_or_else(|e| e.into_inner());
                        realms.get(index as usize).cloned()
                    };
                    let Some(realm) = realm else {
                        sh.event(format!("error|realm|{index} out of range"));
                        // A pick off a list that has no such row is the reference's realm-not-
                        // found answer, not a silent drop of the ask.
                        report(sh, status_failure(STATUS_REALM_LIST_REALM_NOT_FOUND));
                        continue;
                    };
                    sh.event(format!(
                        "realm|{}|{}|{} chars",
                        realm.name, realm.address, realm.characters
                    ));
                    sh.set(ST_WORLD_CONNECTING);
                    let key = *sh.session_key.lock().unwrap_or_else(|e| e.into_inner());
                    match world_connect(sh, &realm.address, &user, key, &realm.name) {
                        Ok(mut s) => match roster(&mut s, sh) {
                            Ok(n) => {
                                sh.event(format!("chars|{n}"));
                                logon.close();
                                session = Some(s);
                                break;
                            }
                            Err(e) => {
                                sh.event(format!("error|char_enum|{e}"));
                                report(sh, roster_failure(&e));
                                sh.set(ST_LOGON_OK);
                            }
                        },
                        Err(e) => {
                            // A queue the player left is not a failure: the `CloseLink` its button
                            // already sent ends the worker on the next receive.
                            if connect_canceled(sh) {
                                sh.event("closed|queue");
                                continue;
                            }
                            sh.event(format!("error|world|{e}"));
                            report(sh, world_failure(&e));
                            sh.set(ST_LOGON_OK);
                        }
                    }
                }
                Ok(Cmd::RealmRefresh) => {
                    if !refresh_realms(sh, &mut logon) {
                        report(sh, status_failure(STATUS_REALM_LIST_FAILED));
                    }
                }
                // The park has no world session to leave, so both the reference's
                // `Logout()` (which the reference drops) and the host's `CloseLink` end the
                // worker here.
                Ok(Cmd::Logout) | Ok(Cmd::CloseLink) | Err(_) => {
                    clear_bank(sh);
                    sh.event("closed|roster");
                    logon.close();
                    sh.set(ST_IDLE);
                    return;
                }
                Ok(_) => {}
            }
        }
    }
    let mut session = session.expect("session");

    // Wait for the host to choose a character. The socket stays authenticated;
    // no read deadline is set, so an idle roster does not time out.
    loop {
        match rx.recv() {
            Ok(Cmd::Enter(guid)) => {
                sh.self_guid.store(guid, Ordering::SeqCst);
                clear_bank(sh);
                clear_trade(sh);
                clear_duel(sh);
                clear_loot_rolls(sh);
                sh.units.lock().unwrap_or_else(|e| e.into_inner()).clear();
                sh.go_templates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                sh.go_asked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                *sh.go_read.lock().unwrap_or_else(|e| e.into_inner()) = None;
                sh.page_text
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                crate::gossip_vm::clear_session();
                // The mail init (`0x4acb10`) forgets the mailbox; the world-enter leg also
                // re-queries the arrival countdown, which seeds `HasNewMail()` and the icon.
                crate::mail::clear_session();
                crate::mail::note_world_enter();
                crate::guild::clear_session();
                crate::battlefield_vm::clear_session();
                crate::quest_log_vm::clear_session();
                // An open trainer window ends with the session, as the app's `Disconnected`
                // handler clears it (`ui_trainer/net.rs`'s `on_session_end`).
                ui_trainer_closed();
                crate::trainer_vm::forget();
                *sh.player.lock().unwrap_or_else(|e| e.into_inner()) = None;
                // The world loop copies `last_pose` into the self record every
                // tick, so a pose left from the previous character would
                // overwrite this session's login pose before the host reads it
                // (and the host places its pawn from that record).
                *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) = None;
                // A teleport left over from the previous body must not snap this one.
                *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) = None;
                clear_self_ride();
                // `SMSG_INITIAL_SPELLS` re-sends every running cooldown at world entry, so a
                // record left from the previous body would outlive the fresh one.
                crate::cooldowns::clear_session();
                sh.interaction_npc.store(0, Ordering::SeqCst);
                *sh.last_input.lock().unwrap_or_else(|e| e.into_inner()) = (0.0, 0.0, 0.0);
                sh.self_pose_from_server.store(false, Ordering::SeqCst);
                *sh.game_time.lock().unwrap_or_else(|e| e.into_inner()) = None;
                clear_world_states(sh);
                sh.set(ST_ENTERING);
                sh.event(format!("enter|{guid}"));
                match session.player_login(guid) {
                    Ok(()) => {
                        sh.set(ST_IN_WORLD);
                        sh.event("world|entered");
                        match run_world(&mut session, &rx, sh) {
                            WorldExit::Closed => {
                                clear_bank(sh);
                                clear_trade(sh);
                                clear_duel(sh);
                                clear_loot_rolls(sh);
                                return;
                            }
                            WorldExit::LoginRefused(result) => {
                                clear_bank(sh);
                                clear_trade(sh);
                                clear_duel(sh);
                                clear_loot_rolls(sh);
                                *sh.player.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                sh.units.lock().unwrap_or_else(|e| e.into_inner()).clear();
                                *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                *sh.last_input.lock().unwrap_or_else(|e| e.into_inner()) =
                                    (0.0, 0.0, 0.0);
                                sh.self_pose_from_server.store(false, Ordering::SeqCst);
                                *sh.game_time.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                clear_world_states(sh);
                                sh.selection.store(0, Ordering::SeqCst);
                                sh.self_guid.store(0, Ordering::SeqCst);
                                sh.mover_ready.store(0, Ordering::SeqCst);
                                crate::gossip_vm::clear_session();
                                crate::mail::clear_session();
                                crate::guild::clear_session();
                                crate::battlefield_vm::clear_session();
                                crate::quest_log_vm::clear_session();
                                set_logout_pending(false);
                                set_logout_quitting(false);
                                let _ = session.set_read_timeout(None);
                                report(sh, status_failure(char_login_status(result)));
                                sh.set(ST_CHARS);
                                match roster(&mut session, sh) {
                                    Ok(n) => sh.event(format!("chars|{n}")),
                                    Err(e) => {
                                        sh.event(format!("error|char_enum|{e}"));
                                        report(sh, roster_failure(&e));
                                    }
                                }
                                continue;
                            }
                            // `SMSG_LOGOUT_COMPLETE`: the same socket is back at the character
                            // park. The reference's Exit Character Selection does exactly this -
                            // the world server keeps answering `CMSG_CHAR_ENUM` on the link after
                            // a logout, so the roster refreshes without re-authenticating.
                            WorldExit::LoggedOut => {
                                clear_bank(sh);
                                clear_trade(sh);
                                clear_duel(sh);
                                clear_loot_rolls(sh);
                                *sh.player.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                sh.units.lock().unwrap_or_else(|e| e.into_inner()).clear();
                                // The parked character's pose belongs to its session:
                                // leaving it behind is what let the next character
                                // adopt the previous one's feet.
                                *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                *sh.last_input.lock().unwrap_or_else(|e| e.into_inner()) =
                                    (0.0, 0.0, 0.0);
                                sh.self_pose_from_server.store(false, Ordering::SeqCst);
                                *sh.game_time.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                clear_world_states(sh);
                                sh.selection.store(0, Ordering::SeqCst);
                                sh.self_guid.store(0, Ordering::SeqCst);
                                sh.mover_ready.store(0, Ordering::SeqCst);
                                crate::gossip_vm::clear_session();
                                crate::mail::clear_session();
                                crate::guild::clear_session();
                                crate::battlefield_vm::clear_session();
                                crate::quest_log_vm::clear_session();
                                set_logout_pending(false);
                                set_logout_quitting(false);
                                // The park waits on the host with no read deadline.
                                let _ = session.set_read_timeout(None);
                                sh.set(ST_CHARS);
                                match roster(&mut session, sh) {
                                    Ok(n) => sh.event(format!("chars|{n}")),
                                    Err(e) => {
                                        sh.event(format!("error|char_enum|{e}"));
                                        report(sh, roster_failure(&e));
                                    }
                                }
                                sh.event("logout|roster");
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        sh.event(format!("error|player_login|{e}"));
                        if mode == RunMode::Glue {
                            report(sh, world_failure(&e));
                            sh.set(ST_CHARS);
                            continue;
                        }
                        sh.set(ST_FAILED);
                    }
                }
                return;
            }
            Ok(Cmd::RefreshRoster) => match roster(&mut session, sh) {
                Ok(n) => sh.event(format!("chars|{n}")),
                Err(e) => {
                    sh.event(format!("error|char_enum|{e}"));
                    if mode == RunMode::Glue {
                        report(sh, roster_failure(&e));
                        sh.set(ST_CHARS);
                        continue;
                    }
                    sh.set(ST_FAILED);
                    return;
                }
            },
            Ok(Cmd::CharCreateReq(req)) => {
                match session.create_character(&req) {
                    Ok(code) => {
                        // A success streams a fresh roster; a refusal is the
                        // name-in-use / limit byte the host's dialog shows.
                        sh.event(format!("char_create|{}|{code}", req.name));
                        *sh.create_reply.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((req.name.clone(), code));
                        if code == CHAR_CREATE_SUCCESS {
                            if let Err(e) = roster(&mut session, sh) {
                                sh.event(format!("error|char_enum|{e}"));
                                report(sh, roster_failure(&e));
                            }
                        }
                    }
                    Err(e) => {
                        sh.event(format!("error|char_create|{e}"));
                        report(sh, world_failure(&e));
                    }
                }
            }
            Ok(Cmd::CharDelete(guid)) => {
                match session.delete_character(guid) {
                    Ok(code) => {
                        sh.event(format!("char_delete|{guid}|{code}"));
                        *sh.delete_reply.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((guid, code));
                        // A success takes the row out of the roster the screen shows.
                        if code == CHAR_DELETE_SUCCESS {
                            if let Err(e) = roster(&mut session, sh) {
                                sh.event(format!("error|char_enum|{e}"));
                                report(sh, roster_failure(&e));
                            }
                        }
                    }
                    Err(e) => {
                        sh.event(format!("error|char_delete|{e}"));
                        report(sh, world_failure(&e));
                    }
                }
            }
            Ok(Cmd::CharRename { guid, name }) => match session.rename_character(guid, &name) {
                Ok((code, renamed)) => {
                    sh.event(format!("char_rename|{guid}|{name}|{code}"));
                    // `0x46b440`: a success is a result of 0 and carries its own guid and name; the
                    // screen renames that record in place and re-asks nothing, because the reply
                    // leaves the state as it found it.
                    let (renamed_guid, renamed_name) = renamed.unwrap_or_default();
                    if code == 0 && renamed_guid != 0 && !renamed_name.is_empty() {
                        rename_in_roster(sh, renamed_guid, &renamed_name);
                    }
                    *sh.rename_reply.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((renamed_guid, renamed_name, code));
                }
                Err(e) => {
                    sh.event(format!("error|char_rename|{e}"));
                    report(sh, world_failure(&e));
                }
            },
            Ok(Cmd::RealmPick(index)) => {
                let realm = {
                    let realms = sh.realms.lock().unwrap_or_else(|e| e.into_inner());
                    realms.get(index as usize).cloned()
                };
                let Some(realm) = realm else {
                    sh.event(format!("error|realm|{index} out of range"));
                    report(sh, status_failure(STATUS_REALM_LIST_REALM_NOT_FOUND));
                    continue;
                };
                sh.event(format!(
                    "realm|{}|{}|{} chars",
                    realm.name, realm.address, realm.characters
                ));
                // World-connect on the chosen address; the old session's socket
                // closes when `session` is replaced below.
                sh.set(ST_WORLD_CONNECTING);
                let key = *sh.session_key.lock().unwrap_or_else(|e| e.into_inner());
                match world_connect(sh, &realm.address, &user, key, &realm.name) {
                    Ok(s) => {
                        session = s;
                        if let Err(e) = roster(&mut session, sh) {
                            sh.event(format!("error|char_enum|{e}"));
                            report(sh, roster_failure(&e));
                            if mode == RunMode::Glue {
                                sh.set(ST_LOGON_OK);
                                continue;
                            }
                            sh.set(ST_FAILED);
                            return;
                        }
                    }
                    Err(e) => {
                        if connect_canceled(sh) {
                            sh.event("closed|queue");
                            continue;
                        }
                        sh.event(format!("error|world|{e}"));
                        report(sh, world_failure(&e));
                        if mode == RunMode::Glue {
                            sh.set(ST_LOGON_OK);
                            continue;
                        }
                        sh.set(ST_FAILED);
                        return;
                    }
                }
            }
            Ok(Cmd::RealmRefresh) => {
                if !refresh_realms(sh, &mut logon) {
                    report(sh, status_failure(STATUS_REALM_LIST_FAILED));
                }
            }
            // The park has no world session to leave. `LogoutToRoster` (the host's back button)
            // and `Logout` (the reference drops a park ask, there is nothing to answer) both end
            // the worker; the host re-logs from the glue screen.
            Ok(Cmd::Logout) | Ok(Cmd::LogoutToRoster) | Ok(Cmd::CloseLink) | Err(_) => {
                sh.event("closed|roster");
                sh.set(ST_IDLE);
                return;
            }
            Ok(_) => {} // world commands before entering are meaningless
        }
    }
}

/// Ask `CMSG_CHAR_ENUM` and fill the shared roster; returns its row count.
fn roster(session: &mut WorldSession, sh: &Shared) -> anyhow::Result<usize> {
    let chars = session.char_enum()?;
    *sh.char_records.lock().unwrap_or_else(|e| e.into_inner()) = chars.clone();
    {
        let mut out = sh.chars.lock().unwrap_or_else(|e| e.into_inner());
        out.clear();
        for c in &chars {
            let mut row = BnNetChar {
                guid: c.guid,
                race: c.race,
                class: c.class,
                gender: c.gender,
                level: c.level,
                map: c.map,
                zone: c.zone,
                flags: c.flags,
                skin: c.skin,
                face: c.face,
                hair_style: c.hair_style,
                hair_color: c.hair_color,
                facial_hair: c.facial_hair,
                ..Default::default()
            };
            copy_name(&mut row.name, &c.name);
            for (i, item) in c.equipment.iter().enumerate().take(19) {
                row.equip_display[i] = item.display_id;
                row.equip_inv[i] = item.inventory_type;
            }
            out.push(row);
        }
    }
    sh.set(ST_CHARS);
    sh.chars_epoch.fetch_add(1, Ordering::SeqCst);
    Ok(chars.len())
}

/// Apply a successful `SMSG_CHAR_RENAME` to the records both the C ABI and the glue VM read. The
/// reference mutates the matching roster record in place (`0x46b440`), clearing its rename flags;
/// asking for another enum would move the stock screen away from the row it was already seated on.
fn rename_in_roster(sh: &Shared, guid: u64, name: &str) {
    {
        let mut records = sh.char_records.lock().unwrap_or_else(|e| e.into_inner());
        for record in records.iter_mut().filter(|record| record.guid == guid) {
            record.name = name.to_owned();
            record.flags &= !(benilla_protocol::CHARACTER_FLAG_RENAME | 0x0200_0000);
        }
    }
    {
        let mut rows = sh.chars.lock().unwrap_or_else(|e| e.into_inner());
        for row in rows.iter_mut().filter(|row| row.guid == guid) {
            copy_name(&mut row.name, name);
            row.flags &= !(benilla_protocol::CHARACTER_FLAG_RENAME | 0x0200_0000);
        }
    }
    sh.chars_epoch.fetch_add(1, Ordering::SeqCst);
}

/// Pump the world stream: one `recv` with a short deadline per loop so queued
/// commands (chat, attack, loot) go out promptly even when the server is quiet.
fn run_world(
    session: &mut WorldSession,
    rx: &std::sync::mpsc::Receiver<Cmd>,
    sh: &Shared,
) -> WorldExit {
    // A command waits for this deadline to expire before it drains, so the deadline is the
    // outbound latency: a right-click costs two sequential writes (the hello, then the greeting's
    // text query) and each paid up to the full window. The reference pumps its queue once a frame.
    let _ = session.set_read_timeout(Some(std::time::Duration::from_millis(20)));

    // A fresh world session owns fresh markers: the previous session's answers name objects that
    // are gone, as the app's cached statuses die with their entities.
    sh.quest_status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    sh.taxi_known
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    sh.quest_epoch.fetch_add(1, Ordering::SeqCst);

    // Movement state machine: mirror the host's directional input to emit the
    // right MSG_MOVE_* opcode edges vmangos expects. Without StartForward the
    // server would just drop every heartbeat and rubber-band us back on the
    // next object update.
    const HB_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
    let mut next_hb = std::time::Instant::now();
    let mut prev_input: (f32, f32, f32) = (0.0, 0.0, 0.0);
    let mut last_move_flags: u32 = 0;
    let mut last_pose_sent: Option<([f32; 3], f32)> = None;
    let mut last_facing: Option<f32> = None;
    let mut next_face_log = std::time::Instant::now();

    loop {
        // Commands first: sending is cheap and must not wait a server packet.
        loop {
            match rx.try_recv() {
                // `COP_GET_REALMS` is a login-screen operation and the world link answers no realm
                // list query; in the world there is nothing to refresh.
                Ok(Cmd::RealmRefresh) => {}
                Ok(Cmd::Chat(msg)) => {
                    if let Err(e) = session.send_chat(&msg) {
                        sh.event(format!("error|chat|{e}"));
                    }
                }
                Ok(Cmd::Attack(guid)) => {
                    // `0x5ecb70`'s send condition: with the attack lock (`+0xc48`) held
                    // the swing goes out only while a stop is in flight (`+0xc54`); a start
                    // re-issued on a locked target is the silent tail alone, which is what
                    // keeps a second press from restarting the swing.
                    let lock = sh.attack_target.load(Ordering::SeqCst);
                    let stop_pending = sh.stop_in_flight.load(Ordering::SeqCst) != 0;
                    if attack_sends_swing(lock, stop_pending) {
                        let _ = session.attack_swing(guid);
                        sh.attack_target.store(guid, Ordering::SeqCst);
                    }
                    // `start_attack_local`'s tail (`0x5ecd78`): a melee start snaps the
                    // weapon out of its sheath, so our own `UNIT_FIELD_BYTES_2` sheath
                    // byte reads drawn to everyone who sees us, not only the anim.
                    let _ = session.set_sheathed(1);
                }
                Ok(Cmd::StopAttack) => {
                    // `0x624370`: the stop goes out and `+0xc54` rises; `+0xc48` stays
                    // until the echo. `0x5ecae4` guards on the lock alone, so a second
                    // stop before the echo sends a second `0x142`.
                    let _ = session.attack_stop();
                    sh.stop_in_flight.store(1, Ordering::SeqCst);
                }
                Ok(Cmd::QuestgiverStatusQuery(npc)) => {
                    let _ = session.questgiver_status_query(npc);
                }
                Ok(Cmd::TaxiNodeStatusQuery(npc)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TAXINODE_STATUS_QUERY,
                        &benilla_protocol::messages::taxi_node_status_query(npc),
                    );
                }
                // The tutorial acknowledges (`0xFE`/`0xFF`/`0x100`): the popup's OK button, the
                // unchecked box, and the reset. The payloads carry no answer.
                Ok(Cmd::TutorialFlag { id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TUTORIAL_FLAG,
                        &benilla_protocol::messages::tutorial_flag(id),
                    );
                }
                Ok(Cmd::TutorialClear) => {
                    let _ = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_TUTORIAL_CLEAR, &[]);
                }
                Ok(Cmd::TutorialReset) => {
                    let _ = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_TUTORIAL_RESET, &[]);
                }
                Ok(Cmd::Target(guid)) => {
                    // The wire has no selection echo; record it here so the target
                    // frame and `PLAYER_TARGET_CHANGED` can follow the pick.
                    sh.selection.store(guid, Ordering::SeqCst);
                    let _ = session.set_selection(guid);
                }
                Ok(Cmd::Loot(guid)) => {
                    let _ = session.loot(guid);
                }
                Ok(Cmd::LootItem(slot)) => {
                    let _ = session.autostore_loot_item(slot);
                }
                Ok(Cmd::LootMoney) => {
                    let _ = session.loot_money();
                }
                Ok(Cmd::LootRelease(guid)) => {
                    let _ = session.loot_release(guid);
                }
                Ok(Cmd::LootRoll {
                    looted_target,
                    item_slot,
                    roll_type,
                }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_LOOT_ROLL,
                        &benilla_protocol::messages::loot_roll(looted_target, item_slot, roll_type),
                    ) {
                        sh.event(format!("error|loot_roll|{e}"));
                    }
                }
                Ok(Cmd::Repop) => {
                    if let Err(e) = session.repop_request() {
                        sh.event(format!("error|repop|{e}"));
                    }
                }
                Ok(Cmd::ReclaimCorpse(corpse)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_RECLAIM_CORPSE,
                        &benilla_protocol::messages::reclaim_corpse(corpse),
                    );
                }
                Ok(Cmd::CorpseQuery) => {
                    let _ = session.corpse_query();
                }
                Ok(Cmd::ResurrectResponse { caster, accept }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_RESURRECT_RESPONSE,
                        &benilla_protocol::messages::resurrect_response(caster, accept),
                    );
                    sh.resurrect_from.store(0, Ordering::SeqCst);
                }
                Ok(Cmd::SpiritHealer(npc)) => {
                    let _ = session.spirit_healer_activate(npc);
                    sh.spirit_healer.store(0, Ordering::SeqCst);
                }
                Ok(Cmd::SelfRes) => {
                    let _ = session.self_res();
                }
                Ok(Cmd::GossipSelect { npc, index }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_GOSSIP_SELECT_OPTION,
                        &benilla_protocol::messages::gossip_select_option(npc, index, None),
                    );
                }
                Ok(Cmd::BattlefieldList { map_id }) => {
                    if let Err(error) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_LIST,
                        &benilla_protocol::messages::battlefield_list(map_id),
                    ) {
                        sh.event(format!("error|battlefield|list|{error}"));
                    }
                }
                Ok(Cmd::BattlemasterJoin {
                    battlemaster,
                    map_id,
                    instance_id,
                    as_group,
                }) => {
                    if let Err(error) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_BATTLEMASTER_JOIN,
                        &benilla_protocol::messages::battlemaster_join(
                            battlemaster,
                            map_id,
                            instance_id,
                            as_group,
                        ),
                    ) {
                        sh.event(format!("error|battlefield|join|{error}"));
                    }
                }
                Ok(Cmd::BattlefieldJoin {
                    map_id,
                    instance_id,
                    as_group,
                }) => {
                    if let Err(error) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_JOIN,
                        &benilla_protocol::messages::battlefield_join(
                            map_id,
                            instance_id,
                            as_group,
                        ),
                    ) {
                        sh.event(format!("error|battlefield|join|{error}"));
                    }
                }
                Ok(Cmd::BattlefieldStatusRequest) => {
                    if let Err(error) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_STATUS,
                        &[],
                    ) {
                        sh.event(format!("error|battlefield|status|{error}"));
                    }
                }
                Ok(Cmd::BattlefieldPort { map_id, accept }) => {
                    if let Err(error) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_PORT,
                        &benilla_protocol::messages::battlefield_port(map_id, accept),
                    ) {
                        sh.event(format!("error|battlefield|port|{error}"));
                    }
                }
                Ok(Cmd::BankerActivate(npc)) => {
                    let _ = session.banker_activate(npc);
                }
                Ok(Cmd::BuyBankSlot(npc)) => {
                    let _ = session.buy_bank_slot(npc);
                }
                Ok(Cmd::NpcTextQuery { text_id, npc }) => {
                    lat("textquery sent");
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_NPC_TEXT_QUERY,
                        &benilla_protocol::messages::npc_text_query(text_id, npc),
                    );
                }
                Ok(Cmd::GossipQuest { npc, quest }) => {
                    let _ = session.questgiver_query_quest(npc, quest);
                }
                Ok(Cmd::QuestAbandon { slot }) => {
                    let _ = session.questlog_remove_quest(slot);
                }
                Ok(Cmd::SetAction { slot, packed }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SET_ACTION_BUTTON,
                        &benilla_protocol::messages::set_action_button(slot, packed),
                    );
                    // The bar is client-authoritative and the server never echoes the write, so the
                    // snapshot the feed diffs takes it here (`ui_action/drain.rs`'s store write): a
                    // dragged spell stays put through the next feed instead of being rolled back to
                    // the login snapshot.
                    let mut actions = sh.actions.lock().unwrap_or_else(|e| e.into_inner());
                    let at = actions.iter().position(|(s, _, _)| *s == slot);
                    if packed == 0 {
                        if let Some(i) = at {
                            actions.remove(i);
                        }
                    } else {
                        let write = (slot, (packed >> 24) as u8, packed & 0x00ff_ffff);
                        match at {
                            Some(i) => actions[i] = write,
                            None => actions.push(write),
                        }
                        actions.sort_by_key(|s| s.0);
                    }
                }
                Ok(Cmd::ActionBarToggles(toggles)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SET_ACTIONBAR_TOGGLES,
                        &benilla_protocol::messages::set_actionbar_toggles(toggles),
                    );
                }
                Ok(Cmd::StandStateChange { state }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_STANDSTATECHANGE,
                        &benilla_protocol::messages::stand_state_change(state),
                    );
                }
                Ok(Cmd::TogglePvp) => {
                    let _ =
                        session.send_body(benilla_protocol::messages::opcode::CMSG_TOGGLE_PVP, &[]);
                }
                Ok(Cmd::ToggleHelm) => {
                    let _ = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_TOGGLE_HELM, &[]);
                }
                Ok(Cmd::ToggleCloak) => {
                    let _ = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_TOGGLE_CLOAK, &[]);
                }
                Ok(Cmd::ItemQuery(entry)) => {
                    let _ = session.item_query(entry, 0);
                }
                Ok(Cmd::LearnTalent { talent_id, rank }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_LEARN_TALENT,
                        &benilla_protocol::messages::learn_talent(talent_id, rank),
                    );
                }
                Ok(Cmd::ChatKind { kind, target, msg }) => {
                    if let Err(e) = session.send_chat_kind(kind, target.as_deref(), &msg) {
                        sh.event(format!("error|chat|{e}"));
                    }
                }
                Ok(Cmd::Channel(command)) => {
                    use benilla_protocol::messages as m;
                    use benilla_protocol::messages::opcode as op;
                    use benilla_ui::script::ChannelCommand as C;
                    let result = match command {
                        C::Join { name, password } => session
                            .send_body(op::CMSG_JOIN_CHANNEL, &m::join_channel(&name, &password)),
                        C::Leave { name } => {
                            session.send_body(op::CMSG_LEAVE_CHANNEL, &m::leave_channel(&name))
                        }
                        C::List { name } => {
                            session.send_body(op::CMSG_CHANNEL_LIST, &m::channel_list(&name))
                        }
                        C::DisplayOwner { name } => {
                            session.send_body(op::CMSG_CHANNEL_OWNER, &m::channel_owner(&name))
                        }
                        C::SetOwner { name, player } => session.send_body(
                            op::CMSG_CHANNEL_SET_OWNER,
                            &m::channel_set_owner(&name, &player),
                        ),
                        C::SetPassword { name, password } => session.send_body(
                            op::CMSG_CHANNEL_PASSWORD,
                            &m::channel_password(&name, &password),
                        ),
                        C::Ban { name, player } => {
                            session.send_body(op::CMSG_CHANNEL_BAN, &m::channel_ban(&name, &player))
                        }
                        C::Invite { name, player } => session
                            .send_body(op::CMSG_CHANNEL_INVITE, &m::channel_invite(&name, &player)),
                        C::Kick { name, player } => session
                            .send_body(op::CMSG_CHANNEL_KICK, &m::channel_kick(&name, &player)),
                        C::Moderator { name, player } => session.send_body(
                            op::CMSG_CHANNEL_MODERATOR,
                            &m::channel_moderator(&name, &player),
                        ),
                        C::Unmoderator { name, player } => session.send_body(
                            op::CMSG_CHANNEL_UNMODERATOR,
                            &m::channel_unmoderator(&name, &player),
                        ),
                        C::Mute { name, player } => session
                            .send_body(op::CMSG_CHANNEL_MUTE, &m::channel_mute(&name, &player)),
                        C::Unmute { name, player } => session
                            .send_body(op::CMSG_CHANNEL_UNMUTE, &m::channel_unmute(&name, &player)),
                        C::Unban { name, player } => session
                            .send_body(op::CMSG_CHANNEL_UNBAN, &m::channel_unban(&name, &player)),
                        C::Moderate { name } => session
                            .send_body(op::CMSG_CHANNEL_MODERATE, &m::channel_moderate(&name)),
                        C::ToggleAnnouncements { name } => session.send_body(
                            op::CMSG_CHANNEL_ANNOUNCEMENTS,
                            &m::channel_announcements(&name),
                        ),
                        C::ListAll => Ok(()),
                    };
                    if let Err(e) = result {
                        sh.event(format!("error|chat|{e}"));
                    }
                }
                Ok(Cmd::RandomRoll { min, max }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_RANDOM_ROLL,
                        &benilla_protocol::messages::random_roll(min, max),
                    );
                }
                Ok(Cmd::TextEmote { text_id, target }) => {
                    let _ = session.set_sheathed(0);
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TEXT_EMOTE,
                        &benilla_protocol::messages::text_emote(text_id, target),
                    );
                }
                Ok(Cmd::GiverHello(npc)) => {
                    let _ = session.questgiver_hello(npc);
                }
                Ok(Cmd::GossipHello(npc)) => {
                    lat("hello sent");
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_GOSSIP_HELLO,
                        &benilla_protocol::messages::gossip_hello(npc),
                    );
                }
                Ok(Cmd::QuestQueryGiver { npc, quest }) => {
                    let _ = session.questgiver_query_quest(npc, quest);
                }
                Ok(Cmd::QuestRequestReward { npc, quest }) => {
                    let _ = session.questgiver_request_reward(npc, quest);
                }
                Ok(Cmd::QuestReward { npc, quest, reward }) => {
                    let _ = session.questgiver_choose_reward(npc, quest, reward);
                }
                Ok(Cmd::GameObjUse(guid)) => {
                    let _ = session.gameobj_use(guid);
                }
                Ok(Cmd::PageTextQuery { page_id, guid }) => {
                    let _ = session.page_text_query(page_id, guid);
                }
                Ok(Cmd::AreaTrigger(trigger_id)) => {
                    let body = benilla_protocol::messages::area_trigger(trigger_id);
                    let _ = session.send_body(MOVE_OP::CMSG_AREATRIGGER, &body);
                }
                Ok(Cmd::QuestAccept { npc, quest }) => {
                    let _ = session.questgiver_accept_quest(npc, quest);
                }
                Ok(Cmd::QuestComplete { npc, quest }) => {
                    let _ = session.questgiver_complete_quest(npc, quest);
                }
                Ok(Cmd::QuestQuery(quest)) => {
                    let _ = session.quest_query(quest);
                }
                Ok(Cmd::Cast { spell, target }) => {
                    let dest = (target != 0).then_some(target);
                    match session.cast_spell(spell, dest) {
                        Ok(()) => {
                            // The GCD arms as the cast goes out (`StartGlobalCooldown 0x6e2de0`
                            // behind `0x6e58fb`), not when the server answers.
                            crate::cooldowns::note(crate::cooldowns::Fact::Gcd { spell });
                            if cast_trace() {
                                eprintln!(
                                    "BnCastLane: sent CMSG_CAST spell={spell} target={target}"
                                );
                            }
                            sh.event(format!(
                                "cast|{spell}|{}",
                                if target != 0 { target } else { 0 }
                            ));
                        }
                        Err(e) => sh.event(format!("error|cast|{e}")),
                    }
                }
                Ok(Cmd::CancelCast(spell)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_CANCEL_CAST,
                        &spell.to_le_bytes(),
                    );
                }
                Ok(Cmd::CancelAura(spell)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_CANCEL_AURA,
                        &spell.to_le_bytes(),
                    );
                }
                Ok(Cmd::UseItem {
                    bag,
                    slot,
                    spell,
                    target,
                }) => {
                    let result = if target == 0 {
                        session.use_item(bag, slot, spell)
                    } else {
                        session.use_item_on_object(bag, slot, spell, target)
                    };
                    if let Err(e) = result {
                        sh.event(format!("error|use_item|{e}"));
                    }
                }
                Ok(Cmd::AutoEquip { bag, slot }) => {
                    // A refused auto-equip is otherwise silent on the host's side, so the choice
                    // this handler makes is traced: `equip|auto|<bag>/<slot>|target=<live,entry>`.
                    let target = equip_target(sh, bag, slot);
                    note(format!("equip|auto|{bag}/{slot}|target={target:?}"));
                    // VMaNGOS 1.12 answers `CMSG_AUTOEQUIP_ITEM` with `ERR_ITEM_NOT_FOUND` for
                    // the very item it names (probe 2026-10-29: 255/26 refused, then equipped by
                    // `CMSG_SWAP_INV_ITEM` 26→4), so the destination is picked here — the
                    // template's static mask, first empty candidate, as the server's own
                    // auto-equip would — and sent as the drag gesture's swap: both ends in the
                    // player's array is `CMSG_SWAP_INV_ITEM`, an item inside a bag is
                    // `CMSG_SWAP_ITEM`. The displaced piece comes back to the source slot. Ammo
                    // (live 0) loads by entry and stays in its bag (`0x5e1704`). A template that
                    // has not answered keeps the client's own packet.
                    match target {
                        Some((0, entry)) => {
                            let body = benilla_protocol::messages::set_ammo(entry);
                            if let Err(e) = session
                                .send_body(benilla_protocol::messages::opcode::CMSG_SET_AMMO, &body)
                            {
                                sh.event(format!("error|set_ammo|{e}"));
                            }
                        }
                        Some((live, _)) => {
                            let dst = live - 1;
                            let sent = if bag == BAG_EQUIPPED {
                                session.swap_inv_item(slot, dst)
                            } else {
                                let body = benilla_protocol::messages::swap_item(
                                    BAG_EQUIPPED,
                                    dst,
                                    bag,
                                    slot,
                                );
                                session.send_body(
                                    benilla_protocol::messages::opcode::CMSG_SWAP_ITEM,
                                    &body,
                                )
                            };
                            if let Err(e) = sent {
                                sh.event(format!("error|equip|{e}"));
                            }
                        }
                        None => {
                            let (row_bag, row_slot) = row_pos_for_wire(bag, slot);
                            let invt = container_inventory_rows(sh)
                                .into_iter()
                                .find(|r| r.bag == row_bag && r.slot == row_slot)
                                .map(|r| r.info.inventory_type);
                            note(format!(
                                "equip|no-slot|{bag}/{slot}|row={row_bag}/{row_slot}|invtype={invt:?}"
                            ));
                            if let Err(e) = session.auto_equip_item(bag, slot) {
                                sh.event(format!("error|equip|{e}"));
                            }
                        }
                    }
                }
                Ok(Cmd::SwapInv { src, dst }) => {
                    if let Err(e) = session.swap_inv_item(src, dst) {
                        sh.event(format!("error|swap|{e}"));
                    }
                }
                Ok(Cmd::SwapItem {
                    dst_bag,
                    dst_slot,
                    src_bag,
                    src_slot,
                }) => {
                    let body =
                        benilla_protocol::messages::swap_item(dst_bag, dst_slot, src_bag, src_slot);
                    if let Err(e) =
                        session.send_body(benilla_protocol::messages::opcode::CMSG_SWAP_ITEM, &body)
                    {
                        sh.event(format!("error|swap_item|{e}"));
                    }
                }
                Ok(Cmd::SplitItem {
                    src_bag,
                    src_slot,
                    dst_bag,
                    dst_slot,
                    count,
                }) => {
                    let body = benilla_protocol::messages::split_item(
                        src_bag, src_slot, dst_bag, dst_slot, count,
                    );
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_SPLIT_ITEM, &body)
                    {
                        sh.event(format!("error|split_item|{e}"));
                    }
                }
                Ok(Cmd::AutoStore {
                    src_bag,
                    src_slot,
                    dst_bag,
                }) => {
                    let body =
                        benilla_protocol::messages::auto_store_bag_item(src_bag, src_slot, dst_bag);
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_AUTOSTORE_BAG_ITEM,
                        &body,
                    ) {
                        sh.event(format!("error|autostore|{e}"));
                    }
                }
                Ok(Cmd::DestroyItem { bag, slot, count }) => {
                    let body = benilla_protocol::messages::destroy_item(bag, slot, count);
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_DESTROYITEM, &body)
                    {
                        sh.event(format!("error|destroy_item|{e}"));
                    }
                }
                Ok(Cmd::SetAmmo(entry)) => {
                    let body = benilla_protocol::messages::set_ammo(entry);
                    if let Err(e) =
                        session.send_body(benilla_protocol::messages::opcode::CMSG_SET_AMMO, &body)
                    {
                        sh.event(format!("error|set_ammo|{e}"));
                    }
                }
                Ok(Cmd::GroupInvite(name)) => {
                    if let Err(e) = session.group_invite(&name) {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::GroupAccept) => {
                    // Close the popup immediately: the roster follows on
                    // SMSG_GROUP_LIST (and a party of one carries no rows).
                    sh.party.lock().unwrap_or_else(|e| e.into_inner()).invite = 0;
                    if let Err(e) = session.group_accept() {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::GroupDecline) => {
                    sh.party.lock().unwrap_or_else(|e| e.into_inner()).invite = 0;
                    if let Err(e) = session.group_decline() {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::GroupDisband) => {
                    if let Err(e) = session.group_disband() {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::GroupSetLeader(guid)) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_GROUP_SET_LEADER,
                        &benilla_protocol::messages::group_set_leader(guid),
                    ) {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::PartyMemberStatsRequest(guid)) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_REQUEST_PARTY_MEMBER_STATS,
                        &benilla_protocol::messages::request_party_member_stats(guid),
                    ) {
                        sh.event(format!("error|group|{e}"));
                    }
                }
                Ok(Cmd::TradeInitiate(target)) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_INITIATE_TRADE,
                        &benilla_protocol::messages::initiate_trade(target),
                    ) {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeBegin) => {
                    if let Err(e) =
                        session.send_body(benilla_protocol::messages::opcode::CMSG_BEGIN_TRADE, &[])
                    {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeAccept) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_ACCEPT_TRADE,
                        &benilla_protocol::messages::accept_trade(),
                    ) {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeUnaccept) => {
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_UNACCEPT_TRADE, &[])
                    {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeCancel) => {
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_CANCEL_TRADE, &[])
                    {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeIgnore) => {
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_IGNORE_TRADE, &[])
                    {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeSetItem {
                    trade_slot,
                    bag,
                    slot,
                }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SET_TRADE_ITEM,
                        &benilla_protocol::messages::set_trade_item(trade_slot, bag, slot),
                    ) {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeClearItem { trade_slot }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_CLEAR_TRADE_ITEM,
                        &benilla_protocol::messages::clear_trade_item(trade_slot),
                    ) {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::TradeSetGold { copper }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SET_TRADE_GOLD,
                        &benilla_protocol::messages::set_trade_gold(copper),
                    ) {
                        sh.event(format!("error|trade|{e}"));
                    }
                }
                Ok(Cmd::DuelAccept { arbiter }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_DUEL_ACCEPTED,
                        &benilla_protocol::messages::duel_accepted(arbiter),
                    ) {
                        sh.event(format!("error|duel|{e}"));
                    }
                }
                Ok(Cmd::DuelCancel { arbiter }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_DUEL_CANCELLED,
                        &benilla_protocol::messages::duel_cancelled(arbiter),
                    ) {
                        sh.event(format!("error|duel|{e}"));
                    }
                }
                Ok(Cmd::Inspect(guid)) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_INSPECT,
                        &benilla_protocol::messages::full_guid(guid),
                    ) {
                        sh.event(format!("error|inspect|{e}"));
                    }
                }
                Ok(Cmd::FriendListRequest) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_FRIEND_LIST,
                        &benilla_protocol::messages::friend_list(),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::AddFriend { name }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_ADD_FRIEND,
                        &benilla_protocol::messages::add_friend(&name),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::SetLookingForGroup { slots, comment }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SET_LOOKING_FOR_GROUP,
                        &benilla_protocol::messages::set_looking_for_group(slots, &comment),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::LfgQuery { criterion, class }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::MSG_LOOKING_FOR_GROUP,
                        &benilla_protocol::messages::looking_for_group_query(criterion, class),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::DelFriend { guid }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_DEL_FRIEND,
                        &benilla_protocol::messages::del_friend(guid),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::AddIgnore { name }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_ADD_IGNORE,
                        &benilla_protocol::messages::add_ignore(&name),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::DelIgnore { guid }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_DEL_IGNORE,
                        &benilla_protocol::messages::del_ignore(guid),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::ChatIgnored { guid }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_CHAT_IGNORED,
                        &benilla_protocol::messages::full_guid(guid),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::Who { request }) => {
                    if let Err(e) = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_WHO,
                        &benilla_protocol::messages::who(&request),
                    ) {
                        sh.event(format!("error|social|{e}"));
                    }
                }
                Ok(Cmd::NameQuery { guid }) => {
                    let mut asked = sh.names_asked.lock().unwrap_or_else(|e| e.into_inner());
                    if guid != 0 && asked.insert(guid) {
                        if let Err(e) = session.name_query(guid) {
                            sh.event(format!("error|name|{e}"));
                        }
                    }
                }
                Ok(Cmd::TrainerList(trainer)) => {
                    // Drop the old window so the feed treats the answer as an open, the way the
                    // vendor list does.
                    sh.trainer.lock().unwrap_or_else(|e| e.into_inner()).guid = 0;
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TRAINER_LIST,
                        &benilla_protocol::messages::trainer_list(trainer),
                    );
                }
                Ok(Cmd::TrainerBuySpell { trainer, spell_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TRAINER_BUY_SPELL,
                        &benilla_protocol::messages::trainer_buy_spell(trainer, spell_id),
                    );
                }
                Ok(Cmd::VendorList(vendor)) => {
                    sh.vendor.lock().unwrap_or_else(|e| e.into_inner()).guid = 0;
                    if let Err(e) = session.list_inventory(vendor) {
                        sh.event(format!("error|vendor|list|{e}"));
                    }
                }
                Ok(Cmd::VendorBuy {
                    vendor,
                    entry,
                    count,
                }) => {
                    if let Err(e) = session.buy_item(vendor, entry, count) {
                        sh.event(format!("error|vendor|buy|{e}"));
                    }
                }
                Ok(Cmd::VendorSell {
                    vendor,
                    item_guid,
                    count,
                }) => {
                    if let Err(e) = session.sell_item(vendor, item_guid, count) {
                        sh.event(format!("error|vendor|sell|{e}"));
                    }
                }
                Ok(Cmd::VendorBuyInSlot {
                    vendor,
                    entry,
                    bag_guid,
                    bag_slot,
                    count,
                }) => {
                    if let Err(e) =
                        session.buy_item_in_slot(vendor, entry, bag_guid, bag_slot, count)
                    {
                        sh.event(format!("error|vendor|buyslot|{e}"));
                    }
                }
                Ok(Cmd::VendorBuyback { vendor, slot }) => {
                    if let Err(e) = session.buyback_item(vendor, slot) {
                        sh.event(format!("error|vendor|buyback|{e}"));
                    }
                }
                Ok(Cmd::VendorRepair { vendor, item_guid }) => {
                    if let Err(e) = session.repair_item(vendor, item_guid) {
                        sh.event(format!("error|vendor|repair|{e}"));
                    }
                    sh.event(format!("vendor|repair|{vendor}|{item_guid}"));
                }
                // The mailbox's sends (`benilla-protocol/src/world/writer/mail.rs`): every one leads
                // with the mailbox guid, which vmangos range-checks to 5 yd (`MailHandler.cpp:69`).
                Ok(Cmd::MailList { mailbox }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_GET_MAIL_LIST,
                        &benilla_protocol::messages::get_mail_list(mailbox),
                    );
                }
                Ok(Cmd::MailTakeMoney { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_TAKE_MONEY,
                        &benilla_protocol::messages::mail_take_money(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailTakeItem { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_TAKE_ITEM,
                        &benilla_protocol::messages::mail_take_item(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailMarkRead { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_MARK_AS_READ,
                        &benilla_protocol::messages::mail_mark_as_read(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailReturn { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_RETURN_TO_SENDER,
                        &benilla_protocol::messages::mail_return_to_sender(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailDelete { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_DELETE,
                        &benilla_protocol::messages::mail_delete(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailCreateTextItem { mailbox, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_MAIL_CREATE_TEXT_ITEM,
                        &benilla_protocol::messages::mail_create_text_item(mailbox, mail_id),
                    );
                }
                Ok(Cmd::MailItemTextQuery { text_id, mail_id }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_ITEM_TEXT_QUERY,
                        &benilla_protocol::messages::item_text_query(text_id, mail_id),
                    );
                }
                Ok(Cmd::QueryNextMailTime) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_QUERY_NEXT_MAIL_TIME,
                        &[],
                    );
                }
                Ok(Cmd::SendMail {
                    mailbox,
                    receiver,
                    subject,
                    body,
                    stationery,
                    package,
                    item_guid,
                    money,
                    cod,
                }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_SEND_MAIL,
                        &benilla_protocol::messages::send_mail(
                            mailbox,
                            &receiver,
                            &subject,
                            &body,
                            stationery,
                            package,
                            item_guid,
                            money,
                            cod,
                        ),
                    );
                }
                // The guild family (`benilla-app/src/ui_petition`, `ui_tabard.rs` ported): the
                // builders own the bodies, so each arm is one `send_body`.
                Ok(Cmd::PetitionShowList(npc)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_PETITION_SHOWLIST,
                        &benilla_protocol::messages::petition_show_list(npc),
                    );
                }
                Ok(Cmd::PetitionBuy { npc, name }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_PETITION_BUY,
                        &benilla_protocol::messages::petition_buy(npc, &name),
                    );
                }
                Ok(Cmd::PetitionShowSignatures(item)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_PETITION_SHOW_SIGNATURES,
                        &benilla_protocol::messages::petition_show_signatures(item),
                    );
                }
                Ok(Cmd::PetitionSign { item, byte }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_PETITION_SIGN,
                        &benilla_protocol::messages::petition_sign(item, byte),
                    );
                }
                Ok(Cmd::PetitionQuery { petition_id, item }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_PETITION_QUERY,
                        &benilla_protocol::messages::petition_query(petition_id, item),
                    );
                }
                Ok(Cmd::PetitionRename { item, name }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_PETITION_RENAME,
                        &benilla_protocol::messages::petition_rename(item, &name),
                    );
                }
                Ok(Cmd::PetitionDecline(item)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_PETITION_DECLINE,
                        &benilla_protocol::messages::petition_decline(item),
                    );
                }
                Ok(Cmd::OfferPetition { item, player }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_OFFER_PETITION,
                        &benilla_protocol::messages::offer_petition(item, player),
                    );
                }
                Ok(Cmd::TurnInPetition(item)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_TURN_IN_PETITION,
                        &benilla_protocol::messages::turn_in_petition(item),
                    );
                }
                Ok(Cmd::TabardVendorActivate(npc)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_TABARDVENDOR_ACTIVATE,
                        &benilla_protocol::messages::tabard_vendor_activate(npc),
                    );
                }
                Ok(Cmd::SaveGuildEmblem { vendor, design }) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::MSG_SAVE_GUILD_EMBLEM,
                        &benilla_protocol::messages::save_guild_emblem(vendor, design),
                    );
                }
                Ok(Cmd::GuildQuery(guild_id)) => {
                    let _ = session.send_body(
                        benilla_protocol::messages::opcode::CMSG_GUILD_QUERY,
                        &benilla_protocol::messages::guild_query(guild_id),
                    );
                }
                Ok(Cmd::CreatureTemplateQuery(entry)) => {
                    let _ = session.creature_query(entry, 0);
                }
                Ok(Cmd::GoTemplateQuery { entry, guid }) => {
                    let _ = session.gameobject_query(entry, guid);
                }
                // The game menu's leaving. `Logout` is the ask, not the exit: the server
                // owns the answer (`SMSG_LOGOUT_RESPONSE`, then `SMSG_LOGOUT_COMPLETE` when
                // its 20 s timer ends), and the worker keeps pumping the link through the
                // countdown so the CAMP dialog's Cancel can reach it. The pending latch is
                // the caller's (`0x5ab05b` sets it inside the request call), and `0x5aaf80`
                // clears it when the cancel sends, so a lost ack cannot strand the player.
                Ok(Cmd::Logout) | Ok(Cmd::LogoutToRoster) => {
                    eprintln!(
                        "bn_net: logout: requested (quitting={}) - awaiting SMSG_LOGOUT_RESPONSE",
                        logout_quitting()
                    );
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_LOGOUT_REQUEST, &[])
                    {
                        sh.event(format!("error|logout_request|{e}"));
                        set_logout_pending(false);
                    }
                }
                Ok(Cmd::LogoutCancel) => {
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_LOGOUT_CANCEL, &[])
                    {
                        sh.event(format!("error|logout_cancel|{e}"));
                    }
                }
                // `ForceLogout` (`0x5aaff0`) bypasses the pending latch and does not set it.
                Ok(Cmd::ForceLogout) => {
                    if let Err(e) = session
                        .send_body(benilla_protocol::messages::opcode::CMSG_PLAYER_LOGOUT, &[])
                    {
                        sh.event(format!("error|player_logout|{e}"));
                    }
                }
                Ok(Cmd::CloseLink) | Err(TryRecvError::Disconnected) => {
                    sh.event("closed|world");
                    sh.set(ST_IDLE);
                    return WorldExit::Closed;
                }
                // Park-only verbs: meaningless in-world, so no-ops here.
                Ok(Cmd::CharCreateReq(_))
                | Ok(Cmd::CharDelete(_))
                | Ok(Cmd::CharRename { .. })
                | Ok(Cmd::RefreshRoster)
                | Ok(Cmd::RealmPick(_))
                | Ok(Cmd::Enter(_)) => {}
                Err(TryRecvError::Empty) => break,
            }
        }

        // Mover claim: vmangos discards MSG_MOVE_* before we claim our guid
        // as the active mover (MovementHandler.cpp:291-293). Only send once,
        // after the server has actually streamed our own UpdateObject -
        // applying that object flips mover_ready from 0 to 1.
        if sh.mover_ready.load(Ordering::SeqCst) == 1 {
            let guid = sh.self_guid.load(Ordering::SeqCst);
            if guid != 0 {
                // Use compare_exchange_weak so only the first tick flips it.
                let claimed =
                    sh.mover_ready
                        .compare_exchange_weak(1, 2, Ordering::SeqCst, Ordering::SeqCst);
                if claimed.is_ok() {
                    if let Err(e) = session.set_active_mover(guid) {
                        sh.event(format!("error|set_active_mover|{e}"));
                    } else {
                        sh.event(format!("move|set_active_mover|{guid}"));
                    }
                    // Note: no worldport_ack here — MSG_MOVE_WORLDPORT_ACK is only
                    // owed after SMSG_NEW_WORLD (map transfer), not at login.
                }
            }
        }

        // Movement state machine: emit MSG_MOVE_START_* / STOP_* edges on
        // input transitions, heartbeat every 500 ms while moving, and a
        // zero-flags heartbeat if the body drifted at rest.
        const MF_FORWARD: u32 = 0x1;
        const MF_BACKWARD: u32 = 0x2;
        const MF_STRAFE_LEFT: u32 = 0x4;
        const MF_STRAFE_RIGHT: u32 = 0x8;
        const MF_TURN_LEFT: u32 = 0x10;
        const MF_TURN_RIGHT: u32 = 0x20;
        let input = {
            let g = sh.last_input.lock().unwrap_or_else(|e| e.into_inner());
            *g
        };
        let pose = {
            let g = sh.last_pose.lock().unwrap_or_else(|e| e.into_inner());
            *g
        };

        if let Some((pos, yaw)) = pose {
            // The ride's ack, sent at the pose its spline ended on: vmangos then relocates us,
            // broadcasts the stop and hands control back (`MovementHandler.cpp:830-841`). Until it
            // arrives the server drops every `MSG_MOVE_*` from us, which is how an un-acked Charge
            // left the two coordinates disagreeing.
            if let Some(spline_id) = take_ride_ack(sh) {
                match session.move_spline_done(pos, yaw, spline_id) {
                    Ok(()) => sh.event(format!("move|spline_done|{spline_id}")),
                    Err(e) => sh.event(format!("error|spline_done|{e}")),
                }
            }
            // Our own body is client-authoritative: the server never relays our `MSG_MOVE_*` back,
            // so the self record only holds the login pose. Without this the host's and the VM's
            // distance tests measure from where we logged in, not where we stand. The exception is
            // the session's first pose: until the server's own create has been read the host's pose
            // is a placeholder (after a character switch, the previous body's feet) and must not
            // hide the login pose.
            if sh.self_pose_from_server.load(Ordering::SeqCst) {
                let self_guid = sh.self_guid.load(Ordering::SeqCst);
                if let Some(rec) = sh
                    .units
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&self_guid)
                {
                    rec.pos = pos;
                    rec.facing = yaw;
                }
            }
            let forward = input.0;
            let strafe = input.1;
            let turn = input.2;
            let moving_fwd = forward > 0.1;
            let moving_bwd = forward < -0.1;
            let strafe_r = strafe > 0.1;
            let strafe_l = strafe < -0.1;
            // The host's turn axis is left-positive, as `bn_player_input`'s and as benilla-app's
            // `gait.rs:54` (`+yaw = turning left`).
            let turning_l = turn > 0.1;
            let turning_r = turn < -0.1;

            let prev_fwd = prev_input.0 > 0.1;
            let prev_bwd = prev_input.0 < -0.1;
            let prev_sr = prev_input.1 > 0.1;
            let prev_sl = prev_input.1 < -0.1;
            let prev_tl = prev_input.2 > 0.1;
            let prev_tr = prev_input.2 < -0.1;

            // Compute current flags from input.
            let cur_flags: u32 = (if moving_fwd { MF_FORWARD } else { 0 })
                | (if moving_bwd { MF_BACKWARD } else { 0 })
                | (if strafe_r { MF_STRAFE_RIGHT } else { 0 })
                | (if strafe_l { MF_STRAFE_LEFT } else { 0 })
                | (if turning_l { MF_TURN_LEFT } else { 0 })
                | (if turning_r { MF_TURN_RIGHT } else { 0 });

            // Use session.send_movement so MovementInfo construction and serialization
            // exactly match WorldWriter.send_movement (no manual struct build + send_body).
            let now_orient = yaw.rem_euclid(std::f32::consts::TAU);
            let mut send_move = |opcode: u16, flags: u32| -> bool {
                match session.send_movement(opcode, flags, pos, now_orient, 0.0, 0, None, None) {
                    Ok(()) => true,
                    Err(e) => {
                        sh.event(format!("error|move|opcode={opcode:#x}|{e}"));
                        false
                    }
                }
            };

            let mut sent_flags: u32 = 0;

            // Forward edge: MSG_MOVE_START_FORWARD on rising edge, MSG_MOVE_STOP on both
            // forward and backward falling (server clears all motion flags on STOP).
            if moving_fwd && !prev_fwd && !prev_bwd {
                send_move(MOVE_OP::MSG_MOVE_START_FORWARD, MF_FORWARD);
                sent_flags |= MF_FORWARD;
                sh.event(format!(
                    "move|StartForward|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }
            if moving_bwd && !prev_bwd && !prev_fwd {
                send_move(MOVE_OP::MSG_MOVE_START_BACKWARD, MF_BACKWARD);
                sent_flags |= MF_BACKWARD;
                sh.event(format!(
                    "move|StartBackward|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }
            if !moving_fwd && !moving_bwd && (prev_fwd || prev_bwd) {
                // STOP clears FORWARD/BACKWARD on the server.
                send_move(MOVE_OP::MSG_MOVE_STOP, 0);
                sh.event(format!(
                    "move|Stop|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }

            // Strafe edges.
            if strafe_r && !prev_sr && !prev_sl {
                send_move(MOVE_OP::MSG_MOVE_START_STRAFE_RIGHT, MF_STRAFE_RIGHT);
                sent_flags |= MF_STRAFE_RIGHT;
                sh.event(format!(
                    "move|StartStrafeRight|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }
            if strafe_l && !prev_sl && !prev_sr {
                send_move(MOVE_OP::MSG_MOVE_START_STRAFE_LEFT, MF_STRAFE_LEFT);
                sent_flags |= MF_STRAFE_LEFT;
                sh.event(format!(
                    "move|StartStrafeLeft|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }
            if !strafe_r && !strafe_l && (prev_sr || prev_sl) {
                send_move(MOVE_OP::MSG_MOVE_STOP_STRAFE, 0);
                sh.event(format!(
                    "move|StopStrafe|{:.1},{:.1},{:.1}",
                    pos[0], pos[1], pos[2]
                ));
            }

            // The turn axis' edges (`movement_net.rs:255-261`): a held turn rotates the mover for
            // every observer through these flags, so no separate facing report goes out.
            if turning_l && !prev_tl && !prev_tr {
                send_move(MOVE_OP::MSG_MOVE_START_TURN_LEFT, MF_TURN_LEFT);
                sh.event(format!("move|StartTurnLeft|{:.3}", yaw));
            }
            if turning_r && !prev_tr && !prev_tl {
                send_move(MOVE_OP::MSG_MOVE_START_TURN_RIGHT, MF_TURN_RIGHT);
                sh.event(format!("move|StartTurnRight|{:.3}", yaw));
            }
            if !turning_l && !turning_r && (prev_tl || prev_tr) {
                send_move(MOVE_OP::MSG_MOVE_STOP_TURN, 0);
                sh.event(format!("move|StopTurn|{:.3}", yaw));
            }

            // A facing change off the turn axis -- the camera drag, the chase turn, a
            // server-authored snap -- is the mover's own report, one `SET_FACING` per tick it
            // differs (`movement_net.rs:262-267`). Without it the server keeps the yaw from the
            // last packet that moved us, so a turn in place is never seen and every melee press
            // comes back `SMSG_ATTACKSWING_BADFACING`. The compare runs whether or not a packet
            // went out, so a released turn leaves no catch-up facing.
            if cur_flags & (MF_TURN_LEFT | MF_TURN_RIGHT) == 0
                && matches!(last_facing, Some(prev) if prev != yaw)
            {
                send_move(MOVE_OP::MSG_MOVE_SET_FACING, cur_flags);
                let fnow = std::time::Instant::now();
                if fnow >= next_face_log {
                    sh.event(format!("move|SetFacing|{:.1}", yaw.to_degrees()));
                    next_face_log = fnow + HB_INTERVAL;
                }
            }
            last_facing = Some(yaw);

            // Heartbeat while moving (every 500 ms, carries all active flags).
            let now = std::time::Instant::now();
            if cur_flags != 0 && now >= next_hb {
                let _ = session.send_movement(
                    MOVE_OP::MSG_MOVE_HEARTBEAT,
                    cur_flags,
                    pos,
                    now_orient,
                    0.0,
                    0,
                    None,
                    None,
                );
                sh.event(format!(
                    "move|heartbeat|flags={:#x}|{:.1},{:.1},{:.1}",
                    cur_flags, pos[0], pos[1], pos[2]
                ));
                next_hb = now + HB_INTERVAL;
            }

            // Resting body drifted a fraction of a yard: server's exact compare
            // would read it as motion on the next stream packet, so echo once.
            if cur_flags == 0 {
                let drifted = match last_pose_sent {
                    Some((lp, _)) => {
                        let dx = pos[0] - lp[0];
                        let dy = pos[1] - lp[1];
                        let dz = pos[2] - lp[2];
                        (dx * dx + dy * dy + dz * dz) > 0.0001
                    }
                    None => true, // very first tick: nail down starting pose
                };
                if drifted {
                    let _ = session.send_movement(
                        MOVE_OP::MSG_MOVE_HEARTBEAT,
                        0,
                        pos,
                        now_orient,
                        0.0,
                        0,
                        None,
                        None,
                    );
                    sh.event(format!(
                        "move|heartbeat@rest|{:.1},{:.1},{:.1}",
                        pos[0], pos[1], pos[2]
                    ));
                    last_pose_sent = Some((pos, yaw));
                }
            }

            prev_input = input;
            last_move_flags = cur_flags;
        }

        match session.recv() {
            Ok(packet) => {
                // NewWorld / TransferPending: the server has announced a map change.
                // The 1.12 client must ack immediately with MSG_MOVE_WORLDPORT_ACK
                // (empty body) so mangosd advances to PLAYER_STATE_LOGGED_IN;
                // without it the socket is dropped after the next update tick.
                match &packet {
                    ServerPacket::LoginVerifyWorld {
                        map,
                        position,
                        orientation,
                    } => {
                        sh.map_id.store(*map, Ordering::SeqCst);
                        crate::battlefield_vm::reset_world_enter();
                        if let Err(error) = session.send_body(
                            benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_STATUS,
                            &[],
                        ) {
                            sh.event(format!("error|battlefield|status|{error}"));
                        }
                        // The entry map/pose is the verified world's, not the
                        // roster row's (which is the last logout and may name
                        // another continent, e.g. logged out inside a dungeon).
                        let guid = sh.self_guid.load(Ordering::SeqCst);
                        if guid != 0 {
                            let pos = [position.x, position.y, position.z];
                            for row in sh
                                .chars
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .iter_mut()
                                .filter(|row| row.guid == guid)
                            {
                                row.map = *map;
                            }
                            if let Some(rec) = sh
                                .units
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_mut(&guid)
                            {
                                rec.pos = pos;
                                rec.facing = *orientation;
                                rec.spline = None;
                                rec.disp = None;
                            }
                            *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((pos, *orientation));
                            sh.event(format!(
                                "self_login_pose|{:.2},{:.2},{:.2}|{:.2}",
                                pos[0], pos[1], pos[2], orientation
                            ));
                            refresh_player(sh);
                        }
                    }
                    ServerPacket::NewWorld {
                        map,
                        position,
                        orientation,
                    } => {
                        sh.map_id.store(*map, Ordering::SeqCst);
                        crate::battlefield_vm::reset_world_enter();
                        if let Err(error) = session.send_body(
                            benilla_protocol::messages::opcode::CMSG_BATTLEFIELD_STATUS,
                            &[],
                        ) {
                            sh.event(format!("error|battlefield|status|{error}"));
                        }
                        if let Err(e) = session.worldport_ack() {
                            sh.event(format!("error|worldport_ack|{e}"));
                        } else {
                            sh.event("worldport_ack");
                        }
                        // The transfer is also the self record's new map/pose:
                        // the roster row still names the continent left behind,
                        // and the host places the body from it on a map change.
                        let guid = sh.self_guid.load(Ordering::SeqCst);
                        if guid != 0 {
                            let pos = [position.x, position.y, position.z];
                            for row in sh
                                .chars
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .iter_mut()
                                .filter(|c| c.guid == guid)
                            {
                                row.map = *map;
                            }
                            if let Some(rec) = sh
                                .units
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_mut(&guid)
                            {
                                rec.pos = pos;
                                rec.facing = *orientation;
                                rec.spline = None;
                                rec.disp = None;
                            }
                            // The host's predictor takes this pose once (same
                            // lane as a same-map Teleport), so the body moves
                            // with the transfer.
                            *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((pos, *orientation));
                            *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((pos, *orientation));
                            sh.event(format!(
                                "self_worldport|{map}|{:.2},{:.2},{:.2}",
                                pos[0], pos[1], pos[2]
                            ));
                            refresh_player(sh);
                        }
                    }
                    ServerPacket::TransferPending { .. } => {
                        if let Err(e) = session.worldport_ack() {
                            sh.event(format!("error|worldport_ack|{e}"));
                        } else {
                            sh.event("worldport_ack");
                        }
                    }
                    // A same-map teleport must be acked at once or the server keeps
                    // the old position and freezes our movement (`WorldSession::
                    // teleport_ack`). Only our own guid; observers' moves arrive as
                    // `PlayerMove`.
                    ServerPacket::Teleport { guid, counter, .. }
                        if *guid == sh.self_guid.load(Ordering::SeqCst) =>
                    {
                        match session.teleport_ack(*guid, *counter) {
                            Ok(()) => sh.event(format!("teleport_ack|{guid}|{counter}")),
                            Err(e) => sh.event(format!("error|teleport_ack|{e}")),
                        }
                    }
                    // The leaving answers: `ui_logout.rs`'s `LogoutState` decision table, in the
                    // same wire order. They are intercepted here rather than in `handle_packet`,
                    // which cannot hand a verdict back to the loop.
                    ServerPacket::CharacterLoginFailed { result } => {
                        // `LogonCharacter` failed (`0x5aad70`), not the whole session: return to
                        // the park and surface the status dialog's key.
                        sh.event(format!("enter|refused|{result}"));
                        return WorldExit::LoginRefused(*result);
                    }
                    ServerPacket::LogoutResponse { reason, instant } => {
                        // Logged as the reference logs it: the server's inputs (combat, resting,
                        // account level) are invisible from here.
                        eprintln!(
                            "bn_net: logout: server answered reason={reason} instant={instant}"
                        );
                        let (mut pending, mut quitting) = (logout_pending(), logout_quitting());
                        if let Some(signal) =
                            apply_logout_response(*reason, *instant, &mut pending, &mut quitting)
                        {
                            push_logout_signal(signal);
                        }
                        set_logout_pending(pending);
                        set_logout_quitting(quitting);
                    }
                    ServerPacket::LogoutCancelAck => {
                        eprintln!("bn_net: logout: cancelled");
                        set_logout_quitting(false);
                        set_logout_pending(false);
                        push_logout_signal(LogoutSignal::Cancelled);
                    }
                    ServerPacket::LogoutComplete => {
                        eprintln!(
                            "bn_net: logout: world session ended (quitting={})",
                            logout_quitting()
                        );
                        set_logout_pending(false);
                        if logout_quitting() {
                            set_logout_quitting(false);
                            sh.event("quit|app");
                            sh.set(ST_IDLE);
                            return WorldExit::Closed;
                        }
                        return WorldExit::LoggedOut;
                    }
                    _ => {}
                }
                handle_packet(&packet, sh);
                crate::net::go_interact::flush_templates(session, sh);
                flush_item_queries(session, sh);
                queue_self_quests(session, sh);
                queue_creature_names(session, sh);
                queue_player_names(session, sh);
            }
            Err(e) => {
                // A read deadline is the normal quiet path; anything else ends
                // the session (the server dropped us, or the link broke).
                // The IO error sits under benilla-protocol's context layer
                // ("reading world header"), so walk the chain - a plain
                // downcast only sees the outermost error. Windows reports a
                // socket deadline as WSAETIMEDOUT (TimedOut), not WouldBlock.
                let quiet = e.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .map(|io| {
                            matches!(
                                io.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            )
                        })
                        .unwrap_or(false)
                });
                if quiet {
                    continue;
                }
                sh.event(format!("error|recv|{e}"));
                disconnected(sh);
                // The host only leaves the world on an event: the stored failure waits for
                // `sync_menu`, which runs on the Glue VM, so a dead in-world link is invisible
                // until the world is torn down. 1.12 answers it with `DISCONNECTED_FROM_SERVER`
                // - `GlueParent.lua` plays glue and shows its DISCONNECTED dialog.
                sh.event("drop|dead");
                sh.set(ST_FAILED);
                return WorldExit::Closed;
            }
        }
    }
}

/// [`ObjectType`] as the byte the host sees in [`BnNetUnit::kind`].
fn object_kind(t: ObjectType) -> u8 {
    match t {
        ObjectType::Object => 0,
        ObjectType::Item => 1,
        ObjectType::Container => 2,
        ObjectType::Unit => 3,
        ObjectType::Player => 4,
        ObjectType::GameObject => 5,
        ObjectType::DynamicObject => 6,
        ObjectType::Corpse => 7,
    }
}

/// Cap on tracked objects: the stream window is a few hundred at most, so this
/// only stops a pathological server from growing the map forever.
const MAX_UNITS: usize = 4096;

/// Queue `CMSG_ITEM_QUERY_SINGLE` for every worn item entry that has not been
/// asked for yet. 1.12 has no Item.dbc, so the display id only arrives in the
/// server's template response; the query is ask-once per entry.
fn queue_visible_items(f: &ObjectFields, sh: &Shared) {
    let mut asked = sh.item_asked.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
    for i in 0..19u8 {
        let entry = f.player_visible_item_entry(i).unwrap_or(0);
        if entry != 0 && asked.insert(entry) {
            queue.push(entry);
        }
    }
}

/// Send the queued item queries (one per player appearance change at most).
fn flush_item_queries(session: &mut WorldSession, sh: &Shared) {
    let pending: Vec<u32> = {
        let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.drain(..).collect()
    };
    for entry in pending {
        let _ = session.item_query(entry, 0);
    }
}

/// Ask for the template of every item object in the player's own equipment,
/// backpack, equipped bags, vault and bank bags. The item guid -> entry lookup is the object
/// table; the caller already holds `units`.
fn queue_self_items(f: &ObjectFields, units: &HashMap<u64, UnitRec>, sh: &Shared) {
    let mut asked = sh.item_asked.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
    let mut ask = |guid: u64| {
        let Some(rec) = units.get(&guid) else {
            return;
        };
        let entry = rec.fields.object_entry().unwrap_or(0);
        if entry != 0 && asked.insert(entry) {
            queue.push(entry);
        }
    };
    for i in 0..23u8 {
        let Some(guid) = f.player_inv_slot(i) else {
            continue;
        };
        if guid == 0 {
            continue;
        }
        if i >= 19 {
            // Equipped bag: the bag object carries its contents in
            // `CONTAINER_FIELD_SLOT_1`, which the server streams in the update
            // block rather than in the player's pack slots.
            ask(guid);
            if let Some(bag) = units.get(&guid) {
                let n = bag.fields.container_num_slots().unwrap_or(0).min(36);
                for s in 0..n {
                    if let Some(item) = bag.fields.container_slot(s as u8) {
                        if item != 0 {
                            ask(item);
                        }
                    }
                }
            }
        } else {
            ask(guid);
        }
    }
    for i in 0..16u8 {
        if let Some(guid) = f.player_pack_slot(i) {
            if guid != 0 {
                ask(guid);
            }
        }
    }
    for i in 0..24u8 {
        if let Some(guid) = f.player_bank_slot(i).filter(|&guid| guid != 0) {
            ask(guid);
        }
    }
    for i in 0..6u8 {
        let Some(guid) = f.player_bank_bag_slot(i).filter(|&guid| guid != 0) else {
            continue;
        };
        ask(guid);
        if let Some(bag) = units.get(&guid) {
            let n = bag.fields.container_num_slots().unwrap_or(0).min(36);
            for s in 0..n {
                if let Some(item) = bag.fields.container_slot(s as u8).filter(|&guid| guid != 0) {
                    ask(item);
                }
            }
        }
    }
}

/// Ask the server for a template of every quest in the log we have not seen
/// yet, so titles/objectives exist without opening the quest log.
fn queue_self_quests(session: &mut WorldSession, sh: &Shared) {
    let ids: Vec<u32> = {
        let player = sh.player.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = player.as_ref() else {
            return;
        };
        p.quest_id[..(p.quest_count as usize).min(20)].to_vec()
    };
    if ids.is_empty() {
        return;
    }
    let mut asked = sh.quest_asked.lock().unwrap_or_else(|e| e.into_inner());
    for id in ids {
        if id != 0 && asked.insert(id) {
            let _ = session.quest_query(id);
        }
    }
}

/// Ask for the creature templates seen in the stream window: the target frame
/// needs the name and rank (elite/boss). Two per packet keeps the burst small
/// while a town full of NPCs streams in.
fn queue_creature_names(session: &mut WorldSession, sh: &Shared) {
    let mut asked: Vec<(u32, u64)> = Vec::new();
    {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = sh.creature_asked.lock().unwrap_or_else(|e| e.into_inner());
        let cache = sh.creatures.lock().unwrap_or_else(|e| e.into_inner());
        for (guid, rec) in units.iter() {
            if rec.kind != 3 {
                continue;
            }
            let entry = rec
                .fields
                .raw_fields()
                .find(|(index, _)| *index == 3)
                .map(|(_, value)| value)
                .unwrap_or(0);
            if entry == 0 || cache.contains_key(&entry) || !seen.insert(entry) {
                continue;
            }
            asked.push((entry, *guid));
            if asked.len() >= 2 {
                break;
            }
        }
    }
    for (entry, guid) in asked {
        let _ = session.creature_query(entry, guid);
    }
}

/// Ask the server for the names of the players in the stream window (the target
/// frame's `UnitName`). Other players' descriptors carry no name, and the roster
/// only names our own row. Two per packet, as for creatures.
fn queue_player_names(session: &mut WorldSession, sh: &Shared) {
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let mut asked: Vec<u64> = Vec::new();
    {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = sh.names_asked.lock().unwrap_or_else(|e| e.into_inner());
        for (guid, rec) in units.iter() {
            if rec.kind != 4 || *guid == self_guid {
                continue;
            }
            if seen.insert(*guid) {
                asked.push(*guid);
                if asked.len() >= 2 {
                    break;
                }
            }
        }
    }
    for guid in asked {
        let _ = session.name_query(guid);
    }
}

/// Build the item info row for one entry (empty when the query has not
/// answered yet).
pub(crate) fn item_info_row(entry: u32, templates: &HashMap<u32, ItemTemplate>) -> BnNetItemInfo {
    let mut row = BnNetItemInfo {
        entry,
        ..Default::default()
    };
    if let Some(t) = templates.get(&entry) {
        row.display_id = t.display_id;
        row.quality = t.quality;
        row.inventory_type = t.inventory_type;
        row.item_level = t.item_level;
        row.required_level = t.required_level;
        row.sell_price = t.sell_price;
        row.buy_price = t.buy_price;
        row.stackable = t.stackable;
        row.class = t.class;
        row.subclass = t.subclass;
        row.bag_family = t.bag_family;
        row.max_durability = t.max_durability;
        copy_name(&mut row.name, &t.name);
    }
    row
}

/// The 1-based live inventory slots a template's `InventoryType` equips into, the static mask
/// `IsValidForSlot` (`0x5da1d0`) reads; `benilla-app`'s `ui_items/mod.rs:869` `find_equip_slot`,
/// which is vmangos' `Player::FindEquipSlot`. Without it every bag item looks like a misfit, so a
/// drop on the doll takes the auto-equip arm instead of the swap and a `CursorCanGoInSlot`
/// highlight never lights.
pub(crate) fn find_equip_slot(inventory_type: u32, has_relic_slot: bool) -> Vec<u8> {
    // Live-API ids: wire `EQUIPMENT_SLOT_*` + 1. Ammo is 0, loaded by entry with `CMSG_SET_AMMO`.
    const AMMO: u8 = 0;
    const HEAD: u8 = 1;
    const NECK: u8 = 2;
    const SHOULDERS: u8 = 3;
    const BODY: u8 = 4;
    const CHEST: u8 = 5;
    const WAIST: u8 = 6;
    const LEGS: u8 = 7;
    const FEET: u8 = 8;
    const WRISTS: u8 = 9;
    const HANDS: u8 = 10;
    const FINGER1: u8 = 11;
    const FINGER2: u8 = 12;
    const TRINKET1: u8 = 13;
    const TRINKET2: u8 = 14;
    const BACK: u8 = 15;
    const MAINHAND: u8 = 16;
    const OFFHAND: u8 = 17;
    const RANGED: u8 = 18;
    const TABARD: u8 = 19;
    match inventory_type {
        1 => vec![HEAD],
        2 => vec![NECK],
        3 => vec![SHOULDERS],
        4 => vec![BODY],
        5 | 20 => vec![CHEST],
        6 => vec![WAIST],
        7 => vec![LEGS],
        8 => vec![FEET],
        9 => vec![WRISTS],
        10 => vec![HANDS],
        11 => vec![FINGER1, FINGER2],
        12 => vec![TRINKET1, TRINKET2],
        13 => vec![MAINHAND, OFFHAND],
        14 => vec![OFFHAND],
        // The RANGED slot is the relic slot for Paladin, Shaman and Druid, so the ranged types and
        // `INVTYPE_RELIC` (28) exclude each other.
        15 if !has_relic_slot => vec![RANGED],
        16 => vec![BACK],
        17 => vec![MAINHAND],
        18 => vec![20, 21, 22, 23],
        19 => vec![TABARD],
        21 => vec![MAINHAND],
        22 | 23 => vec![OFFHAND],
        24 => vec![AMMO],
        25 | 26 if !has_relic_slot => vec![RANGED],
        28 if has_relic_slot => vec![RANGED],
        // NON_EQUIP (0), QUIVER (27) and anything past MAX_INVTYPE are not equippable.
        _ => Vec::new(),
    }
}

/// The first empty candidate of an equip mask, else the first, as vmangos `Player::FindEquipSlot`
/// picks with `swap` set and the socket's occupant goes back to the source.
fn equip_destination(candidates: &[u8], worn: impl Fn(u8) -> bool) -> Option<u8> {
    candidates
        .iter()
        .copied()
        .find(|live| !worn(*live))
        .or_else(|| candidates.first().copied())
}

/// Vanilla's Dual Wield passive (`SPELL_EFFECT_DUAL_WIELD`, `spell_template` effect 40): the
/// server's `m_canDualWield` is set by it, and an offhand weapon without it is refused.
const DUAL_WIELD_SPELL: u32 = 674;

/// The seats an auto-equip may send an item to: the client's own `InventoryType` map, narrowed
/// where the server is stricter. `Player::FindEquipSlot` walks `GetAllowedEquipSlots`, which
/// offers the off hand for `INVTYPE_WEAPON` only to a dual wielder (`Objects/Item.cpp:624-633`)
/// and refuses the offhand equip otherwise (`Player.cpp:9915`).
fn auto_equip_slots(inventory_type: u32, has_relic_slot: bool, can_dual_wield: bool) -> Vec<u8> {
    const INVTYPE_WEAPON: u32 = 13;
    const MAINHAND: u8 = 16;
    let mut slots = find_equip_slot(inventory_type, has_relic_slot);
    if inventory_type == INVTYPE_WEAPON && !can_dual_wield {
        slots.retain(|&s| s == MAINHAND);
    }
    slots
}

/// The inventory row's own addressing for a wire position: rows carry 255 (`BAG_EQUIPPED`) for
/// worn equipment and 0 for the backpack, whose wire seats start at `SLOT_PACK_FIRST` (23) and end
/// at 38 in the player's array. Worn-bag contents (19..22) and bank positions already match.
fn row_pos_for_wire(bag: u8, slot: u8) -> (u8, u8) {
    if bag == BAG_EQUIPPED && (SLOT_PACK_FIRST..SLOT_PACK_FIRST + 16).contains(&slot) {
        (0, slot - SLOT_PACK_FIRST)
    } else {
        (bag, slot)
    }
}

/// The wire position of an inventory row: bag 0 is the backpack, whose wire seats are
/// [`BAG_PLAYER_INVENTORY`]`/`[`SLOT_PACK_FIRST`]..38. A worn item (255) and an item inside an
/// equipped bag (19..22, with its inner slot) already carry the wire address. The inverse of
/// [`row_pos_for_wire`].
fn wire_pos_for_row(bag: u8, slot: u8) -> (u8, u8) {
    if bag == 0 {
        (BAG_PLAYER_INVENTORY, SLOT_PACK_FIRST + slot)
    } else {
        (bag, slot)
    }
}

/// The live slot an `AutoEquip` command sends its item to (0 is the ammo seat, loaded by entry
/// rather than moved) and the entry that names it. `None` when the row is not there or its
/// template names no slot, so the caller can keep the client's own packet.
fn equip_target(sh: &Shared, bag: u8, slot: u8) -> Option<(u8, u32)> {
    let rows = container_inventory_rows(sh);
    let (row_bag, row_slot) = row_pos_for_wire(bag, slot);
    let row = rows
        .iter()
        .find(|r| r.bag == row_bag && r.slot == row_slot)?;
    let can_dual_wield = sh
        .spells
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&DUAL_WIELD_SPELL);
    let candidates = auto_equip_slots(
        row.info.inventory_type,
        sh.relic_slot.load(Ordering::Relaxed),
        can_dual_wield,
    );
    let live = equip_destination(&candidates, |live| {
        live != 0
            && rows
                .iter()
                .any(|r| r.bag == BAG_EQUIPPED && r.slot == live - 1)
    })?;
    Some((live, row.entry))
}

/// Every occupied slot of the player's own inventory, in client order:
/// equipment 0..18 and the four equipped bag items themselves (wire 19..22 - the doll's
/// live 20..23, which `GetInventoryItemTexture` and `SetBagPortaitTexture` read), the
/// backpack, then the contents of those bags.
pub(crate) fn inventory_rows(sh: &Shared) -> Vec<BnNetInvItem> {
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<BnNetInvItem> = Vec::new();
    if self_guid == 0 {
        return out;
    }
    let Some(player) = units.get(&self_guid) else {
        return out;
    };
    let f = &player.fields;

    let mut push = |bag: u8, slot: u8, guid: u64| {
        let Some(rec) = units.get(&guid) else {
            return;
        };
        let entry = rec.fields.object_entry().unwrap_or(0);
        if entry == 0 {
            return;
        }
        let mut row = BnNetInvItem {
            guid,
            entry,
            bag,
            slot,
            count: rec.fields.item_stack_count().unwrap_or(1),
            durability: rec.fields.item_durability().unwrap_or(0),
            max_durability: rec.fields.item_max_durability().unwrap_or(0),
            ..Default::default()
        };
        row.max_durability = row
            .max_durability
            .max(templates.get(&entry).map(|t| t.max_durability).unwrap_or(0));
        row.info = item_info_row(entry, &templates);
        out.push(row);
    };

    for i in 0..23u8 {
        if let Some(guid) = f.player_inv_slot(i) {
            if guid != 0 {
                push(BAG_EQUIPPED, i, guid);
            }
        }
    }
    for i in 0..16u8 {
        if let Some(guid) = f.player_pack_slot(i) {
            if guid != 0 {
                push(0, i, guid);
            }
        }
    }
    for bag_slot in 19..23u8 {
        let Some(bag_guid) = f.player_inv_slot(bag_slot) else {
            continue;
        };
        if bag_guid == 0 {
            continue;
        }
        let Some(bag) = units.get(&bag_guid) else {
            continue;
        };
        let n = bag.fields.container_num_slots().unwrap_or(0).min(36);
        for s in 0..n {
            if let Some(item) = bag.fields.container_slot(s as u8) {
                if item != 0 {
                    push(bag_slot, s as u8, item);
                }
            }
        }
    }
    out
}

/// UI-only bank rows. These deliberately do not enter `inventory_rows`/`bn_net_inv`, so the
/// action bar cannot assign a vault item. Rows keep the wire addresses used by `lua_wire_pos`.
pub(crate) fn bank_inventory_rows(sh: &Shared) -> Vec<BnNetInvItem> {
    const BANK_SLOTS: u8 = 24;
    const BANK_SLOT_FIRST: u8 = 39;
    const BANK_BAG_SLOT_FIRST: u8 = 63;
    const BANK_BAGS: u8 = 6;
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<BnNetInvItem> = Vec::new();
    let Some(player) = (self_guid != 0).then(|| units.get(&self_guid)).flatten() else {
        return out;
    };
    let f = &player.fields;
    let mut push = |bag: u8, slot: u8, guid: u64| {
        let Some(rec) = units.get(&guid) else {
            return;
        };
        let entry = rec.fields.object_entry().unwrap_or(0);
        if entry == 0 {
            return;
        }
        let mut row = BnNetInvItem {
            guid,
            entry,
            bag,
            slot,
            count: rec.fields.item_stack_count().unwrap_or(1),
            durability: rec.fields.item_durability().unwrap_or(0),
            max_durability: rec.fields.item_max_durability().unwrap_or(0),
            ..Default::default()
        };
        row.max_durability = row
            .max_durability
            .max(templates.get(&entry).map(|t| t.max_durability).unwrap_or(0));
        row.info = item_info_row(entry, &templates);
        out.push(row);
    };
    for i in 0..BANK_SLOTS {
        if let Some(guid) = f.player_bank_slot(i).filter(|&guid| guid != 0) {
            push(BAG_PLAYER_INVENTORY, BANK_SLOT_FIRST + i, guid);
        }
    }
    for i in 0..BANK_BAGS {
        let wire_slot = BANK_BAG_SLOT_FIRST + i;
        let Some(bag_guid) = f.player_bank_bag_slot(i).filter(|&guid| guid != 0) else {
            continue;
        };
        push(BAG_EQUIPPED, wire_slot, bag_guid);
        let Some(bag) = units.get(&bag_guid) else {
            continue;
        };
        let n = bag.fields.container_num_slots().unwrap_or(0).min(36);
        for s in 0..n {
            if let Some(item) = bag.fields.container_slot(s as u8).filter(|&guid| guid != 0) {
                push(wire_slot, s as u8, item);
            }
        }
    }
    out
}

/// Fold one `SMSG_UPDATE_OBJECT` entry into the tracked object table.
fn apply_object(obj: &Object, sh: &Shared) {
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let mut units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    match obj {
        Object::Values { guid, mask } => {
            let is_self = *guid == self_guid;
            if let Some(rec) = units.get_mut(guid) {
                rec.fields.merge(mask.clone());
                if rec.kind == 4 {
                    queue_visible_items(mask, sh);
                }
            } else if units.len() < MAX_UNITS {
                units.insert(
                    *guid,
                    UnitRec {
                        kind: if is_self { 4 } else { 0 },
                        fields: mask.clone(),
                        pos: [0.0; 3],
                        facing: 0.0,
                        spline: None,
                        disp: None,
                        move_flags: 0,
                        jump_arc: None,
                    },
                );
            }
            if is_self {
                // Safe to claim mover ownership once our own object exists
                // anywhere in the stream; vmangos drops mover claims for
                // unknown guids.
                sh.mover_ready.store(1, Ordering::SeqCst);
            }
        }
        Object::Movement { guid, movement } => {
            let is_self = *guid == self_guid;
            if let Some(rec) = units.get_mut(guid) {
                if let Some((v, o)) = movement.position {
                    rec.pos = [v.x, v.y, v.z];
                    rec.facing = o;
                    rec.spline = None;
                    rec.disp = None;
                }
            }
            if is_self {
                sh.mover_ready.store(1, Ordering::SeqCst);
                if movement.position.is_some() {
                    sh.self_pose_from_server.store(true, Ordering::SeqCst);
                }
            }
        }
        Object::Create {
            guid,
            object_type,
            movement,
            mask,
        } => {
            let (pos, facing) = match movement.position {
                Some((v, o)) => ([v.x, v.y, v.z], o),
                None => ([0.0; 3], 0.0),
            };
            let kind = object_kind(*object_type);
            units.insert(
                *guid,
                UnitRec {
                    kind,
                    fields: mask.clone(),
                    pos,
                    facing,
                    spline: None,
                    disp: None,
                    move_flags: 0,
                    jump_arc: None,
                },
            );
            if *object_type == ObjectType::Player {
                queue_visible_items(mask, sh);
            }
            if *guid == self_guid {
                sh.mover_ready.store(1, Ordering::SeqCst);
                if movement.position.is_some() {
                    sh.self_pose_from_server.store(true, Ordering::SeqCst);
                }
            }
        }
        Object::OutOfRange { guids } => {
            for g in guids {
                units.remove(g);
            }
        }
        // Proximity hints only affect the client's update cadence.
        Object::Near { .. } => {}
    }
}

/// Rebuild the host's player snapshot after its descriptor changed.
fn refresh_player(sh: &Shared) {
    let guid = sh.self_guid.load(Ordering::SeqCst);
    if guid == 0 {
        return;
    }
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = units.get(&guid) else {
        return;
    };
    let f = &rec.fields;
    let power_type = f.unit_power_type();
    // The map id is the world stream's (`SMSG_LOGIN_VERIFY_WORLD`/`SMSG_NEW_WORLD`), the same id
    // the reference's world-enter sync `0x4947ac` reads. The roster row mirrors the character's
    // last logout, so it can name another map (34 here while the body stands in Azeroth); it is
    // only the fallback for the gap before the first world packet.
    let map = current_map_id().unwrap_or_else(|| {
        sh.chars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|c| c.guid == guid)
            .map(|c| c.map)
            .unwrap_or(0)
    });
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let roster = sh
                .chars
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|c| c.guid == guid)
                .map(|c| (c.map, c.zone, c.level));
            eprintln!(
                "diag: refresh_player map={} current_map_id={:?} roster={:?}",
                map,
                current_map_id(),
                roster
            );
        });
    }
    let mut p = BnNetPlayer {
        guid,
        map,
        level: f.unit_level().unwrap_or(0),
        health: f.unit_health().unwrap_or(0),
        max_health: f.unit_max_health().unwrap_or(0),
        mana: f.unit_power(power_type).unwrap_or(0),
        max_mana: f.unit_max_power(power_type).unwrap_or(0),
        xp: f.player_xp().unwrap_or(0),
        next_xp: f.player_next_level_xp().unwrap_or(0),
        money: f.player_money().unwrap_or(0),
        target: f.unit_target().unwrap_or(0),
        mount: f.unit_mount_display_id(),
        combo: f.player_combo_points().unwrap_or(0),
        // `0x605f30`: a ghost carries health 1, so `unit_is_dead` alone leaves
        // the death screen and Release Spirit unreachable.
        dead: f.is_dead_or_ghost() as u8,
        ghost: f.player_is_ghost() as u8,
        stat: std::array::from_fn(|i| f.unit_stat(i as u8).unwrap_or(0)),
        armor: f.unit_resistance(0).unwrap_or(0),
        attack_power: f.unit_attack_power().unwrap_or(0),
        damage_min: f.unit_min_damage().unwrap_or(0.0),
        damage_max: f.unit_max_damage().unwrap_or(0.0),
        attack_time: f.unit_base_attack_time(0).unwrap_or(0),
        pos: rec.pos,
        facing: rec.facing,
        ..Default::default()
    };
    let mut slot = 0usize;
    for i in 0..20u8 {
        let Some(q) = f.player_quest_log(i) else {
            continue;
        };
        if q.quest_id == 0 {
            continue;
        }
        p.quest_id[slot] = q.quest_id;
        p.quest_state[slot] = q.state;
        slot += 1;
    }
    p.quest_count = slot as u32;
    // Live buffs/debuffs, straight off the descriptor block: the host draws the
    // buff bar from these, and the spell ids resolve to icons through Spell.dbc.
    let mut auras = 0usize;
    for a in f.unit_auras() {
        if auras >= p.aura_slot.len() {
            break;
        }
        p.aura_slot[auras] = a.slot;
        p.aura_spell[auras] = a.spell_id;
        p.aura_stacks[auras] = a.stacks;
        auras += 1;
    }
    p.aura_count = auras as u32;
    // The item objects behind the pack/bag guids may have just arrived (or
    // changed); make sure their templates are asked for.
    queue_self_items(f, &units, sh);
    drop(units);
    // The clip follows the worn main hand, not the last attack: an equip, an
    // unequip or a lost item object lands here before the next hit.
    store_self_swing_anim(sh, self_main_swing(sh));
    *sh.player.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
}

fn handle_packet(packet: &ServerPacket, sh: &Shared) {
    match packet {
        // Our own same-map teleport: the body is client-authoritative, so the
        // server's pose must be adopted here or the local predictor overwrites it
        // (`last_pose` below). `bn_player_tick` takes the pose once and calls
        // `set_server_pose`; `last_pose` is written too so the next heartbeat
        // cannot echo the old spot back.
        ServerPacket::Teleport {
            guid,
            position,
            orientation,
            ..
        } => {
            if *guid == sh.self_guid.load(Ordering::SeqCst) {
                let pos = [position.x, position.y, position.z];
                // The teleport relocates us: the ride under it is void and owes no ack, which is
                // what a taxi landing looks like (`MovementHandler.cpp:819-820`).
                clear_self_ride();
                *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((pos, *orientation));
                *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) = Some((pos, *orientation));
                if let Some(rec) = sh
                    .units
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(guid)
                {
                    rec.pos = pos;
                    rec.facing = *orientation;
                    rec.spline = None;
                }
                sh.event(format!(
                    "self_teleport|{:.2},{:.2},{:.2}|{:.2}",
                    pos[0], pos[1], pos[2], orientation
                ));
            }
        }
        // The unit frames' names: `CMSG_NAME_QUERY` is asked once per player guid
        // (queue_player_names); an empty name is the server's unknown answer.
        ServerPacket::NameQueryResponse { guid, name, .. } => {
            sh.names
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*guid, name.clone());
        }
        ServerPacket::ChannelList {
            channel,
            flags: _,
            members,
        } => {
            // The chat frame's own line (`CHAT_MSG_CHANNEL_LIST`); the social model keeps the
            // member rows for the channel UI.
            crate::chat_vm::channel_list(channel, members);
            crate::net::push_social_event(SessionEvent::ChannelList {
                channel: channel.clone(),
                flags: 0,
                members: members.clone(),
            })
        }
        ServerPacket::ChannelNotify(notice) => {
            // The chat line first, then the social model: a `YOU_JOINED` claims its slot before
            // the line is stamped, a `YOU_LEFT` frees it after.
            crate::chat_vm::channel_notice(notice);
            crate::net::push_social_event(SessionEvent::ChannelNotify {
                notice: notice.notice,
                channel: notice.channel.clone(),
                tail: notice.tail.clone(),
            })
        }
        ServerPacket::RandomRoll {
            min,
            max,
            roll,
            guid,
        } => crate::net::push_social_event(SessionEvent::RandomRoll {
            min: *min,
            max: *max,
            roll: *roll,
            guid: *guid,
        }),
        ServerPacket::FriendList { friends } => {
            crate::net::push_social_event(SessionEvent::FriendList {
                friends: friends.to_vec(),
            });
        }
        ServerPacket::IgnoreList { guids } => {
            crate::net::push_social_event(SessionEvent::IgnoreList {
                guids: guids.to_vec(),
            });
        }
        ServerPacket::FriendStatus(status) => {
            crate::net::push_social_event(SessionEvent::FriendStatus(*status));
        }
        ServerPacket::WhoResults(results) => {
            crate::net::push_social_event(SessionEvent::WhoResults(results.clone()));
        }
        // The death UI's inputs: the offer the DEATH/RESURRECT dialog answers,
        // the spirit healer's confirm, the reclaim delay and our own combat latch.
        ServerPacket::ResurrectRequest(r) => {
            sh.resurrect_from.store(r.caster, Ordering::SeqCst);
            sh.resurrect_sickness
                .store(u32::from(r.sickness), Ordering::SeqCst);
            sh.resurrect_has_timer
                .store(u32::from(r.has_timer), Ordering::SeqCst);
        }
        ServerPacket::SpiritHealerConfirm { npc } => {
            sh.spirit_healer.store(*npc, Ordering::SeqCst);
            // `fetch_add` wraps, so a generation never panics the session thread.
            sh.spirit_confirm.fetch_add(1, Ordering::SeqCst);
        }
        ServerPacket::CorpseReclaimDelay { delay_ms } => {
            sh.corpse_delay_ms.store(*delay_ms, Ordering::SeqCst);
        }
        // The one corpse ask, answered by the same opcode: a found answer is the map marker, a
        // not-found one (the bones push, `Map.cpp:3615-3619`) drops it.
        ServerPacket::CorpseQuery(loc) => {
            let answer = loc.found.then(|| UiCorpse {
                display_map: loc.display_map,
                position: loc.position,
                corpse_map: loc.corpse_map,
            });
            *sh.corpse.lock().unwrap_or_else(|e| e.into_inner()) = answer;
            sh.event(format!("corpse|{}", u8::from(loc.found)));
        }
        // `SMSG_LOGIN_SETTIMESPEED`: the realm clock the lighting's day/night curve reads.
        // Vanilla sends it as the world loads, so the first frames keep the noon row.
        ServerPacket::TimeSpeed {
            hours,
            minutes,
            timescale,
            ..
        } => {
            *sh.game_time.lock().unwrap_or_else(|e| e.into_inner()) = Some(GameClock {
                base_minute: u32::from(*hours) * 60 + u32::from(*minutes),
                timescale: *timescale,
                received: Instant::now(),
            });
            sh.event(format!(
                "time|{}|{}",
                u32::from(*hours) * 60 + u32::from(*minutes),
                timescale
            ));
        }
        ServerPacket::AttackStart { attacker, .. } => {
            sh.engaged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*attacker);
            if *attacker == sh.self_guid.load(Ordering::SeqCst) {
                sh.self_attacking.store(1, Ordering::SeqCst);
                store_self_swing_anim(sh, self_main_swing(sh));
            }
        }
        ServerPacket::AttackStop { attacker, .. } => {
            sh.engaged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(attacker);
            if *attacker == sh.self_guid.load(Ordering::SeqCst) {
                // `0x624e40`: the echo is the only thing that clears the attack lock
                // (`+0xc48`) and the stop flag (`+0xc54`).
                sh.self_attacking.store(0, Ordering::SeqCst);
                sh.attack_target.store(0, Ordering::SeqCst);
                sh.stop_in_flight.store(0, Ordering::SeqCst);
            }
        }
        ServerPacket::MessageChat(msg) => {
            // chat|<type>|<sender>|<text>: a trace of every message the wire carried, for the
            // host log. Type ids are the client's ChatType ids (0x00 say, 0x0A system, ...).
            let who = msg
                .sender_name
                .clone()
                .unwrap_or_else(|| msg.sender_guid.to_string());
            sh.event(format!("chat|{}|{}|{}", msg.chat_type, who, msg.text));
            // The chat frame is printed only by the stock UI's event: the FFI has no app chat
            // router, so the VM's own `ChatFrame_OnEvent` prints it and owns the new-message
            // indicator. The host must not draw this trace line a second time.
            crate::chat_vm::enqueue(msg);
        }
        ServerPacket::TextEmote {
            guid,
            text_emote,
            target_name,
        } => crate::chat_vm::enqueue_text(*guid, *text_emote, target_name.clone()),
        ServerPacket::Emote { guid, emote_id } => {
            if let Some(anim) = crate::net::ui_emotes().and_then(|emotes| emotes.anim(*emote_id)) {
                crate::net::push_event(format!("react|{guid}|{anim}|1"));
            }
        }
        // `SMSG_NOTIFICATION` (`0x1cb`, handler `0x401800`): the red error-frame line — `0x4945b0`'s
        // kind 1 with the server's own text, never a chat line. vmangos sends `.gm on` as both a
        // system line and a notification (`Objects/Player.cpp:2676-2677`).
        ServerPacket::Notification { text } => {
            push_chat_event("UI_ERROR_MESSAGE", vec![ScriptValue::Str(text.clone())]);
        }
        // `SMSG_AREA_TRIGGER_MESSAGE` (`0x2b8`, arm `0x48f8ff` of `0x48f690`): the yellow line,
        // `0x4945b0`'s kind 0 — why a trigger refused us.
        ServerPacket::AreaTriggerMessage { text } => {
            push_chat_event("UI_INFO_MESSAGE", vec![ScriptValue::Str(text.clone())]);
        }
        // `SMSG_TUTORIAL_FLAGS` (`0xFD`, handler `0x4b5700`): the account's two tutorial banks,
        // which the stock `TutorialFrame` reads through `TutorialsEnabled`.
        ServerPacket::TutorialFlags(flags) => {
            crate::tutorial::flags_arrived(flags.bytes.clone());
        }
        // The world stream is very chatty; object updates are the bulk, so they
        // are folded into the tracked table rather than echoed as events.
        ServerPacket::UpdateObject { objects } => {
            for obj in objects {
                apply_object(obj, sh);
            }
            refresh_player(sh);
        }
        // Creature/self splines: MaNGOS moves everything except free players
        // with `SMSG_MONSTER_MOVE`, so without this every npc stands still.
        ServerPacket::MonsterMove {
            guid,
            start,
            path,
            facing,
            stop,
            spline_id,
            duration_ms,
            flying,
            run_mode,
            ..
        } => {
            let start = [start.x, start.y, start.z];
            let path: Vec<[f32; 3]> = path.iter().map(|p| [p.x, p.y, p.z]).collect();
            if *guid == sh.self_guid.load(Ordering::SeqCst) {
                apply_self_monster_move(
                    &path,
                    *stop,
                    *spline_id,
                    *duration_ms,
                    *flying,
                    *run_mode,
                    sh,
                );
            } else {
                apply_monster_move(
                    *guid,
                    start,
                    &path,
                    facing,
                    *stop,
                    *spline_id,
                    *duration_ms,
                    *flying,
                    *run_mode,
                    sh,
                );
            }
        }
        // A relayed player `MSG_MOVE_*`: an authoritative snap. Ours is never echoed back while we
        // hold the mover, so one that names our guid came from the server (a relocation, an
        // interrupted ride) and the local predictor has to adopt it — benilla-app's
        // `apply_self_move`, which runs after the teleports so a same-frame teleport wins.
        ServerPacket::PlayerMove {
            guid,
            flags,
            position,
            orientation,
            fall_time,
            jump,
            ..
        } => {
            let pos = [position.x, position.y, position.z];
            let is_self = *guid == sh.self_guid.load(Ordering::SeqCst);
            if is_self {
                *sh.self_teleport.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((pos, *orientation));
                *sh.last_pose.lock().unwrap_or_else(|e| e.into_inner()) = Some((pos, *orientation));
            }
            let mut units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = units.get_mut(guid) {
                rec.pos = pos;
                rec.facing = *orientation;
                rec.spline = None;
                // A relayed player carries no `SMSG_MONSTER_MOVE`: its flags word is the gait
                // the reference's picker (`0x5fd100`) plays, and its jump tail the take-off
                // state the receiver extrapolates the arc with. Our own body is predicted
                // locally (`player.rs`), so neither is recorded for it.
                if !is_self {
                    let was_falling = rec.move_flags & MOVE_FLAG_FALLING != 0;
                    let now_falling = *flags & MOVE_FLAG_FALLING != 0;
                    rec.move_flags = *flags;
                    if now_falling && *flags & MOVE_FLAG_ON_TRANSPORT == 0 {
                        if !was_falling {
                            rec.jump_arc = start_jump_arc(jump.as_ref(), *fall_time, pos);
                        } else if let Some(arc) = rec.jump_arc.as_mut() {
                            // The pose stays authoritative: if the arc has drifted from it,
                            // move the launch height (not the phase) back under the wire.
                            let t = arc.t0.elapsed().as_secs_f32().min(4.0);
                            let predicted = arc.z0 + arc.vz * t - 0.5 * GRAVITY * t * t;
                            if (predicted - pos[2]).abs() > 1.5 {
                                arc.z0 += pos[2] - predicted;
                            }
                        }
                    } else {
                        rec.jump_arc = None;
                    }
                }
            }
        }
        // The normal carrier past vmangos's 300-packet/10s threshold: a deflated
        // batch of the same movement packets, folded in by recursion.
        ServerPacket::CompressedMoves { packets } => {
            for p in packets {
                handle_packet(p, sh);
            }
        }
        ServerPacket::DestroyObject { guid } => {
            sh.units
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(guid);
            refresh_player(sh);
        }
        ServerPacket::ItemQueryResponse { entry, info } => {
            if let Some(info) = info {
                sh.item_displays
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(*entry, info.display_info_id);
                sh.item_templates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        *entry,
                        ItemTemplate {
                            name: info.name.clone(),
                            display_id: info.display_info_id,
                            quality: info.quality,
                            inventory_type: info.inventory_type,
                            item_level: info.item_level,
                            required_level: info.required_level,
                            sell_price: info.sell_price,
                            buy_price: info.buy_price,
                            stackable: info.stackable,
                            class: info.class,
                            subclass: info.subclass,
                            bag_family: info.bag_family,
                            max_durability: info.max_durability,
                            start_quest: info.start_quest,
                            material: info.material,
                            sheath: info.sheath,
                            info: info.clone(),
                        },
                    );
            } else {
                sh.item_unknown
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(*entry);
            }
        }
        ServerPacket::GameObjectQueryResponse { entry, info } => {
            crate::net::go_interact::insert_template(
                sh,
                *entry,
                info.as_ref().map_or(0, |i| i.type_id),
                info.as_ref().map_or(&[0; 24], |i| &i.data),
                info.as_ref().map_or(String::new(), |i| i.name.clone()),
            );
        }
        // `PageText.wdb` answers, one page per packet; the reader re-reads the cache each tick.
        ServerPacket::PageTextQueryResponse {
            page_id,
            text,
            next_page_id,
        } => {
            sh.page_text
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*page_id, (text.clone(), *next_page_id));
        }
        // The mailbox (`benilla-app/src/ui_mail/net.rs`'s handlers, ported): the inbox, a verb's
        // verdict, a letter body, and the two packets behind `HasNewMail()`.
        ServerPacket::MailList { mails } => crate::mail::on_list(mails.clone()),
        ServerPacket::SendMailResult {
            mail_id,
            action,
            error,
            equip_error,
            ..
        } => crate::mail::on_result(*mail_id, *action, *error, *equip_error),
        ServerPacket::ItemTextQueryResponse { text_id, text } => {
            crate::mail::on_text(*text_id, text.clone());
        }
        ServerPacket::ReceivedMail { seconds } => crate::mail::on_received(*seconds),
        ServerPacket::NextMailTime { seconds } => crate::mail::on_next_time(*seconds),
        // Creature templates: the target frame's name, rank (elite/boss) and
        // creature type come from here; 1.12 answers with `info = None` for an
        // unknown entry, cached as an empty row so it is not re-asked.
        ServerPacket::CreatureQueryResponse { entry, info } => {
            let row = match info {
                Some(i) => CreatureTemplateLite {
                    name: i.name.clone(),
                    subname: i.subname.clone(),
                    creature_type: i.creature_type,
                    rank: i.rank,
                    civilian: i.civilian,
                    racial_leader: i.racial_leader,
                    type_flags: i.type_flags,
                },
                None => CreatureTemplateLite {
                    name: String::new(),
                    subname: String::new(),
                    creature_type: 0,
                    rank: 0,
                    civilian: false,
                    racial_leader: false,
                    type_flags: 0,
                },
            };
            sh.creatures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*entry, row);
        }
        // The "You receive …" line; `bag`/`slot` locate the new row so the host
        // can refresh an inventory panel. Our own push also arms the stock bag
        // buttons' item animation: `OnItemPush`'s guid gate (`0x491b56`/`0x491b61`)
        // keeps another player's push out of the interface (the line is unguarded
        // and prints either way).
        ServerPacket::ItemPushResult(p) => {
            let me = sh.self_guid.load(Ordering::SeqCst);
            if me != 0 && p.player_guid == me {
                let entry = p.item_entry;
                // `0x491a60`'s tutorial sites, resolved on the next feed with the template.
                crate::tutorial::item_received(entry, p.bag_slot, p.item_slot);
                let fresh = sh
                    .item_asked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(entry);
                if fresh {
                    sh.item_queue
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(entry);
                }
                let mut q = sh.item_pushes.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= 64 {
                    q.pop_front();
                }
                q.push_back(PendingItemPush {
                    entry,
                    container: push_container(p.bag_slot, p.item_slot),
                    tries: 0,
                });
            }
            sh.event(format!(
                "item|push|{}|{}|{}|{}|{}|{}",
                p.item_entry,
                p.count,
                p.bag_slot,
                p.item_slot,
                u8::from(p.from_npc),
                u8::from(p.created)
            ));
        }
        // A refused equip/use/swap: the trace line for the host log, and the reason to the UI
        // tick, which shows the client's own localized `DisplayError` line. Reason 0 is
        // `EQUIP_ERR_OK`, the one coded suppression (`benilla_protocol::events`).
        ServerPacket::InventoryChangeFailure {
            reason,
            required_level,
            item_guid,
            ..
        } => {
            sh.event(format!(
                "inv|fail|{}|{}|{}",
                reason,
                required_level.unwrap_or(0),
                item_guid
            ));
            if *reason != 0 {
                push_inv_fail(*reason);
            }
        }
        // ---- combat feedback: the numbers the client floats over units ----
        ServerPacket::AttackerState(s) => {
            // A landed swing is `0x5ea800`'s first act: `0x5ecdb0(0)`, the latch
            // cleared, for our own guid only (`0x6259b6`).
            if s.attacker == sh.self_guid.load(Ordering::SeqCst) {
                clear_swing_refusal();
            }
            // Every swing plays the attacker's own clip off this record (`0x6246a0`
            // reads the weapon through `GetWeapon`), and `HitInfo & 0x10000` is the
            // one suppression — a whiff swings as a hit does. The host only plays it;
            // the numbers below are the victim's side.
            if s.attacker != 0 && s.hit_info & 0x10000 == 0 {
                sh.event(format!("animate|swing|{}|{}", s.attacker, s.hit_info));
                // The swing's sound rides the same record (`0x6246a0`): the game thread
                // resolves the weapon's weight and rings the kit beside the animation.
                push_visual_event(VisualEvent::Swing {
                    attacker: s.attacker,
                    victim: s.victim,
                    hit_info: s.hit_info,
                });
            }
            // `displayed` is the client gate: a dodged or
            // parried on-next-swing ability gets neither log line nor number.
            if s.displayed() {
                sh.event(format!(
                    "dmg|melee|{}|{}|{}|{}|{}|{}|{}",
                    s.victim, s.attacker, s.damage, s.victim_state, s.hit_info, s.absorb, s.resist
                ));
                // The victim's reaction clip (`0x60ea70`, defense through `$CPP` `0x624a01`),
                // and the melee spurt's side/size for the host's particle child (`0x624530`).
                if let Some((anim, full_body)) = victim_reaction(sh, s) {
                    sh.event(format!(
                        "react|{}|{}|{}",
                        s.victim,
                        anim,
                        u8::from(full_body)
                    ));
                }
                if let Some((display, attach, large)) = melee_blood(sh, s) {
                    sh.event(format!(
                        "fx|blood|{}|{}|{}|{}",
                        s.victim,
                        display,
                        attach,
                        u8::from(large)
                    ));
                }
            }
        }
        ServerPacket::SpellDamageLog(s) => {
            sh.event(format!(
                "dmg|spell|{}|{}|{}|{}|{}|{}|{}|{}",
                s.target,
                s.attacker,
                s.damage,
                s.school,
                u8::from(s.hit_info & 0x2 != 0), // crit bit, SpellDefines.h:179
                s.absorb,
                s.resist,
                u8::from(s.periodic)
            ));
        }
        ServerPacket::SpellHealLog(s) => {
            sh.event(format!(
                "heal|{}|{}|{}|{}",
                s.target,
                s.healer,
                s.amount,
                u8::from(s.critical)
            ));
        }
        ServerPacket::SpellEnergizeLog(s) => {
            sh.event(format!("power|{}|{}|{}", s.target, s.power, s.amount));
        }
        ServerPacket::AttackSwingError(e) => {
            let code = match e {
                AttackSwingError::NotInRange => 1,
                AttackSwingError::BadFacing => 2,
                AttackSwingError::DeadOrUnattackable => 3,
            };
            // `0x625a8a`/`0x625aa1`: the two refusals that latch a line; the third
            // arm only stops the attack (`0x625ab8`), no message.
            if code == 3 {
                stop_attack();
            } else {
                latch_swing_refusal(code);
            }
            sh.event(format!("attack|error|{code}"));
        }
        // `0x5e7dd0`, `SMSG_CANCEL_COMBAT`: the stop arm of the same family, byte
        // for byte — the server forced our auto-attack off, silently.
        ServerPacket::CancelCombat => stop_attack(),
        ServerPacket::XpGain(x) => {
            sh.event(format!("xp|{}|{}|{}", x.total, x.base, u8::from(x.kill)));
        }
        ServerPacket::LevelUp(info) => {
            // `0x5e38c0`'s level-gated tutorial arm, queued for the next feed.
            crate::tutorial::level_up(info.level);
            // The gains wait here for the `UNIT_FIELD_LEVEL` edge to spend them: the packet and
            // the descriptor update are separate sends, and the ding belongs to the edge (`0x6045b0`).
            sh.level_up_gains
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((*info, u32::from(info.level >= 10)));
            sh.event(format!(
                "levelup|{}|{}|{}",
                info.level, info.health, info.powers[0]
            ));
        }
        // The quest log detail template; the log itself only carries ids, so
        // this is the only source of titles/objectives.
        ServerPacket::QuestQueryResponse(t) => {
            sh.quests.lock().unwrap_or_else(|e| e.into_inner()).insert(
                t.quest_id,
                QuestTemplateLite {
                    level: t.level,
                    zone: t.zone_or_sort,
                    quest_type: t.quest_type,
                    money: t.money,
                    flags: t.flags,
                    title: t.title.clone(),
                    objectives: t.objectives_text.clone(),
                    details: t.details.clone(),
                    end_text: t.end_text.clone(),
                    src_item_id: t.src_item_id,
                    reward_spell: t.reward_spell,
                    objective_rows: t
                        .objectives
                        .iter()
                        .map(|o| QuestObjectiveLite {
                            creature_or_go: o.creature_or_go,
                            required_count: o.required_count,
                            item_id: o.item_id,
                            item_count: o.item_count,
                            text: o.text.clone(),
                        })
                        .collect(),
                    rewards: t.rewards,
                    choices: t.choices,
                },
            );
            // Pipes would break the host's field split; quest titles have none
            // in practice, but flatten defensively.
            sh.event(format!(
                "quest|info|{}|{}|{}",
                t.quest_id,
                t.level,
                t.title.replace('|', "/")
            ));
        }
        // The spell book: learned ids in server order; rank-ups supersede the
        // old id in place.
        ServerPacket::InitialSpells {
            spell_ids,
            cooldowns,
        } => {
            let mut book = sh.spells.lock().unwrap_or_else(|e| e.into_inner());
            book.clear();
            for id in spell_ids {
                let id = *id as u32;
                if !book.contains(&id) {
                    book.push(id);
                }
            }
            // The cooldowns still running at world entry are the whole truth (`0x6e9670`).
            crate::cooldowns::note(crate::cooldowns::Fact::Initial(cooldowns.clone()));
        }
        ServerPacket::LearnedSpell { spell_id } => {
            let mut book = sh.spells.lock().unwrap_or_else(|e| e.into_inner());
            let id = *spell_id as u32;
            if !book.contains(&id) {
                book.push(id);
            }
        }
        ServerPacket::RemovedSpell { spell_id } => {
            let id = *spell_id as u32;
            sh.spells
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|s| *s != id);
        }
        ServerPacket::SupercededSpell {
            old_spell_id,
            new_spell_id,
        } => {
            let old = *old_spell_id as u32;
            let new = *new_spell_id as u32;
            let mut book = sh.spells.lock().unwrap_or_else(|e| e.into_inner());
            book.retain(|s| *s != old);
            if !book.contains(&new) {
                book.push(new);
            }
        }
        ServerPacket::ActionButtons { buttons } => {
            let mut slots: Vec<(u8, u8, u32)> =
                buttons.iter().map(|b| (b.slot, b.kind, b.action)).collect();
            slots.sort_by_key(|s| s.0);
            *sh.actions.lock().unwrap_or_else(|e| e.into_inner()) = slots;
        }
        // The loot window: RESPONSE opens it (gold + rows), RELEASE/ERROR close
        // it, REMOVED drops a taken row. Names for the rows come from the same
        // item-template cache as the bag panel, so the entries are queued here.
        ServerPacket::LootResponse {
            guid, gold, items, ..
        } => {
            let mut window = BnNetLoot {
                guid: *guid,
                gold: *gold,
                ..Default::default()
            };
            {
                let mut asked = sh.item_asked.lock().unwrap_or_else(|e| e.into_inner());
                let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
                for it in items.iter().take(window.items.len()) {
                    window.items[window.count as usize] = BnNetLootItem {
                        slot: it.slot,
                        slot_type: it.slot_type,
                        item_id: it.item_id,
                        count: it.count,
                        display_info_id: it.display_info_id,
                    };
                    window.count += 1;
                    if it.item_id != 0 && asked.insert(it.item_id) {
                        queue.push(it.item_id);
                    }
                }
            }
            let count = window.count;
            *sh.loot.lock().unwrap_or_else(|e| e.into_inner()) = window;
            sh.event(format!("loot|open|{}|{}|{}", guid, gold, count));
        }
        ServerPacket::LootError { guid, error } => {
            *sh.loot.lock().unwrap_or_else(|e| e.into_inner()) = BnNetLoot::default();
            sh.event(format!("loot|error|{}|{}", guid, error));
        }
        ServerPacket::LootReleaseResponse { .. } => {
            *sh.loot.lock().unwrap_or_else(|e| e.into_inner()) = BnNetLoot::default();
            sh.event("loot|close".to_string());
        }
        ServerPacket::LootRemoved { slot } => {
            let mut window = sh.loot.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = BnNetLoot {
                guid: window.guid,
                gold: window.gold,
                ..Default::default()
            };
            for i in 0..window.count as usize {
                if window.items[i].slot != *slot {
                    out.items[out.count as usize] = window.items[i];
                    out.count += 1;
                }
            }
            *window = out;
        }
        ServerPacket::LootMoneyNotify { amount } => {
            sh.event(format!("loot|money|{}", amount));
        }
        ServerPacket::LootClearMoney => {
            sh.loot.lock().unwrap_or_else(|e| e.into_inner()).gold = 0;
        }
        // `SMSG_SHOW_BANK` ends the old quest interaction before the Lua frame takes over.
        ServerPacket::ShowBank { banker } => {
            ui_giver_closed();
            crate::gossip_vm::complete();
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = BnNetGiver::default();
            *sh.banker.lock().unwrap_or_else(|e| e.into_inner()) = Some(*banker);
            note_interaction_npc(*banker, sh);
            sh.event(format!("bank|open|{banker}"));
        }
        ServerPacket::BuyBankSlotResult { result } => {
            sh.bank_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(*result);
        }
        // The trade window's state machine and its two offers, folded on the network thread; the
        // UI feed pushes the session into the VM and fires `TRADE_SHOW`/`TRADE_CLOSED` and the
        // per-slot events.
        ServerPacket::TradeStatus { status } => on_trade_status(*status, sh),
        ServerPacket::TradeStatusExtended { state } => on_trade_extended(state, sh),
        // The duel family: the challenge popup, the 1-second countdown, the bounds events and the
        // outcome line (`benilla-app/src/ui_duel.rs`).
        ServerPacket::DuelRequested {
            arbiter,
            challenger,
        } => on_duel_requested(*arbiter, *challenger, sh),
        ServerPacket::DuelOutOfBounds => {
            sh.duel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .out_of_bounds = true;
        }
        ServerPacket::DuelInBounds => {
            sh.duel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .out_of_bounds = false;
        }
        ServerPacket::DuelComplete { started } => on_duel_complete(*started, sh),
        ServerPacket::DuelWinner {
            fled,
            winner,
            loser,
        } => {
            sh.duel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lines
                .push_back(DuelLine::Winner {
                    fled: *fled,
                    winner: winner.clone(),
                    loser: loser.clone(),
                });
        }
        ServerPacket::DuelCountdown { seconds } => on_duel_countdown(*seconds, sh),
        // The breath, fatigue and feign-death bars: each edge is forwarded to the VM, which the
        // stock `MirrorTimer.lua` integrates between packets.
        ServerPacket::MirrorTimerStart(start) => {
            sh.mirror
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(MirrorEdge::Start(*start));
        }
        ServerPacket::MirrorTimerPause { kind, paused } => {
            sh.mirror
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(MirrorEdge::Pause {
                    kind: *kind,
                    paused: *paused,
                });
        }
        ServerPacket::MirrorTimerStop { kind } => {
            sh.mirror
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(MirrorEdge::Stop { kind: *kind });
        }
        // The group loot rolls: the feed keeps the open frames and fires `START_LOOT_ROLL` and
        // `CANCEL_LOOT_ROLL` in the stock four-frame order.
        ServerPacket::LootStartRoll(p) => {
            sh.loot_rolls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(LootRollPacket::Start(*p));
        }
        ServerPacket::LootRoll(p) => {
            sh.loot_rolls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(LootRollPacket::Roll(*p));
        }
        ServerPacket::LootRollWon(p) => {
            sh.loot_rolls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(LootRollPacket::Won(*p));
        }
        ServerPacket::LootAllPassed(p) => {
            sh.loot_rolls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(LootRollPacket::AllPassed(*p));
        }
        // Questgiver window. The gossip menu is the VM's own (`gossip_vm`): it latches open on this
        // packet, queries the greeting it lacks, and shows the stock `GossipFrame` once the text
        // lands — the reference's `0x4e26e0`. The `BnNetGiver` snapshot keeps feeding the host's
        // quest panels and its `bn.Ui giver` probe.
        ServerPacket::GossipMessage {
            npc,
            text_id,
            options,
            quests,
        } => {
            lat("gossip recv");
            let mut giver = BnNetGiver {
                npc: *npc,
                // The gossip latch records only which NPC has a window and what its rows are: a
                // `mode` of 1 is the greeting panel, and that one belongs to
                // `SMSG_QUESTGIVER_QUEST_LIST` alone (the reference's `QuestView::Greeting`, which
                // `ui_gossip` never writes from a gossip packet). Latching it here left an empty
                // `body` in the cell, so the stock `QuestFrame` greeting opened on it the moment
                // the conversation ended and `gossip_vm` stopped owning the npc.
                mode: 0,
                ..Default::default()
            };
            for (i, q) in quests.iter().take(giver.quests.len()).enumerate() {
                giver.quests[i] = BnNetGiverQuest {
                    quest_id: q.quest_id,
                    icon: q.icon,
                    level: q.level,
                    title: [0; 96],
                };
                put_str(&mut giver.quests[i].title, &q.title);
            }
            giver.quest_count = quests.len().min(giver.quests.len()) as u32;
            let count = giver.quest_count;
            note_interaction_npc(*npc, sh);
            // The greeting is the giver's own panel opening over anything the cell held
            // (`0x500bd0`'s latch-first `0x500d74`): a quest window the player declined goes with it.
            ui_giver_closed();
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = giver;
            let gender = ui_unit(*npc)
                .and_then(|u| u.fields.unit_gender())
                .unwrap_or(0);
            if crate::gossip_vm::open(*npc, *text_id, options.clone(), quests.clone(), gender) {
                let _ = send_cmd(Cmd::NpcTextQuery {
                    text_id: *text_id,
                    npc: *npc,
                });
            }
            sh.event(format!("giver|open|{}|{}", npc, count));
        }
        ServerPacket::NpcText { text_id, blocks } => {
            lat("npctext recv");
            let open = crate::gossip_vm::npc();
            let gender = if open == 0 {
                0
            } else {
                ui_unit(open)
                    .and_then(|u| u.fields.unit_gender())
                    .unwrap_or(0)
            };
            crate::gossip_vm::text_arrived(*text_id, blocks.clone(), gender);
        }
        ServerPacket::GossipComplete => {
            ui_giver_closed();
            crate::gossip_vm::complete();
            sh.event("giver|close".to_string());
        }
        ServerPacket::BattlefieldList(list) => {
            crate::battlefield_vm::apply_list(list.clone());
            sh.event(format!(
                "battlefield|list|master={:#x}|map={}|instances={}",
                list.battlemaster,
                list.map_id,
                list.instances.len()
            ));
        }
        ServerPacket::BattlefieldStatus(status) => {
            crate::battlefield_vm::apply_status(status.clone());
            sh.event(format!(
                "battlefield|status|slot={}|map={}|status={}",
                status.slot, status.map_id, status.status
            ));
        }
        ServerPacket::GroupJoinedBattleground { result } => {
            crate::battlefield_vm::apply_verdict(*result);
            sh.event(format!("battlefield|verdict|{result}"));
        }
        ServerPacket::BattlegroundPlayer { guid, joined } => {
            crate::battlefield_vm::apply_player(*guid, *joined);
            sh.event(format!("battlefield|player|{guid:#x}|joined={joined}"));
        }
        ServerPacket::QuestGiverQuestList(list) => {
            let mut giver = BnNetGiver {
                npc: list.npc,
                mode: 1,
                ..Default::default()
            };
            put_str(&mut giver.body, &list.greeting);
            for (i, q) in list.quests.iter().take(giver.quests.len()).enumerate() {
                giver.quests[i] = BnNetGiverQuest {
                    quest_id: q.quest_id,
                    icon: q.icon,
                    level: q.level,
                    title: [0; 96],
                };
                put_str(&mut giver.quests[i].title, &q.title);
            }
            giver.quest_count = list.quests.len().min(giver.quests.len()) as u32;
            let count = giver.quest_count;
            note_interaction_npc(list.npc, sh);
            ui_giver_closed();
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = giver;
            sh.event(format!("giver|open|{}|{}", list.npc, count));
        }
        ServerPacket::QuestGiverDetails(d) => {
            let mut giver = BnNetGiver {
                npc: d.npc,
                mode: 2,
                quest_id: d.quest_id,
                auto_finish: d.auto_finish,
                money: d.money,
                ..Default::default()
            };
            put_str(&mut giver.title, &d.title);
            put_str(&mut giver.body, &d.details);
            put_str(&mut giver.objectives, &d.objectives);
            giver.choice_count = d.choices.len().min(giver.choices.len()) as u32;
            for (i, c) in d.choices.iter().take(giver.choices.len()).enumerate() {
                giver.choices[i] = BnNetGiverReward {
                    item_id: c.item_id,
                    count: c.count,
                    display_id: c.display_id,
                };
            }
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = giver;
            // The details publisher `0x500ef0` writes `autoFinish` into the cancel latch (`0x50101a`).
            note_quest_close_on_cancel(d.auto_finish);
            note_interaction_npc(d.npc, sh);
            sh.event(format!("giver|details|{}", d.quest_id));
        }
        ServerPacket::QuestGiverOfferReward(r) => {
            let mut giver = BnNetGiver {
                npc: r.npc,
                mode: 4,
                quest_id: r.quest_id,
                auto_finish: r.auto_finish,
                money: r.money,
                can_complete: 1,
                ..Default::default()
            };
            put_str(&mut giver.title, &r.title);
            put_str(&mut giver.body, &r.offer_text);
            giver.choice_count = r.choices.len().min(giver.choices.len()) as u32;
            for (i, c) in r.choices.iter().take(giver.choices.len()).enumerate() {
                giver.choices[i] = BnNetGiverReward {
                    item_id: c.item_id,
                    count: c.count,
                    display_id: c.display_id,
                };
            }
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = giver;
            note_quest_close_on_cancel(r.auto_finish);
            note_interaction_npc(r.npc, sh);
            sh.event(format!("giver|reward|{}", r.quest_id));
        }
        ServerPacket::QuestGiverRequestItems(r) => {
            let mut giver = BnNetGiver {
                npc: r.npc,
                mode: 3,
                quest_id: r.quest_id,
                money: r.required_money as i32,
                can_complete: u32::from(r.is_complete),
                ..Default::default()
            };
            put_str(&mut giver.title, &r.title);
            put_str(&mut giver.body, &r.request_text);
            *sh.giver.lock().unwrap_or_else(|e| e.into_inner()) = giver;
            // The request publisher `0x501070` writes its own flag into the same latch (`0x50111a`).
            note_quest_close_on_cancel(r.close_on_cancel);
            sh.event(format!("giver|progress|{}", r.quest_id));
        }
        ServerPacket::QuestGiverComplete(c) => {
            // The completion handler `0x5dc400` ends with the panel teardown (`0x501130`).
            ui_giver_closed();
            // A turn-in can move every giver's marker (`QuestGiver::bump_reask`).
            sh.quest_epoch.fetch_add(1, Ordering::SeqCst);
            sh.event(format!(
                "giver|complete|{}|{}|{}",
                c.quest_id, c.xp, c.money
            ));
        }
        // The overhead marker answers. `npc` is the queried guid; the sweep's re-ask rules
        // decide when it is asked again, so this only stores the latest answer.
        ServerPacket::QuestGiverStatus { npc, status } => {
            sh.quest_status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*npc, *status);
        }
        // The flight master's green `!` (`ui_taxi`'s `FlightMasterStatus`): absent means known.
        ServerPacket::TaxiNodeStatus { guid, known } => {
            sh.taxi_known
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*guid, *known);
        }
        // Both refusal handlers (`0x5dbca0`, `0x5dc840`) show their line and then close the window
        // with `0x501130(0, 0)`.
        ServerPacket::QuestGiverInvalid { .. } => {
            ui_giver_closed();
            sh.event("giver|invalid".to_string());
        }
        ServerPacket::QuestGiverFailed { .. } => {
            ui_giver_closed();
            sh.event("giver|failed".to_string());
        }
        // ---- vendor / shop ----
        ServerPacket::VendorList { vendor, items } => {
            let mut win = BnNetVendor {
                guid: *vendor,
                ..Default::default()
            };
            let n = items.len().min(win.rows.len());
            for i in 0..n {
                let it = &items[i];
                win.rows[i] = BnNetVendorRow {
                    slot: it.slot,
                    entry: it.entry,
                    display_id: it.display_id,
                    count: it.current_count,
                    price: it.price,
                    max_durability: it.max_durability,
                    buy_count: it.buy_count,
                };
                if it.entry != 0 {
                    let mut asked = sh.item_asked.lock().unwrap_or_else(|e| e.into_inner());
                    let mut queue = sh.item_queue.lock().unwrap_or_else(|e| e.into_inner());
                    if asked.insert(it.entry) {
                        queue.push(it.entry);
                    }
                }
            }
            win.count = n as u32;
            note_interaction_npc(*vendor, sh);
            *sh.vendor.lock().unwrap_or_else(|e| e.into_inner()) = win;
            sh.event(format!("vendor|open|{vendor}|{n}"));
        }
        ServerPacket::BuyItem {
            vendor,
            slot,
            new_count,
            purchase_count,
        } => {
            // The purchase is applied through the next SMSG_UPDATE_OBJECT; the
            // stock row refreshes in place so the host can redraw the price.
            let mut win = sh.vendor.lock().unwrap_or_else(|e| e.into_inner());
            let i = (*slot as usize).saturating_sub(1);
            if i < win.rows.len() {
                win.rows[i].count = *new_count;
            }
            sh.event(format!(
                "vendor|bought|{vendor}|slot={slot}|new_stock={new_count}|count={purchase_count}"
            ));
        }
        ServerPacket::SellItemResult {
            vendor,
            item_guid,
            reason,
        } => {
            // Successful sells are silent (the server only shows them in the
            // player's own UPDATE_OBJECT), so a SELL packet means a refusal.
            sh.event(format!("vendor|sellfail|{vendor}|{item_guid}|{reason}"));
        }
        ServerPacket::BuyFailed {
            vendor,
            item_entry,
            reason,
        } => {
            sh.event(format!("vendor|buyfail|{vendor}|{item_entry}|{reason}"));
        }
        // ---- trainer ----
        ServerPacket::TrainerList {
            trainer,
            trainer_type,
            services,
            title,
        } => {
            note_interaction_npc(*trainer, sh);
            sh.event(format!(
                "trainer|open|{trainer:#x}|{}|{trainer_type}",
                services.len()
            ));
            let mut win = sh.trainer.lock().unwrap_or_else(|e| e.into_inner());
            win.guid = *trainer;
            win.trainer_type = *trainer_type;
            win.greeting = title.clone();
            win.services = services.clone();
            win.fresh_list = true;
        }
        ServerPacket::TrainerBuySucceeded { trainer, spell_id } => {
            // The reference registers no handler (`0x5ab650`/`0x537a60`): the bought row repaints
            // off `SMSG_LEARNED_SPELL`'s re-evaluation, so the answer is only an event line.
            sh.event(format!("trainer|bought|{trainer:#x}|{spell_id}"));
        }
        ServerPacket::TrainerBuyFailed {
            trainer,
            spell_id,
            error,
        } => {
            // The stock window shows no failure text; the code is the event line.
            sh.event(format!("trainer|buyfail|{trainer:#x}|{spell_id}|{error}"));
        }
        // The server's verdict on our own cast: failures are reported to the
        // host as `castfail|spell|reason|arg` (reason = SpellCastResult), while
        // a success needs no event (the SpellStart/SpellGo pair follows).
        ServerPacket::CastResult { spell_id, outcome } => match outcome {
            CastOutcome::Ok => {}
            CastOutcome::Failed { reason, arg } => {
                // A failed cast drops its hold and plays no cast kit (`0x61…`
                // Fail edge): the cast row IS the hold, so it must not outlive
                // the verdict or the caster is pinned in the cast pose.
                let self_guid = sh.self_guid.load(Ordering::SeqCst);
                if self_guid != 0 {
                    push_visual_event(VisualEvent::Fail {
                        caster: self_guid,
                        spell: *spell_id,
                    });
                    sh.casts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&self_guid);
                }
                // The stock red line, resolved on the UI tick where the Lua VM lives.
                push_cast_fail(*spell_id, *reason, *arg);
                // A refused cast drops the GCD armed at its send (`0x6e1d83`, `0x6e1630`), or the
                // running GCD would be spent on a spell that never went off.
                crate::cooldowns::note(crate::cooldowns::Fact::Fail { spell: *spell_id });
                sh.event(format!(
                    "castfail|{}|{}|{}",
                    spell_id,
                    reason,
                    arg.unwrap_or(0)
                ));
            }
        },
        // Cast bars: START opens one, GO / FAILED closes it; pushback moves the
        // start later, which is exactly how the client shrinks the fill.
        ServerPacket::SpellStart(s) => {
            push_visual_event(VisualEvent::Start {
                caster: s.caster,
                spell: s.spell_id,
                cast_time_ms: s.cast_time_ms,
            });
            if s.caster != 0 && s.cast_time_ms > 0 {
                sh.casts.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    s.caster,
                    CastState {
                        spell_id: s.spell_id,
                        started: Instant::now(),
                        duration_ms: s.cast_time_ms,
                        target: s.targets.unit_target.unwrap_or(0),
                    },
                );
            }
            // The kit is armed by the wire, not by the cast bar: `0x6e7700` plays a
            // precast kit for an instant cast too, which never opens a cast bar.
            if s.caster != 0 && s.caster == sh.self_guid.load(Ordering::SeqCst) {
                *sh.self_cast_arm.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.spell_id);
            }
            // Our own release lane takes the precast kit from the player's body; every other
            // caster's wind-up is queued for the tick that can read the visual tables.
            if s.caster != 0 && s.caster != sh.self_guid.load(Ordering::SeqCst) {
                push_kit(&sh.precast_kits, "precast", s.caster, s.spell_id);
            } else if cast_trace() && s.caster != 0 {
                eprintln!(
                    "BnCastLane: wire start self spell={} ms={}",
                    s.spell_id, s.cast_time_ms
                );
            }
        }
        ServerPacket::SpellGo(g) => {
            sh.casts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&g.caster);
            // A completed own cast starts the spell's recovery timer. The
            // duration is a Spell.dbc column (recovery_ms / category recovery),
            // so `0` tells the host to resolve it from the catalogue.
            if g.caster == sh.self_guid.load(Ordering::SeqCst) {
                *sh.self_cast_release
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(g.spell_id);
                // The recovery starts at our own GO (`0x6e8498`); when the wire names the cast
                // item, its ON_USE block keys the record instead (`0x6e8566`).
                let item_entry = if benilla_protocol::guid::is_item(g.item_or_caster) {
                    inventory_rows(sh)
                        .into_iter()
                        .find(|i| i.guid == g.item_or_caster)
                        .map(|i| i.entry)
                        .unwrap_or(0)
                } else {
                    0
                };
                crate::cooldowns::note(crate::cooldowns::Fact::Go {
                    spell: g.spell_id,
                    item_entry,
                });
                sh.event(format!("cooldown|{}|0", g.spell_id));
            } else {
                push_kit(&sh.release_kits, "cast", g.caster, g.spell_id);
            }
            push_visual_event(VisualEvent::Go {
                caster: g.caster,
                spell: g.spell_id,
                hits: g.hits.clone(),
                misses: g.misses.clone(),
                dest: g.targets.dest.map(|v| [v.x, v.y, v.z]),
                ammo_display_id: g.ammo_display_id,
            });
        }
        // Server-pushed cooldowns (school lockout, pet, item procs, GM reset)
        // carry explicit durations; 0 ms falls back to the DBC recovery.
        ServerPacket::SpellCooldownList { caster, cooldowns } => {
            if *caster == 0 || *caster == sh.self_guid.load(Ordering::SeqCst) {
                for (spell_id, ms) in cooldowns {
                    // `SMSG_SPELL_COOLDOWN` (`0x6e9460`) is the server's override of the DBC pair.
                    crate::cooldowns::note(crate::cooldowns::Fact::Wire {
                        spell: *spell_id,
                        ms: *ms,
                    });
                    sh.event(format!("cooldown|{}|{}", spell_id, ms));
                }
            }
        }
        ServerPacket::CooldownEvent { spell_id, caster } => {
            if *caster == sh.self_guid.load(Ordering::SeqCst) {
                crate::cooldowns::note(crate::cooldowns::Fact::Event { spell: *spell_id });
                sh.event(format!("cooldown|{}|0", spell_id));
            }
        }
        ServerPacket::ClearCooldown { spell_id, caster } => {
            if *caster == sh.self_guid.load(Ordering::SeqCst) {
                crate::cooldowns::note(crate::cooldowns::Fact::Clear { spell: *spell_id });
                sh.event(format!("cooldownclear|{}", spell_id));
            }
        }
        ServerPacket::CooldownCheat { caster } => {
            if *caster == sh.self_guid.load(Ordering::SeqCst) {
                crate::cooldowns::note(crate::cooldowns::Fact::Cheat);
                sh.event("cooldownclear|0".to_string());
            }
        }
        ServerPacket::SpellFailedOther { caster, spell_id } => {
            push_visual_event(VisualEvent::Fail {
                caster: *caster,
                spell: *spell_id,
            });
            if cast_trace() {
                eprintln!("BnCastLane: wire failed caster={caster}");
            }
            sh.casts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(caster);
        }
        ServerPacket::SpellDelayed { caster, delay_ms } => {
            let mut casts = sh.casts.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = casts.get_mut(caster) {
                c.started += Duration::from_millis(*delay_ms as u64);
            }
        }
        // `SMSG_LOGOUT_COMPLETE` is answered in `run_world`'s recv loop, where it can end the
        // world session.
        // `0x4c5650`: the table is replaced whole, map and zone included; the trailing `(0, 0)`
        // pair vmangos counts is data, as the reference keeps it.
        ServerPacket::InitWorldStates(w) => {
            let mut states = sh.world_states.lock().unwrap_or_else(|e| e.into_inner());
            states.1.clear();
            for &(id, value) in &w.states {
                states.1.insert(id, value);
            }
            states.0 = states.0.wrapping_add(1);
            sh.event(format!("pkt|{}", packet.name()));
        }
        ServerPacket::UpdateWorldState { id, value } => {
            let mut states = sh.world_states.lock().unwrap_or_else(|e| e.into_inner());
            states.1.insert(*id, *value);
            states.0 = states.0.wrapping_add(1);
            sh.event(format!("pkt|{}", packet.name()));
        }
        ServerPacket::QuestLogFull => {
            sh.event(format!("pkt|{}", packet.name()));
        }
        // Every packet whose answer to a giver can change without our own descriptor moving:
        // the quest-log progress (`QuestGiver::bump_reask` in `ui_quest/net.rs`), a standing that
        // feeds `SatisfyQuestReputation`, and a group roster (`ui_party/net.rs`).
        ServerPacket::QuestUpdateComplete { .. }
        | ServerPacket::QuestUpdateAddKill { .. }
        | ServerPacket::QuestUpdateAddItem { .. }
        | ServerPacket::SetFactionStanding { .. } => {
            sh.quest_epoch.fetch_add(1, Ordering::SeqCst);
            sh.event(format!("pkt|{}", packet.name()));
        }
        // ---- group / party ----
        ServerPacket::GroupInvite { inviter } => {
            {
                let mut party = sh.party.lock().unwrap_or_else(|e| e.into_inner());
                party.invite = 1;
                copy_name(&mut party.inviter, inviter);
            }
            sh.event(format!("group_invite|{inviter}"));
        }
        ServerPacket::GroupDecline { name } => {
            {
                let mut party = sh.party.lock().unwrap_or_else(|e| e.into_inner());
                // Only clear the popup when the decliner is the one who asked.
                let inviter = name_of(&party.inviter);
                if inviter.eq_ignore_ascii_case(name) {
                    party.invite = 0;
                }
            }
            sh.event(format!("group_decline|{name}"));
        }
        // Kick or leave: the roster is gone (an empty list follows too, the
        // full reset here keeps the frames from lingering one packet).
        ServerPacket::GroupUninvited => {
            *sh.party.lock().unwrap_or_else(|e| e.into_inner()) = BnNetParty::default();
            sh.event("group_leave");
        }
        ServerPacket::GroupDestroyed => {
            *sh.party.lock().unwrap_or_else(|e| e.into_inner()) = BnNetParty::default();
            sh.event("group_destroyed");
        }
        ServerPacket::GroupLeaderChanged { name } => {
            {
                let mut party = sh.party.lock().unwrap_or_else(|e| e.into_inner());
                for row in party.members.iter_mut() {
                    row.leader = (name_of(&row.name) == *name) as u32;
                }
            }
            sh.event(format!("group_leader|{name}"));
        }
        // The full roster (the recipient has no row). An empty list is the
        // client's own "you left the group" signal; live stats the server
        // already sent are carried over by guid so the frame never flashes 0.
        ServerPacket::GroupList {
            group_type,
            members,
            leader,
            ..
        } => {
            let mut party = sh.party.lock().unwrap_or_else(|e| e.into_inner());
            if members.is_empty() {
                *party = BnNetParty::default();
            } else {
                let old = party.members;
                let mut next = BnNetParty::default();
                next.in_group = 1;
                next.group_type = u32::from(*group_type) + 1;
                next.count = members.len().min(BN_PARTY_SLOTS) as u32;
                for (i, m) in members.iter().take(BN_PARTY_SLOTS).enumerate() {
                    let mut row = BnNetPartyMember::default();
                    row.guid = m.guid;
                    copy_name(&mut row.name, &m.name);
                    row.online = m.listed_online() as u32;
                    row.leader = (m.guid == *leader) as u32;
                    if let Some(prev) = old.iter().find(|o| o.guid == m.guid) {
                        row.level = prev.level;
                        row.zone = prev.zone;
                        row.dead = prev.dead;
                        row.health = prev.health;
                        row.max_health = prev.max_health;
                        row.power = prev.power;
                        row.max_power = prev.max_power;
                        row.power_type = prev.power_type;
                    }
                    next.members[i] = row;
                }
                *party = next;
            }
            let n = party.count;
            let roster: Vec<u64> = party.members[..n as usize]
                .iter()
                .map(|m| m.guid)
                .filter(|&guid| guid != 0)
                .collect();
            drop(party);
            // A member out of range has no object to read bars from: the reference asks the
            // server for that member's stats on the roster's edge (`0x4e83f1`), which is what
            // keeps an out-of-range party frame showing numbers instead of an empty bar.
            {
                let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
                for guid in roster {
                    if !units.contains_key(&guid) {
                        let _ = send_cmd(Cmd::PartyMemberStatsRequest(guid));
                    }
                }
            }
            // A new roster can open quest dialogs we could not see (`ui_party/net.rs`).
            sh.quest_epoch.fetch_add(1, Ordering::SeqCst);
            sh.event(format!("group|{n}"));
        }
        // A delta (or the asked-for _FULL form): patch only the present fields.
        ServerPacket::PartyMemberStats { guid, info, .. } => {
            let mut party = sh.party.lock().unwrap_or_else(|e| e.into_inner());
            let count = party.count as usize;
            let mut known = false;
            for row in party.members.iter_mut().take(count) {
                if row.guid != *guid {
                    continue;
                }
                known = true;
                if let Some(s) = info.status {
                    // ONLINE 0x01; DEAD 0x04 / GHOST 0x08 both draw as dead.
                    row.online = (s & 0x01 != 0) as u32;
                    row.dead = (s & 0x0c != 0) as u32;
                }
                if let Some(v) = info.cur_hp {
                    row.health = u32::from(v);
                }
                if let Some(v) = info.max_hp {
                    row.max_health = u32::from(v);
                }
                if let Some(v) = info.cur_power {
                    row.power = u32::from(v);
                }
                if let Some(v) = info.max_power {
                    row.max_power = u32::from(v);
                }
                if let Some(v) = info.power_type {
                    row.power_type = u32::from(v);
                }
                if let Some(v) = info.level {
                    row.level = u32::from(v);
                }
                if let Some(v) = info.zone {
                    row.zone = u32::from(v);
                }
                break;
            }
            drop(party);
            if !known {
                sh.event("pkt|PARTY_MEMBER_STATS".to_string());
            }
        }
        ServerPacket::PartyCommandResult {
            operation,
            member,
            result,
        } => {
            sh.event(format!("group_result|{operation}|{member}|{result}"));
        }
        // The server seated us (a drink, an AI rest, a scripted pose). `0x603e50` applies
        // the byte to the local player through the setter, gated by nothing and sending
        // nothing back; the body takes it off this latch, ahead of the field echo.
        ServerPacket::StandStateUpdate { state } => {
            sh.stand_state_update
                .store(u32::from(*state) + 1, Ordering::SeqCst);
        }
        // ---- guild registrar, charter, tabard ----
        // The state lives in `guild`'s session; the feed turns its edges into events, the same
        // shape the mail lane uses.
        ServerPacket::PetitionShowList(list) => {
            crate::guild::on_show_list(list.clone());
            sh.event(format!("guild|showlist|{}", list.entries.len()));
        }
        ServerPacket::PetitionShowSignatures(sigs) => {
            crate::guild::on_show_signatures(sigs.clone());
            sh.event(format!("guild|signatures|{}", sigs.signatures.len()));
        }
        ServerPacket::PetitionQueryResponse(resp) => {
            crate::guild::on_query_response(resp.clone());
            sh.event(format!("guild|query|{}", resp.petition_id));
        }
        ServerPacket::PetitionSignResults(results) => {
            crate::guild::on_sign_results(results.clone());
            sh.event(format!("guild|sign|{}|{}", results.player, results.result));
        }
        ServerPacket::TurnInPetitionResults { result } => {
            crate::guild::on_turn_in_results(*result);
            sh.event(format!("guild|turnin|{result}"));
        }
        ServerPacket::PetitionDeclined { player } => {
            crate::guild::on_declined(*player);
            sh.event(format!("guild|declined|{player}"));
        }
        ServerPacket::PetitionRenamed(rename) => {
            crate::guild::on_renamed(rename.clone());
            sh.event(format!("guild|renamed|{}", rename.item));
        }
        ServerPacket::TabardVendorActivate(npc) => {
            crate::guild::on_tabard_activate(*npc);
            sh.event(format!("guild|tabard-open|{npc}"));
        }
        ServerPacket::SaveGuildEmblemResult(result) => {
            crate::guild::on_save_emblem(*result);
            sh.event(format!("guild|emblem|{result}"));
        }
        ServerPacket::GuildQueryResponse(resp) => {
            crate::guild::on_guild_query(resp.clone());
            sh.event(format!("guild|guild-query|{}", resp.guild_id));
        }
        _ => {}
    }
}

// ---- C ABI ----

fn cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(|s| s.to_owned())
}

/// `std::env::var` as an `Option` (an empty value is `Some("")`).
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Start a login on a worker thread. `host` is the realmd address ("host" or
/// "host:port"), `user`/`pass` the account. Empty strings fall back to the
/// `WOW_HOST` / `WOW_USER` / `WOW_PASS` environment variables, so the host can
/// call `bn_net_connect("", "", "")` for an env-driven logon. Returns 1 when
/// the worker started.
#[no_mangle]
pub extern "C" fn bn_net_connect(
    host: *const c_char,
    user: *const c_char,
    pass: *const c_char,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let host = cstr(host)
        .filter(|s| !s.is_empty())
        .or_else(|| env_var("WOW_HOST"))
        // Neither names one: the client's own realmlist law, read through the door it gives a
        // host with no VM of its own, whose answer is the `realmList` CVar's stock default.
        .unwrap_or_else(|| realmlist_address(None));
    let user = cstr(user)
        .filter(|s| !s.is_empty())
        .or_else(|| env_var("WOW_USER"));
    let pass = cstr(pass)
        .filter(|s| !s.is_empty())
        .or_else(|| env_var("WOW_PASS"));
    let (Some(user), Some(pass)) = (user, pass) else {
        return 0;
    };
    {
        let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return 0; // a session is already running
        }
        let (tx, rx) = channel();
        clear_visual_events();
        *guard = Some(tx);
        std::thread::Builder::new()
            .name("bn-net".into())
            .spawn(move || {
                worker(host, user, pass, rx, RunMode::Auto);
                let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
                *guard = None;
            })
            .ok();
    }
    1
}

// ---- glue-menu helpers (the frame's host drives the login flow) ----

/// One read of the worker's menu state for the glue host.
pub(crate) struct MenuSnapshot {
    pub status: u32,
    pub realms_epoch: u64,
    pub chars_epoch: u64,
    /// 1 while the worker thread is alive (commands channel still open).
    pub alive: bool,
}

pub(crate) fn menu_snapshot() -> MenuSnapshot {
    let sh = shared();
    let alive = commands()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    MenuSnapshot {
        status: sh.status(),
        realms_epoch: sh.realms_epoch.load(Ordering::SeqCst),
        chars_epoch: sh.chars_epoch.load(Ordering::SeqCst),
        alive,
    }
}

pub(crate) fn menu_realms() -> Vec<RealmInfo> {
    shared()
        .realms
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The roster as the protocol read it, so the glue VM's records are built by the client's own
/// enum law (`benilla_app::roster_record`) rather than re-derived from the C ABI rows.
pub(crate) fn menu_roster() -> Vec<Character> {
    shared()
        .char_records
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Index of `name` in the published realm list (the list rows are also read by
/// index, so a picked realm maps straight back).
pub(crate) fn menu_realm_index(name: &str) -> Option<u32> {
    let realms = shared().realms.lock().unwrap_or_else(|e| e.into_inner());
    realms
        .iter()
        .position(|r| r.name.eq_ignore_ascii_case(name))
        .map(|i| i as u32)
}

/// Start a glue-mode login: publish the realmd realm list and wait for a
/// `RealmPick` from the menu instead of auto-connecting. Fails when a session
/// is already running.
pub(crate) fn menu_login(host: &str, user: &str, pass: &str) -> bool {
    let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return false; // a session is already running
    }
    let (tx, rx) = channel();
    *guard = Some(tx);
    let (host, user, pass) = (host.to_string(), user.to_string(), pass.to_string());
    std::thread::Builder::new()
        .name("bn-net".into())
        .spawn(move || {
            worker(host, user, pass, rx, RunMode::Glue);
            let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
        })
        .ok();
    true
}

/// 1 while a worker owns the session (login in flight or the menu's link up).
pub(crate) fn menu_active() -> bool {
    commands()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

pub(crate) fn menu_pick_realm(index: u32) -> bool {
    send_cmd(Cmd::RealmPick(index))
}

/// `RequestRealmList`'s query, asked for real rather than served from the rows already held.
pub(crate) fn menu_realm_refresh() -> bool {
    send_cmd(Cmd::RealmRefresh)
}

/// The queue cells the world dial filled: whether it is queued now, the generation its ring
/// belongs to, the realm to name in the text, and the packets not yet folded into that ring.
pub(crate) fn menu_queue() -> (bool, u64, String, Vec<(Option<u32>, u32)>) {
    let sh = shared();
    let packets = sh
        .queue_packets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect();
    (
        sh.queued.load(Ordering::SeqCst),
        sh.connect_gen.load(Ordering::SeqCst),
        sh.queue_realm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default(),
        packets,
    )
}

/// Drop the menu's link at the worker (the logon or the held realmd socket). The latch goes up
/// first, so a dial still waiting in a queue abandons instead of taking its place.
pub(crate) fn menu_logout() -> bool {
    shared().connect_cancel.store(true, Ordering::SeqCst);
    send_cmd(Cmd::CloseLink)
}

pub(crate) fn menu_enter(guid: u64) -> bool {
    send_cmd(Cmd::Enter(guid))
}

pub(crate) fn menu_refresh_roster() -> bool {
    send_cmd(Cmd::RefreshRoster)
}

pub(crate) fn menu_create_character(req: CharCreateReq) -> bool {
    send_cmd(Cmd::CharCreateReq(req))
}

pub(crate) fn menu_delete_character(guid: u64) -> bool {
    send_cmd(Cmd::CharDelete(guid))
}

pub(crate) fn menu_rename_character(guid: u64, name: String) -> bool {
    send_cmd(Cmd::CharRename { guid, name })
}

pub(crate) fn menu_take_error() -> Option<MenuFailure> {
    shared()
        .menu_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

pub(crate) fn menu_take_create_reply() -> Option<(String, u8)> {
    shared()
        .create_reply
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

pub(crate) fn menu_take_delete_reply() -> Option<(u64, u8)> {
    shared()
        .delete_reply
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

pub(crate) fn menu_take_rename_reply() -> Option<(u64, String, u8)> {
    shared()
        .rename_reply
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

#[allow(dead_code)]
const _BN_NET_PATCH_V1: () = ();

#[no_mangle]
pub extern "C" fn bn_net_status() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared().status()
}

#[no_mangle]
pub extern "C" fn bn_net_char_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .chars
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len() as u32
}

/// Fill `out` with the i-th roster entry. Returns 1 on success.
#[no_mangle]
pub extern "C" fn bn_net_char(index: u32, out: *mut BnNetChar) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let chars = shared().chars.lock().unwrap_or_else(|e| e.into_inner());
    let Some(row) = chars.get(index as usize) else {
        return 0;
    };
    unsafe { *out = *row };
    1
}

/// Queue `player_login` for a roster guid (after `bn_net_char_count` > 0).
#[no_mangle]
pub extern "C" fn bn_net_enter(guid: u64) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    send_cmd(Cmd::Enter(guid)) as u32
}

/// The account's realm list (the host's server picker). 0 when no logon has
/// completed.
#[no_mangle]
pub extern "C" fn bn_net_realm_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .realms
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len() as u32
}

/// Fill `out` with the i-th realm row. Returns 1 on success.
#[no_mangle]
pub extern "C" fn bn_net_realm(index: u32, out: *mut BnNetRealm) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let realms = shared().realms.lock().unwrap_or_else(|e| e.into_inner());
    let Some(r) = realms.get(index as usize) else {
        return 0;
    };
    let mut row = BnNetRealm::default();
    copy_name(&mut row.address, &r.address);
    copy_name(&mut row.name, &r.name);
    row.characters = r.characters;
    row.realm_type = r.realm_type;
    row.flags = r.flags;
    unsafe {
        *out = row;
    }
    1
}

/// World-connect on realm `index`'s address and re-read the roster. Returns 1
/// when the pick was queued (the answer is a fresh `chars|N` event line at
/// `ST_CHARS`).
#[no_mangle]
pub extern "C" fn bn_net_realm_pick(index: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    send_cmd(Cmd::RealmPick(index)) as u32
}

/// Create a character. `name` is NUL-terminated; the appearance bytes are the
/// `CharSections` indices the host's char-create form collects. The result byte
/// answers as `char_create|<name>|<code>` on the event queue; a 0x2E (success)
/// is followed by a fresh `chars|N` roster.
#[no_mangle]
pub extern "C" fn bn_net_char_create(
    name: *const c_char,
    race: u8,
    class: u8,
    gender: u8,
    skin: u8,
    face: u8,
    hair: u8,
    hair_color: u8,
    facial: u8,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let Some(name) = cstr(name) else {
        return 0;
    };
    if name.is_empty() {
        return 0;
    }
    send_cmd(Cmd::CharCreateReq(CharCreateReq {
        name,
        race,
        class,
        gender,
        skin,
        face,
        hair_style: hair,
        hair_color,
        facial_hair: facial,
    })) as u32
}

/// Delete a roster character. Answers as `char_delete|<guid>|<code>`.
#[no_mangle]
pub extern "C" fn bn_net_char_delete(guid: u64) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if guid == 0 {
        return 0;
    }
    send_cmd(Cmd::CharDelete(guid)) as u32
}

/// Rename a character the server flagged for it. Answers as
/// `char_rename|<guid>|<code>`, and a success re-reads the roster.
#[no_mangle]
pub extern "C" fn bn_net_char_rename(guid: u64, name: *const c_char) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let Some(name) = cstr(name) else {
        return 0;
    };
    if name.is_empty() {
        return 0;
    }
    send_cmd(Cmd::CharRename { guid, name }) as u32
}

/// Re-ask the roster (after the host's own refresh, or re-entry to the park).
#[no_mangle]
pub extern "C" fn bn_net_refresh_roster() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    send_cmd(Cmd::RefreshRoster) as u32
}

/// Log out to the character park on the same link (a `bn_net_send` kind 9 in
/// the world does the in-world logout; this one is the park's own back
/// button). Answers as `logout|roster` plus a fresh roster at `ST_CHARS`.
#[no_mangle]
pub extern "C" fn bn_net_logout_to_roster() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    send_cmd(Cmd::LogoutToRoster) as u32
}

/// Re-login with the cached `bn_net_connect` credentials: drops any session
/// (roster or world) and starts a fresh worker on the same host/account.
/// The answer is the usual `logon|ok` / `chars|N` event cascade. 0 when there
/// is nothing cached yet.
#[no_mangle]
pub extern "C" fn bn_net_reconnect() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let creds = shared()
        .creds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some((host, user, pass)) = creds else {
        return 0;
    };
    // Close whatever link is running first, so only one worker owns the state.
    let _ = menu_logout();
    // Give the running worker a beat to notice its close before we restart.
    std::thread::sleep(Duration::from_millis(50));
    {
        let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return 0;
        }
        let (tx, rx) = channel();
        *guard = Some(tx);
        std::thread::Builder::new()
            .name("bn-net".into())
            .spawn(move || {
                worker(host, user, pass, rx, RunMode::Auto);
                let mut guard = commands().lock().unwrap_or_else(|e| e.into_inner());
                *guard = None;
            })
            .ok();
    }
    1
}

/// Kernel for every in-world action:
/// kind 1 = chat (text), 2 = attack (a=guid), 3 = target (a=guid),
/// 4 = loot (a=guid), 5 = use gameobject (a=guid),
/// 6 = accept quest (a=npc, b=quest), 7 = complete quest (a=npc, b=quest),
/// 8 = quest query (b=quest), 9 = logout,
/// 11 = use item (b = bag<<8 | slot, a = spell slot),
/// 12 = auto-equip (b = bag<<8 | slot),
/// both at an inventory row's own bag (0 the backpack, 19..22 a worn bag, 0xFF the doll),
/// 13 = swap inventory slots (a = src, b = dst),
/// 24 = accept a group invite, 25 = leave/disband the group,
/// 26 = invite by name (text), 27 = decline the pending invite,
/// 37 = banker activation (a = banker guid), 38 = buy a bank bag slot (a = banker guid).
/// A bag byte of 0xFF means the player's own equipment array
/// ([`BAG_EQUIPPED`]). Returns 1 when the command was queued.
#[no_mangle]
pub extern "C" fn bn_net_send(kind: u32, a: u64, b: u32, text: *const c_char) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let cmd = match kind {
        1 => match cstr(text) {
            Some(t) => Cmd::Chat(t),
            None => return 0,
        },
        2 => Cmd::Attack(a),
        3 => Cmd::Target(a),
        4 => Cmd::Loot(a),
        5 => Cmd::GameObjUse(a),
        6 => Cmd::QuestAccept { npc: a, quest: b },
        7 => Cmd::QuestComplete { npc: a, quest: b },
        8 => Cmd::QuestQuery(b),
        9 => Cmd::Logout,
        // 10 = cast at self (a = spell id); targeted casts go through
        // `bn_net_cast`, which can carry the full 64-bit guid.
        10 => Cmd::Cast {
            spell: a as u32,
            target: 0,
        },
        // Both name the row the way the inventory rows do — backpack 0, a worn bag 19..22, the
        // doll 255 — and both speak the wire's player array, where the backpack's seats are
        // 255/23..38. A host that sent the row's bag 0 straight through asked the server for an
        // item at its head slot, so a click did nothing.
        11 => {
            let (bag, slot) = wire_pos_for_row(((b >> 8) & 0xff) as u8, (b & 0xff) as u8);
            Cmd::UseItem {
                bag,
                slot,
                spell: (a & 0xff) as u8,
                target: 0,
            }
        }
        12 => {
            let (bag, slot) = wire_pos_for_row(((b >> 8) & 0xff) as u8, (b & 0xff) as u8);
            Cmd::AutoEquip { bag, slot }
        }
        13 => Cmd::SwapInv {
            src: (a & 0xff) as u8,
            dst: (b & 0xff) as u8,
        },
        // 14 = autostore one loot row by slot, 15 = take the coins, 16 = close.
        14 => Cmd::LootItem(a as u8),
        15 => Cmd::LootMoney,
        16 => Cmd::LootRelease(a),
        // 17 = release the spirit (the dead screen's button).
        17 => Cmd::Repop,
        // 18 = gossip hello (a = npc), 19 = query a quest's accept panel
        // (a = npc, b = quest), 20 = accept (a = npc, b = quest),
        // 21 = complete/hand-in (a = npc, b = quest), 22 = choose reward
        // (a = npc, b = quest | reward << 16), 23 = request the reward panel
        // (a = npc, b = quest).
        18 => Cmd::GiverHello(a),
        19 => Cmd::QuestQueryGiver {
            npc: a,
            quest: b & 0xffff,
        },
        20 => Cmd::QuestAccept {
            npc: a,
            quest: b & 0xffff,
        },
        21 => Cmd::QuestComplete {
            npc: a,
            quest: b & 0xffff,
        },
        22 => Cmd::QuestReward {
            npc: a,
            quest: b & 0xffff,
            reward: b >> 16,
        },
        23 => Cmd::QuestRequestReward {
            npc: a,
            quest: b & 0xffff,
        },
        // 24 = accept a group invite, 25 = leave/disband,
        // 26 = invite by name (text), 27 = decline the pending invite.
        24 => Cmd::GroupAccept,
        25 => Cmd::GroupDisband,
        26 => match cstr(text) {
            Some(name) if !name.is_empty() => Cmd::GroupInvite(name),
            _ => return 0,
        },
        27 => Cmd::GroupDecline,
        // 28 = open the vendor's stock list (a = vendor guid); answers as
        // `vendor|open|...` on the event queue.
        // 29 = buy (a = vendor guid, b = entry | ((count-1) << 16), 1..256).
        // 30 = sell whole stack (a = our item guid, at the open vendor).
        // 31 = buyback (a = vendor guid, b = absolute buyback slot 69..80).
        // 32 = repair one item (a = item guid, at the open vendor).
        // 33 = repair everything (a = vendor guid, b = 0).
        28 => Cmd::VendorList(a),
        29 => Cmd::VendorBuy {
            vendor: a,
            entry: (b & 0xFFFF) as u32,
            count: (((b >> 16) & 0xFF) as u8).max(1),
        },
        30 => Cmd::VendorSell {
            // A sale only makes sense at the list that is open, and that guid is 64-bit: the
            // u32 `b` cannot carry it, so the middle layer names its own open vendor.
            vendor: ui_vendor().guid,
            item_guid: a,
            count: 0,
        },
        31 => Cmd::VendorBuyback { vendor: a, slot: b },
        32 => Cmd::VendorRepair {
            vendor: ui_vendor().guid,
            item_guid: a,
        },
        33 => Cmd::VendorRepair {
            vendor: a,
            item_guid: 0,
        },
        // 34 = gossip hello (a = npc): the menu of a unit with `UNIT_NPC_FLAGS`
        // gossip, which the questgiver hello's quest list never fills.
        // 35 = the trainer's service list (a = trainer guid); answers as `trainer|open|...`.
        // 36 = learn a service (a = trainer guid, b = the wire spell id).
        34 => Cmd::GossipHello(a),
        35 => Cmd::TrainerList(a),
        36 => Cmd::TrainerBuySpell {
            trainer: a,
            spell_id: b as u32,
        },
        // 37 = ask a banker to show the vault (a = banker guid).
        // 38 = buy a bag slot (a = open banker guid).
        37 => Cmd::BankerActivate(a),
        38 => Cmd::BuyBankSlot(a),
        _ => return 0,
    };
    send_cmd(cmd) as u32
}

/// `UNIT_NPC_FLAGS` (`cursor_mode.rs::npc_flags`), 1.12 numbering, for the arms this kernel can
/// send. REPAIR (0x4000) is never consulted by the ladder (`0x5f0130`).
mod npc_flags {
    pub const GOSSIP: u32 = 0x1;
    pub const QUESTGIVER: u32 = 0x2;
    pub const VENDOR: u32 = 0x4;
    pub const BANKER: u32 = 0x100;
    pub const PETITIONER: u32 = 0x200;
    pub const TABARDDESIGNER: u32 = 0x400;
    pub const TRAINER: u32 = 0x10;
    pub const SPIRITHEALER: u32 = 0x20;
}

/// The cached `SMSG_QUESTGIVER_STATUS` gate (`cursor_mode.rs::questgiver_has_quest`, `0x5df490`):
/// a quest-less questgiver opens a frame of placeholder text, so its arm never fires.
fn questgiver_has_quest(status: Option<u32>) -> bool {
    use benilla_protocol::messages::dialog_status;
    !matches!(
        status,
        None | Some(dialog_status::NONE) | Some(dialog_status::UNAVAILABLE)
    )
}

/// The first-match-wins NPC-service ladder (`click.rs`'s `service_arm` over `0x5f0130`),
/// projected onto the kinds this kernel sends: gossip `34`, questgiver `18`, vendor `28`, banker
/// `37`, petitioner `39`, tabard designer `40`. The other higher bits (taxi, trainer, binder,
/// stable) have no verb here. Bit 5's "verb" is the XP-loss dialog: `bn_net_unit_click` takes that
/// arm itself, because it needs no packet.
fn service_send(npc_flags: u32, quest_status: Option<u32>) -> Option<u32> {
    if npc_flags & npc_flags::GOSSIP != 0 {
        Some(34)
    } else if npc_flags & npc_flags::QUESTGIVER != 0 && questgiver_has_quest(quest_status) {
        Some(18)
    } else if npc_flags & npc_flags::VENDOR != 0 {
        Some(28)
    } else if npc_flags & npc_flags::BANKER != 0 {
        Some(37)
    } else if npc_flags & npc_flags::PETITIONER != 0 {
        Some(39)
    } else if npc_flags & npc_flags::TABARDDESIGNER != 0 {
        Some(40)
    } else {
        None
    }
}

/// Queue one click command and answer with the `bn_net_send` kind the host logs it under, or 0
/// when the session thread is not there to take it.
fn queued(cmd: Cmd, kind: u32) -> u32 {
    lat(&format!("queued kind {kind}"));
    if send_cmd(cmd) {
        kind
    } else {
        0
    }
}

/// The service arm of the click ladder (`0x5f0130`'s tail, once the reach gate passes): the first
/// matching NPC flag picks the service, gated by the cached quest status. Returns the kind queued,
/// or 3 for a select alone. Both a settled right-click and the talk walk that the reach gate armed
/// run through here, so walking up arrives at the same window the click would have opened.
fn service_arm(guid: u64, npc_flags: u32) -> u32 {
    let hello = service_send(npc_flags, ui_quest_status(guid));
    if hello.is_some() {
        clear_click_refusal();
    }
    match hello {
        Some(34) => queued(Cmd::GossipHello(guid), 34),
        Some(18) => queued(Cmd::GiverHello(guid), 18),
        Some(28) => queued(Cmd::VendorList(guid), 28),
        Some(37) => queued(Cmd::BankerActivate(guid), 37),
        // The two guild bits, in the reference's own order: the petitioner answers the showlist
        // with `SMSG_PETITION_SHOWLIST`, the tabard designer with `MSG_TABARDVENDOR_ACTIVATE`.
        Some(39) => crate::guild::note_registrar_click(guid),
        Some(40) => crate::guild::note_tabard_click(guid),
        // The ghost's healer arm (`0x5f03bc` into `SpiritHealerDialog` `0x5df730`), after every
        // arm the ladder tests above it: it queues no packet, it only announces the dialog.
        _ if npc_flags & npc_flags::SPIRITHEALER != 0
            && ui_player().is_some_and(|p| p.ghost != 0) =>
        {
            clear_click_refusal();
            ask_spirit_healer(guid);
            3
        }
        // The same NPC answers nothing to a corpse, which is the state a player who
        // has not released into a spirit is in. The reference has no line for it
        // because its healer is not clickable there; ours is, so the stock
        // `You are dead!` says why the click did nothing.
        _ if npc_flags & npc_flags::SPIRITHEALER != 0
            && ui_player().is_some_and(|p| p.dead != 0 && p.ghost == 0) =>
        {
            latch_click_refusal(2);
            3
        }
        _ => 3,
    }
}

/// Talk stops at half the 5.5556 yd service reach (`0x60e680`), so the walk leaves no doubt about
/// the range gate when it runs the verb.
const TALK_STOP: f32 = 5.555_555_3 * 0.5;
/// No approach starts or lasts at 80 yd or more: the modes 5-7, 9 and 10 rows of `0x860a58`, read by
/// `0x60e5d1`.
const APPROACH_LEASH_SQ: f32 = 6400.0;
/// `UNIT_FLAG_TAXI_FLIGHT`: a unit riding a flight carries no talk (`0x610f13`).
const UNIT_FLAG_TAXI_FLIGHT: u32 = 0x0010_0000;

/// The talk walk's arm (`StartAutoMoveToObject(&guid, 5)`, `0x611130`): `CanAutoInteract`
/// (`0x60f900`) is the `AutoInteract` option the stock Controls panel owns - off by default outside
/// koKR (`0x603368`-`0x603376`) - plus a live body of our own, and the leash. Stores the guid in the
/// one cell the mover reads, so arming a walk ends any walk already in it.
fn start_talk_walk(guid: u64, unit: &UiUnitRec) -> bool {
    let no = |why: &str| {
        walk_trace(format_args!("arm refused {why}"));
        false
    };
    if crate::video_cvar("AutoInteract").as_deref() != Some("1") {
        return no("AutoInteract off");
    }
    let Some(own) = ui_player() else {
        return no("no player row");
    };
    if own.dead != 0 {
        return no("own dead");
    }
    let d2 = crate::cursor::dist_sq(unit.pos, own.pos);
    if d2.is_finite() && d2 >= APPROACH_LEASH_SQ {
        return no("leash at arm");
    }
    *shared().talk_walk.lock().unwrap_or_else(|e| e.into_inner()) = guid;
    walk_trace(format_args!("arm guid={guid} d2={d2:.1}"));
    true
}

/// The mover's read of the armed walk: takes the cell, since the body owns the steering from there.
pub(crate) fn take_talk_walk() -> u64 {
    let sh = shared();
    let mut cell = sh.talk_walk.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *cell)
}

/// Temporary trace for the live walk proof (stderr never reaches the host log).
pub(crate) fn walk_trace(args: std::fmt::Arguments) {
    use std::io::Write;
    static CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let ms = CLOCK.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1000.0;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r"D:\bnlogs\bnwalk.log")
    {
        let _ = writeln!(f, "{ms:9.1} {args}");
    }
}
/// Temporary: the gossip latency ladder, click -> hello -> menu -> text -> window.
pub(crate) fn lat(msg: &str) {
    walk_trace(format_args!("lat {msg}"));
}
static WALK_TICK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// One frame of the talk walk, from the body's own feet: the unit's live pose to steer to, or
/// `None` when the walk is over. It ends without a service when the unit is gone, dead, or riding a
/// taxi (`0x610f13`-`0x610f40`) or when it has leashed past 80 yd, and it runs the hello owed at the
/// stop (the pending dispatcher `0x60fa20`).
///
/// Deviation: the reference measures the arrive distance in 3D (`0x610add`-`0x610b07`); this uses the
/// ground plane against the server row, the same pair of positions the reach gate refused the click
/// with, so arriving cannot disagree with the gate that armed the walk.
pub(crate) fn talk_walk_frame(own: [f32; 3], guid: u64) -> Option<[f32; 3]> {
    let Some(unit) = ui_unit(guid) else {
        walk_trace(format_args!("gone own=({:.1},{:.1})", own[0], own[1]));
        return None;
    };
    let at = ui_unit_pose(guid).unwrap_or(unit.pos);
    let dead = unit.fields.unit_is_dead();
    let taxi = unit.fields.unit_flags() & UNIT_FLAG_TAXI_FLIGHT != 0;
    let flat = |a: [f32; 3], b: [f32; 3]| {
        let dx = a[0] - b[0];
        let dy = a[1] - b[1];
        (dx * dx + dy * dy).sqrt()
    };
    let pose_d = flat(at, own);
    let row_d = flat(unit.pos, own);
    let row_d2 = crate::cursor::dist_sq(unit.pos, own);
    let tick = WALK_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if tick % 15 == 0 {
        walk_trace(format_args!(
            "t{tick} pose_d={pose_d:.2} row_d={row_d:.2} stop={TALK_STOP:.3} \
             gate={}",
            row_d2.is_finite() && row_d2 > crate::cursor::SERVICE_RANGE_SQ,
        ));
    }
    if dead || taxi {
        walk_trace(format_args!("end dead={dead} taxi={taxi}"));
        return None;
    }
    if row_d <= TALK_STOP {
        let kind = if unit.kind == 5 {
            go_click_arm(guid, &unit)
        } else {
            service_arm(guid, unit.fields.unit_npc_flags())
        };
        walk_trace(format_args!("arrive row_d={row_d:.2} pose_d={pose_d:.2} kind={kind}"));
        return None;
    }
    if row_d2.is_finite() && row_d2 >= APPROACH_LEASH_SQ {
        walk_trace(format_args!("leash row_d={row_d:.1}"));
        return None;
    }
    Some(at)
}

/// The GameObject leg of the click ladder (`OnUse 0x5f8660`), which the approach walk re-runs at its
/// stop. A mailbox is the one use the client answers by itself: `0x5f6820` writes no packet, it
/// opens the window, and `MAIL_SHOW`'s `CheckInbox` is what asks for the list.
fn go_click_arm(guid: u64, unit: &UiUnitRec) -> u32 {
    let sh = shared();
    let template = unit.fields.object_entry().and_then(ui_go_template);
    let type_id = template.as_ref().map_or(0, |t| t.type_id);
    if type_id == GO_TYPE_MAILBOX {
        // Out of the interact reach the reference walks up first (`CanAutoInteract 0x60f900`); the
        // server's own 5 yd gate would otherwise leave the window open and empty.
        if let Some(own) = ui_player() {
            let d2 = crate::cursor::dist_sq(unit.pos, own.pos);
            if d2.is_finite() && d2 > crate::cursor::go_interact_range_sq(type_id as i32) {
                if start_talk_walk(guid, unit) {
                    return 3;
                }
                latch_click_refusal(1);
                return 3;
            }
        }
        crate::mail::note_mailbox_use(guid);
        return 5;
    }
    // A readable plaque opens its chain from the template's own `data[0]`, locally: this core never
    // sends SMSG_GAMEOBJECT_PAGETEXT for `GAMEOBJECT_TYPE_TEXT`.
    if type_id == GO_TYPE_TEXT && template.is_some_and(|t| t.page_id != 0) {
        *sh.go_read.lock().unwrap_or_else(|e| e.into_inner()) = Some(guid);
    }
    let (cmd, kind) = crate::net::go_interact::action(sh, &unit.fields, guid);
    if kind == 0 {
        0
    } else {
        queued(cmd, kind)
    }
}


///
/// Returns the `bn_net_send` kind queued for the branch (2 attack, 4 loot, 5 use, 18/28/34/37 a
/// service hello), or 3 for a select alone. An unresolved faction is read as hostile, the way the
/// reference reads a data gap: a missing DBC row must never cost the player their swing.
/// The world click's whole gesture on a picked object, which is the middle layer's decision, not
/// the host's: `button` 0 = left, 1 = right, as the settled click of `bn_ui_mouse_button`'s bits 2
/// and 3 reports it. The left button selects and nothing else (`0x493540`); the right one selects
/// first (`0x492820`) and then runs the unit dispatcher's branch (`0x60bea0`): the loot fork for a
/// corpse, `CanAttack` for anything hostile, else the service ladder.
#[no_mangle]
pub extern "C" fn bn_net_unit_click(button: u32, guid: u64) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if guid == 0 {
        // An empty-world click settles as `SetSelection(0)`: the pick ran, nothing was under the
        // cursor, and the reference still sends the selection command (the server has no echo).
        return if button == 0 {
            queued(Cmd::Target(0), 3)
        } else {
            0
        };
    }
    let Some(unit) = ui_unit(guid) else {
        return 0;
    };
    if button == 0 {
        return queued(Cmd::Target(guid), 3);
    }
    // A GameObject is used and never selected (`OnUse 0x5f8660`).
    if unit.kind == 5 {
        return go_click_arm(guid, &unit);
    }
    // The click's entry selects first, whatever leg follows (`0x492820`).
    send_cmd(Cmd::Target(guid));
    // The dead fork (`0x60bf75`) is terminal and never reaches a service: a corpse with loot
    // loots and one without does nothing - which is why a kill used to look like it dropped
    // nothing. `UNIT_DYNFLAG_DEAD` is the body still in its death animation, not yet a corpse.
    let dead = unit.fields.unit_is_dead();
    if unit.kind == 7 || (dead && !unit.fields.unit_dynflag_dead() && unit.fields.unit_lootable()) {
        return queued(Cmd::Loot(guid), 4);
    }
    if dead {
        return 3;
    }
    // The sword comes after the service ladder, as the cursor's classifier (`0x482200` through
    // `CanInteract 0x6067f0` into `0x60c162`) and the app's click both transcribe it: a talkable NPC
    // is never swung at. The sword also needs the player's own legs (`0x48264a`: not dead or a
    // ghost, not mounted, not pacified). A ghost swinging at its healer is what hid the revive
    // dialog behind a repeated `ERR_BADATTACKFACING`. An unknown local player keeps the old
    // behaviour: a data gap must not cost a live player their swing.
    let own = ui_self_fields();
    let talkable = own
        .as_ref()
        .is_some_and(|own| crate::cursor::can_interact(&unit.fields, own));
    let sword = own
        .as_ref()
        .map_or(true, |own| crate::cursor::player_attack_legs(own))
        && crate::ui_feed::attackable(guid);
    if !talkable && sword {
        // `SetSelection`'s teardown stops the old attack (`0x493a08`) before the new
        // unit's swing (`0x4936a3`), which is why that start may send past a stop that
        // is still in flight; a same-unit re-click returns before either (`0x493617`).
        if ui_attack_target() != 0 && ui_attack_target() != guid {
            stop_attack();
        }
        return queued(Cmd::Attack(guid), 2);
    }
    // The alive branch (`0x60c162`): `UNIT_NPC_FLAGS`, gated by the cached quest status.
    let npc_flags = unit.fields.unit_npc_flags();
    // The service gate of `InteractWithNpc` (`0x5f0130`): centre to centre, squared, against
    // `s_interactRangeSq` (`0xc4c28c`). Beyond it the reference sends nothing - it only walks up
    // first when `walk` is set, which is `CanAutoInteract` (`0x60f900`) - and a NaN distance passes
    // the way it does there. A player with no position is a data gap, and the verb is not lost to it.
    let own_pos = ui_player().map(|player| player.pos);
    if own_pos.is_some_and(|own| {
        let d2 = crate::cursor::dist_sq(unit.pos, own);
        d2.is_finite() && d2 > crate::cursor::SERVICE_RANGE_SQ
    }) {
        // The `walk` leg (`StartAutoMoveToObject(&guid, 5)`, `0x611130`): the service runs at the
        // stop, so one click on a distant NPC is a walk rather than a refusal. With the option off
        // there is no walk to start.
        if start_talk_walk(guid, &unit) {
            return 3;
        }
        // Deviation from the reference, which walks the player up instead of
        // saying anything: the line is the stock too-far one the error frame owns.
        latch_click_refusal(1);
        return 3;
    }
    service_arm(guid, npc_flags)
}

/// The open loot window as the host draws it. Returns 1 while a window is open
/// (`guid` set), 0 otherwise.
#[no_mangle]
pub extern "C" fn bn_net_loot(out: *mut BnNetLoot) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let window = *shared().loot.lock().unwrap_or_else(|e| e.into_inner());
    let open = window.guid != 0;
    unsafe {
        *out = window;
    }
    open as u32
}

/// The live group snapshot as the host draws it. Returns 1 while in a group
/// or with a pending invite, 0 otherwise (the caller then skips the frames).
#[no_mangle]
pub extern "C" fn bn_net_group(out: *mut BnNetParty) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let party = *shared().party.lock().unwrap_or_else(|e| e.into_inner());
    let active = party.in_group != 0 || party.invite != 0;
    unsafe {
        *out = party;
    }
    active as u32
}

/// The open vendor/shop window; returns the number of stock rows (0 = closed).
#[no_mangle]
pub extern "C" fn bn_net_vendor(out: *mut BnNetVendor) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let window = *shared().vendor.lock().unwrap_or_else(|e| e.into_inner());
    let count = window.count;
    unsafe {
        *out = window;
    }
    count
}

/// The trainer whose list is showing, 0 when none — the rows themselves are the VM's, which the
/// DLL feeds from the store, so the host needs only the guid. Its use is the same as
/// `bn_net_gossip_npc`'s: the portrait a stock frame titles itself with.
#[no_mangle]
pub extern "C" fn bn_net_trainer_npc() -> u64 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .trainer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .guid
}

/// The open questgiver window. Returns its mode (0 closed, 1 menu,
/// 2 accept panel, 3 reward/progress panel).
#[no_mangle]
pub extern "C" fn bn_net_giver(out: *mut BnNetGiver) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let giver = *shared().giver.lock().unwrap_or_else(|e| e.into_inner());
    let mode = giver.mode;
    unsafe {
        *out = giver;
    }
    mode
}

/// Cast `spell` at `target` (0 = self). Answers arrive as `cast|spell|target`
/// or `error|cast|...` event lines.
#[no_mangle]
pub extern "C" fn bn_net_cast(spell: u32, target: u64) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    send_cmd(Cmd::Cast { spell, target }) as u32
}

/// Pop queued event lines ("kind|field|...") into `buf`, NUL-terminated.
/// Returns the byte count (0 when the queue is empty or `cap` is too small).
#[no_mangle]
pub extern "C" fn bn_net_event(buf: *mut c_char, cap: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if buf.is_null() || cap == 0 {
        return 0;
    }
    let text = shared().drain_events(cap as usize - 1);
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const c_char, buf, n);
        *buf.add(n) = 0;
    }
    n as u32
}

/// Close the session (also used on world teardown): end the worker and drop the
/// link, no logout ask on the wire.
#[no_mangle]
pub extern "C" fn bn_net_disconnect() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    clear_visual_events();
    menu_logout() as u32
}

/// Feed the host's latest player pose so the world worker can echo it back to
/// the server as a movement heartbeat. Positions are raw WoW world yards, yaw
/// is radians (0 = +X, same convention `player` uses). The server owns the
/// authoritative position; this only keeps it in sync with the client's local
/// simulation so rubber-banding stops.
#[no_mangle]
pub extern "C" fn bn_net_set_pose(x: f32, y: f32, z: f32, yaw: f32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    *shared().last_pose.lock().unwrap_or_else(|e| e.into_inner()) = Some(([x, y, z], yaw));
    1
}

/// Feed the host's latest directional input: (forward, strafe, turn) each -1..1.
/// Positive forward = W, negative = S. Positive strafe = D, negative = A.
/// Positive turn = right, negative = left. The world worker uses these to
/// drive the MSG_MOVE_START/STOP opcode edges vmangos requires — only
/// heartbeats would leave the server stuck with FORWARD set forever.
///
/// While the stock UI's bindings hold a movement key (`ui_set_move`), the
/// heartbeats follow the bindings and the host's raw key state is ignored, so
/// the server sees exactly the axes the world frame started.
#[no_mangle]
pub extern "C" fn bn_net_set_input(forward: f32, strafe: f32, turn: f32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if UI_MOVE.load(Ordering::SeqCst) {
        return 1;
    }
    *shared()
        .last_input
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = (forward, strafe, turn);
    1
}

/// The stock UI's held axes, written by the binding drain each frame:
/// `held` marks a binding-owned axis, after which the host's per-frame
/// `bn_net_set_input` no longer writes the heartbeat inputs.
static UI_MOVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn ui_set_move(forward: f32, strafe: f32, turn: f32, held: bool) {
    UI_MOVE.store(held, Ordering::SeqCst);
    *shared()
        .last_input
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = (forward, strafe, turn);
}

/// Fill `out` with the logged-in player's descriptor state. Returns 1 when a
/// snapshot exists (i.e. the world stream has delivered the player object).
#[no_mangle]
pub extern "C" fn bn_net_player(out: *mut BnNetPlayer) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let sh = shared();
    let player = sh.player.lock().unwrap_or_else(|e| e.into_inner());
    match player.as_ref() {
        Some(p) => {
            unsafe { *out = *p };
            1
        }
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn bn_net_self_guid() -> u64 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared().self_guid.load(Ordering::SeqCst)
}

/// The guid a unit token names right now (`"player"`, `"target"`, `"party1"`, a `target` hop
/// chain), 0 when it names no live unit. The interface's own resolver state answers it, so a host
/// that bakes a unit's portrait finds the body the same way the frames do.
#[no_mangle]
pub extern "C" fn bn_net_token_guid(token: *const c_char) -> u64 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let Some(token) = crate::cstr_to_str(token) else {
        return 0;
    };
    crate::ui_feed::token_guid(token)
}

/// Number of objects currently tracked from the world stream.
/// The player's selection guid, the client-side target the reference keeps in `0x493540`
/// (`ui_selection`). The host's selection ring and 3D-name pass key on it; 0 when nothing is
/// selected. 1.12 has no server echo of the target, so this is the only source.
#[no_mangle]
pub extern "C" fn bn_net_selection() -> u64 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared().selection.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn bn_net_unit_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .units
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len() as u32
}

/// Fill `out` with one tracked object. Returns 1 on success.
#[no_mangle]
pub extern "C" fn bn_net_unit(index: u32, out: *mut BnNetUnit) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let units = shared().units.lock().unwrap_or_else(|e| e.into_inner());
    // Deterministic order: guids sorted, so the host can page through a stable
    // view while its own hash order is irrelevant.
    let mut guids: Vec<u64> = units.keys().copied().collect();
    guids.sort_unstable();
    let Some(guid) = guids.get(index as usize).copied() else {
        return 0;
    };
    let rec = units.get(&guid).expect("guid from the same map");
    let row = unit_row(guid, rec);
    unsafe { *out = row };
    1
}

/// Every tracked object's row, in `bn_net_unit` order, into `out[..cap]`. Returns the
/// number written; a short write means the caller's buffer is smaller than the table.
/// One lock and one guid sort per frame is the point: the host walks the whole table
/// for its entity, nameplate, minimap and picking passes, and `bn_net_unit` sorted the
/// key list again for every single row.
#[no_mangle]
pub extern "C" fn bn_net_unit_rows(out: *mut BnNetUnit, cap: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() || cap == 0 {
        return 0;
    }
    let units = shared().units.lock().unwrap_or_else(|e| e.into_inner());
    let mut guids: Vec<u64> = units.keys().copied().collect();
    guids.sort_unstable();
    let n = guids.len().min(cap as usize);
    let rows = unsafe { std::slice::from_raw_parts_mut(out, n) };
    for (row, guid) in rows.iter_mut().zip(guids.iter().copied()) {
        let rec = units.get(&guid).expect("guid from the same map");
        *row = unit_row(guid, rec);
    }
    n as u32
}

/// The visible-item slots the three hands read from, in `WeaponAttackType` order
/// (mainhand, offhand, ranged): the reference's `PLAYER_HELD_SLOTS`.
const PLAYER_HELD_SLOTS: [u8; 3] = [15, 16, 17];

/// One hand's item as `bn_net_unit_virtual_items` reads it: `(display, (class,
/// subclass, material, inventory type), sheath)`. A player's hand is the worn
/// `PLAYER_VISIBLE_ITEM` entry through its template, the reference's pass 1; a
/// creature's is its own `UNIT_VIRTUAL_ITEM_SLOT_*` fields (`0x605e30`).
fn held_hand(
    rec: &UnitRec,
    slot: u8,
    templates: &HashMap<u32, ItemTemplate>,
) -> (u32, (u8, u8, u8, u8), u8) {
    if rec.kind != 4 {
        return (
            rec.fields.unit_virtual_item_display(slot).unwrap_or(0),
            rec.fields
                .unit_virtual_item_info(slot)
                .unwrap_or((0, 0, 0, 0)),
            rec.fields.unit_virtual_item_sheath(slot).unwrap_or(0),
        );
    }
    let entry = rec
        .fields
        .player_visible_item_entry(PLAYER_HELD_SLOTS[slot as usize])
        .unwrap_or(0);
    match templates.get(&entry) {
        Some(t) => (
            t.display_id,
            (
                t.class as u8,
                t.subclass as u8,
                t.material as u8,
                t.inventory_type as u8,
            ),
            t.sheath as u8,
        ),
        None => (0, (0, 0, 0, 0), 0),
    }
}

/// Whether a hand stands in a melee stance, the pick behind the reference's ready
/// pose (`0x5fcdc0`): only an ItemClass 2 weapon whose subclass stands Ready1H,
/// Ready2H or Ready2HL. Everything else — a bare hand, a fishing pole (`0x14`), any
/// non-weapon class — stands ReadyUnarmed (25).
fn is_melee_hand(display: u32, class: u8, subclass: u8) -> bool {
    display != 0
        && class == 2
        && matches!(
            subclass,
            0x0 | 0x1 | 0x4 | 0x5 | 0x6 | 0x7 | 0x8 | 0xa | 0xb | 0xc | 0xd | 0xe | 0xf | 0x11
        )
}

/// Whether a drawn off-hand shield leaves the hand for its sheath. At every hand-item
/// attach the reference asks the animation (`0x60b770` calls `0x60b6e0`): for the
/// unarmed clips 16/20/25/117/118 it clears the shield's in-hand flag
/// (`0x60b8c9`/`0x60b8d9`), and the move (`0x60b590`) then hangs it at the sheath point
/// `0x47a070(sheath type 4)` = 28, the back. A drawn unit whose main hand holds no melee
/// weapon stands ReadyUnarmed (25), so asking the same question from the equipment here
/// answers it the same way.
fn shield_leaves_hand(unit_sheath: Option<u8>, shield: bool, main_melee: bool) -> bool {
    unit_sheath == Some(1) && shield && !main_melee
}

/// One tracked unit's three weapon slots as `(display, class, subclass, material,
/// inventory_type, sheath)` per hand. A creature's come from
/// `UNIT_VIRTUAL_ITEM_SLOT_DISPLAY`/`UNIT_VIRTUAL_ITEM_INFO`, which the server only
/// fills for units; a player's come from the worn entry in `PLAYER_VISIBLE_ITEM`
/// resolved through its template, exactly the reference's pass 1
/// (`benilla-app/src/entities/equipment/resolve.rs`: `EntityKind::Player =>
/// player_visible_item_entry(PLAYER_HELD_SLOTS[slot])` then `templates.held(entry)`).
/// benilla's own rule (`placement`) turns these into an attachment slot.
/// Always writes 3 entries (a 0 display means "nothing there").
#[no_mangle]
pub extern "C" fn bn_net_unit_virtual_items(
    guid: u64,
    out_displays: *mut u32,
    out_info: *mut u8,
    out_sheath: *mut u8,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out_displays.is_null() || out_info.is_null() || out_sheath.is_null() {
        return 0;
    }
    // The same lock order as `inventory_rows`: units, then templates.
    let sh = shared();
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = units.get(&guid) else {
        return 0;
    };
    let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
    for slot in 0..3u8 {
        let s = slot as usize;
        let (disp, (c, sc, m, it), sheath) = held_hand(rec, slot, &templates);
        unsafe {
            *out_displays.add(s) = disp;
            *out_info.add(s * 4) = c;
            *out_info.add(s * 4 + 1) = sc;
            *out_info.add(s * 4 + 2) = m;
            *out_info.add(s * 4 + 3) = it;
            *out_sheath.add(s) = sheath;
        }
    }
    3
}

/// The sheath byte the hands are placed by: a unit's `UNIT_FIELD_BYTES_2` byte 0
/// (0 stowed, 1 melee drawn, 2 ranged drawn), or 0xFF while the object has not
/// delivered that field. For our own body it is whatever we last sent in
/// `CMSG_SETSHEATHED`, which the server echoes back (the reference's setter
/// `0x611cf0`).
///
/// One equipment state overrides the byte: a drawn unit whose main hand holds no melee
/// weapon stands ReadyUnarmed (25), and the reference then carries an off-hand shield on
/// the back — see `shield_leaves_hand`. Answering 0 (the stowed byte) puts the shield at
/// its own sheath point, and the host re-hangs the weapons only when this or the
/// equipment moves, so the shield stays there across a whole unarmed fight.
#[no_mangle]
pub extern "C" fn bn_net_unit_sheath(guid: u64) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let sh = shared();
    let state = if guid == sh.self_guid.load(Ordering::SeqCst) {
        ui_self_fields().and_then(|f| f.unit_sheath_state())
    } else {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        units.get(&guid).and_then(|r| r.fields.unit_sheath_state())
    };
    let Some(state) = state else {
        return 0xFF;
    };
    if state != 1 {
        return u32::from(state);
    }
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = units.get(&guid) else {
        return u32::from(state);
    };
    let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
    let (main_display, (main_class, main_subclass, _, _), _) = held_hand(rec, 0, &templates);
    let (off_display, (_, _, _, off_inv), _) = held_hand(rec, 1, &templates);
    let shield = off_display != 0 && off_inv == 14; // INVTYPE_SHIELD
    if shield_leaves_hand(
        Some(state),
        shield,
        is_melee_hand(main_display, main_class, main_subclass),
    ) {
        0
    } else {
        u32::from(state)
    }
}

/// The AnimationData id of a main-hand melee swing for `guid`: the reference's `swing_anim_main`
/// (benilla-app/src/creature_anim/select.rs) over the unit's `UNIT_VIRTUAL_ITEM_INFO` main hand,
/// or, for our own body, the worn `PLAYER_VISIBLE_ITEM` entry's template. 16 (AttackUnarmed) when
/// no weapon template answers, which is the clip a bare fist plays.
///
/// Another player's main hand is its public worn entry too (`PLAYER_VISIBLE_ITEM_1_0`, the field
/// the held weapon model is drawn from); reading only the virtual-item slots left every armed
/// remote player swinging the unarmed clip.
#[no_mangle]
pub extern "C" fn bn_unit_swing_anim(guid: u64) -> u16 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let sh = shared();
    if guid == sh.self_guid.load(Ordering::SeqCst) {
        return self_main_swing(sh);
    }
    let (worn, virtual_class) = {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        match units.get(&guid) {
            Some(r) => (
                r.fields.player_visible_item_entry(PLAYER_HELD_SLOTS[0]),
                r.fields
                    .unit_virtual_item_info(0)
                    .map(|(c, sc, _, _)| (u32::from(c), u32::from(sc))),
            ),
            None => (None, None),
        }
    };
    let worn_class = worn.and_then(|entry| {
        let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
        templates.get(&entry).map(|t| (t.class, t.subclass))
    });
    let (class, subclass) = main_hand_class(worn_class, virtual_class);
    swing_anim_main(class, subclass)
}

/// The yd/s a remote body's server spline carries, 0 while it is at rest or on the local player's
/// own guid (whose mover the middle layer already rates). `0x5fe2f0`'s numerator for a unit the
/// client does not drive: the reference scales a drawn gait by the path speed it was handed.
pub(crate) fn unit_spline_speed(guid: u64) -> f32 {
    let sh = shared();
    if guid == sh.self_guid.load(Ordering::SeqCst) {
        return 0.0;
    }
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    match units.get(&guid).and_then(|r| r.spline.as_ref()) {
        Some(s) if s.running(std::time::Instant::now()) => s.speed(),
        _ => 0.0,
    }
}

/// The equipped main hand as the swing clip reads it.
#[derive(Clone, Copy, Default)]
struct MainHand {
    /// The worn entry `PLAYER_VISIBLE_ITEM_1_0`, the field the held weapon's
    /// model is resolved from; 0 while nothing is worn.
    worn: u32,
    class: u32,
    subclass: u32,
}

/// The main hand's class and subclass, (0, 0) while bare. The worn entry
/// answers first: it is what the held model is drawn from, and it outlives the
/// equipped item's own update object, which the stream can drop mid-fight -
/// reading the clip off that object left a drawn weapon swinging unarmed. The
/// item object's row is the fallback for a body whose fields have not carried
/// the worn entry yet.
fn self_main_hand(sh: &Shared) -> MainHand {
    let guid = sh.self_guid.load(Ordering::SeqCst);
    let worn = if guid == 0 {
        None
    } else {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        units
            .get(&guid)
            .and_then(|r| r.fields.player_visible_item_entry(PLAYER_HELD_SLOTS[0]))
    };
    let worn_class = worn.and_then(|entry| {
        let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
        templates.get(&entry).map(|t| (t.class, t.subclass))
    });
    let row_class = if worn_class.is_none() {
        // INV_SLOT_MAINHAND = 15.
        inventory_rows(sh)
            .iter()
            .find(|r| r.bag == BAG_EQUIPPED && r.slot == 15)
            .map(|r| (r.info.class, r.info.subclass))
    } else {
        None
    };
    let (class, subclass) = main_hand_class(worn_class, row_class);
    MainHand {
        worn: worn.unwrap_or(0),
        class,
        subclass,
    }
}

/// The worn entry wins over the equipped item object's row.
fn main_hand_class(worn: Option<(u32, u32)>, row: Option<(u32, u32)>) -> (u32, u32) {
    worn.or(row).unwrap_or((0, 0))
}

fn self_main_swing(sh: &Shared) -> u16 {
    let hand = self_main_hand(sh);
    swing_anim_main(hand.class, hand.subclass)
}

/// [`bn_unit_swing_anim`]'s table: only class 2 (weapon) picks a weapon clip, by subclass — 1H
/// axe/mace/sword/exotic/misc, 2H, polearm/staff/spear/fishing pole, dagger, everything else
/// unarmed.
fn swing_anim_main(class: u32, subclass: u32) -> u16 {
    if class != 2 {
        return 16;
    }
    match subclass {
        0x0 | 0x4 | 0x7 | 0xb | 0xe => 17,
        0x1 | 0x5 | 0x8 | 0xc => 18,
        0x6 | 0xa | 0x11 | 0x14 => 19,
        0xf => 85,
        _ => 16,
    }
}

/// One tracked object by guid (the host's target lookup: no sort, one hit).
#[no_mangle]
pub extern "C" fn bn_net_unit_by_guid(guid: u64, out: *mut BnNetUnit) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() || guid == 0 {
        return 0;
    }
    let units = shared().units.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = units.get(&guid) else {
        return 0;
    };
    let row = unit_row(guid, rec);
    unsafe { *out = row };
    1
}

/// The vanilla walk speed: the boundary the reference's moving-clip picker doubles.
const VANILLA_WALK_SPEED: f32 = 2.5;

/// The unit's own gait off the server's spline, by the reference's test (`0x5fd100`/`0x5fd224`):
/// Run only above twice the walk speed, else Walk; a finished spline stands (AnimationData 0).
/// The picker reads the speed the mover actually carries, so the spline's run bit is not the
/// clip's selector — `SMSG_MONSTER_MOVE` sets it on every spline here while a patrol travels at
/// 2.5 yd/s, and the reference plays that as Walk. The local player's own picker uses the same
/// boundary (`crate::player`, `hs > 2.0 * 2.5`).
fn spline_gait(rec: &UnitRec) -> u32 {
    match rec.spline.as_ref() {
        Some(s) if s.running(std::time::Instant::now()) => {
            if s.speed() > 2.0 * VANILLA_WALK_SPEED {
                5
            } else {
                4
            }
        }
        // A free player moves by `MSG_MOVE_*`, never a server spline: its relayed flags word is
        // the same gait decision (`0x5fd100`'s `[9e8] & 0xf` gate, then Walk vs Run). Creatures
        // have no relay, so this arm answers 0 for them, as a finished spline does.
        _ => {
            let f = rec.move_flags;
            if f & MOVE_FLAG_ANY_MOVE != 0 {
                if f & MOVE_FLAG_WALK_MODE != 0 {
                    4
                } else {
                    5
                }
            } else {
                0
            }
        }
    }
}

/// `CreatureTemplate.type_flags` bit that refuses the wound flinch and the parry (`0x6125f0`).
const DO_NOT_PLAY_WOUND_ANIM: u32 = 0x8;

/// The victim's defense reaction (`$CPP`, `0x624a01` → `0x60ec00`): dodge, shield block, and a
/// parry picked by the mainhand's subclass through the LUT at `0x60ec98`, bailing with no clip on
/// anything else (`0x60ec3a`). `None` for a state that carries no defense.
fn defense_anim(victim_state: u32, main: Option<(u8, u8)>) -> Option<u16> {
    match victim_state {
        2 | 8 => Some(30), // DODGE / DEFLECTS → Dodge
        5 => Some(24),     // BLOCKS → ShieldBlock
        3 => match main {
            Some((2, sub)) => match sub {
                0 | 4 | 7 | 0xb | 0xe | 0xf => Some(21), // 1H family, misc, dagger
                1 | 5 | 8 | 0xc => Some(22),             // 2H family
                6 | 0xa | 0x11 => Some(23),              // polearm, staff, spear
                0xd => Some(20),                         // fist → ParryUnarmed
                _ => None,
            },
            _ => None, // empty or non-weapon mainhand: bail
        },
        _ => None,
    }
}

/// The victim's wound flinch (`0x60ea70`), by severity and engagement alone: a crit (`HitInfo &
/// 0x80`) CombatCritical, an engaged victim CombatWound, else StandWound.
fn wound_anim(hit_info: u32, engaged: bool) -> u16 {
    if hit_info & 0x80 != 0 {
        10
    } else if engaged {
        9
    } else {
        8
    }
}

/// Whether the wound takes the full body rather than the upper body (`0x60eae8`, `0x60eb9a`):
/// a ready stance under it, or StandWound on a unit that is neither moving nor mounted. The FFI
/// carries no ready stance (only the spline's gait), so the first clause cannot fire here.
fn wound_full_body(id: u16, base_anim: u32, moving: bool, mounted: bool) -> bool {
    matches!(base_anim, 25..=29) || (id == 8 && !mounted && !moving)
}

/// The victim's mainhand weapon `(class, subclass)` as the parry LUT reads it: a player's worn
/// entry through its template, a creature's `UNIT_VIRTUAL_ITEM_INFO[0]`.
fn victim_mainhand(sh: &Shared, guid: u64) -> Option<(u8, u8)> {
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let rec = units.get(&guid)?;
    if rec.kind == 4 {
        let entry = rec.fields.player_visible_item_entry(15).unwrap_or(0);
        let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
        let t = templates.get(&entry)?;
        Some((t.class as u8, t.subclass as u8))
    } else {
        rec.fields
            .unit_virtual_item_info(0)
            .filter(|&(class, _, _, _)| class != 0)
            .map(|(class, sub, _, _)| (class, sub))
    }
}

/// The inputs every wound entry reads: the victim's template entry, the gait the full-body test
/// needs, whether it is moving, whether it is mounted. `None` for a unit not streamed to us or a
/// corpse (`0x624552`: a lootable body shows neither flinch nor spurt).
///
/// Our own body is client-authoritative: the server never sends it a spline, so `UnitRec.spline`
/// stays empty while we walk and `spline_gait` would call us standing. The gait has to come from
/// our own movement input, the same Walk/Run split `player::anim` reads, or a moving wound takes
/// the whole body.
fn wound_context(sh: &Shared, victim: u64) -> Option<(u32, u32, bool, bool)> {
    let self_guid = sh.self_guid.load(Ordering::SeqCst);
    let self_moving = if victim == self_guid {
        let input = *sh.last_input.lock().unwrap_or_else(|e| e.into_inner());
        // The same committed-lower-body test `player::lower_body_committed` uses: any
        // forward/strafe/turn axis, not just a held key at speed.
        input.0.abs() > 0.01 || input.1.abs() > 0.01 || input.2.abs() > 0.01
    } else {
        false
    };
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let rec = units.get(&victim)?;
    if rec.fields.unit_is_dead() || rec.fields.unit_lootable() {
        return None;
    }
    let entry = rec
        .fields
        .raw_fields()
        .find(|(index, _)| *index == 3)
        .map(|(_, value)| value)
        .unwrap_or(0);
    let (gait, moving) = if victim == self_guid {
        (u32::from(self_moving) * 4, self_moving)
    } else {
        let gait = spline_gait(rec);
        (gait, gait != 0)
    };
    Some((entry, gait, moving, rec.fields.unit_mount_display_id() != 0))
}

/// Whether the victim is in combat, which picks CombatWound over StandWound (`0x60ea70`).
fn engaged(sh: &Shared, victim: u64) -> bool {
    sh.engaged
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&victim)
}

/// The template's `DO_NOT_PLAY_WOUND_ANIM` (`0x60ea9f`), which gates the animation only.
fn no_wound_anim(sh: &Shared, entry: u32) -> bool {
    sh.creatures
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .is_some_and(|t| t.type_flags & DO_NOT_PLAY_WOUND_ANIM != 0)
}

/// The impact leg's flinch (`0x6e8c89` → `0x60ea70(unit, 0)`): severity 0, so engagement alone
/// picks CombatWound over StandWound. `None` when the victim's template refuses it. The caller
/// holds the two `Spell.dbc` gates: Speed at or below 0 (`0x6e8159`, impacts not missiles) and
/// hostility 2 (`0x6ea280`, [`benilla_formats::SpellDisplay::is_harmful`]).
fn spell_wound(sh: &Shared, victim: u64) -> Option<(u16, bool)> {
    let (entry, base_anim, moving, mounted) = wound_context(sh, victim)?;
    if no_wound_anim(sh, entry) {
        return None;
    }
    let id = wound_anim(0, engaged(sh, victim));
    Some((id, wound_full_body(id, base_anim, moving, mounted)))
}

/// The one reaction clip a melee swing asks of its victim: the defense arm first (a defended hit
/// never flinches, `0x624552`), else the wound flinch, with the full-body choice. `None` when the
/// victim is dead, the template refuses it, or the swing dealt no damage.
fn victim_reaction(sh: &Shared, s: &AttackerState) -> Option<(u16, bool)> {
    let (entry, base_anim, moving, mounted) = wound_context(sh, s.victim)?;
    let no_wound = no_wound_anim(sh, entry);
    if let Some(anim) = defense_anim(s.victim_state, victim_mainhand(sh, s.victim)) {
        // The flag refuses only the parry (`0x60ec1f`); dodge and block are ungated.
        if s.victim_state == 3 && no_wound {
            return None;
        }
        // `0x60ec00` goes through the unit's animation request, whose mask rule
        // (`0x5fe6a1`) puts an upper-body id on the key bone only while the unit turns,
        // moves or is not standing: a still, unmounted victim takes the whole body.
        return Some((anim, !moving && !mounted));
    }
    if !matches!(s.victim_state, 1 | 4) || s.damage == 0 || no_wound {
        return None;
    }
    let id = wound_anim(s.hit_info, engaged(sh, s.victim));
    Some((id, wound_full_body(id, base_anim, moving, mounted)))
}

/// The melee spurt's inputs (`0x624530` → `0x625010`): the client's gate (`HitInfo & 0x2`,
/// damage, victim state 1 or 4), front/back by where the attacker stands, and the crushing
/// `0x2000` bit for the large row. Returns `(display id, attach 15 front / 16 back, large)`.
fn melee_blood(sh: &Shared, s: &AttackerState) -> Option<(i32, u8, bool)> {
    if s.hit_info & 0x2 == 0 || s.damage == 0 || !matches!(s.victim_state, 1 | 4) {
        return None;
    }
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let victim = units.get(&s.victim)?;
    if victim.fields.unit_lootable() {
        return None;
    }
    let display = victim.fields.unit_displayid().unwrap_or(0);
    if display == 0 {
        return None;
    }
    // The sign of `victimForward · (attackerPos − victimPos)`; an unresolved attacker counts
    // as front, as the app's `blood.rs` does.
    let (vpos, facing) = effective_pose(victim);
    let front = units
        .get(&s.attacker)
        .map(|a| {
            let (apos, _) = effective_pose(a);
            facing.cos() * (apos[0] - vpos[0]) + facing.sin() * (apos[1] - vpos[1]) >= 0.0
        })
        .unwrap_or(true);
    Some((
        display,
        if front { 15 } else { 16 },
        s.hit_info & 0x2000 != 0,
    ))
}

fn unit_row(guid: u64, rec: &UnitRec) -> BnNetUnit {
    let f = &rec.fields;
    let (pos, facing) = effective_pose(rec);
    // Player appearance bytes; creatures leave all of this zero.
    let bytes0 = f.unit_bytes_0().unwrap_or(0);
    let pb = f.player_bytes().unwrap_or(0);
    let pb2 = f.player_bytes_2().unwrap_or(0);
    // `OBJECT_FIELD_ENTRY` = descriptor index 3. A creature's template answers
    // the target frame's name/rank; a player has no such row.
    let entry = f
        .raw_fields()
        .find(|(index, _)| *index == 3)
        .map(|(_, value)| value)
        .unwrap_or(0);
    let template = shared()
        .creatures
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .cloned();
    BnNetUnit {
        guid,
        kind: rec.kind,
        level: f.unit_level().unwrap_or(0),
        // A gameobject's look never rides `UNIT_FIELD_DISPLAYID`: the reference
        // reads `GAMEOBJECT_DISPLAYID` for kind 5 (`live_display.rs`). A corpse reads
        // `CORPSE_FIELD_DISPLAY_ID`, which is why `Interface\Corpses\` is absent from the
        // patch chain: the body is an ordinary `CreatureDisplayInfo` model (`0x5d6ce0`).
        display_id: if rec.kind == 5 {
            f.gameobject_displayid().unwrap_or(0)
        } else if rec.kind == 7 {
            i32::try_from(f.corpse_display_id().unwrap_or(0)).unwrap_or(0)
        } else {
            f.unit_displayid().unwrap_or(0)
        },
        health: f.unit_health().unwrap_or(0),
        max_health: f.unit_max_health().unwrap_or(0),
        target: f.unit_target().unwrap_or(0),
        mount: f.unit_mount_display_id(),
        // A corpse carries no `UNIT_FIELD_HEALTH`: its object type is its death, and the host's
        // death-pose latch keys on this bit.
        dead: (f.unit_is_dead() || rec.kind == 7) as u8,
        x: pos[0],
        y: pos[1],
        z: pos[2],
        facing,
        race: (bytes0 & 0xff) as u8,
        sex: ((bytes0 >> 16) & 0xff) as u8,
        skin: (pb & 0xff) as u8,
        face: ((pb >> 8) & 0xff) as u8,
        hair: ((pb >> 16) & 0xff) as u8,
        hair_color: ((pb >> 24) & 0xff) as u8,
        facial: (pb2 & 0xff) as u8,
        // Equipment slots are only broadcast for players; each visible entry is
        // an item template the server answers with its display id.
        visible_display: {
            let displays = shared()
                .item_displays
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::array::from_fn(|i| {
                if rec.kind != 4 {
                    return 0;
                }
                let entry = f.player_visible_item_entry(i as u8).unwrap_or(0);
                displays.get(&entry).copied().unwrap_or(0)
            })
        },
        // Template entry (OBJECT_FIELD_ENTRY) plus the creature name/rank once
        // the query answers; players have no creature template, so both stay 0.
        entry,
        rank: template.as_ref().map(|t| t.rank).unwrap_or(0),
        creature_type: template.as_ref().map(|t| t.creature_type).unwrap_or(0),
        name: {
            let mut buf = [0 as c_char; 64];
            if let Some(t) = &template {
                for (dst, src) in buf.iter_mut().zip(t.name.as_bytes().iter().take(63)) {
                    *dst = *src as c_char;
                }
            }
            buf
        },
        // Gait straight off the server's spline: a live spline plays Run when it
        // carried `SPLINEFLAG_RUNMODE`, else Walk (`MOVEFLAG_WALK_MODE`); once
        // the spline's duration is over the unit has arrived and stands. This is
        // the same source the Bevy client's gait picker reads (`Spline::speed`
        // exists for it), so the host only mirrors an id, it never guesses one.
        // A dead unit whose dynamic flags still carry bit 0 (lootable, `0x600680`'s
        // input): the corpse sparkle lives until the server clears the bit after
        // the loot is emptied.
        lootable: (f.unit_is_dead() && f.unit_lootable()) as u8,
        // A remote looter kneels (50) while `UNIT_FLAG_LOOTING` is set with
        // `UNIT_FLAG_LOOT_SUPPRESS` clear (`0x6126db`/`0x612710`), on top of the
        // standing gait only: any direction outranks the kneel.
        anim: {
            let gait = spline_gait(rec);
            let flags = f.unit_flags();
            let mf = rec.move_flags;
            if mf & MOVE_FLAG_FALLING != 0 {
                // The reference's Special picker (`0x5fd8e8`): Fall (40) once FALLINGFAR
                // latches, else JumpStart (37) then the Jump hang (38) for a launched jump; a
                // step-off keeps its gait. Our own body's jump is the local mover's.
                if mf & MOVE_FLAG_FALLING_FAR != 0 {
                    40
                } else if let Some(arc) = rec.jump_arc {
                    let ms = arc.t0.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    if ms < JUMP_START_CLIP_MS {
                        37
                    } else {
                        38
                    }
                } else {
                    gait
                }
            } else if gait == 0
                && flags & UNIT_FLAG_LOOTING != 0
                && flags & UNIT_FLAG_LOOT_SUPPRESS == 0
            {
                50
            } else if gait == 0 {
                // `0x5fd550`: a still unit holds the pose in `UNIT_FIELD_BYTES_1` byte 0.
                // Sit 97, Sleep 100, Kneel 115; the chair lows/mids/highs are 102/103/104.
                // Movement outranks the pose, which is why this sits under `gait == 0`.
                match f.unit_stand_state() {
                    1 => 97,
                    3 => 100,
                    4 => 102,
                    5 => 103,
                    6 => 104,
                    8 => 115,
                    _ => gait,
                }
            } else {
                gait
            }
        },
        npc_flags: f.unit_npc_flags(),
        // The reference places a GameObject by its placement quaternion, never the movement
        // block's facing: a plaque's model is authored upright and only this rotation lays it
        // against the wall (`net/motion.rs`, across the boundary).
        quat: if rec.kind == 5 {
            f.gameobject_rotation().unwrap_or([0.0; 4])
        } else {
            [0.0; 4]
        },
        // The reference's render scale: a GameObject is drawn at `OBJECT_FIELD_SCALE_X`, its
        // template `size` (the "Archbishop Alonsus Faol" plaque is 1.7). At 1.0 it sits
        // undersized inside the recess cut for it.
        scale: if rec.kind == 5 {
            f.object_scale_x().unwrap_or(1.0)
        } else {
            1.0
        },
    }
}

/// Drop the tracked objects, e.g. after leaving the world.
#[no_mangle]
pub extern "C" fn bn_net_units_clear() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let sh = shared();
    clear_bank(sh);
    clear_trade(sh);
    clear_duel(sh);
    clear_loot_rolls(sh);
    sh.units.lock().unwrap_or_else(|e| e.into_inner()).clear();
    clear_self_ride();
    *sh.player.lock().unwrap_or_else(|e| e.into_inner()) = None;
    1
}

/// Fill `out` with one quest template (title, objectives, details). Returns 0
/// until the server answers the log's query.
#[no_mangle]
pub extern "C" fn bn_net_quest_info(quest_id: u32, out: *mut BnNetQuestInfo) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() || quest_id == 0 {
        return 0;
    }
    let sh = shared();
    let quests = sh.quests.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = quests.get(&quest_id) else {
        return 0;
    };
    let mut row = BnNetQuestInfo {
        quest_id,
        level: q.level,
        zone: q.zone,
        money: q.money,
        flags: q.flags,
        ..Default::default()
    };
    copy_name(&mut row.title, &q.title);
    copy_name(&mut row.objectives, &q.objectives);
    copy_name(&mut row.details, &q.details);
    unsafe { *out = row };
    1
}

/// Learned spells in book order.
#[no_mangle]
pub extern "C" fn bn_net_spell_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .spells
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len() as u32
}

/// The spell id at `index`; 0 when out of range.
#[no_mangle]
pub extern "C" fn bn_net_spell(index: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    let sh = shared();
    let book = sh.spells.lock().unwrap_or_else(|e| e.into_inner());
    book.get(index as usize).copied().unwrap_or(0)
}

/// Occupied action-bar slots, sorted by slot index.
#[no_mangle]
pub extern "C" fn bn_net_action_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    shared()
        .actions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len() as u32
}

/// One action-bar slot (`slot`, `kind` 0 spell/0x40 macro/0x80 item, `action`).
#[no_mangle]
pub extern "C" fn bn_net_action(index: u32, out: *mut BnNetAction) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let sh = shared();
    let slots = sh.actions.lock().unwrap_or_else(|e| e.into_inner());
    let Some((slot, kind, action)) = slots.get(index as usize) else {
        return 0;
    };
    let row = BnNetAction {
        slot: *slot,
        kind: *kind,
        action: *action,
    };
    unsafe { *out = row };
    1
}

/// An active cast by `caster` (0 = the local player). Returns 1 with the
/// elapsed/duration split the host fills a cast bar with, 0 when idle. Stale
/// entries (missed GO) expire after their duration plus a second.
#[no_mangle]
pub extern "C" fn bn_net_cast_state(caster: u64, out: *mut BnNetCast) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() {
        return 0;
    }
    let sh = shared();
    let guid = if caster != 0 {
        caster
    } else {
        sh.self_guid.load(Ordering::SeqCst)
    };
    let mut casts = sh.casts.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = casts.get(&guid) else {
        return 0;
    };
    let elapsed = c.started.elapsed();
    let dur = c.duration_ms as u64;
    if elapsed.as_millis() as u64 > dur + 1000 {
        casts.remove(&guid);
        return 0;
    }
    let row = BnNetCast {
        caster: guid,
        spell_id: c.spell_id,
        duration_ms: c.duration_ms,
        elapsed_ms: (elapsed.as_millis() as u64).min(dur) as u32,
        target: c.target,
    };
    unsafe { *out = row };
    1
}

/// Occupied inventory slots (equipment 0..18, backpack, equipped bags).
#[no_mangle]
pub extern "C" fn bn_net_inv_count() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    inventory_rows(shared()).len() as u32
}

/// Fill up to `cap` inventory rows; returns how many were written. The row's
/// `bag`/`slot` feed `bn_net_send` kinds 11/12 unchanged.
#[no_mangle]
pub extern "C" fn bn_net_inv(out: *mut BnNetInvItem, cap: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() || cap == 0 {
        return 0;
    }
    let rows = inventory_rows(shared());
    let n = rows.len().min(cap as usize);
    unsafe {
        std::ptr::copy_nonoverlapping(rows.as_ptr(), out, n);
    }
    n as u32
}

/// Fill `out` with one item template (name, quality, slot family). Returns 1
/// once the server has answered the entry's query.
#[no_mangle]
pub extern "C" fn bn_net_item_info(entry: u32, out: *mut BnNetItemInfo) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NET);
    if out.is_null() || entry == 0 {
        return 0;
    }
    let sh = shared();
    let templates = sh.item_templates.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_) = templates.get(&entry) else {
        return 0;
    };
    let row = item_info_row(entry, &templates);
    unsafe { *out = row };
    1
}

#[cfg(test)]
mod tests {
    use super::{
        attack_sends_swing, auto_equip_slots, clear_swing_refusal, defense_anim, equip_destination,
        find_equip_slot, is_melee_hand, latch_swing_refusal, main_hand_class, row_pos_for_wire,
        shield_leaves_hand, swing_anim_main, take_due_swing_refusal, wire_pos_for_row, wound_anim,
        wound_full_body, BAG_EQUIPPED, BAG_PLAYER_INVENTORY,
    };

    /// The ready-pose table (`0x5fcdc0`) behind the shield rule: a class 2 weapon that
    /// stands Ready1H/2H/2HL is a melee hand; a bow, gun, thrown weapon, wand, fishing
    /// pole, any other class, or an empty hand stands ReadyUnarmed (25).
    #[test]
    fn a_hand_stands_armed_only_with_a_melee_weapon() {
        for sc in [
            0x0, 0x1, 0x4, 0x5, 0x6, 0x7, 0x8, 0xa, 0xb, 0xc, 0xd, 0xe, 0xf, 0x11,
        ] {
            assert!(
                is_melee_hand(0x1234, 2, sc),
                "subclass {sc:#x} stands armed"
            );
        }
        for sc in [0x2, 0x3, 0x9, 0x10, 0x12, 0x13, 0x14] {
            assert!(
                !is_melee_hand(0x1234, 2, sc),
                "subclass {sc:#x} stands unarmed"
            );
        }
        assert!(!is_melee_hand(0x1234, 4, 0x0), "armor never arms the hand");
        assert!(!is_melee_hand(0, 2, 0x7), "an empty hand has no display");
    }

    /// A drawn shield leaves the hand only behind an unarmed stance; the stowed and
    /// ranged bytes already place it at its sheath point through the item's own sheath
    /// type, so only the drawn byte reaches this question.
    #[test]
    fn a_drawn_shield_leaves_an_unarmed_hand() {
        assert!(
            shield_leaves_hand(Some(1), true, false),
            "drawn shield, bare main hand"
        );
        assert!(
            !shield_leaves_hand(Some(1), true, true),
            "a sword keeps the shield in hand"
        );
        assert!(!shield_leaves_hand(Some(0), true, false), "stowed");
        assert!(!shield_leaves_hand(Some(2), true, false), "ranged drawn");
        assert!(
            !shield_leaves_hand(None, true, false),
            "no field, no override"
        );
        assert!(
            !shield_leaves_hand(Some(1), false, false),
            "no shield, nothing to move"
        );
    }

    /// The attack lock (`+0xc48`) survives a stop, so a start re-issued before the
    /// `SMSG_ATTACKSTOP` echo sends no swing (`0x5ecb70`): hammering the attack key
    /// stops and stops again rather than restarting the swing on every press. Only a
    /// stop in flight re-arms it — the target switch's stop-then-swing (`0x4936a3`).
    #[test]
    fn a_locked_attack_sends_no_second_swing() {
        assert!(
            !attack_sends_swing(0x42, false),
            "locked and no stop: nothing goes out"
        );
        assert!(
            attack_sends_swing(0x42, true),
            "the switch's stop in flight re-arms"
        );
        assert!(attack_sends_swing(0, false), "an idle player swings");
        assert!(
            attack_sends_swing(0, true),
            "a stop on nothing still lets the start send"
        );
    }

    /// A one-handed weapon reaches the off hand only for a dual wielder, as
    /// `Player::FindEquipSlot` gives it; every other type keeps the client's own map.
    #[test]
    fn an_offhand_weapon_needs_dual_wield() {
        assert_eq!(auto_equip_slots(13, false, true), vec![16, 17]);
        assert_eq!(auto_equip_slots(13, false, false), vec![16]);
        assert_eq!(auto_equip_slots(17, false, false), vec![16]);
        assert_eq!(auto_equip_slots(14, false, false), vec![17]);
    }

    /// The wire seat a player-array source names maps back to the row: worn 0..18 stays, the
    /// backpack's 23..38 is row bag 0 slot 0..15, and a worn bag's own slot is unchanged.
    #[test]
    fn a_wire_position_maps_back_to_its_row() {
        assert_eq!(row_pos_for_wire(BAG_EQUIPPED, 4), (BAG_EQUIPPED, 4));
        assert_eq!(row_pos_for_wire(BAG_EQUIPPED, 23), (0, 0));
        assert_eq!(row_pos_for_wire(BAG_EQUIPPED, 38), (0, 15));
        assert_eq!(row_pos_for_wire(19, 3), (19, 3));
    }

    /// The row's backpack (bag 0) is the player array's 23..38 on the wire, and a worn item or a
    /// bag item already carries its wire address.
    #[test]
    fn a_row_maps_to_its_wire_position() {
        assert_eq!(wire_pos_for_row(0, 0), (BAG_PLAYER_INVENTORY, 23));
        assert_eq!(wire_pos_for_row(0, 5), (BAG_PLAYER_INVENTORY, 28));
        assert_eq!(wire_pos_for_row(0, 15), (BAG_PLAYER_INVENTORY, 38));
        assert_eq!(wire_pos_for_row(BAG_EQUIPPED, 4), (BAG_EQUIPPED, 4));
        assert_eq!(wire_pos_for_row(19, 3), (19, 3));
        assert_eq!(wire_pos_for_row(22, 35), (22, 35));
    }

    /// A failed `CMSG_AUTOEQUIP_ITEM` becomes a swap to this slot: the first empty candidate of
    /// the template's mask, the first when every candidate is worn, and the ammo seat (live 0)
    /// when the item is a projectile.
    #[test]
    fn an_equip_lands_in_its_first_empty_candidate() {
        assert_eq!(equip_destination(&[11, 12], |live| live == 11), Some(12));
        assert_eq!(equip_destination(&[11, 12], |_| true), Some(11));
        assert_eq!(equip_destination(&[0], |_| true), Some(0));
        assert_eq!(equip_destination(&[], |_| false), None);
    }

    /// The masks the destination is picked from: rings and trinkets fill both seats, the ranged
    /// types swap places with the relic's, and a bag's seats are the worn bag slots.
    #[test]
    fn the_equip_masks_name_the_reference_slots() {
        assert_eq!(find_equip_slot(11, false), vec![11, 12]);
        assert_eq!(find_equip_slot(13, false), vec![16, 17]);
        assert_eq!(find_equip_slot(15, false), vec![18]);
        assert_eq!(find_equip_slot(15, true), Vec::<u8>::new());
        assert_eq!(find_equip_slot(28, true), vec![18]);
        assert_eq!(find_equip_slot(24, false), vec![0]);
        assert_eq!(find_equip_slot(18, false), vec![20, 21, 22, 23]);
        assert_eq!(find_equip_slot(0, false), Vec::<u8>::new());
    }

    /// The same rows benilla-app's `select::tests` pins: the reference's `swing_anim_main` table,
    /// so the host's swing clip is the one the real client plays for that weapon.
    #[test]
    fn swing_anim_main_matches_the_reference_table() {
        assert_eq!(swing_anim_main(2, 7), 17); // 1H sword
        assert_eq!(swing_anim_main(2, 5), 18); // 2H mace
        assert_eq!(swing_anim_main(2, 0xa), 19); // staff
        assert_eq!(swing_anim_main(2, 0x14), 19); // fishing pole
        assert_eq!(swing_anim_main(2, 0xf), 85); // dagger stabs, not Attack1H
        assert_eq!(swing_anim_main(2, 0xd), 16); // fist swings unarmed
        assert_eq!(swing_anim_main(2, 2), 16); // bow in melee swings unarmed
        assert_eq!(swing_anim_main(4, 6), 16); // non-weapon class
        assert_eq!(swing_anim_main(0, 0), 16); // no virtual item at all
    }

    /// The clip rides the worn entry, so a drawn weapon whose own update object
    /// left the stream still swings Attack1H; only a body with no worn entry
    /// falls back to the item object's row.
    #[test]
    fn the_swing_clip_follows_the_worn_entry() {
        assert_eq!(main_hand_class(Some((2, 7)), None), (2, 7));
        assert_eq!(main_hand_class(None, Some((2, 5))), (2, 5));
        assert_eq!(main_hand_class(Some((2, 7)), Some((4, 0))), (2, 7));
        assert_eq!(main_hand_class(None, None), (0, 0));
    }

    /// `0x5ec950`: a latched refusal is due at once, repeats only after the 4 s
    /// re-arm (`0x5ec9b6`), and a landed swing clears it (`0x5ecdb0(0)`).
    #[test]
    fn a_refusal_line_shows_once_then_rearms() {
        clear_swing_refusal();
        assert_eq!(take_due_swing_refusal(), None);
        latch_swing_refusal(2);
        assert_eq!(take_due_swing_refusal(), Some(2));
        assert_eq!(take_due_swing_refusal(), None, "re-armed four seconds out");
        clear_swing_refusal();
        assert_eq!(take_due_swing_refusal(), None);
    }

    /// The victim's defense clip (`0x60ec00`): dodge and deflect, shield block, and the
    /// parry chosen from the mainhand subclass through the LUT at `0x60ec98`.
    #[test]
    fn a_defended_hit_plays_its_own_reaction() {
        assert_eq!(defense_anim(2, None), Some(30)); // DODGE
        assert_eq!(defense_anim(8, None), Some(30)); // DEFLECTS
        assert_eq!(defense_anim(5, None), Some(24)); // BLOCKS
        assert_eq!(defense_anim(3, Some((2, 7))), Some(21)); // 1H sword parries
        assert_eq!(defense_anim(3, Some((2, 5))), Some(22)); // 2H mace
        assert_eq!(defense_anim(3, Some((2, 6))), Some(23)); // staff
        assert_eq!(defense_anim(3, Some((2, 0xd))), Some(20)); // fist: ParryUnarmed
        assert_eq!(defense_anim(3, Some((4, 6))), None); // not a weapon: no clip
        assert_eq!(defense_anim(3, None), None);
        assert_eq!(defense_anim(1, None), None); // a landed hit carries no defense
    }

    /// The wound flinch (`0x60ea70`) is picked by severity alone: a crit, an engaged victim,
    /// else the standing wound.
    #[test]
    fn the_wound_flinch_follows_severity_and_engagement() {
        assert_eq!(wound_anim(0x80, false), 10); // CombatCritical
        assert_eq!(wound_anim(0, true), 9); // CombatWound
        assert_eq!(wound_anim(0, false), 8); // StandWound
    }

    /// The full-body choice (`0x60eb9a`): StandWound takes the whole body only on a unit that
    /// stands still and is not mounted; the moving wound clips are upper-body only.
    #[test]
    fn only_a_still_standing_wound_takes_the_whole_body() {
        assert!(wound_full_body(8, 0, false, false));
        assert!(!wound_full_body(8, 4, true, false)); // walking
        assert!(!wound_full_body(8, 0, false, true)); // mounted
        assert!(!wound_full_body(9, 0, false, false)); // CombatWound stays upper-body
        assert!(wound_full_body(9, 27, false, false)); // a ready stance takes it all
    }
}

/// The two server-pushed error-frame messages: `SMSG_NOTIFICATION` (`0x1cb`, handler `0x401800`)
/// and `SMSG_AREA_TRIGGER_MESSAGE` (`0x2b8`, arm `0x48f8ff` of `0x48f690`) both go through
/// `DisplayError` (`0x4945b0`) — kind 1 red and kind 0 yellow — and never into a chat frame.
#[cfg(test)]
mod notification_tests {
    use super::*;

    /// Both tests drain the process-wide event queue.
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_notification_is_a_red_line_and_a_trigger_refusal_a_yellow_one() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sh = shared();
        take_chat_events();
        handle_packet(
            &ServerPacket::Notification {
                text: "You are now in Ghost mode.".to_string(),
            },
            sh,
        );
        handle_packet(
            &ServerPacket::AreaTriggerMessage {
                text: "You can't enter there while dead.".to_string(),
            },
            sh,
        );
        assert_eq!(
            take_chat_events(),
            vec![
                (
                    "UI_ERROR_MESSAGE".to_string(),
                    vec![ScriptValue::Str("You are now in Ghost mode.".to_string())]
                ),
                (
                    "UI_INFO_MESSAGE".to_string(),
                    vec![ScriptValue::Str(
                        "You can't enter there while dead.".to_string()
                    )]
                ),
            ]
        );
    }
}
