//! The `$`-token expansion of server-authored NPC text (gossip greetings, questgiver panels,
//! quest-log bodies). The client, not the server, expands these: the reference routes its call
//! sites through one expander (`0x506f70`, token handler `0x5070a0`), and `benilla-app`'s
//! `npc_text` is the ported law. The FFI used to expand `$N` alone at each push; this is that
//! same law over the fields this layer holds.
//!
//! - Accepted set `B C E G N R T W`, in either case; anything else re-emits the `$` and keeps the
//!   letter as text.
//! - A decimal prefix is consumed ahead of every token, but only `W` and `E` read it.
//! - Case is the output switch for `R`/`C`/`T` (lower-cased output), as `_strlwr` does.

use crate::net;
use crate::ui_feed;

/// Everything a token reads. Bad rows resolve to empty strings, never a fault: the reference
/// faults on a race/class id outside the table, which a hostile server could trigger.
struct Subject {
    name: String,
    race: String,
    class: String,
    gender: u8,
}

fn subject_of(guid: u64) -> Option<Subject> {
    if guid == 0 {
        return None;
    }
    let fields = net::ui_unit(guid)?.fields;
    let name = net::ui_names()
        .get(&guid)
        .cloned()
        .filter(|n| !n.is_empty())
        .or_else(|| net::ui_creature_name(guid))
        .unwrap_or_default();
    let race = fields
        .unit_race()
        .and_then(ui_feed::race_name)
        .unwrap_or_default();
    let class = fields
        .unit_class()
        .and_then(ui_feed::class_name)
        .unwrap_or_default();
    let gender = fields.unit_gender().unwrap_or(0);
    Some(Subject {
        name,
        race,
        class,
        gender,
    })
}

fn subject() -> Option<Subject> {
    let fields = net::ui_self_fields()?;
    let names = net::ui_names();
    let name = names.get(&net::ui_self_guid()).cloned().unwrap_or_default();
    let race = fields
        .unit_race()
        .and_then(ui_feed::race_name)
        .unwrap_or_default();
    let class = fields
        .unit_class()
        .and_then(ui_feed::class_name)
        .unwrap_or_default();
    let gender = fields.unit_gender().unwrap_or(0);
    Some(Subject {
        name,
        race,
        class,
        gender,
    })
}

/// Expand the macros in `text` against our own player. With no streamed self the person tokens
/// re-emit their `$`, which the next feed re-substitutes.
pub(crate) fn substitute(text: &str) -> String {
    substitute_over(text, None)
}

/// The same expansion against another unit as the subject, as the chat router does for a monster
/// line whose `$N` names the addressee (`0x49d5e4` reads the guid the packet carries).
pub(crate) fn substitute_subject(text: &str, guid: u64) -> String {
    if guid == 0 || text.is_empty() {
        return text.to_string();
    }
    substitute_over(text, Some(subject_of(guid)))
}

/// Expand with `subject` given up front, else late-bound against self: a read per string, not per
/// token. `Some(None)` is a resolved-but-unknown subject, which re-emits its tokens; `None` asks
/// for self.
fn substitute_over(text: &str, preset: Option<Option<Subject>>) -> String {
    if !text.contains('$') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    // Late-bound so a world-state read is taken once per string, not per token.
    let mut subject_memo: Option<Option<Subject>> = preset;
    let mut states: Option<std::collections::HashMap<u32, u32>> = None;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while chars.get(j).is_some_and(char::is_ascii_digit) {
            j += 1;
        }
        let mut fail = false;
        match chars.get(j).copied() {
            Some('B' | 'b') => {
                out.push('\n');
                i = j + 1;
            }
            Some(tok @ ('W' | 'w' | 'E' | 'e')) => {
                let n: u32 = chars[i + 1..j]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0);
                let key = if matches!(tok, 'E' | 'e') {
                    n.wrapping_neg()
                } else {
                    n
                };
                let table = states.get_or_insert_with(net::ui_world_states);
                out.push_str(&table.get(&key).copied().unwrap_or(0).to_string());
                i = j + 1;
            }
            Some('N' | 'n') => match subject_memo.get_or_insert_with(subject).as_ref() {
                Some(s) => {
                    out.push_str(&s.name);
                    i = j + 1;
                }
                None => fail = true,
            },
            Some(tok @ ('R' | 'r' | 'C' | 'c')) => {
                match subject_memo.get_or_insert_with(subject).as_ref() {
                    Some(s) => {
                        let name = if matches!(tok, 'R' | 'r') {
                            &s.race
                        } else {
                            &s.class
                        };
                        if tok.is_ascii_lowercase() {
                            out.push_str(&name.to_ascii_lowercase());
                        } else {
                            out.push_str(name);
                        }
                        i = j + 1;
                    }
                    None => fail = true,
                }
            }
            Some('G' | 'g' | 'T' | 't') => {
                match subject_memo.get_or_insert_with(subject).as_ref() {
                    Some(s) => {
                        let mut k = j + 1;
                        while chars.get(k) == Some(&' ') {
                            k += 1;
                        }
                        match parse_branch(&chars, k) {
                            Some((first, second, end)) => {
                                out.extend(if s.gender == 0 { first } else { second });
                                i = end;
                            }
                            // Malformed: the marker and its spaces go, the argument stays as text.
                            None => i = k,
                        }
                    }
                    None => fail = true,
                }
            }
            _ => fail = true,
        }
        if fail {
            out.push('$');
            i = j;
        }
    }
    out
}

/// `first:second;` — the two arms and the index past the `;`.
fn parse_branch(chars: &[char], start: usize) -> Option<(&[char], &[char], usize)> {
    let colon = (start..chars.len()).find(|&j| chars[j] == ':' || chars[j] == ';')?;
    if chars[colon] != ':' {
        return None;
    }
    let semi = (colon + 1..chars.len()).find(|&j| chars[j] == ';')?;
    Some((
        trim_spaces(&chars[start..colon]),
        trim_spaces(&chars[colon + 1..semi]),
        semi + 1,
    ))
}

fn trim_spaces(arm: &[char]) -> &[char] {
    let start = arm.iter().position(|&c| c != ' ').unwrap_or(arm.len());
    let end = arm.iter().rposition(|&c| c != ' ').map_or(start, |p| p + 1);
    &arm[start..end]
}
