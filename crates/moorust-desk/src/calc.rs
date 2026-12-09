//! The calculator.

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const KEYS: [[&str; 4]; 5] = [["C", "(", ")", "/"], ["7", "8", "9", "*"], ["4", "5", "6", "-"], ["1", "2", "3", "+"], ["0", ".", "<-", "="]];
const SIZE: i32 = 56;
const TOP: i32 = 72;

#[derive(Default)]
pub struct Calc {
    line: String,
    /// The sum that gave the shown result.
    before: String,
}

fn rect(row: usize, col: usize) -> Rect {
    Rect { x: 8 + col as i32 * (SIZE + 6), y: TOP + row as i32 * (SIZE - 8), w: SIZE, h: SIZE - 14 }
}

/// + - * / with the usual precedence, brackets and signs.
pub fn evaluate(text: &str) -> Option<f64> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    fn sum(c: &[char], i: &mut usize, depth: u32) -> Option<f64> {
        let mut v = product(c, i, depth)?;
        while let Some(&op @ ('+' | '-')) = c.get(*i) {
            *i += 1;
            let r = product(c, i, depth)?;
            v = if op == '+' { v + r } else { v - r };
        }
        Some(v)
    }
    fn product(c: &[char], i: &mut usize, depth: u32) -> Option<f64> {
        let mut v = value(c, i, depth)?;
        while let Some(&op @ ('*' | '/')) = c.get(*i) {
            *i += 1;
            let r = value(c, i, depth)?;
            v = if op == '*' { v * r } else { v / r };
        }
        Some(v)
    }
    fn value(c: &[char], i: &mut usize, depth: u32) -> Option<f64> {
        if depth > 64 {
            return None;
        }
        match c.get(*i)? {
            '-' => {
                *i += 1;
                Some(-value(c, i, depth + 1)?)
            }
            '(' => {
                *i += 1;
                let v = sum(c, i, depth + 1)?;
                (c.get(*i) == Some(&')')).then_some(())?;
                *i += 1;
                Some(v)
            }
            _ => {
                let from = *i;
                while c.get(*i).is_some_and(|d| d.is_ascii_digit() || *d == '.') {
                    *i += 1;
                }
                c[from..*i].iter().collect::<String>().parse().ok()
            }
        }
    }
    let mut i = 0;
    let v = sum(&chars, &mut i, 0)?;
    (i == chars.len() && v.is_finite()).then_some(v)
}

fn show(v: f64) -> String {
    // Hide the last bits of binary fractions: 0.1+0.2 reads 0.3.
    let text = format!("{:.10}", v);
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" { "0".into() } else { text.into() }
}

impl Calc {
    fn press(&mut self, key: &str) {
        if self.line == "Error" {
            self.line.clear();
        }
        match key {
            "C" => (self.line, self.before) = (String::new(), String::new()),
            "<-" => {
                self.line.pop();
            }
            "=" if !self.line.is_empty() => {
                self.before = format!("{} =", self.line);
                self.line = evaluate(&self.line).map_or("Error".into(), show);
            }
            "=" => {}
            k if self.line.len() < 64 => self.line.push_str(k),
            _ => {}
        }
    }
}

impl App for Calc {
    fn size(&self) -> (i32, i32) {
        (4 * (SIZE + 6) + 10, TOP + 5 * (SIZE - 8) + 2)
    }

    fn title(&self) -> String {
        "Calculator".into()
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::BACK);
        c.fill(8, 8, c.w - 16, 56, ui::FIELD);
        let room = ((c.w - 28) / glyph_w()) as usize;
        for (text, y, colour) in [(&self.before, 14, ui::DIM), (&self.line, 40, ui::TEXT)] {
            let tail: String = text.chars().skip(text.chars().count().saturating_sub(room)).collect();
            c.text(c.w - 14 - tail.chars().count() as i32 * glyph_w(), y, &tail, colour);
        }
        for (r, row) in KEYS.iter().enumerate() {
            for (col, key) in row.iter().enumerate() {
                let colour = match *key {
                    "=" => ui::ACCENT,
                    "C" => ui::WARN,
                    _ => ui::BUTTON,
                };
                ui::button(c, rect(r, col), key, colour);
            }
        }
    }

    fn key(&mut self, p: Press) {
        match bytes_for(p.code, p.mods, p.locked, false).as_slice() {
            [b'\r'] | [b'='] => self.press("="),
            [0x7f] => self.press("<-"),
            [0x1b] | [b'c'] => self.press("C"),
            [b] if b"0123456789.+-*/()".contains(b) => self.press(&(*b as char).to_string()),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        for (r, row) in KEYS.iter().enumerate() {
            for (col, key) in row.iter().enumerate() {
                if rect(r, col).has(x, y) {
                    self.press(key);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums() {
        assert_eq!(evaluate("2+3*4"), Some(14.0));
        assert_eq!(evaluate("(2+3)*-4"), Some(-20.0));
        assert_eq!(show(evaluate("0.1+0.2").unwrap()), "0.3");
        assert_eq!(evaluate("1/0"), None);
        assert_eq!(evaluate("2+"), None);
        assert_eq!(evaluate("(1"), None);
    }
}
