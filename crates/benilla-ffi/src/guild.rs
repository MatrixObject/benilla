//! The guild registrar, the charter and the tabard designer for the render host, ported from
//! `crates/benilla-app/src/ui_petition` and `crates/benilla-app/src/ui_tabard.rs`.
//!
//! Both windows are opened by the server, not by a client verb: a registrar's gossip option answers
//! `SMSG_PETITION_SHOWLIST` (`0x5eeb80`) and a tabard vendor's answers `MSG_TABARDVENDOR_ACTIVATE`
//! (`0x5e70c0` → `0x4f5840`). The reference's interact-NPC latch has no counterpart here, so each
//! window owns its own guid cell, as the mailbox does.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use benilla_protocol::messages::{
    petition_result, GuildQueryResponse, PetitionQueryResponse, PetitionRename, PetitionShowList,
    PetitionShowSignatures, PetitionSignResults,
};
use benilla_ui::script::{
    PetitionRecordView, PetitionRequest, PetitionState as VmPetition, TabardHost, TabardIntent,
    UiScript, PETITION_TYPE_CHARTER, PETITION_TYPE_PETITION, TABARD_COUNTS, TABARD_CREATION_COST,
};

use crate::net::{self, Cmd};
use crate::ui_feed;

/// `UNIT_NPC_FLAGS` bits 9 and 10 (`cursor_mode.rs::npc_flags`), both of which the showlist handler
/// requires on its NPC (`0x5eec33`, `0x5eec3b`).
const REGISTRAR_NPC_FLAGS: u32 = 0x200 | 0x400;

/// One composed line: a `GlobalStrings` key and the `%s` fill some rows take. Surfaced on the kind
/// the message catalog names, which is why a plain key and a `_S` row cannot share a type.
#[derive(Clone, PartialEq, Eq)]
enum Line {
    Key(&'static str),
    Name(&'static str, String),
}

impl Line {
    fn key(&self) -> &'static str {
        match self {
            Line::Key(k) | Line::Name(k, _) => k,
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Line::Key(_) => None,
            Line::Name(_, name) => Some(name),
        }
    }
}

/// The charter the petition window is showing, from `SMSG_PETITION_SHOW_SIGNATURES`.
struct OpenCharter {
    /// The charter item's guid, the handle every verb in the family takes.
    item: u64,
    /// The packet's owner; the close's decline test reads it.
    owner: u64,
    petition_id: u32,
    /// In wire order; names resolve at feed time, so a late name repaints without a packet.
    signers: Vec<u64>,
}

/// One petition's record, from `SMSG_PETITION_QUERY_RESPONSE`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Record {
    /// The record's owner, not the packet's: `GetPetitionInfo`'s `isOriginator` compares against it
    /// (`0x4f447a`), as does `CanSignPetition`'s owner refusal.
    owner: u64,
    name: String,
    body_text: String,
    /// Signatures required (`min_signatures`), signed as the binding pushes it.
    required: i32,
    /// `flags` bit 0, set for a guild charter: picks `GetPetitionInfo`'s first return and gates
    /// `CanSignPetition`'s guild-member and full-list refusals.
    is_charter: bool,
    /// The record landed, as opposed to the placeholder a rename echo writes.
    answered: bool,
}

#[derive(Default)]
struct Session {
    /// `[0xbdceb0]`: the registrar's NPC, and `[0xbdce2c]`-ish its price.
    registrar_npc: Option<u64>,
    registrar_cost: u32,
    /// What the feed last announced, so `GUILD_REGISTRAR_SHOW` rides an edge.
    fed_registrar: Option<u64>,
    /// A successful turn-in's bare `GUILD_REGISTRAR_CLOSED`, queued for the feed (`0x5ef166`).
    registrar_closed_event: bool,
    lines: Vec<Line>,

    /// The open charter and its record cache, keyed by the server's petition id.
    open: Option<OpenCharter>,
    records: HashMap<u32, Record>,
    asked: HashSet<u32>,
    /// `[0xbdce1c]`: our own sign is outstanding, which gates the close's decline leg (`0x4f3f89`).
    signing: bool,
    fed_charter: Option<u64>,
    fed_record: Option<Record>,
    fed_signers: Vec<Option<String>>,

    /// The tabard designer: `[0xbdcee8]` and the save latch `[0xc4d780]`.
    tabard_npc: Option<u64>,
    save_pending: bool,
    tabard_open_event: bool,
    tabard_pending_events: u32,
    /// The design our own body wears while the designer is open, for the host's 3D preview.
    design: Option<[i32; 5]>,
    /// Our guild's cached emblem record, and which guild id it answers for.
    guild_record: Option<[i32; 5]>,
    guild_record_id: u32,
    guild_record_asked: u32,
    /// Whether the feed last pushed this host, for `TABARD_CANSAVE_CHANGED`.
    fed_host: Option<TabardHost>,
}

fn state() -> &'static Mutex<Session> {
    static SESSION: OnceLock<Mutex<Session>> = OnceLock::new();
    SESSION.get_or_init(|| Mutex::new(Session::default()))
}

/// Peek a cached player name, asking the server once on a miss.
fn resolve(guid: u64) -> Option<String> {
    match net::ui_player_name(guid) {
        Some(name) => Some(name),
        None => {
            net::ask_player_name(guid);
            None
        }
    }
}

/// The session's end, with no events: the VM goes with it.
pub(crate) fn clear_session() {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    *s = Session::default();
}

// ── Inbound ──────────────────────────────────────────────────────────────────────────────────

/// `SMSG_PETITION_SHOWLIST` (`0x5eeb80`): the registrar opens only past the two gates, and the
/// feed's edge then fires `GUILD_REGISTRAR_SHOW` (`0x4f5003`).
pub(crate) fn on_show_list(list: PetitionShowList) {
    let flags = net::ui_unit(list.npc).map(|u| u.fields.unit_npc_flags());
    if flags.is_none_or(|f| f & REGISTRAR_NPC_FLAGS != REGISTRAR_NPC_FLAGS) {
        net::push_event(format!("guild|showlist|{:#x}|no-registrar-flags", list.npc));
        return;
    }
    if list.entries.first().is_none_or(|e| e.entry_flags & 1 == 0) {
        net::push_event("guild|showlist|entry0-hidden".to_string());
        return;
    }
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.registrar_npc = Some(list.npc);
    s.registrar_cost = list.entries[0].charter_cost as u32;
}

/// `SMSG_PETITION_SHOW_SIGNATURES`: our charter or one offered to us. An ignored owner suppresses
/// the whole update, silently (`0x5eeefe`-`0x5eef0b`).
pub(crate) fn on_show_signatures(sigs: PetitionShowSignatures) {
    if crate::social::is_ignored(sigs.owner) {
        return;
    }
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.open = Some(OpenCharter {
        item: sigs.item,
        owner: sigs.owner,
        petition_id: sigs.petition_id,
        signers: sigs.signatures.into_iter().map(|p| p.signer).collect(),
    });
    ask_record(&mut s, sigs.petition_id, sigs.item);
}

/// `SMSG_PETITION_QUERY_RESPONSE`: the record cache fill.
pub(crate) fn on_query_response(resp: PetitionQueryResponse) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.asked.remove(&resp.petition_id);
    s.records.insert(
        resp.petition_id,
        Record {
            owner: resp.owner,
            name: resp.name,
            body_text: resp.body_text,
            required: resp.min_signatures as i32,
            is_charter: resp.flags & 1 != 0,
            answered: true,
        },
    );
}

/// `SMSG_PETITION_SIGN_RESULTS`: signer and owner get identical copies, told apart by the player
/// guid (`0x5eefee`). Another's signature is appended, result unread (`0x4f41c0`); ours prints its
/// line, clears the latch, and on success closes the window (`0x5ef037`).
pub(crate) fn on_sign_results(results: PetitionSignResults) {
    let me = net::ui_self_guid();
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if results.player != me {
        if let Some(open) = s.open.as_mut().filter(|o| o.item == results.item) {
            if !open.signers.contains(&results.player) {
                open.signers.push(results.player);
            }
            // The owner's line needs the name already cached (`0x4f42f6`); on a miss the client
            // bumps its pending-name counter and says nothing.
            if let Some(name) = resolve(results.player) {
                s.lines.push(Line::Name("ERR_PETITION_SIGNED_S", name));
            }
        }
        return;
    }
    s.signing = false;
    if let Some(key) = my_sign_line(results.result) {
        s.lines.push(Line::Key(key));
    }
    if results.result == petition_result::OK {
        s.open = None;
    }
}

/// The line `SMSG_PETITION_SIGN_RESULTS` prints when we signed (the switch at `0x5eeff5`).
fn my_sign_line(result: u32) -> Option<&'static str> {
    Some(match result {
        petition_result::OK => "ERR_PETITION_SIGNED",
        petition_result::ALREADY_SIGNED => "ERR_PETITION_ALREADY_SIGNED",
        petition_result::ALREADY_IN_GUILD => "ERR_PETITION_IN_GUILD",
        petition_result::CANT_SIGN_OWN => "ERR_PETITION_CREATOR",
        petition_result::NOT_SERVER => "ERR_PETITION_NOT_SAME_SERVER",
        // `NEED_MORE` (4) and >= 6: the default arm, debug console only (`0x63cb50`).
        _ => return None,
    })
}

/// The line `SMSG_TURN_IN_PETITION_RESULTS` prints; success prints nothing (`0x5ef166`).
fn turn_in_line(result: u32) -> Option<&'static str> {
    Some(match result {
        petition_result::ALREADY_IN_GUILD => "ERR_PETITION_IN_GUILD",
        petition_result::NEED_MORE => "ERR_PETITION_NOT_ENOUGH_SIGNATURES",
        _ => return None,
    })
}

/// `SMSG_TURN_IN_PETITION_RESULTS`: success prints nothing and fires `GUILD_REGISTRAR_CLOSED` bare
/// (`0x5ef166`), leaving the cell for the frame's `OnHide`; the charter's window closes too, since
/// the server destroyed the item.
pub(crate) fn on_turn_in_results(result: u32) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if result != petition_result::OK {
        if let Some(key) = turn_in_line(result) {
            s.lines.push(Line::Key(key));
        }
        return;
    }
    s.open = None;
    s.registrar_closed_event = true;
}

/// `MSG_PETITION_DECLINE` inbound: a line only if the decliner's name is already cached, with no
/// query or retry (`0x5ef12a`/`0x5ef139`).
pub(crate) fn on_declined(player: u64) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(name) = net::ui_player_name(player) {
        s.lines.push(Line::Name("ERR_PETITION_DECLINED_S", name));
    }
}

/// `MSG_PETITION_RENAME` inbound: the echo's name overwrites the cached title in place, with no
/// re-query (`0x5ef292`, which then fires `PETITION_SHOW`).
pub(crate) fn on_renamed(rename: PetitionRename) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(id) = s
        .open
        .as_ref()
        .filter(|o| o.item == rename.item)
        .map(|o| o.petition_id)
    else {
        return;
    };
    s.records
        .entry(id)
        .and_modify(|r| r.name = rename.name.clone())
        .or_insert(Record {
            name: rename.name.clone(),
            ..Default::default()
        });
}

/// `MSG_TABARDVENDOR_ACTIVATE` (`0x5e70c0` → `0x4f5840`): the cell first, then `OPEN_TABARD_FRAME`.
/// With the designer already open on another vendor the reference's latch closes it and it reopens
/// (`0x493310`); here a reopen on the same vendor stays silent and a different one runs the close.
pub(crate) fn on_tabard_activate(npc: u64) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if s.tabard_npc == Some(npc) {
        return;
    }
    s.tabard_npc = Some(npc);
    s.tabard_open_event = true;
}

/// The close core `0x4f58a0`, run when the designer holds the cell: the cell clears and
/// `CLOSE_TABARD_FRAME` fires.
fn tabard_close_core(s: &mut Session, script: &mut UiScript) {
    if s.tabard_npc.take().is_none() {
        return;
    }
    s.design = None;
    s.save_pending = false;
    s.tabard_pending_events = 0;
    script.fire_event("CLOSE_TABARD_FRAME", vec![]);
}

/// `MSG_SAVE_GUILD_EMBLEM` inbound (`0x5e715f`): the row's line, the latch cleared, and on failure
/// a re-fire of `TABARD_SAVE_PENDING`. Success evicts our guild's cached record so the next read
/// re-queries it.
pub(crate) fn on_save_emblem(result: u32) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.save_pending = false;
    if let Some(Some(key)) = usize::try_from(result)
        .ok()
        .and_then(|i| benilla_protocol::messages::GUILD_EMBLEM_RESULT_MESSAGES.get(i))
        .copied()
    {
        s.lines.push(Line::Key(key));
    }
    if result != 0 {
        s.tabard_pending_events += 1;
    } else {
        s.guild_record = None;
        s.guild_record_asked = u32::MAX;
    }
}

/// `SMSG_GUILD_QUERY_RESPONSE`: our guild's emblem record, `-1` per slot until designed. A guild id
/// that is not ours any more is dropped, as the reference drops an empty name (`0x5552ae`).
pub(crate) fn on_guild_query(resp: GuildQueryResponse) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if s.guild_record_asked != resp.guild_id {
        return;
    }
    s.guild_record_id = resp.guild_id;
    s.guild_record = Some([
        resp.emblem_style,
        resp.emblem_color,
        resp.border_style,
        resp.border_color,
        resp.background_color,
    ]);
}

/// Ask for a charter's record once (`0x4f4230`), the way the reference's cache does.
fn ask_record(s: &mut Session, petition_id: u32, item: u64) {
    if petition_id == 0 || s.records.contains_key(&petition_id) || !s.asked.insert(petition_id) {
        return;
    }
    let _ = net::send_cmd(Cmd::PetitionQuery { petition_id, item });
}

// ── Feed ───────────────────────────────────────────────────────────────────────────────────────

/// Push the registrar's price, the charter snapshot and the designer's host, then fire the windows'
/// events on their edges. Returns whether the VM saw anything.
pub(crate) fn feed(script: &mut UiScript) -> bool {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = false;

    for line in std::mem::take(&mut s.lines) {
        ui_feed::fire_line(script, line.key(), line.name());
        changed = true;
    }

    // The registrar's open; its close is the core's.
    if s.registrar_npc.is_some() && s.fed_registrar != s.registrar_npc {
        s.fed_registrar = s.registrar_npc;
        script.fire_event("GUILD_REGISTRAR_SHOW", vec![]);
        changed = true;
    }
    if std::mem::take(&mut s.registrar_closed_event) {
        script.fire_event("GUILD_REGISTRAR_CLOSED", vec![]);
        changed = true;
    }

    // The charter snapshot, rebuilt every frame: reading the caches issues their queries.
    let signers: Vec<Option<String>> = s
        .open
        .as_ref()
        .map(|o| o.signers.iter().map(|g| resolve(*g)).collect())
        .unwrap_or_default();
    let open_item = s.open.as_ref().map(|o| o.item);
    let record = s
        .open
        .as_ref()
        .and_then(|o| s.records.get(&o.petition_id))
        .filter(|r| r.answered)
        .map(|r| {
            let owner = s.open.as_ref().map_or(0, |o| o.owner);
            (
                r.clone(),
                PetitionRecordView {
                    petition_type: if r.is_charter {
                        PETITION_TYPE_CHARTER
                    } else {
                        PETITION_TYPE_PETITION
                    }
                    .to_string(),
                    title: r.name.clone(),
                    body_text: r.body_text.clone(),
                    max_signatures: r.required,
                    // Nil until the name lands, and not waited for.
                    originator: resolve(owner),
                    // The record's owner, which the binding compares (`0x4f447a`), not the packet's.
                    is_originator: r.owner == net::ui_self_guid(),
                },
            )
        });
    let me_in_guild = net::ui_self_fields()
        .is_some_and(|f| f.player_guild_id() != 0);
    let can_sign = match (&s.open, record.as_ref()) {
        (Some(o), Some((r, v))) => {
            // `CanSignPetition`'s charter legs (`0x4f4600`): a guild member and a full list are
            // refused only for a charter, then the owner and an already-signed row.
            let charter_refusal =
                r.is_charter && (me_in_guild || o.signers.len() as i32 >= r.required);
            !charter_refusal && !v.is_originator && !o.signers.contains(&net::ui_self_guid())
        }
        // No record: only the signer scan runs.
        (Some(o), None) => !o.signers.contains(&net::ui_self_guid()),
        (None, _) => true,
    };
    script.set_petition(VmPetition {
        charter_cost: s.registrar_cost,
        signers: signers.clone(),
        record: record.as_ref().map(|(_, v)| v.clone()),
        can_sign,
    });

    // `PETITION_SHOW` waits for the record and every signer name (`0x4f419b`-`0x4f41ad`).
    let ready = record.is_some() && s.open.as_ref().is_some_and(|o| {
        signers.len() == o.signers.len() && signers.iter().all(Option::is_some)
    });
    let now_charter = open_item.filter(|_| ready);
    let shown_record = record.as_ref().map(|(r, _)| r.clone());
    match (s.fed_charter, now_charter) {
        (Some(a), Some(b)) if a != b => {
            script.fire_event("PETITION_CLOSED", vec![]);
            script.fire_event("PETITION_SHOW", vec![]);
            // Firing `PETITION_CLOSED` runs `OnHide`, whose `ClosePetition()` would shut the new
            // charter and decline it on the wire.
            script.drop_petition_close_intents();
            changed = true;
        }
        (None, Some(_)) => {
            script.fire_event("PETITION_SHOW", vec![]);
            changed = true;
        }
        (Some(_), None) => {
            script.fire_event("PETITION_CLOSED", vec![]);
            changed = true;
        }
        // A rename echo, or a name resolving after the window was already up.
        (Some(_), Some(_))
            if s.fed_record != shown_record || s.fed_signers != signers =>
        {
            script.fire_event("PETITION_SHOW", vec![]);
            changed = true;
        }
        _ => {}
    }
    s.fed_charter = now_charter;
    s.fed_record = shown_record;
    s.fed_signers = signers;

    // The designer: its host, its open, and the save latch's re-fires.
    let guild_id = net::ui_self_fields().map_or(0, |f| f.player_guild_id());
    let host = TabardHost {
        guild_record: own_emblem_record(&mut s, guild_id),
        save_pending: s.save_pending,
    };
    if s.fed_host != Some(host) {
        let reask = s.fed_host.is_some_and(|old| old.guild_record != host.guild_record)
            && s.tabard_npc.is_some();
        s.fed_host = Some(host);
        script.set_tabard_host(host);
        if reask {
            script.fire_event("TABARD_CANSAVE_CHANGED", vec![]);
        }
        changed = true;
    }
    if std::mem::take(&mut s.tabard_open_event) {
        script.fire_event("OPEN_TABARD_FRAME", vec![]);
        changed = true;
    }
    for _ in 0..std::mem::take(&mut s.tabard_pending_events) {
        script.fire_event("TABARD_SAVE_PENDING", vec![]);
        changed = true;
    }
    // The body wears the pane's design while the designer is open; `TabardModel:SetUnit("player")`
    // mirrors that body.
    let shown = s.tabard_npc.is_some() && script.frame_visible("TabardFrame");
    s.design = shown.then(|| script.tabard_design()).flatten();
    changed
}

/// `TabardFrame_OnClick`'s close (`CloseTabardCreation`, `0x4f5900` → `0x4f58a0`) through the VM's
/// own verb, drained before the intents so the latch's double-fire is not replayed.
pub(crate) fn feed_close(script: &mut UiScript) -> bool {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut closed = false;
    if script.take_tabard_close() {
        tabard_close_core(&mut s, script);
        closed = true;
    }
    if script.take_registrar_close() {
        registrar_close_core(&mut s, script);
        closed = true;
    }
    closed
}

/// The registrar's close core `0x4f5010`: the cell cleared, then `GUILD_REGISTRAR_CLOSED`. Sends
/// nothing.
fn registrar_close_core(s: &mut Session, script: &mut UiScript) {
    if s.registrar_npc.take().is_none() {
        return;
    }
    s.registrar_cost = 0;
    s.fed_registrar = None;
    script.fire_event("GUILD_REGISTRAR_CLOSED", vec![]);
}

/// Our guild's cached emblem record, the ask issued on a miss (`0x5e2890`'s gate for
/// `CanSaveTabardNow`).
fn own_emblem_record(s: &mut Session, guild_id: u32) -> Option<[i32; 5]> {
    if guild_id == 0 {
        s.guild_record = None;
        s.guild_record_id = 0;
        return None;
    }
    if s.guild_record_id == guild_id {
        return s.guild_record;
    }
    s.guild_record = None;
    s.guild_record_id = 0;
    if s.guild_record_asked != guild_id {
        s.guild_record_asked = guild_id;
        let _ = net::send_cmd(Cmd::GuildQuery(guild_id));
    }
    None
}

// ── Intents ────────────────────────────────────────────────────────────────────────────────────

/// Turn the charter windows' Lua verbs into sends.
pub(crate) fn intents(script: &mut UiScript) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    for request in script.take_petition_requests() {
        match request {
            PetitionRequest::Buy(name) => {
                // The petition module's latch (`[0xbdceb0]`), not the target or `CGGameUI`'s NPC.
                let Some(npc) = s.registrar_npc else {
                    continue;
                };
                let _ = net::send_cmd(Cmd::PetitionBuy { npc, name });
            }
            PetitionRequest::TurnIn => {
                // A fresh bag scan per call (`0x5ef2b0`); the charter's `max_count` is 1.
                match net::ui_inventory()
                    .into_iter()
                    .find(|row| row.entry == benilla_protocol::messages::CHARTER_ITEM_ENTRY)
                {
                    Some(row) => {
                        let _ = net::send_cmd(Cmd::TurnInPetition(row.guid));
                    }
                    // No charter, no packet: a red line (`0x5ef49a`).
                    None => s.lines.push(Line::Key("ERR_NO_GUILD_CHARTER")),
                }
            }
            // Sends nothing; the core runs.
            PetitionRequest::CloseRegistrar => registrar_close_core(&mut s, script),
            PetitionRequest::TabardInfo => {
                let npc = s.registrar_npc.unwrap_or(0);
                // `0x5e00e0`: nothing while the designer is open on that guid, the refusal while our
                // display id is not its native one (`0x5e0102`), else the packet.
                let designer = s.tabard_npc.unwrap_or(0);
                if designer != npc {
                    let display = net::ui_self_fields()
                        .map(|f| (f.unit_displayid(), f.unit_native_displayid()));
                    match display {
                        Some((display, native)) if display != native => {
                            s.lines
                                .push(Line::Key("ERR_EMBLEMERROR_NOTABARDGEOSET"));
                        }
                        _ => {
                            let _ = net::send_cmd(Cmd::TabardVendorActivate(npc));
                        }
                    }
                }
                registrar_close_core(&mut s, script);
            }
            PetitionRequest::ClosePetition => {
                decline_on_close(&mut s);
                s.open = None;
            }
            PetitionRequest::Sign(byte) => {
                let Some(item) = s.open.as_ref().map(|o| o.item) else {
                    continue;
                };
                let _ = net::send_cmd(Cmd::PetitionSign { item, byte });
                // The in-flight latch: a close while our signature is outstanding is no decline.
                s.signing = true;
            }
            PetitionRequest::Offer => {
                let Some(item) = s.open.as_ref().map(|o| o.item) else {
                    continue; // guard 1, silent
                };
                // `OfferPetition()` offers to the current target; with none it is silent (guard 2).
                let player = net::ui_selection();
                if player == 0 {
                    continue;
                }
                let me = net::ui_self_guid();
                if player == me {
                    // Guard 6; guards 3-5, 7 and 8 are not built, and the server refuses those.
                    s.lines.push(Line::Key("ERR_PETITION_CREATOR"));
                    continue;
                }
                let _ = net::send_cmd(Cmd::OfferPetition { item, player });
                // Printed on the send, unconfirmed: the server answers only the target.
                let name = resolve(player).unwrap_or_default();
                s.lines.push(Line::Name("ERR_PETITION_OFFERED_S", name));
            }
            PetitionRequest::Rename(name) => {
                let Some(item) = s.open.as_ref().map(|o| o.item) else {
                    continue;
                };
                let _ = net::send_cmd(Cmd::PetitionRename { item, name });
            }
            // The client's own name validator refused it; no packet is built.
            PetitionRequest::NameRefused(key) => s.lines.push(Line::Key(refused_key(key))),
        }
    }

    for intent in script.take_tabard_intents() {
        match intent {
            TabardIntent::Close => tabard_close_core(&mut s, script),
            TabardIntent::Save(design) => save_emblem(&mut s, script, design),
        }
    }
}

/// A key `0x6c9b70` is not known to produce becomes the generic row, never a raw key.
fn refused_key(key: &str) -> &'static str {
    match key {
        "ERR_GUILD_ENTER_NAME" => "ERR_GUILD_ENTER_NAME",
        "ERR_GUILD_NAME_INVALID_SPACE" => "ERR_GUILD_NAME_INVALID_SPACE",
        "ERR_GUILD_NAME_NAME_CONSECUTIVE_SPACES" => "ERR_GUILD_NAME_NAME_CONSECUTIVE_SPACES",
        "ERR_GUILD_NAME_TOO_SHORT" => "ERR_GUILD_NAME_TOO_SHORT",
        _ => "ERR_GUILD_NAME_INVALID",
    }
}

/// The `MSG_PETITION_DECLINE` `ClosePetition()` sends (`0x4f3f60`'s leg at `0x4f3fb5`): only with a
/// petition open, no sign of ours in flight, a record cached, and not our own charter.
fn decline_on_close(s: &mut Session) {
    let Some(open) = s.open.as_ref() else {
        return;
    };
    let me = net::ui_self_guid();
    if s.signing || !s.records.get(&open.petition_id).is_some_and(|r| r.answered) || open.owner == me
    {
        return;
    }
    let item = open.item;
    let _ = net::send_cmd(Cmd::PetitionDecline(item));
}

/// The save's checks in the reference's order (`0x5e03f0`), each a `UI_ERROR_MESSAGE` key; the
/// money check is the client's own `ERR_NOT_ENOUGH_MONEY` (0x25), not the server's.
fn preflight(design: [i32; 5], record: Option<[i32; 5]>, guild_rank: u32, purse: u32) -> Result<[u32; 5], &'static str> {
    if design.iter().any(|v| *v < 0) || design.iter().zip(TABARD_COUNTS).any(|(v, n)| *v >= n) {
        return Err("ERR_GUILDEMBLEM_INVALID_TABARD_COLORS");
    }
    let Some(record) = record else {
        return Err("ERR_GUILDEMBLEM_NOGUILD");
    };
    if record == design {
        return Err("ERR_GUILDEMBLEM_SAME");
    }
    if guild_rank != 0 {
        return Err("ERR_GUILDEMBLEM_NOTGUILDMASTER");
    }
    if purse < TABARD_CREATION_COST {
        return Err("ERR_NOT_ENOUGH_MONEY");
    }
    Ok(design.map(|v| v as u32))
}

/// `Save()` (`0x5e03f0`): preflight, then the send with the latch written before the event, so a
/// handler calling `CanSaveTabardNow()` from `TABARD_SAVE_PENDING` already sees it set.
fn save_emblem(s: &mut Session, script: &mut UiScript, design: [i32; 5]) {
    let Some(vendor) = s.tabard_npc else {
        return;
    };
    let fields = net::ui_self_fields();
    let guild_id = fields.as_ref().map_or(0, |f| f.player_guild_id());
    let rank = fields.as_ref().map_or(0, |f| f.player_guild_rank());
    let purse = fields
        .as_ref()
        .and_then(|f| f.player_money())
        .unwrap_or(0);
    let record = own_emblem_record(s, guild_id);
    match preflight(design, record, rank, purse) {
        Err(key) => s.lines.push(Line::Key(key)),
        Ok(design) => {
            let _ = net::send_cmd(Cmd::SaveGuildEmblem { vendor, design });
            s.save_pending = true;
            let host = TabardHost {
                guild_record: record,
                save_pending: true,
            };
            s.fed_host = Some(host);
            script.set_tabard_host(host);
            script.fire_event("TABARD_SAVE_PENDING", vec![]);
        }
    }
}

/// A registrar click (`0x5f0130`'s petitioner arm): `CMSG_PETITION_SHOWLIST`, whose answer opens the
/// panel. Returns the `bn_net_send` kind the host logs it under.
pub(crate) fn note_registrar_click(npc: u64) -> u32 {
    if net::send_cmd(Cmd::PetitionShowList(npc)) {
        39
    } else {
        0
    }
}

/// A tabard vendor's click (`0x5f0130`'s tabard arm): `MSG_TABARDVENDOR_ACTIVATE` asks the server to
/// activate the designer, which answers with the same opcode.
pub(crate) fn note_tabard_click(npc: u64) -> u32 {
    if net::send_cmd(Cmd::TabardVendorActivate(npc)) {
        40
    } else {
        0
    }
}

/// `CGItem::Use`'s charter rung (`0x5d8f95`, template `Flags & 0x2000`): `0x5eef40` sends
/// `CMSG_PETITION_SHOW_SIGNATURES` for the item instead of `CMSG_USE_ITEM`.
pub(crate) fn use_charter(item: u64) {
    let _ = net::send_cmd(Cmd::PetitionShowSignatures(item));
}

/// A template carrying the charter bit (`ITEM_FLAG_CHARTER`, the same test as `0x5d9a90`): the bag and
/// bar click arms on this rather than casting.
pub(crate) fn is_charter(template: &benilla_protocol::messages::ItemInfo) -> bool {
    template.flags & benilla_protocol::messages::ITEM_FLAG_CHARTER != 0
}
