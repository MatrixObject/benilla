//! The mailbox session for the render host, ported from `crates/benilla-app/src/ui_mail`.
//!
//! A mailbox use (`0x5f6820`) writes no packet: it latches the window open, and the stock
//! `MailFrame`'s `OnShow` runs `CheckInbox()`, which is the `CMSG_GET_MAIL_LIST` ask. The rows the
//! answer carries are resolved against the host's own caches on the UI tick, pushed whole as
//! [`MailState`], and the VM's verbs drain back as the mail `CMSG`s.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use benilla_protocol::messages::{mail_action, mail_error, mail_message_type, MailListEntry};
use benilla_ui::script::{
    MailInboxRow, MailInvoice, MailState, PackageView, ScriptValue, StationeryView, UiScript,
};

use crate::net::{self, Cmd};
use crate::ui_feed::{self, Catalogs};

/// `checked` mask bits (vmangos `Mail.h`): READ, RETURNED, COPIED, COD_PAYMENT.
const CHECKED_READ: u32 = 0x1;
const CHECKED_RETURNED: u32 = 0x2;
const CHECKED_COPIED: u32 = 0x4;
const CHECKED_COD_PAYMENT: u32 = 0x8;

/// `MAIL_STATIONERY_GM` (`Stationery.dbc` row 61): a GM row names `GM_EMAIL_NAME` and cannot be
/// answered (`0x4aedb6`'s type-0 leg with the GM stationery).
const STATIONERY_GM: u32 = 61;

/// The yellow info line (`0x167`) a successful send shows before the form reset (`0x4ad0b1`).
const MAIL_SENT_KEY: &str = "ERR_MAIL_SENT";

/// The epsilon `HasNewMail()` (`0x4afea0`) and the per-frame step (`0x4ade60`) compare `fabs`
/// against: `[0x8029d4]`, 2^-22.
const MAIL_TIME_EPSILON: f32 = f32::from_bits(0x3480_0000);
/// The "no mail" stamp the module init (`0x4acb87`) and the query sender (`0x4ade25`) write.
const MAIL_TIME_NO_MAIL: f32 = -1.0;

/// `InboxItemCanDelete`'s codes (`0x4ad147`): `OK` shows [`MAIL_SENT_KEY`] and `EQUIP_ERROR` goes
/// through the equip-error table (`0x4ad12e` → `0x622630`); every other code shares one line.
fn mail_refusal(error: u32) -> &'static str {
    match error {
        mail_error::CANNOT_SEND_TO_SELF => "ERR_MAIL_TO_SELF",
        mail_error::NOT_ENOUGH_MONEY => "ERR_NOT_ENOUGH_MONEY",
        mail_error::RECIPIENT_NOT_FOUND => "ERR_MAIL_TARGET_NOT_FOUND",
        mail_error::NOT_YOUR_TEAM => "ERR_PLAYER_WRONG_FACTION",
        mail_error::TRIAL_ACCOUNT => "ERR_RESTRICTED_ACCOUNT",
        mail_error::TOO_MANY_ATTACHMENTS => "ERR_MAIL_REACHED_CAP",
        // INTERNAL_ERROR (6) and every other code.
        _ => "ERR_MAIL_DATABASE_ERROR",
    }
}

/// The auction notice's subject, `<itemEntry>:<randomProperty>:<resultCode>` (`0x4ace70`), and the
/// body's invoice numbers (`GetInboxInvoiceInfo 0x4af360`), parsed with the reference's formats.
mod invoice {
    /// The subject's `resultCode` (vmangos `Mail.h:102`); the client bounds it to `0..=5`.
    pub(super) const OUTBID: u32 = 0;
    pub(super) const WON: u32 = 1;
    pub(super) const SOLD: u32 = 2;
    pub(super) const EXPIRED: u32 = 3;
    pub(super) const CANCELLED_TO_BIDDER: u32 = 4;
    pub(super) const CANCELLED: u32 = 5;

    #[derive(Clone, Copy)]
    pub(super) struct Subject {
        pub entry: u32,
        pub result: u32,
    }

    /// Strict: a subject whose fields do not all parse in range is not an auction notice.
    pub(super) fn parse_subject(subject: &str) -> Option<Subject> {
        let mut parts = subject.trim().split(':');
        let entry: u32 = parts.next()?.trim().parse().ok()?;
        let random_property: i32 = parts.next()?.trim().parse().ok()?;
        let result: u32 = parts.next()?.trim().parse().ok()?;
        let _ = random_property;
        if parts.next().is_some() || result > CANCELLED {
            return None;
        }
        Some(Subject { entry, result })
    }

    /// The `AUCTION_*_MAIL_SUBJECT` key a result displays under (`0x4acfec`); the cancel codes
    /// share one. The strings are the install's own (`GlobalStrings.lua:83-99`).
    pub(super) fn subject_key(result: u32) -> Option<&'static str> {
        Some(match result {
            OUTBID => "AUCTION_OUTBID_MAIL_SUBJECT",
            WON => "AUCTION_WON_MAIL_SUBJECT",
            SOLD => "AUCTION_SOLD_MAIL_SUBJECT",
            EXPIRED => "AUCTION_EXPIRED_MAIL_SUBJECT",
            CANCELLED_TO_BIDDER | CANCELLED => "AUCTION_REMOVED_MAIL_SUBJECT",
            _ => return None,
        })
    }

    pub(super) struct Numbers {
        pub player_guid: u64,
        pub bid: u32,
        pub buyout: u32,
        pub deposit: u32,
        pub consignment: u32,
    }

    /// `%16I64X:%d:%d:%d:%d` for a seller, `%16I64X:%d:%d` for a buyer. Deviation: a wrong field
    /// count is no invoice, where the reference would read the missing fields uninitialised.
    pub(super) fn parse_body(body: &str, seller: bool) -> Option<Numbers> {
        let fields: Vec<&str> = body.trim().split(':').map(str::trim).collect();
        if fields.len() != if seller { 5 } else { 3 } {
            return None;
        }
        let player_guid = u64::from_str_radix(fields[0], 16).ok()?;
        let bid = fields[1].parse().ok()?;
        let buyout = fields[2].parse().ok()?;
        let (deposit, consignment) = if seller {
            (fields[3].parse().ok()?, fields[4].parse().ok()?)
        } else {
            (0, 0)
        };
        Some(Numbers {
            player_guid,
            bid,
            buyout,
            deposit,
            consignment,
        })
    }
}

/// One `SMSG_SEND_MAIL_RESULT`, queued in arrival order for [`feed`]. Every arm ends at the
/// handler's common tail (`0x4ad15f`-`0x4ad16a`), which lifts the locks and signals `MAIL_FAILED`,
/// so every result owes the event, success included.
#[derive(Debug, Default, PartialEq)]
struct MailResult {
    line: Option<&'static str>,
    /// A `SEND` result and whether it succeeded: it lifts the send-pending flag (`0x4ad159`), and a
    /// success resets the compose tab (`0x4ad0ca`).
    send: Option<bool>,
    /// The 1-based row a take emptied and purged, owed a `CLOSE_INBOX_ITEM`.
    close_inbox: Option<u32>,
    inbox_update: bool,
}

/// The session, its arrival countdown and the feed's memos, in one cell: the wire thread writes the
/// first group, the UI thread the rest.
struct MailSession {
    mailbox: Option<u64>,
    /// Wire order, which is the 1-based display order.
    mails: Vec<MailListEntry>,
    /// Letter bodies by `item_text_id`, asked once per id.
    bodies: HashMap<u32, String>,
    bodies_asked: HashSet<u32>,
    /// `MAIL_SHOW` owed: every mailbox use re-shows the window (`0x4acd10`).
    show_requested: bool,
    /// A list or send answer landed since the last feed: the VM's request lock clears.
    request_resolved: bool,
    /// Inbox results parsed since the last feed, each owed a `MAIL_INBOX_UPDATE` (`0x4ad5c6`).
    list_results: u32,
    results: Vec<MailResult>,
    /// Refusals of a request the client never sent a packet for, as message keys.
    errors: Vec<&'static str>,
    /// A mailbox use from the click thread, awaiting this tick.
    use_latch: Option<u64>,
    /// Seconds until mail is waiting (`0x845eac`); the "no mail" stamp until the reply.
    countdown: f32,
    /// Re-ask on close (`[0xb6efcc]`): armed by the mark-as-read sender (`0x4adda6`) and by an
    /// arrival while open (`0x4ad642`), read only by the close core (`0x4acda8`).
    refresh: bool,
    /// A queued `UPDATE_PENDING_MAIL`, fired at the reference's three sites only.
    notify: bool,
    /// The world-enter init's `MSG_QUERY_NEXT_MAIL_TIME`, sent once the link is up.
    query_on_enter: bool,
    // ---- the feed's memos ----
    shown: Option<MailState>,
    shown_mailbox: Option<u64>,
    shown_stationeries: Vec<StationeryView>,
    packages_pushed: bool,
    shown_has_new: bool,
}

impl Default for MailSession {
    fn default() -> Self {
        Self {
            mailbox: None,
            mails: Vec::new(),
            bodies: HashMap::new(),
            bodies_asked: HashSet::new(),
            show_requested: false,
            request_resolved: false,
            list_results: 0,
            results: Vec::new(),
            errors: Vec::new(),
            use_latch: None,
            countdown: MAIL_TIME_NO_MAIL,
            refresh: false,
            notify: false,
            query_on_enter: false,
            shown: None,
            shown_mailbox: None,
            shown_stationeries: Vec::new(),
            packages_pushed: false,
            shown_has_new: false,
        }
    }
}

impl MailSession {
    /// `HasNewMail()` (`0x4afea0`): `|countdown| < ε`, false at equality and for NaN. Not `<= 0`:
    /// the server answers "no unread mail" with `-86400.0`.
    fn has_new_mail(&self) -> bool {
        self.countdown.abs() < MAIL_TIME_EPSILON
    }

    /// The per-frame step (`0x4ade60`): a non-positive countdown stays put; a positive one steps
    /// down to `0.0` in f64 as the x87 chain runs it (PC_53), signalling the crossing edge once.
    fn step(&mut self, dt: f32) {
        if self.countdown > 0.0 {
            let diff = f64::from(self.countdown) - f64::from(dt);
            self.countdown = if diff > 0.0 { diff as f32 } else { 0.0 };
            if self.has_new_mail() {
                self.notify = true;
            }
        }
    }

    fn mail_id_at(&self, index_1based: u32) -> Option<u32> {
        index_1based
            .checked_sub(1)
            .and_then(|i| self.mails.get(i as usize))
            .map(|e| e.message_id)
    }
}

fn state() -> &'static Mutex<MailSession> {
    static S: OnceLock<Mutex<MailSession>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(MailSession::default()))
}

fn with<R>(f: impl FnOnce(&mut MailSession) -> R) -> R {
    f(&mut state().lock().unwrap_or_else(|e| e.into_inner()))
}

/// A mailbox use from the click thread: the open core's cell write (`0x4acd27`), keeping the rows
/// whichever mailbox they came from, and `MAIL_SHOW` owed.
pub(crate) fn note_mailbox_use(mailbox: u64) {
    with(|s| {
        s.mailbox = Some(mailbox);
        s.show_requested = true;
    });
}

/// The world-enter init (`0x4acb10`) also re-queries the arrival countdown.
pub(crate) fn note_world_enter() {
    with(|s| s.query_on_enter = true);
}

/// The session end: no mailbox, no rows, no countdown memo. The next world enter re-queries.
pub(crate) fn clear_session() {
    *state().lock().unwrap_or_else(|e| e.into_inner()) = MailSession::default();
}

/// `SMSG_MAIL_LIST_RESULT` replaces the rows; an expired row (`expire_days <= 0`) is deleted with
/// `CMSG_MAIL_DELETE` and dropped, as the handler `0x4ad1b0` does.
pub(crate) fn on_list(mails: Vec<MailListEntry>) {
    with(|s| {
        s.request_resolved = true;
        s.list_results += 1;
        let mailbox = s.mailbox.unwrap_or(0);
        s.mails = mails
            .into_iter()
            .filter(|e| {
                if e.expire_days <= 0.0 {
                    let _ = net::send_cmd(Cmd::MailDelete {
                        mailbox,
                        mail_id: e.message_id,
                    });
                    false
                } else {
                    true
                }
            })
            .collect();
    });
}

/// Whether a take leaves the mail empty, which the client deletes itself: the money leg
/// (`0x4ad6b0`) purges a COD payment or an auction notice with no item; the item leg (`0x4ad7b0`)
/// purges once the money is gone and the mail is an auction notice or has neither a text id
/// (`0x4ad7fd`) nor a template id (`0x4ad809`).
fn take_empties(entry: &MailListEntry, action: u32) -> bool {
    let auction = entry.message_type == mail_message_type::AUCTION;
    match action {
        mail_action::MONEY_TAKEN => {
            entry.checked & CHECKED_COD_PAYMENT != 0 || (auction && entry.item.is_none())
        }
        mail_action::ITEM_TAKEN => {
            entry.money == 0
                && (auction || (entry.item_text_id == 0 && entry.mail_template_id == 0))
        }
        _ => false,
    }
}

/// `SMSG_SEND_MAIL_RESULT` (`0x4ad050`). A successful take, return, delete or copy edits the held
/// rows in place as its arm does and owes that arm's `MAIL_INBOX_UPDATE`; a mail the rows do not
/// hold ends the arm silently, and nothing re-asks for the list.
pub(crate) fn on_result(mail_id: u32, action: u32, error: u32, equip_error: Option<u32>) {
    with(|s| {
        // Every result lifts the request lock at the handler's common tail (`0x4ad164`).
        s.request_resolved = true;
        let mut result = MailResult::default();
        if action == mail_action::SEND {
            if error == mail_error::EQUIP_ERROR {
                // The result carries no bag slot: 255 is the wire's "own array" sentinel.
                net::push_inv_fail(equip_error.unwrap_or(0) as u8);
            }
            result.send = Some(error == mail_error::OK);
            result.line = match error {
                mail_error::OK => Some(MAIL_SENT_KEY),
                mail_error::EQUIP_ERROR => None,
                other => Some(mail_refusal(other)),
            };
            s.results.push(result);
            return;
        }
        match error {
            mail_error::OK => {
                if let Some(pos) = s.mails.iter().position(|e| e.message_id == mail_id) {
                    result.inbox_update = true;
                    match action {
                        mail_action::MONEY_TAKEN | mail_action::ITEM_TAKEN => {
                            if action == mail_action::MONEY_TAKEN {
                                s.mails[pos].money = 0;
                            } else {
                                s.mails[pos].item = None;
                            }
                            if take_empties(&s.mails[pos], action) {
                                // Sent whether or not a mailbox is open (`0x4ad74d`).
                                let mailbox = s.mailbox.unwrap_or(0);
                                let _ = net::send_cmd(Cmd::MailDelete { mailbox, mail_id });
                                result.close_inbox = Some(pos as u32 + 1);
                            }
                        }
                        mail_action::RETURNED | mail_action::DELETED => {
                            s.mails.remove(pos);
                        }
                        mail_action::MADE_PERMANENT => s.mails[pos].checked |= CHECKED_COPIED,
                        _ => result.inbox_update = false,
                    }
                }
            }
            mail_error::EQUIP_ERROR => {
                net::push_inv_fail(equip_error.unwrap_or(0) as u8);
            }
            other => result.line = Some(mail_refusal(other)),
        }
        s.results.push(result);
    });
}

/// `SMSG_ITEM_TEXT_QUERY_RESPONSE`: the body lands in the cache and the feed repaints.
pub(crate) fn on_text(text_id: u32, text: String) {
    with(|s| {
        s.bodies.insert(text_id, text);
    });
}

/// `SMSG_RECEIVED_MAIL` (`0x4ad620`): with a mailbox open it arms the deferred refresh instead of
/// moving the icon.
///
/// Deviation: an open mailbox also re-lists at once, past `CheckInbox`'s 60 s throttle, because a
/// mail announced while the player stands there should show; the reference waits for the close.
pub(crate) fn on_received(seconds: f32) {
    let mailbox = with(|s| {
        if s.mailbox.is_some() {
            s.refresh = true;
        } else if f64::from(seconds).abs() < f64::from(MAIL_TIME_EPSILON) {
            s.countdown = seconds;
            s.notify = true;
        } else if s.countdown < 0.0 || seconds < s.countdown {
            s.countdown = seconds;
        }
        s.mailbox
    });
    if let Some(mailbox) = mailbox {
        let _ = net::send_cmd(Cmd::MailList { mailbox });
    }
}

/// The `MSG_QUERY_NEXT_MAIL_TIME` reply: stored as sent, and `UPDATE_PENDING_MAIL` always fires
/// (`0x4ad5f0`, `0x4ad605`).
pub(crate) fn on_next_time(seconds: f32) {
    with(|s| {
        s.countdown = seconds;
        s.notify = true;
    });
}

/// One wire row as the Lua-facing row; anything still in flight stays `None` until it lands.
fn resolve_row(
    s: &MailSession,
    entry: &MailListEntry,
    cats: Option<&Catalogs>,
    script: &UiScript,
) -> MailInboxRow {
    let get_text = |key: &str| ui_feed::localized_label(script, key);
    // A GM row is a player mail (`0x4aedb6`'s type-0 leg) on stationery 61: it names
    // `GM_EMAIL_NAME`, drops can-reply and sets the GM flag.
    let is_gm = entry.message_type == mail_message_type::NORMAL && entry.stationery == STATIONERY_GM;
    let returned = entry.checked & CHECKED_RETURNED != 0;
    // Reply only to an unreturned mail from a player (`MailFrame.lua:281` reads it).
    let can_reply = entry.sender_guid.is_some() && !returned && !is_gm;
    // `InboxItemCanDelete` (`0x4afd57`-`0x4afd77`): the returned or COD-payment flag, a message type
    // other than 0, or nothing left to take.
    let can_delete = returned
        || entry.checked & CHECKED_COD_PAYMENT != 0
        || entry.message_type != mail_message_type::NORMAL
        || (entry.item.is_none() && entry.money == 0);

    let (item_id, item_roll, item_count, item_name, item_texture, item_quality) = match &entry.item {
        Some(att) => {
            net::ask_item_template(att.entry);
            let info = net::ui_item_info(att.entry);
            let known = net::ui_item_template(att.entry).is_some();
            let (base, quality, icon) = ui_feed::item_look(&info, cats);
            let roll = att.random_prop_id as i32;
            let name = base.map(|n| {
                cats.and_then(|c| c.random_properties.as_ref())
                    .map_or_else(|| n.clone(), |p| p.suffixed_name(&n, roll))
            });
            (
                att.entry,
                att.random_prop_id,
                u32::from(att.count),
                name,
                icon,
                known.then_some(quality),
            )
        }
        None => (0, 0, 0, None, None, None),
    };

    // The sender by message type (`0x4aedb6`'s jump over types 0 to 4): the player leg asks the name
    // cache, the auction leg reads AuctionHouse.dbc, the creature and GameObject legs the template
    // caches. Type 1 has no sender, and neither does a type above 4.
    let sender = match entry.message_type {
        mail_message_type::NORMAL if is_gm => get_text("GM_EMAIL_NAME"),
        mail_message_type::NORMAL => entry
            .sender_guid
            .and_then(|g| net::ui_player_name(g).or_else(|| {
                net::ask_player_name(g);
                None
            })),
        mail_message_type::AUCTION => entry
            .sender_id
            .and_then(|id| cats?.auction_houses.as_ref()?.get(id))
            .map(|h| h.name.clone()),
        mail_message_type::CREATURE => entry.sender_id.and_then(|id| {
            let name = net::ui_creature(id).map(|c| c.name).filter(|n| !n.is_empty());
            if name.is_none() {
                let _ = net::send_cmd(Cmd::CreatureTemplateQuery(id));
            }
            name
        }),
        mail_message_type::GAMEOBJECT => entry.sender_id.and_then(|id| {
            let name = net::ui_go_template(id).map(|t| t.name).filter(|n| !n.is_empty());
            if name.is_none() {
                let _ = net::send_cmd(Cmd::GoTemplateQuery {
                    entry: id,
                    guid: 0,
                });
            }
            name
        }),
        _ => None,
    };

    // The header's second icon is the stationery item's own icon, nil until its template lands; the
    // GM row's is that of `Stationery.dbc` 61's item.
    let stationery_icon = cats
        .and_then(|c| c.stationery.as_ref())
        .and_then(|st| st.rows().iter().find(|r| r.id == entry.stationery))
        .map(|row| row.item)
        .filter(|item| net::ui_item_template(*item).is_some())
        .and_then(|item| {
            net::ask_item_template(item);
            ui_feed::item_look(&net::ui_item_info(item), cats).2
        });
    let stationery_texture = cats
        .and_then(|c| c.stationery.as_ref())
        .map(|st| st.texture(entry.stationery).to_string())
        .unwrap_or_else(|| benilla_formats::StationeryCatalog::DEFAULT_TEXTURE.to_string());

    // The raw body: the invoice parses it before any `$`-macro expansion. A mail that names a
    // template and has no item text takes the template's body (`0x4af217`), which the reference
    // expands without the text filter (`0x4af266` runs only on cached item text).
    let template_text = cats
        .filter(|_| entry.item_text_id == 0 && entry.mail_template_id != 0)
        .and_then(|c| c.mail_templates.as_ref())
        .and_then(|t| t.get(entry.mail_template_id))
        .map(|t| t.text.clone());
    let raw_body = (entry.item_text_id != 0)
        .then(|| s.bodies.get(&entry.item_text_id).cloned())
        .flatten()
        .or(template_text);

    // The auction house's mail (`0x4ace70`, `0x4af360`): every notice gets its displayed subject,
    // and only a won or sold one carries an invoice once its body is fetched.
    let auction = (entry.message_type == mail_message_type::AUCTION)
        .then(|| invoice::parse_subject(&entry.subject))
        .flatten();
    // The notice's item comes from the subject: a sold notice names an item it does not carry.
    let notice_item_name = auction
        .filter(|a| net::ui_item_template(a.entry).is_some())
        .and_then(|a| ui_feed::item_look(&net::ui_item_info(a.entry), cats).0);
    // Until the item template lands, the raw triplet stands.
    let subject = match (auction, &notice_item_name) {
        (Some(a), Some(name)) => invoice::subject_key(a.result)
            .and_then(get_text)
            .map(|t| t.replace("%s", name))
            .unwrap_or_else(|| entry.subject.clone()),
        _ => entry.subject.clone(),
    };
    // Won and sold notices only, not every auction mail.
    let is_invoice = auction
        .is_some_and(|a| matches!(a.result, invoice::WON | invoice::SOLD));
    let auction_invoice = auction
        .filter(|a| matches!(a.result, invoice::WON | invoice::SOLD))
        .and_then(|a| {
            let seller = a.result == invoice::SOLD;
            let n = invoice::parse_body(raw_body.as_deref()?, seller)?;
            // An unresolved counterparty fills in when its name lands, as in the reference.
            let player_name = net::ui_player_name(n.player_guid).or_else(|| {
                net::ask_player_name(n.player_guid);
                None
            })?;
            Some(MailInvoice {
                seller,
                item_name: notice_item_name.clone()?,
                player_name,
                bid: n.bid,
                buyout: n.buyout,
                deposit: n.deposit,
                consignment: n.consignment,
            })
        });

    let has_body = raw_body.is_some();
    let body = raw_body.map(|b| crate::npc_text::substitute(&b));

    MailInboxRow {
        package_icon: item_texture.clone(),
        stationery_icon,
        sender,
        subject,
        money: entry.money,
        cod: entry.cod,
        days_left: entry.expire_days,
        item_count,
        was_read: entry.checked & CHECKED_READ != 0,
        was_returned: returned,
        text_created: entry.checked & CHECKED_COPIED != 0,
        cod_payment: entry.checked & CHECKED_COD_PAYMENT != 0,
        message_type: entry.message_type,
        mail_template_id: entry.mail_template_id,
        can_reply,
        is_gm,
        // The body runs the `$`-macro expander for the local player, as `GetInboxText` does.
        body,
        stationery_texture,
        is_invoice,
        invoice: auction_invoice,
        has_body,
        item_id,
        item_random_property_id: item_roll,
        item_name,
        item_texture,
        item_quality,
        can_delete,
    }
}

/// The inbox as the client holds it; `open` is the mailbox cell's presence (`[0xb6ef88]`).
fn snapshot(s: &MailSession, cats: Option<&Catalogs>, script: &UiScript) -> Option<MailState> {
    Some(MailState {
        open: s.mailbox.is_some(),
        inbox: s
            .mails
            .iter()
            .map(|e| resolve_row(s, e, cats, script))
            .collect(),
    })
}

/// The usable stationery list (`0x4ad970`): rows always available (`Flags & 1`) or whose item the
/// player carries, with a cached template, sorted by buy price (`0x4ada90`). A carried paper has no
/// cost line.
fn stationeries(cats: Option<&Catalogs>) -> Vec<StationeryView> {
    let Some(rows) = cats.and_then(|c| c.stationery.as_ref()).map(|s| s.rows()) else {
        return Vec::new();
    };
    let inv = net::ui_inventory();
    let mut out: Vec<(u32, StationeryView)> = Vec::new();
    for row in rows {
        net::ask_item_template(row.item);
        let known = net::ui_item_template(row.item).is_some();
        let info = net::ui_item_info(row.item);
        let Some((Some(name), _, icon)) = known.then(|| ui_feed::item_look(&info, cats)) else {
            continue;
        };
        let carried = inv.iter().any(|i| i.entry == row.item);
        if row.flags & 1 == 0 && !carried {
            continue;
        }
        out.push((
            info.buy_price,
            StationeryView {
                id: row.id,
                name,
                icon: icon.unwrap_or_default(),
                cost: (!carried).then_some(info.buy_price),
                texture: row.texture.clone(),
            },
        ));
    }
    out.sort_by_key(|(price, v)| (*price, v.id));
    out.into_iter().map(|(_, v)| v).collect()
}

/// `Package.dbc`'s row as the engine answers it: the icon under `StringLookups.dbc` row 3's folder
/// (`0x4ae4ab`), which 1.12's file leaves as `Interface\Icons\`.
fn package_view(row: &benilla_formats::PackageRow) -> PackageView {
    PackageView {
        id: row.id,
        name: row.name.clone(),
        icon: format!("Interface\\Icons\\{}", row.icon),
        cost: row.cost,
    }
}

/// The close core's ordinary arm (`0x4acd50` with `cl = 0`): the compose tab's silent reset first and
/// always, then, with a mailbox open, the cell cleared, `MAIL_CLOSED` and the tail's deferred
/// re-query (`0x4acda8`).
fn close_core(s: &mut MailSession, script: &mut UiScript) {
    script.reset_compose_tab_silently();
    if s.mailbox.take().is_none() {
        return;
    }
    s.show_requested = false;
    s.errors.clear();
    script.mail_closed();
    script.fire_event("MAIL_CLOSED", Vec::new());
    if std::mem::take(&mut s.refresh) {
        s.countdown = MAIL_TIME_NO_MAIL;
        let _ = net::send_cmd(Cmd::QueryNextMailTime);
    }
}

/// Push the session's rows, stationery, packages and arrival flag, and fire the events the wire
/// answered for. Returns whether the VM saw anything.
pub(crate) fn feed(script: &mut UiScript, cats: Option<&Catalogs>, dt: f32) -> bool {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut changed_any = false;
    if !s.packages_pushed {
        if let Some(rows) = cats.and_then(|c| c.packages.as_ref()) {
            let views: Vec<PackageView> = rows.iter().map(package_view).collect();
            s.packages_pushed = true;
            script.set_mail_packages(views);
        }
    }
    // The world-enter re-query, sent once the link accepts it.
    if std::mem::take(&mut s.query_on_enter) {
        s.countdown = MAIL_TIME_NO_MAIL;
        let _ = net::send_cmd(Cmd::QueryNextMailTime);
    }
    let fresh = snapshot(&s, cats, script);
    let opened = s.shown_mailbox.is_none() && s.mailbox.is_some();
    let show_requested = std::mem::take(&mut s.show_requested);
    let lists = std::mem::take(&mut s.list_results);
    let changed = fresh != s.shown;
    if changed {
        script.set_mail(fresh.clone());
        changed_any = true;
    }
    // A request refused before it went out, on the surface its message row names.
    for key in std::mem::take(&mut s.errors) {
        ui_feed::fire_error(script, key);
        changed_any = true;
    }
    // The results read the rows as their arms left them.
    let mut arm_updates = 0u32;
    for result in std::mem::take(&mut s.results) {
        if let Some(key) = result.line {
            ui_feed::fire_error(script, key);
        }
        if result.send == Some(true) {
            script.reset_compose_tab();
        }
        if let Some(index) = result.close_inbox {
            script.fire_event("CLOSE_INBOX_ITEM", vec![ScriptValue::Int(i64::from(index))]);
        }
        if result.inbox_update {
            arm_updates += 1;
            script.fire_event("MAIL_INBOX_UPDATE", Vec::new());
        }
        if result.send.is_some() {
            script.mail_send_resolved();
        }
        script.mail_request_resolved();
        script.fire_event("MAIL_FAILED", Vec::new());
        changed_any = true;
    }
    // The usable paper is asked ahead of any mailbox so the list is whole when
    // `SendMailFrame_Reset` selects row 1 on show.
    let usable = stationeries(cats);
    if usable != s.shown_stationeries {
        s.shown_stationeries = usable.clone();
        script.set_mail_stationeries(usable);
        changed_any = true;
    }
    if opened {
        // The open core (`0x4acd10`) resets the compose tab before `MAIL_SHOW`, the stationery
        // selection with it (`0x4ace07`).
        script.reset_compose_tab();
        script.fire_event("MAIL_SHOW", Vec::new());
        changed_any = true;
    } else if s.mailbox.is_some() {
        if show_requested {
            script.fire_event("MAIL_SHOW", Vec::new());
            changed_any = true;
        }
        // A change no result announced: a name, template or body that landed after the row was
        // drawn. A list or an arm that fired this frame already showed the rows as they stand.
        if changed && lists == 0 && arm_updates == 0 {
            script.fire_event("MAIL_INBOX_UPDATE", Vec::new());
            changed_any = true;
        }
    }
    // Every list result ends its parse in the lock clear (`0x4ad5d0`) and the event (`0x4ad5d6`).
    for _ in 0..lists {
        script.mail_request_resolved();
        script.fire_event("MAIL_INBOX_UPDATE", Vec::new());
        changed_any = true;
    }
    if std::mem::take(&mut s.request_resolved) {
        script.mail_request_resolved();
        changed_any = true;
    }
    s.shown = fresh;
    s.shown_mailbox = s.mailbox;

    s.step(dt);
    let has_new = s.has_new_mail();
    if has_new != s.shown_has_new {
        s.shown_has_new = has_new;
        script.set_has_new_mail(has_new);
        changed_any = true;
    }
    if std::mem::take(&mut s.notify) {
        script.fire_event("UPDATE_PENDING_MAIL", Vec::new());
        changed_any = true;
    }
    changed_any
}

/// The Lua intents out as the mail `CMSG`s. `CloseMail` runs the core, which sends nothing.
pub(crate) fn intents(script: &mut UiScript) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(mailbox) = s.mailbox else {
        // No session: still honor a stray close, and drop everything else. A request the VM let
        // through took its lock; dropped unsent, it gives the lock back.
        if script.take_mail_close() {
            close_core(&mut s, script);
        }
        let _ = script.take_mail_opens();
        let mut dropped = script.take_mail_check_inbox();
        dropped |= !script.take_mail_take_items().is_empty();
        dropped |= !script.take_mail_take_money().is_empty();
        dropped |= !script.take_mail_deletes().is_empty();
        dropped |= !script.take_mail_returns().is_empty();
        dropped |= !script.take_mail_take_texts().is_empty();
        dropped |= script.take_mail_send().is_some();
        if dropped {
            script.mail_request_resolved();
        }
        return;
    };

    // `CheckInbox`: the list query the VM let through its 60 s throttle (`0x4aeab0`).
    if script.take_mail_check_inbox() {
        let _ = net::send_cmd(Cmd::MailList { mailbox });
    }

    // An opened mail: mark read, then ask for the body, in `0x4af110`'s order.
    for index in script.take_mail_opens() {
        let Some((mail_id, text_id, read)) = index
            .checked_sub(1)
            .and_then(|i| s.mails.get(i as usize))
            .map(|e| (e.message_id, e.item_text_id, e.checked & CHECKED_READ != 0))
        else {
            continue;
        };
        // Every open arms the refresh, read or not: `GetInboxText` calls the mark-as-read sender
        // unconditionally, which sets `[0xb6efcc]` (`0x4adda6`).
        s.refresh = true;
        if !read {
            if let Some(e) = s.mails.get_mut(index as usize - 1) {
                e.checked |= CHECKED_READ;
            }
            let _ = net::send_cmd(Cmd::MailMarkRead { mailbox, mail_id });
        }
        if text_id != 0 && s.bodies_asked.insert(text_id) {
            let _ = net::send_cmd(Cmd::MailItemTextQuery { text_id, mail_id });
        }
    }

    let verb = |s: &mut MailSession,
                    index: u32,
                    make: fn(u64, u32) -> Cmd,
                    script: &mut UiScript| {
        match s.mail_id_at(index) {
            Some(mail_id) => {
                let _ = net::send_cmd(make(mailbox, mail_id));
            }
            // No row behind the VM's index: nothing sent, so the lock it took goes back.
            None => script.mail_request_resolved(),
        }
    };
    for index in script.take_mail_take_items() {
        verb(&mut s, index, |m, i| Cmd::MailTakeItem {
            mailbox: m,
            mail_id: i,
        }, script);
    }
    for index in script.take_mail_take_money() {
        verb(&mut s, index, |m, i| Cmd::MailTakeMoney {
            mailbox: m,
            mail_id: i,
        }, script);
    }
    for index in script.take_mail_deletes() {
        verb(&mut s, index, |m, i| Cmd::MailDelete {
            mailbox: m,
            mail_id: i,
        }, script);
    }
    for index in script.take_mail_returns() {
        verb(&mut s, index, |m, i| Cmd::MailReturn {
            mailbox: m,
            mail_id: i,
        }, script);
    }
    for index in script.take_mail_take_texts() {
        verb(&mut s, index, |m, i| Cmd::MailCreateTextItem {
            mailbox: m,
            mail_id: i,
        }, script);
    }

    // `SendMail`: the attachment's slot is read at send time, as in the reference.
    if let Some(req) = script.take_mail_send() {
        let item_guid = req
            .item
            .and_then(|(bag, slot)| {
                ui_feed::lua_wire_pos(bag, slot).and_then(ui_feed::inv_row_at)
            })
            .map(|row| row.guid);
        if req.item.is_some() && item_guid.is_none() {
            // The item left its slot: `ERR_ITEM_NOT_FOUND`, no packet, the attachment dropped
            // (`0x4ae98d`), ahead of the lock's write (`0x4aea7b`).
            s.errors.push("ERR_ITEM_NOT_FOUND");
            script.drop_send_mail_item();
            script.mail_request_resolved();
            script.mail_send_resolved();
        } else {
            let _ = net::send_cmd(Cmd::SendMail {
                mailbox,
                receiver: req.target,
                subject: req.subject,
                body: req.body,
                stationery: req.stationery,
                item_guid: item_guid.unwrap_or(0),
                money: req.money,
                cod: req.cod,
                // The package id rides only with an item (`0x4ae8f3`).
                package: if item_guid.is_some() { req.package } else { 0 },
            });
        }
    }

    if script.take_mail_close() {
        close_core(&mut s, script);
    }
}
