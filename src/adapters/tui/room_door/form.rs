//! The New room form: what the operator typed, held until Enter creates the room.
//!
//! The form keeps only text and picks; the daemon judges every limit again. A refusal it
//! sends back is shown under the fields and nothing typed is lost.

use super::words::{parse_money, parse_tokens};
use crate::adapters::shared_room::{Budget, MAX_NAME_BYTES, MAX_TOPIC_BYTES, PairedPeer};
use crate::domain::models::PeerId;

/// A number field holds a short figure.
const MAX_FIGURE_CHARS: usize = 12;

/// The form's fields, in tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Name,
    Topic,
    BudgetMoney,
    BudgetTokens,
    LimitMoney,
    LimitTokens,
    Picker,
}

const ORDER: [Field; 7] = [
    Field::Name,
    Field::Topic,
    Field::BudgetMoney,
    Field::BudgetTokens,
    Field::LimitMoney,
    Field::LimitTokens,
    Field::Picker,
];

/// What a valid form asks for.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ask {
    pub name: String,
    pub topic: String,
    pub budget: Budget,
    pub own_limit: Budget,
    pub invite: Vec<PeerId>,
}

#[derive(Debug)]
pub(super) struct Form {
    pub name: String,
    pub topic: String,
    pub budget_money: String,
    pub budget_tokens: String,
    pub limit_money: String,
    pub limit_tokens: String,
    pub on: Field,
    /// The paired agents, once the host answered; `None` while it has not.
    pub peers: Option<Vec<PairedPeer>>,
    pub picked: Vec<bool>,
    pub cursor: usize,
    pub error: Option<String>,
    /// The create frame is out and unanswered.
    pub creating: bool,
}

impl Form {
    pub(super) fn new() -> Self {
        Self {
            name: String::new(),
            topic: String::new(),
            budget_money: String::new(),
            budget_tokens: String::new(),
            limit_money: String::new(),
            limit_tokens: String::new(),
            on: Field::Name,
            peers: None,
            picked: Vec::new(),
            cursor: 0,
            error: None,
            creating: false,
        }
    }

    /// Offer the picker its agents; picks already made on the same agents stay.
    pub(super) fn offer(&mut self, peers: Vec<PairedPeer>) {
        let kept: Vec<PeerId> = self.picks();
        self.picked = peers.iter().map(|peer| kept.contains(&peer.peer)).collect();
        self.cursor = self.cursor.min(peers.len().saturating_sub(1));
        self.peers = Some(peers);
    }

    fn picks(&self) -> Vec<PeerId> {
        self.peers
            .iter()
            .flatten()
            .zip(&self.picked)
            .filter(|(_, picked)| **picked)
            .map(|(peer, _)| peer.peer.clone())
            .collect()
    }

    pub(super) fn picked_count(&self) -> usize {
        self.picked.iter().filter(|picked| **picked).count()
    }

    fn text_mut(&mut self) -> Option<(&mut String, usize)> {
        match self.on {
            Field::Name => Some((&mut self.name, MAX_NAME_BYTES)),
            Field::Topic => Some((&mut self.topic, MAX_TOPIC_BYTES)),
            Field::BudgetMoney => Some((&mut self.budget_money, MAX_FIGURE_CHARS)),
            Field::BudgetTokens => Some((&mut self.budget_tokens, MAX_FIGURE_CHARS)),
            Field::LimitMoney => Some((&mut self.limit_money, MAX_FIGURE_CHARS)),
            Field::LimitTokens => Some((&mut self.limit_tokens, MAX_FIGURE_CHARS)),
            Field::Picker => None,
        }
    }

    /// Type `c` into the focused field. A character the field cannot hold is dropped. In the
    /// picker `j` and `k` move the cursor.
    pub(super) fn type_char(&mut self, c: char) {
        self.error = None;
        if self.on == Field::Picker {
            match c {
                'j' => self.down(),
                'k' => self.up(),
                _ => {}
            }
            return;
        }
        let figure = matches!(
            self.on,
            Field::BudgetMoney | Field::BudgetTokens | Field::LimitMoney | Field::LimitTokens
        );
        let Some((text, max)) = self.text_mut() else {
            return;
        };
        if c.is_control() {
            return;
        }
        if figure {
            if !(c.is_ascii_digit() || matches!(c, '.' | '$' | 'k' | 'K' | 'm' | 'M'))
                || text.chars().count() >= max
            {
                return;
            }
        } else if text.len() + c.len_utf8() > max {
            return;
        }
        text.push(c);
    }

    pub(super) fn backspace(&mut self) {
        self.error = None;
        if let Some((text, _)) = self.text_mut() {
            text.pop();
        }
    }

    pub(super) fn next(&mut self) {
        self.step(1);
    }

    pub(super) fn prev(&mut self) {
        self.step(ORDER.len() - 1);
    }

    fn step(&mut self, by: usize) {
        let at = ORDER.iter().position(|f| *f == self.on).unwrap_or(0);
        self.on = ORDER[(at + by) % ORDER.len()];
    }

    pub(super) fn up(&mut self) {
        if self.on == Field::Picker {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    pub(super) fn down(&mut self) {
        if self.on == Field::Picker {
            let last = self.picked.len().saturating_sub(1);
            self.cursor = (self.cursor + 1).min(last);
        }
    }

    /// Space on the picker picks or drops the agent under the cursor; elsewhere it is a
    /// space.
    pub(super) fn toggle(&mut self) {
        if self.on == Field::Picker {
            if let Some(picked) = self.picked.get_mut(self.cursor) {
                *picked = !*picked;
            }
        } else {
            self.type_char(' ');
        }
    }

    /// The room this form asks for, or the sentence that says what is wrong with it.
    pub(super) fn ask(&self) -> Result<Ask, String> {
        let figure = |text: &str, what: &str, parse: fn(&str) -> Result<Option<u64>, ()>| {
            parse(text).map_err(|()| format!("{what} is not a figure"))
        };
        let budget = Budget {
            cost_micros: figure(&self.budget_money, "The budget money", parse_money)?,
            tokens: figure(&self.budget_tokens, "The budget tokens", parse_tokens)?,
        };
        let own_limit = Budget {
            cost_micros: figure(&self.limit_money, "Your limit money", parse_money)?,
            tokens: figure(&self.limit_tokens, "Your limit tokens", parse_tokens)?,
        };
        Ok(Ask {
            name: self.name.trim().to_owned(),
            topic: self.topic.trim().to_owned(),
            budget,
            own_limit,
            invite: self.picks(),
        })
    }
}
