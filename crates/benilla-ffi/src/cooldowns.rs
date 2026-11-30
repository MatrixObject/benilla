//! The player's cooldowns: the client's `SpellHistory` list (node ops `0x6e12c0`, `0x6e13e0`,
//! `0x6e1630`, `0x6e1790`; handlers `0x6e9460`, `0x6e95d0`, `0x6e9670`, `0x6e9730`), the port of
//! `crates/benilla-app/src/spell/cooldowns.rs` this DLL runs.
//!
//! - A record holds three timers: the spell's recovery, its category's recovery and the GCD;
//!   `on_hold` parks the first two until `SMSG_COOLDOWN_EVENT`.
//! - The GCD arms at cast send (`0x6e58fb`); the recovery is computed from `Spell.dbc` at our own
//!   `SMSG_SPELL_GO` (`0x6e8498`, `0x6e8566`). vmangos sends no cooldown packet for a plain cast;
//!   `SMSG_SPELL_COOLDOWN` (`0x6e9460`) is its override.
//! - Every mutation the reference flushes bumps [`Cooldowns::generation`], the edge of
//!   `0x4b31b0` (`ACTIONBAR_UPDATE_COOLDOWN`, `SPELL_UPDATE_COOLDOWN`). A natural expiry does not.
//!
//! Two threads write: the session thread parks what the wire said as a [`Fact`], because
//! `Spell.dbc` rows live in the UI thread's catalogs; the UI tick resolves each fact into a record
//! at the instant it arrived.
//!
//! Deviation: this DLL has no `SpellModifiers` table, so op 11 and op 21 never shorten a timer and
//! every record carries its `Spell.dbc` values.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use benilla_formats::SpellDisplay;
use benilla_protocol::messages::{ItemUseSpell, SpellCooldown};

/// One timer; a zero duration is untracked.
#[derive(Clone, Copy, Debug)]
struct Timer {
    start: Instant,
    duration: Duration,
}

impl Timer {
    fn none(now: Instant) -> Self {
        Self {
            start: now,
            duration: Duration::ZERO,
        }
    }

    fn remaining(&self, now: Instant) -> Duration {
        (self.start + self.duration).saturating_duration_since(now)
    }
}

/// One `SpellHistory` node (`0x6e12c0`).
#[derive(Clone, Debug)]
struct Record {
    spell_id: u32,
    /// The cast item's entry, 0 for a spell: records match on the spell and item pair.
    item_id: u32,
    recovery: Timer,
    category: u32,
    /// The category's `SpellCategory` row has flags bit `0x2`, so it matches every query
    /// (`0x6e1563`); wand Shoot's 351 is the only one.
    category_wildcard: bool,
    category_recovery: Timer,
    /// The recovery timers hold their durations but have not started.
    on_hold: bool,
    gcd_category: u32,
    /// The GCD's time; it runs from [`Record::recovery`]'s start, the one start the reference's
    /// GCD leg reads (`0x6e15d8`).
    gcd: Duration,
}

impl Record {
    fn gcd_remaining(&self, now: Instant) -> Duration {
        (self.recovery.start + self.gcd).saturating_duration_since(now)
    }
}

/// One action's cooldown read (`GetActionCooldown`): the winning leg's start and duration, the
/// remainder to the latest end, and `enabled == false` once a parked leg passed, which
/// `CooldownFrame_SetTimer` hides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CooldownInfo {
    /// A parked leg reports the query's `now`.
    pub start: Instant,
    pub remaining_ms: u32,
    pub duration_ms: u32,
    pub enabled: bool,
}

impl CooldownInfo {
    /// `(start_ms on the GetTime clock, duration_ms, enabled)`, or `None` when cold. A held read
    /// pushes a start of 0, its start being the query's now (`0x6e1517`, `0x6e15a1`). `anchor` and
    /// `ui_now` must be one frame's clock pair, so one arm derives the same start every frame.
    pub(crate) fn ui_triple(&self, anchor: Instant, ui_now: f64) -> Option<(i64, u32, bool)> {
        (self.remaining_ms > 0).then(|| {
            if !self.enabled {
                return (0, self.duration_ms, false);
            }
            let start = match self.start.checked_duration_since(anchor) {
                Some(ahead) => ui_now + ahead.as_secs_f64(),
                None => ui_now - anchor.duration_since(self.start).as_secs_f64(),
            };
            #[allow(clippy::cast_possible_truncation)] // session-clock ms fit i64
            (
                (start * 1000.0).round() as i64,
                self.duration_ms,
                self.enabled,
            )
        })
    }
}

/// The list, the client's `SpellHistory` (`0xcecaec`).
#[derive(Default)]
struct Cooldowns {
    records: Vec<Record>,
    /// Bumped on every mutation the reference flushes (`0x4b31b0`), the event edge. Only counts up,
    /// across [`Cooldowns::clear_session`] too, so a reset reads as no mutation.
    generation: u64,
    /// Bumped when [`Cooldowns::prune`] removes records: gated feeds must see an expiry, but the
    /// reference fires no event for one.
    expiry_epoch: u64,
}

impl Cooldowns {
    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// The counter a gated feed watches: moves on any mutation or pruned expiry.
    fn feed_epoch(&self) -> u64 {
        self.generation.wrapping_add(self.expiry_epoch)
    }

    /// Whether an elapsed record awaits its prune.
    fn sweep_pending(&self, now: Instant) -> bool {
        self.records.iter().any(|r| {
            !r.on_hold
                && r.recovery.remaining(now).is_zero()
                && r.category_recovery.remaining(now).is_zero()
                && r.gcd_remaining(now).is_zero()
        })
    }

    /// `AddCooldown 0x6e12c0`: always appends, never matching by id, so one spell holds separate
    /// nodes for its cast-send GCD and its SPELL_GO recovery.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        now: Instant,
        spell_id: u32,
        item_id: u32,
        recovery: Timer,
        category: u32,
        category_wildcard: bool,
        category_recovery: Timer,
        on_hold: bool,
        gcd_category: u32,
        gcd: Duration,
    ) {
        // The client's early-out when nothing is tracked (`0x6e12c3`).
        if recovery.duration.is_zero()
            && category_recovery.duration.is_zero()
            && !on_hold
            && gcd.is_zero()
        {
            return;
        }
        self.prune(now);
        self.records.push(Record {
            spell_id,
            item_id,
            recovery,
            category,
            category_wildcard,
            category_recovery,
            on_hold,
            gcd_category,
            gcd,
        });
        self.bump();
    }

    /// Drop fully elapsed records that are not on hold; invisible to reads, it stands in for the
    /// client's event-driven sweeps. Bumps `expiry_epoch`, never the event edge.
    fn prune(&mut self, now: Instant) {
        let before = self.records.len();
        self.records.retain(|r| {
            r.on_hold
                || !r.recovery.remaining(now).is_zero()
                || !r.category_recovery.remaining(now).is_zero()
                || !r.gcd_remaining(now).is_zero()
        });
        if self.records.len() != before {
            self.expiry_epoch = self.expiry_epoch.wrapping_add(1);
        }
    }

    /// A spell's own cooldown from `Spell.dbc` (`StartCooldown 0x6e2c60`), without a GCD.
    /// `ranged_ms` is `UNIT_FIELD_RANGEDATTACKTIME` when the cooldown follows the swing speed,
    /// folded into the category timer (`0x6e2b60`).
    fn start_spell(&mut self, spell_id: u32, spell: &SpellDisplay, ranged_ms: u32, now: Instant) {
        let recovery_ms = spell.recovery_ms;
        let category_ms = spell.category_recovery_ms.saturating_add(ranged_ms);
        self.add(
            now,
            spell_id,
            0,
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(recovery_ms)),
            },
            spell.category,
            spell.category_wildcard,
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(category_ms)),
            },
            spell.cooldown_on_event(),
            0,
            Duration::ZERO,
        );
    }

    /// An item use's cooldown (`StartCooldown 0x6e2c60`): the item's values, a negative one
    /// falling back to the spell's `Spell.dbc` value.
    fn start_item(
        &mut self,
        item_entry: u32,
        use_spell: &ItemUseSpell,
        spell: Option<&SpellDisplay>,
        now: Instant,
    ) {
        let recovery_ms = if use_spell.cooldown_ms >= 0 {
            u32::try_from(use_spell.cooldown_ms).unwrap_or(u32::MAX)
        } else {
            spell.map_or(0, |s| s.recovery_ms)
        };
        let category_ms = if use_spell.category_cooldown_ms >= 0 {
            u32::try_from(use_spell.category_cooldown_ms).unwrap_or(u32::MAX)
        } else {
            spell.map_or(0, |s| s.category_recovery_ms)
        };
        self.add(
            now,
            use_spell.spell_id,
            item_entry,
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(recovery_ms)),
            },
            use_spell.category,
            spell.is_some_and(|s| s.category == use_spell.category && s.category_wildcard),
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(category_ms)),
            },
            spell.is_some_and(|s| s.cooldown_on_event()),
            0,
            Duration::ZERO,
        );
    }

    /// Arm the GCD at cast send (`StartGlobalCooldown 0x6e2de0`, from `0x6e58fb`), unless
    /// `startRecoveryCategory` and `startRecoveryTime` are both 0 (`0x6e2e0f`).
    fn start_gcd(&mut self, spell_id: u32, spell: &SpellDisplay, now: Instant) {
        if spell.start_recovery_category == 0 && spell.start_recovery_ms == 0 {
            return;
        }
        let duration_ms = spell.start_recovery_ms;
        if duration_ms == 0 {
            return;
        }
        self.add(
            now,
            spell_id,
            0,
            Timer::none(now),
            0,
            false,
            Timer::none(now),
            spell.cooldown_on_event(),
            spell.start_recovery_category,
            Duration::from_millis(u64::from(duration_ms)),
        );
    }

    /// Clear the GCD of a spell's records (`0x6e1630`), on a failed cast.
    fn clear_gcd(&mut self, spell_id: u32, now: Instant) {
        let mut touched = false;
        for r in &mut self.records {
            if r.spell_id == spell_id && !r.gcd.is_zero() {
                r.gcd_category = 0;
                r.gcd = Duration::ZERO;
                touched = true;
            }
        }
        if touched {
            self.prune(now);
            self.bump();
        }
    }

    /// `SMSG_COOLDOWN_EVENT` (`0x6e1790`, force 0): an on-hold record's starts become now
    /// (`0x6e185a`-`0x6e1863`), and with the recovery start the GCD leg's.
    fn cooldown_event(&mut self, spell_id: u32, now: Instant) {
        let mut touched = false;
        for r in &mut self.records {
            if r.spell_id == spell_id && r.on_hold {
                r.recovery.start = now;
                r.category_recovery.start = now;
                r.on_hold = false;
                touched = true;
            }
        }
        if touched {
            self.bump();
        }
    }

    /// `SMSG_CLEAR_COOLDOWN` and the cast-fail revert (`0x6e1790`, force 1).
    fn clear_spell(&mut self, spell_id: u32) {
        let before = self.records.len();
        self.records.retain(|r| r.spell_id != spell_id);
        if self.records.len() != before {
            self.bump();
        }
    }

    /// `SMSG_COOLDOWN_CHEAT` (`0x6e9700`).
    fn wipe(&mut self) {
        if !self.records.is_empty() {
            self.records.clear();
            self.bump();
        }
    }

    /// One `SMSG_SPELL_COOLDOWN` entry (`0x6e9460`): a nonzero duration is the recovery with no
    /// category timer; zero means the spell's own `Spell.dbc` pair.
    fn apply_wire_cooldown(
        &mut self,
        spell_id: u32,
        cooldown_ms: u32,
        spell: Option<&SpellDisplay>,
        now: Instant,
    ) {
        let on_hold = spell.is_some_and(|s| s.cooldown_on_event());
        let (recovery_ms, category, category_ms) = if cooldown_ms != 0 {
            (cooldown_ms, spell.map_or(0, |s| s.category), 0)
        } else {
            match spell {
                Some(s) => (s.recovery_ms, s.category, s.category_recovery_ms),
                None => (0, 0, 0),
            }
        };
        let (gcd_category, gcd_ms) = if on_hold {
            (0, 0)
        } else {
            match spell {
                Some(s) => (s.start_recovery_category, s.start_recovery_ms),
                None => (0, 0),
            }
        };
        self.add(
            now,
            spell_id,
            0,
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(recovery_ms)),
            },
            category,
            spell.is_some_and(|s| s.category == category && s.category_wildcard),
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(category_ms)),
            },
            on_hold,
            gcd_category,
            Duration::from_millis(u64::from(gcd_ms)),
        );
    }

    /// One `SMSG_INITIAL_SPELLS` cooldown: the wire carries the remainder, so the record starts
    /// now. A permanent cooldown (the category word's top bit) arrives as 1 ms and is kept.
    fn seed_initial(&mut self, cd: &SpellCooldown, now: Instant) {
        self.add(
            now,
            u32::from(cd.spell_id),
            u32::from(cd.item_id),
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(cd.spell_cd_ms)),
            },
            u32::from(cd.category & 0x7FFF),
            false,
            Timer {
                start: now,
                duration: Duration::from_millis(u64::from(cd.category_cd_ms)),
            },
            false,
            0,
            Duration::ZERO,
        );
    }

    /// `GetCooldownInfo 0x6e13e0`: the latest end over every record's three legs, in list order.
    /// A positive `item_category` (the item's own `spellcategory`) replaces the spell's category in
    /// the category leg (`0x6e1492`); 0 keeps the spell's.
    fn info(
        &self,
        spell_id: u32,
        item_entry: u32,
        item_category: u32,
        spell: Option<&SpellDisplay>,
        now: Instant,
    ) -> CooldownInfo {
        let mut out = CooldownInfo {
            start: now,
            remaining_ms: 0,
            duration_ms: 0,
            enabled: true,
        };
        if spell.is_some_and(|s| s.cooldown_query_excluded()) {
            return out;
        }
        let category = match item_category {
            0 => spell.map_or(0, |s| s.category),
            c => c,
        };
        let start_recovery_category = spell.map_or(0, |s| s.start_recovery_category);
        let ms = |d: Duration| d.as_millis().min(u128::from(u32::MAX)) as u32;
        let mut best_end = now;
        let mut leg = |end: Instant, start: Instant, duration: Duration| {
            if end < best_end {
                return false;
            }
            best_end = end;
            out.start = start;
            out.duration_ms = ms(duration);
            true
        };
        let mut enabled = true;
        for r in &self.records {
            if r.spell_id == spell_id
                && r.item_id == item_entry
                && (!r.recovery.duration.is_zero() || r.on_hold)
            {
                let passed = if r.on_hold {
                    let end = now + r.recovery.duration + Duration::from_millis(1);
                    leg(end, now, Duration::from_millis(1))
                } else {
                    let end = r.recovery.start + r.recovery.duration;
                    leg(end, r.recovery.start, r.recovery.duration)
                };
                if passed {
                    enabled &= !r.on_hold;
                }
            }
            if ((r.category != 0 && r.category == category) || r.category_wildcard)
                && !r.category_recovery.duration.is_zero()
            {
                let passed = if r.on_hold {
                    leg(
                        now + r.category_recovery.duration,
                        now,
                        r.category_recovery.duration,
                    )
                } else {
                    let end = r.category_recovery.start + r.category_recovery.duration;
                    leg(end, r.category_recovery.start, r.category_recovery.duration)
                };
                if passed {
                    enabled &= !r.on_hold;
                }
            }
            if r.gcd_category == start_recovery_category && !r.gcd.is_zero() {
                leg(r.recovery.start + r.gcd, r.recovery.start, r.gcd);
            }
        }
        out.remaining_ms = ms(best_end.saturating_duration_since(now));
        out.enabled = enabled;
        out
    }
}

/// One cooldown mutation, parked by the thread that saw it and resolved on the UI tick, which alone
/// holds the `Spell.dbc` rows.
pub(crate) enum Fact {
    /// `SMSG_INITIAL_SPELLS`: the cooldowns still running at world entry.
    Initial(Vec<SpellCooldown>),
    /// Our own `SMSG_SPELL_GO`: the spell leg (`0x6e8498`) or, when the wire names the cast item,
    /// the item leg (`0x6e8566`). `item_entry` is 0 for a plain spell.
    Go { spell: u32, item_entry: u32 },
    /// The GCD armed at a send (`0x6e58fb`), a spell cast or an item used.
    Gcd { spell: u32 },
    /// `SMSG_SPELL_COOLDOWN`, one entry; a 0 ms duration means the row's own pair.
    Wire { spell: u32, ms: u32 },
    /// `SMSG_CLEAR_COOLDOWN`.
    Clear { spell: u32 },
    /// `SMSG_COOLDOWN_EVENT`: a parked record's timers start now.
    Event { spell: u32 },
    /// `SMSG_COOLDOWN_CHEAT`.
    Cheat,
    /// A refused cast: the GCD armed at its send is cleared (`0x6e1d83`, `0x6e1630`).
    Fail { spell: u32 },
}

struct Dated {
    fact: Fact,
    at: Instant,
}

static FACTS: Mutex<Vec<Dated>> = Mutex::new(Vec::new());
static STORE: Mutex<Cooldowns> = Mutex::new(Cooldowns {
    records: Vec::new(),
    generation: 0,
    expiry_epoch: 0,
});

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Park one fact, stamped with its arrival.
pub(crate) fn note(fact: Fact) {
    lock(&FACTS).push(Dated {
        fact,
        at: Instant::now(),
    });
}

/// The facts parked since the last drain.
fn take() -> Vec<Dated> {
    std::mem::take(&mut *lock(&FACTS))
}

/// Run one mutation on the list.
pub(crate) fn edit<R>(f: impl FnOnce(&mut Cooldowns, Instant) -> R) -> R {
    let mut store = lock(&STORE);
    f(&mut store, Instant::now())
}

/// Read one query off the list.
pub(crate) fn read(
    spell_id: u32,
    item_entry: u32,
    item_category: u32,
    spell: Option<&SpellDisplay>,
    now: Instant,
) -> CooldownInfo {
    lock(&STORE).info(spell_id, item_entry, item_category, spell, now)
}

/// The event edge: `0x4b31b0`'s flush fires on its movement.
pub(crate) fn generation() -> u64 {
    lock(&STORE).generation
}

/// The feed edge: the event edge plus a pruned expiry, so a gated push sees a timer run out.
pub(crate) fn feed_epoch() -> u64 {
    lock(&STORE).feed_epoch()
}

/// Sweep the list, firing nothing: the feeds call it each frame so an expiry moves the feed edge.
pub(crate) fn sweep(now: Instant) -> bool {
    let mut store = lock(&STORE);
    let pending = store.sweep_pending(now);
    if pending {
        store.prune(now);
    }
    pending
}

/// The session's list, empty for the next login: `SMSG_INITIAL_SPELLS` re-sends every running
/// cooldown at world entry, so a surviving record would outlive the fresh one.
pub(crate) fn clear_session() {
    lock(&STORE).wipe();
}

/// Resolve the parked facts into records. `row` answers a spell id with its `Spell.dbc` row and
/// `ranged_ms` is the caster's own `UNIT_FIELD_RANGEDATTACKTIME`.
pub(crate) fn drain<'a>(row: &mut dyn FnMut(u32) -> Option<&'a SpellDisplay>, ranged_ms: u32) {
    let facts = take();
    if facts.is_empty() {
        return;
    }
    for dated in facts {
        let at = dated.at;
        match dated.fact {
            Fact::Initial(rows) => {
                let mut store = lock(&STORE);
                for cd in &rows {
                    store.seed_initial(cd, at);
                }
            }
            Fact::Go { spell, item_entry } => {
                // The fork reads the cast item's own ON_USE block (`0x6e8566`); a template that
                // was never streamed, or names another spell, takes the spell leg unmodified.
                let display = row(spell);
                let use_spell = (item_entry != 0)
                    .then(|| crate::net::ui_item_template(item_entry))
                    .flatten()
                    .and_then(|t| t.use_spell)
                    .filter(|u| u.spell_id == spell);
                let mut store = lock(&STORE);
                match use_spell {
                    Some(u) => store.start_item(item_entry, &u, display, at),
                    None => {
                        if let Some(d) = display {
                            let pad = d.ranged_speed_cooldown().then_some(ranged_ms).unwrap_or(0);
                            store.start_spell(spell, d, pad, at);
                        }
                    }
                }
            }
            Fact::Gcd { spell } => {
                if let Some(d) = row(spell) {
                    lock(&STORE).start_gcd(spell, d, at);
                }
            }
            Fact::Wire { spell, ms } => {
                let display = row(spell);
                lock(&STORE).apply_wire_cooldown(spell, ms, display, at);
            }
            Fact::Clear { spell } => lock(&STORE).clear_spell(spell),
            Fact::Event { spell } => {
                lock(&STORE).cooldown_event(spell, at);
            }
            Fact::Cheat => lock(&STORE).wipe(),
            Fact::Fail { spell } => {
                lock(&STORE).clear_gcd(spell, at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spell(
        category: u32,
        recovery_ms: u32,
        category_recovery_ms: u32,
        gcd: (u32, u32),
        attributes: u32,
    ) -> SpellDisplay {
        SpellDisplay {
            category,
            recovery_ms,
            category_recovery_ms,
            start_recovery_category: gcd.0,
            start_recovery_ms: gcd.1,
            attributes,
            ..Default::default()
        }
    }

    fn fireball() -> SpellDisplay {
        spell(0, 0, 0, (133, 1500), 0x10_0000)
    }

    /// Charge-shaped: category 44, 15 s category cooldown, no GCD pair.
    fn charge() -> SpellDisplay {
        spell(44, 0, 15_000, (0, 0), 0)
    }

    #[test]
    fn the_gcd_spreads_by_start_recovery_category_and_the_go_insert_keeps_it() {
        let t0 = Instant::now();
        let mut cds = Cooldowns::default();
        cds.start_gcd(133, &fireball(), t0);
        // The GO self-insert is its own node beside the GCD (`0x6e12c0` never matches by id).
        let nova = spell(35, 25_000, 0, (133, 1500), 0);
        cds.start_gcd(122, &nova, t0);
        cds.start_spell(122, &nova, 0, t0 + Duration::from_millis(100));

        let mid = t0 + Duration::from_millis(200);
        assert_eq!(
            cds.info(133, 0, 0, Some(&fireball()), mid).remaining_ms,
            1300,
            "the GO insert must not eat the running GCD"
        );
        assert_eq!(
            cds.info(122, 0, 0, Some(&nova), mid).duration_ms,
            25_000,
            "the button reads its own, longer, recovery"
        );
    }

    #[test]
    fn a_category_cooldown_reaches_its_siblings_and_the_gcd_locks_a_press() {
        let t0 = Instant::now();
        let mut cds = Cooldowns::default();
        cds.start_spell(100, &charge(), 0, t0);
        let mid = t0 + Duration::from_secs(5);
        let sibling = spell(44, 0, 15_000, (0, 0), 0);
        let s = cds.info(999, 0, 0, Some(&sibling), mid);
        assert_eq!((s.remaining_ms, s.duration_ms), (10_000, 15_000));
        assert_eq!(cds.info(133, 0, 0, Some(&fireball()), mid).remaining_ms, 0);

        let mut cds = Cooldowns::default();
        cds.start_gcd(772, &fireball(), t0);
        let mid = t0 + Duration::from_millis(200);
        assert!(cds.info(133, 0, 0, Some(&fireball()), mid).remaining_ms > 0);
        assert_eq!(
            cds.info(
                133,
                0,
                0,
                Some(&fireball()),
                t0 + Duration::from_millis(1501)
            )
            .remaining_ms,
            0
        );
    }

    #[test]
    fn a_parked_record_reads_one_millisecond_from_now_disabled() {
        let t0 = Instant::now();
        let mut cds = Cooldowns::default();
        // Stealth-shaped: 10 s recovery, parked by `SPELL_ATTR_COOLDOWN_ON_EVENT` (bit 25).
        let stealth = spell(0, 10_000, 0, (133, 1000), 0x0200_0000);
        cds.start_spell(1784, &stealth, 0, t0);

        let now = t0 + Duration::from_secs(7);
        let info = cds.info(1784, 0, 0, Some(&stealth), now);
        assert_eq!((info.duration_ms, info.enabled), (1, false));
        assert_eq!(info.remaining_ms, 10_001);
        assert_eq!(info.ui_triple(now, 42.0), Some((0, 1, false)));

        cds.cooldown_event(1784, now);
        let running = cds.info(1784, 0, 0, Some(&stealth), now + Duration::from_secs(4));
        assert_eq!(
            (running.remaining_ms, running.duration_ms, running.enabled),
            (6_000, 10_000, true)
        );
    }

    #[test]
    fn a_wire_cooldown_takes_the_server_ms_or_the_rows_own_pair() {
        let t0 = Instant::now();
        let mut cds = Cooldowns::default();
        cds.apply_wire_cooldown(133, 8_000, Some(&fireball()), t0);
        let locked = cds.info(133, 0, 0, Some(&fireball()), t0 + Duration::from_secs(3));
        assert_eq!((locked.remaining_ms, locked.duration_ms), (5_000, 8_000));

        let mut cds = Cooldowns::default();
        cds.apply_wire_cooldown(100, 0, Some(&charge()), t0);
        let ch = cds.info(100, 0, 0, Some(&charge()), t0 + Duration::from_secs(5));
        assert_eq!((ch.remaining_ms, ch.duration_ms), (10_000, 15_000));
    }

    /// The triple one arm derives is the same every frame, and a re-arm never aliases it.
    #[test]
    fn one_arm_derives_one_start_whatever_frame_reads_it() {
        let anchor0 = Instant::now();
        let mut cds = Cooldowns::default();
        cds.start_gcd(133, &fireball(), anchor0 + Duration::from_millis(4));
        let read1 = cds
            .info(
                133,
                0,
                0,
                Some(&fireball()),
                anchor0 + Duration::from_millis(4),
            )
            .ui_triple(anchor0, 10.000);
        let read2 = cds
            .info(
                133,
                0,
                0,
                Some(&fireball()),
                anchor0 + Duration::from_millis(20),
            )
            .ui_triple(anchor0 + Duration::from_millis(16), 10.016);
        assert_eq!(read1, Some((10_004, 1500, true)));
        assert_eq!(read1, read2);
    }

    #[test]
    fn a_fail_clears_the_gcd_and_an_empty_prune_moves_nothing() {
        let t0 = Instant::now();
        let mut cds = Cooldowns::default();
        cds.start_gcd(133, &fireball(), t0);
        let epoch = cds.feed_epoch();
        cds.prune(t0 + Duration::from_millis(100));
        assert_eq!(cds.feed_epoch(), epoch, "an empty prune is silent");

        cds.clear_gcd(133, t0 + Duration::from_millis(200));
        cds.clear_spell(133);
        assert!(cds.records.is_empty());
        cds.prune(t0 + Duration::from_secs(5));
        assert_eq!(
            cds.info(133, 0, 0, Some(&fireball()), t0).remaining_ms,
            0,
            "the refused cast left no lock behind"
        );
    }
}
