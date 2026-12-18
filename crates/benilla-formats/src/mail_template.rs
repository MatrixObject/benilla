//! `MailTemplate.dbc`: the text a templated mail carries instead of its own body (`SMSG_MAIL_LIST_RESULT`'s
//! `mailTemplateId`). `GetInboxText` (`0x4af110`) takes the localized template body when a mail names a
//! template and has no item-text id (`0x4af217`), expands it for `$` tokens, and skips the text filter, which
//! runs only on cached item text (`0x4af266`).
//!
//! 10 columns of 40 B in 5875 (`reference`'s `dbc_schemas.tsv` row, and the store at `0xc0dab4` holds records
//! of `0x28`): `ID`, then `Text` as one 9-column loc-string block (8 locales, then flags). The reader takes
//! `[row + locale*4 + 4]` (`0x4af217`), the locale's column of that block. There is no subject column: a
//! templated mail's subject is the wire's.

use std::collections::HashMap;

use anyhow::{Context, Result};
use benilla_dbc::{FieldType, Schema, SchemaField};

use crate::chain::Chain;
use crate::dbc::{loc_str, parse, u32_at};

const MAIL_TEMPLATE: &str = "DBFilesClient\\MailTemplate.dbc";

/// One `MailTemplate.dbc` row, in the client's locale.
#[derive(Clone, Debug, Default)]
pub struct MailTemplate {
    pub id: u32,
    /// The letter's body, with the reference's `$n`/`$N` macros still in it.
    pub text: String,
}

/// Every template row, indexed by id. `GetInboxText` keys a mail's text by the wire's template id, so the
/// file's order is not used.
pub struct MailTemplateCatalog {
    by_id: HashMap<u32, MailTemplate>,
}

impl MailTemplateCatalog {
    /// The row for a template id; `None` for id 0 (no template) and one the table lacks.
    pub fn get(&self, id: u32) -> Option<&MailTemplate> {
        self.by_id.get(&id)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

pub(crate) fn schema() -> Schema {
    let mut s = Schema::new("MailTemplate");
    s.add_field(SchemaField::new("ID", FieldType::UInt32));
    s.add_field(SchemaField::new("Text", FieldType::String)); // locale 0
    s.add_field(SchemaField::new_array(
        "TextOtherLocales",
        FieldType::String,
        7,
    ));
    s.add_field(SchemaField::new("TextFlags", FieldType::UInt32));
    s
}

/// Read `MailTemplate.dbc` off the patch chain into a [`MailTemplateCatalog`].
pub fn load_mail_templates(chain: &mut Chain) -> Result<MailTemplateCatalog> {
    let bytes = chain
        .read_file(MAIL_TEMPLATE)
        .context("reading MailTemplate.dbc")?;
    let rs = parse(&bytes, schema(), "MailTemplate")?;
    let locale = chain.locale();
    let mut by_id = HashMap::with_capacity(rs.records().len());
    for r in rs.records() {
        let Some(id) = u32_at(r, 0) else { continue };
        by_id.insert(
            id,
            MailTemplate {
                id,
                text: loc_str(&rs, r, 1, locale).unwrap_or_default(),
            },
        );
    }
    Ok(MailTemplateCatalog { by_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 5875 layout: one text column per row, read in the install's locale.
    #[test]
    fn real_mail_template_layout_sanity() {
        let data = crate::wow_data_or_skip!();
        let mut chain = crate::open_chain(&data).expect("open chain");
        let cat = load_mail_templates(&mut chain).expect("load MailTemplate");
        assert_eq!(cat.len(), 96, "all 96 rows load");
        let filled = cat
            .by_id
            .values()
            .filter(|t| !t.text.is_empty())
            .count();
        assert_eq!(filled, cat.len(), "every template row has text in this locale");
        // Row 110 is a quest-reward letter that names its reader by macro: the tokens reach the
        // caller, which expands them, so no column is read twice or shifted.
        assert!(cat.get(110).is_some_and(|t| t.text.contains("$n")));
    }
}
