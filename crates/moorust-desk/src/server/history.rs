//! The notifications shown so far, for the bell on the panel: the last ones are kept in
//! memory, with the time they came, so that a message that went by too fast can be read.

use std::collections::VecDeque;

/// How many are kept; older ones are dropped.
pub const KEEP: usize = 50;

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// "HH:MM", as the panel's clock showed it.
    pub time: String,
    pub text: String,
}

#[derive(Default)]
pub struct History {
    notes: VecDeque<Note>,
    unread: usize,
    /// Do not disturb: notifications are still kept, but not shown as they come.
    pub quiet: bool,
}

impl History {
    pub fn push(&mut self, time: &str, text: &str) {
        if self.notes.len() == KEEP {
            self.notes.pop_front();
        }
        self.notes.push_back(Note { time: time.to_string(), text: text.to_string() });
        self.unread = (self.unread + 1).min(self.notes.len());
    }

    /// The newest first, as the list shows them.
    pub fn newest_first(&self) -> impl Iterator<Item = &Note> {
        self.notes.iter().rev()
    }

    pub fn len(&self) -> usize {
        self.notes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    /// How many came since the list was last looked at: the bell's dot.
    pub fn unread(&self) -> usize {
        self.unread
    }

    pub fn seen(&mut self) {
        self.unread = 0;
    }

    /// Forget them all; do not disturb stays as it was.
    pub fn clear(&mut self) {
        self.notes.clear();
        self.unread = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_ones_newest_first() {
        let mut h = History::default();
        assert!(h.is_empty());
        h.push("09:00", "first");
        h.push("09:01", "second");
        assert_eq!(h.unread(), 2);
        let texts: Vec<&str> = h.newest_first().map(|n| n.text.as_str()).collect();
        assert_eq!(texts, ["second", "first"]);
        assert_eq!(h.newest_first().next().unwrap().time, "09:01");
        h.seen();
        assert_eq!(h.unread(), 0);
        for i in 0..KEEP + 7 {
            h.push("10:00", &format!("n{}", i));
        }
        assert_eq!(h.len(), KEEP);
        // The oldest went first; the unread count never passes what is kept.
        assert_eq!(h.newest_first().next().unwrap().text, format!("n{}", KEEP + 6));
        assert_eq!(h.newest_first().last().unwrap().text, "n7");
        assert_eq!(h.unread(), KEEP);
        h.quiet = true;
        h.clear();
        assert!(h.is_empty() && h.unread() == 0 && h.quiet);
    }
}
