//! What the user typed in a card's `code` blocks, shared by the corner card of
//! `kova ask` (`crate::ask_card`) and the views agents dock in panes
//! (`crate::window::dock_view`). A new version of the card must not throw away
//! a text being typed: it is carried over to the block it was meant for.

use std::collections::HashMap;

use crate::decision_card::{Block, Card};

#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockEdit {
    /// The card's own text and label for that block, on `CardEdits::version`.
    original: String,
    label: Option<String>,
    text: String,
    /// Typed on an earlier version than the one shown.
    carried: bool,
}

/// The user's texts for one card, and the card version they apply to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardEdits {
    version: u32,
    blocks: HashMap<usize, BlockEdit>,
    /// A click delivered these texts: the next version is the asker's reply to
    /// them, so they are not carried over it.
    sent: bool,
}

fn code_blocks(card: &Card) -> impl Iterator<Item = (usize, &String, &Option<String>)> {
    card.blocks.iter().enumerate().filter_map(|(i, b)| match b {
        Block::Code { text, label } => Some((i, text, label)),
        _ => None,
    })
}

impl CardEdits {
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The text block `block` of `card` (at `version`) now holds.
    pub fn record(&mut self, version: u32, card: &Card, block: usize, text: String) {
        if self.version != version {
            *self = CardEdits { version, ..CardEdits::default() };
        }
        let Some((_, original, label)) = code_blocks(card).find(|(i, ..)| *i == block) else { return };
        let before = self.blocks.get(&block);
        if before.map(|b| &b.text).unwrap_or(original) != &text {
            self.sent = false;
        }
        let carried = before.is_some_and(|b| b.carried);
        self.blocks.insert(block, BlockEdit { original: original.clone(), label: label.clone(), text, carried });
    }

    /// The user's text for `block`, and whether it was typed on an earlier version.
    pub fn text(&self, version: u32, block: usize) -> Option<(&str, bool)> {
        let b = self.blocks.get(&block).filter(|_| self.version == version)?;
        Some((&b.text, b.carried && b.text != b.original))
    }

    pub fn texts(&self) -> Vec<(usize, String)> {
        self.blocks.iter().map(|(i, b)| (*i, b.text.clone())).collect()
    }

    pub fn mark_sent(&mut self) {
        self.sent = true;
    }

    /// The card is now `card`, at `version`. A text the user changed and has not
    /// sent goes to the block with the same label (the one at the same place if
    /// several have it). No such block: it is dropped, because a text written
    /// for one recipient must never land in another's block.
    pub fn carry_to(&mut self, version: u32, card: &Card) {
        if self.version == version {
            return;
        }
        let old = std::mem::replace(self, CardEdits { version, ..CardEdits::default() });
        if old.sent {
            return;
        }
        for (index, edit) in old.blocks.into_iter().filter(|(_, e)| e.text != e.original) {
            let same: Vec<(usize, &String)> =
                code_blocks(card).filter(|(_, _, l)| **l == edit.label).map(|(i, t, _)| (i, t)).collect();
            let target = match same.as_slice() {
                [only] => Some(*only),
                several => several.iter().find(|(i, _)| *i == index).copied(),
            };
            if let Some((i, text)) = target {
                self.blocks.insert(i, BlockEdit { original: text.clone(), carried: true, ..edit });
            }
        }
    }
}

/// The caption of a block showing a carried text: the asker's new text is not
/// what is on screen, and the user should know.
pub fn carried_caption(label: Option<&str>) -> String {
    format!("{} · your text, kept over the update", label.unwrap_or("Text"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(blocks: &[(Option<&str>, &str)]) -> Card {
        let blocks: Vec<_> = blocks
            .iter()
            .map(|(label, text)| match label {
                Some(l) => serde_json::json!({"type": "code", "label": l, "text": text}),
                None => serde_json::json!({"type": "context", "text": text}),
            })
            .collect();
        let doc = serde_json::json!({"version": 1, "title": "T", "blocks": blocks, "actions": [{"id": "ok", "label": "OK"}]});
        let facts = crate::decision_card::AskerFacts { session_id: None, claude: false };
        crate::decision_card::validate(&doc, None, &facts).unwrap()
    }

    fn typed(card: &Card, block: usize, text: &str) -> CardEdits {
        let mut e = CardEdits::default();
        e.record(1, card, block, text.into());
        e
    }

    #[test]
    fn a_new_version_keeps_the_text_being_typed() {
        let mut e = typed(&card(&[(Some("Draft"), "a")]), 0, "mine");
        // The block moved down: its label finds it.
        e.carry_to(2, &card(&[(None, "new context"), (Some("Draft"), "b")]));
        assert_eq!(e.text(2, 1), Some(("mine", true)));
        assert_eq!(e.texts(), vec![(1, "mine".to_string())]);
        assert_eq!(e.text(1, 0), None, "nothing is left for the old version");
        // And a second update keeps it still.
        e.carry_to(3, &card(&[(Some("Draft"), "c")]));
        assert_eq!(e.text(3, 0), Some(("mine", true)));
    }

    #[test]
    fn a_text_left_as_it_was_gives_way_to_the_new_one() {
        let mut e = typed(&card(&[(Some("Draft"), "a")]), 0, "a");
        e.carry_to(2, &card(&[(Some("Draft"), "b")]));
        assert_eq!(e.text(2, 0), None);
    }

    #[test]
    fn a_sent_text_is_not_carried_unless_changed_again() {
        let one = card(&[(Some("Draft"), "a")]);
        let two = card(&[(Some("Draft"), "rewritten")]);
        let mut e = typed(&one, 0, "mine");
        e.mark_sent();
        let mut again = e.clone();
        e.carry_to(2, &two);
        assert_eq!(e.text(2, 0), None, "the new version answers the click");
        again.record(1, &one, 0, "mine, more".into());
        again.carry_to(2, &two);
        assert_eq!(again.text(2, 0), Some(("mine, more", true)));
    }

    #[test]
    fn a_text_never_lands_in_another_recipients_block() {
        let mut e = typed(&card(&[(Some("DM Bob"), "a")]), 0, "for Bob");
        e.carry_to(2, &card(&[(Some("DM Alice"), "b")]));
        assert!(e.texts().is_empty());
        // Same label twice: the same place decides.
        let mut e = typed(&card(&[(Some("D"), "a"), (Some("D"), "b")]), 1, "second");
        e.carry_to(2, &card(&[(Some("D"), "c"), (Some("D"), "d")]));
        assert_eq!(e.texts(), vec![(1, "second".to_string())]);
    }
}
