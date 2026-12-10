//! Cursor motions, searching and text objects.

use super::editor::{class, is_blank, is_word, Editor, Kind, Pos};
use super::parse::Motion;
use super::render::index_at;
use crate::regex::Regex;

impl Editor {
    fn cls(&self, p: Pos, big: bool) -> u8 {
        self.line(p.0).get(p.1).map(|c| class(*c, big)).unwrap_or(0)
    }

    fn eol(&self, p: Pos) -> bool {
        p.1 >= self.len(p.0)
    }

    /// Next position including the virtual end-of-line position.
    fn next(&self, p: Pos) -> Option<Pos> {
        if p.1 < self.len(p.0) {
            Some((p.0, p.1 + 1))
        } else if p.0 < self.last() {
            Some((p.0 + 1, 0))
        } else {
            None
        }
    }

    fn prev(&self, p: Pos) -> Option<Pos> {
        if p.1 > 0 {
            Some((p.0, p.1 - 1))
        } else if p.0 > 0 {
            Some((p.0 - 1, self.len(p.0 - 1)))
        } else {
            None
        }
    }

    /// Next / previous real character, skipping line ends.
    fn next_char(&self, p: Pos) -> Option<Pos> {
        if p.1 + 1 < self.len(p.0) {
            return Some((p.0, p.1 + 1));
        }
        (p.0 + 1..self.nlines()).find(|&y| self.len(y) > 0).map(|y| (y, 0))
    }

    fn prev_char(&self, p: Pos) -> Option<Pos> {
        if p.1 > 0 {
            return Some((p.0, (p.1 - 1).min(self.len(p.0).saturating_sub(1))));
        }
        (0..p.0).rev().find(|&y| self.len(y) > 0).map(|y| (y, self.len(y) - 1))
    }

    fn char_at(&self, p: Pos) -> Option<char> {
        self.line(p.0).get(p.1).copied()
    }

    pub fn word_fwd(&self, mut p: Pos, big: bool) -> Pos {
        let c0 = self.cls(p, big);
        if c0 != 0 {
            while !self.eol(p) && self.cls(p, big) == c0 {
                p.1 += 1;
            }
        }
        loop {
            if self.eol(p) {
                if p.0 >= self.last() {
                    return p;
                }
                p = (p.0 + 1, 0);
                // An empty line counts as a word.
                if self.len(p.0) == 0 {
                    return p;
                }
                continue;
            }
            if self.cls(p, big) == 0 {
                p.1 += 1;
                continue;
            }
            return p;
        }
    }

    pub fn word_end(&self, start: Pos, big: bool) -> Pos {
        let Some(mut p) = self.next(start) else { return start };
        while self.eol(p) || self.cls(p, big) == 0 {
            match self.next(p) {
                Some(q) => p = q,
                None => return start,
            }
        }
        let c = self.cls(p, big);
        while p.1 + 1 < self.len(p.0) && self.cls((p.0, p.1 + 1), big) == c {
            p.1 += 1;
        }
        p
    }

    pub fn word_back(&self, start: Pos, big: bool) -> Pos {
        let Some(mut p) = self.prev(start) else { return start };
        loop {
            if self.eol(p) {
                if self.len(p.0) == 0 {
                    return p;
                }
                p.1 = self.len(p.0) - 1;
                continue;
            }
            if self.cls(p, big) == 0 {
                match self.prev(p) {
                    Some(q) => p = q,
                    None => return p,
                }
                continue;
            }
            break;
        }
        let c = self.cls(p, big);
        while p.1 > 0 && self.cls((p.0, p.1 - 1), big) == c {
            p.1 -= 1;
        }
        p
    }

    pub fn word_end_back(&self, start: Pos, big: bool) -> Pos {
        let c0 = self.cls(start, big);
        let Some(mut q) = self.prev(start) else { return start };
        if c0 != 0 {
            while q.0 == start.0 && !self.eol(q) && self.cls(q, big) == c0 {
                match self.prev(q) {
                    Some(x) => q = x,
                    None => return (0, 0),
                }
            }
        }
        loop {
            if self.eol(q) {
                if self.len(q.0) == 0 {
                    return q;
                }
                q.1 = self.len(q.0) - 1;
                continue;
            }
            if self.cls(q, big) == 0 {
                match self.prev(q) {
                    Some(x) => q = x,
                    None => return (0, 0),
                }
                continue;
            }
            return q;
        }
    }

    fn find_char(&mut self, kind: char, ch: char, n: usize, repeat: bool) -> Option<(Pos, Kind)> {
        let l = self.line(self.cy);
        let x = self.cx;
        match kind {
            'f' | 't' => {
                // Repeating `t` must not stop in front of the same character again.
                let mut i = x + 1 + usize::from(kind == 't' && repeat);
                let mut found = None;
                for _ in 0..n {
                    let p = (i..l.len()).find(|&j| l[j] == ch)?;
                    found = Some(p);
                    i = p + 1;
                }
                let p = found?;
                Some(((self.cy, if kind == 't' { p - 1 } else { p }), Kind::Inclusive))
            }
            _ => {
                let mut i = x.saturating_sub(usize::from(kind == 'T' && repeat));
                let mut found = None;
                for _ in 0..n {
                    let p = (0..i).rev().find(|&j| l[j] == ch)?;
                    found = Some(p);
                    i = p;
                }
                let p = found?;
                Some(((self.cy, if kind == 'T' { p + 1 } else { p }), Kind::Exclusive))
            }
        }
    }

    /// The bracket matching the one at `p`.
    fn match_from(&self, p: Pos) -> Option<Pos> {
        let c = self.char_at(p)?;
        let (open, close, fwd) = match c {
            '(' => ('(', ')', true),
            ')' => ('(', ')', false),
            '[' => ('[', ']', true),
            ']' => ('[', ']', false),
            '{' => ('{', '}', true),
            '}' => ('{', '}', false),
            _ => return None,
        };
        let mut depth = 0i64;
        let mut q = p;
        loop {
            match self.char_at(q) {
                Some(x) if x == open => depth += 1,
                Some(x) if x == close => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return Some(q);
            }
            q = if fwd { self.next_char(q)? } else { self.prev_char(q)? };
        }
    }

    /// The unmatched `open` bracket enclosing `p` (searching backwards).
    fn enclosing(&self, p: Pos, open: char, close: char) -> Option<Pos> {
        if self.char_at(p) == Some(open) {
            return Some(p);
        }
        let mut depth = 0;
        let mut q = p;
        if self.char_at(p) == Some(close) {
            depth = -1;
        }
        loop {
            match self.char_at(q) {
                Some(x) if x == close => depth += 1,
                Some(x) if x == open => {
                    if depth == 0 {
                        return Some(q);
                    }
                    depth -= 1;
                }
                _ => {}
            }
            q = self.prev_char(q)?;
        }
    }

    pub fn compile(&self, pat: &str) -> Result<Regex, String> {
        let mut icase = self.opts.ignorecase && !(self.opts.smartcase && pat.chars().any(char::is_uppercase));
        let mut out = String::new();
        let mut it = pat.chars();
        while let Some(c) = it.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('<') | Some('>') => out.push_str("\\b"),
                Some('c') => icase = true,
                Some('C') => icase = false,
                Some('=') => out.push_str("\\?"),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push_str("\\\\"),
            }
        }
        Regex::new(&out, false, icase).map_err(|e| format!("E383: Invalid search string: {} ({})", pat, e))
    }

    /// Next match from `from` (not at it), wrapping around the file.
    pub fn find_match(&self, re: &Regex, from: Pos, fwd: bool) -> Option<(Pos, bool)> {
        let n = self.nlines();
        for k in 0..=n {
            if fwd {
                let y = (from.0 + k) % n;
                let line = self.line(y);
                let start = if k == 0 { from.1 + 1 } else { 0 };
                if start > line.len() {
                    continue;
                }
                if let Some(c) = re.find_at(line, start) {
                    let s = c[0].map(|m| m.0).unwrap_or(0);
                    if k == n && s > from.1 {
                        return None;
                    }
                    return Some(((y, s), from.0 + k >= n));
                }
            } else {
                let y = (from.0 + n - k) % n;
                let line = self.line(y);
                let limit = if k == 0 { from.1 } else { usize::MAX };
                let mut best = None;
                let mut pos = 0;
                while pos <= line.len() {
                    let Some(c) = re.find_at(line, pos) else { break };
                    let s = c[0].map(|m| m.0).unwrap_or(0);
                    if s >= limit {
                        break;
                    }
                    best = Some(s);
                    pos = s + 1;
                }
                if let Some(s) = best {
                    return Some(((y, s), k > from.0));
                }
            }
        }
        None
    }

    fn search(&mut self, pat: &str, fwd: bool, n: usize, from: Pos) -> Option<Pos> {
        let re = match self.compile(pat) {
            Ok(r) => r,
            Err(e) => {
                self.err(e);
                return None;
            }
        };
        let mut p = from;
        let mut wrapped = false;
        for _ in 0..n {
            match self.find_match(&re, p, fwd) {
                Some((q, w)) => {
                    p = q;
                    wrapped |= w;
                }
                None => {
                    self.err(format!("E486: Pattern not found: {}", pat));
                    return None;
                }
            }
        }
        if wrapped {
            self.err(if fwd {
                "search hit BOTTOM, continuing at TOP"
            } else {
                "search hit TOP, continuing at BOTTOM"
            });
        } else {
            self.info(format!("{}{}", if fwd { '/' } else { '?' }, pat));
        }
        Some(p)
    }

    fn is_jump(m: &Motion) -> bool {
        matches!(
            m,
            Motion::FirstLine
                | Motion::LastLine
                | Motion::Search(..)
                | Motion::SearchNext(_)
                | Motion::Star(_)
                | Motion::MatchPair
                | Motion::ParaFwd
                | Motion::ParaBack
                | Motion::Mark(..)
                | Motion::ScreenTop
                | Motion::ScreenMid
                | Motion::ScreenBottom
        )
    }

    /// Where motion `m` goes from the cursor; `None` when it cannot move.
    pub fn motion(&mut self, m: &Motion, count: Option<usize>, for_op: bool) -> Option<(Pos, Kind)> {
        let old = (self.cy, self.cx);
        let r = self.motion_inner(m, count, for_op);
        if r.is_some() && Self::is_jump(m) && !for_op {
            self.marks.insert('\'', old);
            self.marks.insert('`', old);
        }
        r
    }

    fn motion_inner(&mut self, m: &Motion, count: Option<usize>, for_op: bool) -> Option<(Pos, Kind)> {
        use Kind::*;
        let n = count.unwrap_or(1).max(1);
        let (cy, cx) = (self.cy, self.cx);
        let len = self.len(cy);
        let last = self.last();
        let ts = self.opts.tabstop;
        let line_at = |s: &Self, y: usize| Some(((y, s.first_nonblank(y)), Linewise));
        match m {
            Motion::Left => (cx > 0).then(|| ((cy, cx.saturating_sub(n)), Exclusive)),
            Motion::Right => {
                let max = if for_op { len } else { len.saturating_sub(1) };
                (cx < max).then(|| ((cy, (cx + n).min(max)), Exclusive))
            }
            Motion::Up => {
                if cy == 0 {
                    return None;
                }
                let y = cy.saturating_sub(n);
                Some(((y, index_at(self.line(y), self.want, ts)), Linewise))
            }
            Motion::Down => {
                if cy >= last {
                    return None;
                }
                let y = (cy + n).min(last);
                Some(((y, index_at(self.line(y), self.want, ts)), Linewise))
            }
            Motion::WordFwd(big) => {
                let mut p = (cy, cx);
                for i in 0..n {
                    let prev = p;
                    p = self.word_fwd(p, *big);
                    if for_op && i == n - 1 && p.0 > prev.0 && !(prev.1 == 0 && self.len(prev.0) == 0) {
                        // `dw` on the last word of a line stops at the line end.
                        p = (prev.0, self.len(prev.0));
                    }
                }
                (p != (cy, cx)).then_some((p, Exclusive))
            }
            Motion::WordBack(big) => {
                let mut p = (cy, cx);
                for _ in 0..n {
                    p = self.word_back(p, *big);
                }
                (p != (cy, cx)).then_some((p, Exclusive))
            }
            Motion::WordEnd(big) => {
                let mut p = (cy, cx);
                for _ in 0..n {
                    p = self.word_end(p, *big);
                }
                (p != (cy, cx)).then_some((p, Inclusive))
            }
            Motion::WordEndBack(big) => {
                let mut p = (cy, cx);
                for _ in 0..n {
                    p = self.word_end_back(p, *big);
                }
                (p != (cy, cx)).then_some((p, Inclusive))
            }
            Motion::LineStart => Some(((cy, 0), Exclusive)),
            Motion::FirstNonBlank => Some(((cy, self.first_nonblank(cy)), Exclusive)),
            Motion::LineEnd => {
                let y = (cy + n - 1).min(last);
                if self.len(y) == 0 {
                    return Some(((y, 0), Exclusive));
                }
                Some(((y, self.len(y) - 1), Inclusive))
            }
            Motion::Column => Some(((cy, index_at(self.line(cy), n - 1, ts)), Exclusive)),
            Motion::FirstLine => line_at(self, count.map(|c| c.max(1) - 1).unwrap_or(0).min(last)),
            Motion::LastLine => line_at(self, count.map(|c| c.max(1) - 1).unwrap_or(last).min(last)),
            Motion::ScreenTop | Motion::ScreenMid | Motion::ScreenBottom => {
                let rows = self.rows.max(1);
                let bottom = (self.top + rows - 1).min(last);
                let y = match m {
                    Motion::ScreenTop => (self.top + n - 1).min(bottom),
                    Motion::ScreenMid => self.top + (bottom - self.top) / 2,
                    _ => bottom.saturating_sub(n - 1).max(self.top),
                };
                line_at(self, y)
            }
            Motion::Find(kind, ch) => {
                self.last_find = Some((*kind, *ch));
                self.find_char(*kind, *ch, n, false)
            }
            Motion::RepeatFind(rev) => {
                let (kind, ch) = self.last_find?;
                let kind = if *rev {
                    match kind {
                        'f' => 'F',
                        'F' => 'f',
                        't' => 'T',
                        _ => 't',
                    }
                } else {
                    kind
                };
                self.find_char(kind, ch, n, true)
            }
            Motion::MatchPair => {
                if let Some(c) = count {
                    let y = ((c.min(100) * self.nlines()).div_ceil(100)).max(1) - 1;
                    return line_at(self, y.min(last));
                }
                let l = self.line(cy);
                let x = (cx..l.len()).find(|&i| "(){}[]".contains(l[i]))?;
                self.match_from((cy, x)).map(|p| (p, Inclusive))
            }
            Motion::ParaFwd => {
                let mut y = cy;
                for _ in 0..n {
                    while y < last && self.len(y) == 0 {
                        y += 1;
                    }
                    while y < last && self.len(y) != 0 {
                        y += 1;
                    }
                }
                if y == last && self.len(last) != 0 {
                    let x = if for_op { self.len(last) } else { self.len(last) - 1 };
                    return ((last, x) != (cy, cx)).then_some(((last, x), Exclusive));
                }
                ((y, 0) != (cy, cx)).then_some(((y, 0), Exclusive))
            }
            Motion::ParaBack => {
                let mut y = cy;
                for _ in 0..n {
                    while y > 0 && self.len(y) == 0 {
                        y -= 1;
                    }
                    while y > 0 && self.len(y) != 0 {
                        y -= 1;
                    }
                }
                ((y, 0) != (cy, cx)).then_some(((y, 0), Exclusive))
            }
            Motion::SearchNext(rev) => {
                let Some((pat, fwd)) = self.last_search.clone() else {
                    self.err("E35: No previous regular expression");
                    return None;
                };
                self.search(&pat, fwd != *rev, n, (cy, cx)).map(|p| (p, Exclusive))
            }
            Motion::Search(fwd, pat) => {
                let pat = if pat.is_empty() {
                    match &self.last_search {
                        Some((p, _)) => p.clone(),
                        None => {
                            self.err("E35: No previous regular expression");
                            return None;
                        }
                    }
                } else {
                    pat.clone()
                };
                self.last_search = Some((pat.clone(), *fwd));
                self.search(&pat, *fwd, n, (cy, cx)).map(|p| (p, Exclusive))
            }
            Motion::Star(fwd) => {
                let l = self.line(cy);
                let Some(x) = (cx..l.len()).find(|&i| is_word(l[i])) else {
                    self.err("E348: No string under cursor");
                    return None;
                };
                let mut s = x;
                while s > 0 && is_word(l[s - 1]) {
                    s -= 1;
                }
                let mut e = x;
                while e < l.len() && is_word(l[e]) {
                    e += 1;
                }
                let word: String = l[s..e].iter().collect();
                let pat = format!("\\<{}\\>", word);
                self.last_search = Some((pat.clone(), *fwd));
                self.search(&pat, *fwd, n, (cy, s)).map(|p| (p, Exclusive))
            }
            Motion::NextLine => (cy + n <= last).then(|| ((cy + n, self.first_nonblank(cy + n)), Linewise)),
            Motion::PrevLine => (cy >= n).then(|| ((cy - n, self.first_nonblank(cy - n)), Linewise)),
            Motion::CurLine => line_at(self, (cy + n - 1).min(last)),
            Motion::Mark(exact, c) => {
                let Some(&p) = self.marks.get(c) else {
                    self.err("E20: Mark not set");
                    return None;
                };
                let y = p.0.min(last);
                if *exact {
                    Some(((y, p.1.min(self.len(y))), Exclusive))
                } else {
                    line_at(self, y)
                }
            }
        }
    }

    /// Text object around the cursor: (start, end, kind) with the same end rules as motions.
    pub fn text_object(&self, inner: bool, c: char, n: usize) -> Option<(Pos, Pos, Kind)> {
        match c {
            'w' | 'W' => self.word_object(inner, c == 'W'),
            '"' | '\'' | '`' => self.quote_object(inner, c),
            '(' | ')' | 'b' => self.bracket_object(inner, '(', ')', n),
            '{' | '}' | 'B' => self.bracket_object(inner, '{', '}', n),
            '[' | ']' => self.bracket_object(inner, '[', ']', n),
            '<' | '>' => self.bracket_object(inner, '<', '>', n),
            'p' => Some(self.para_object(inner)),
            _ => None,
        }
    }

    fn word_object(&self, inner: bool, big: bool) -> Option<(Pos, Pos, Kind)> {
        let l = self.line(self.cy);
        if l.is_empty() {
            return None;
        }
        let x = self.cx.min(l.len() - 1);
        let k = class(l[x], big);
        let mut s = x;
        while s > 0 && class(l[s - 1], big) == k {
            s -= 1;
        }
        let mut e = x;
        while e + 1 < l.len() && class(l[e + 1], big) == k {
            e += 1;
        }
        if !inner {
            if k != 0 {
                let mut e2 = e;
                while e2 + 1 < l.len() && is_blank(l[e2 + 1]) {
                    e2 += 1;
                }
                if e2 > e {
                    e = e2;
                } else {
                    while s > 0 && is_blank(l[s - 1]) {
                        s -= 1;
                    }
                }
            } else if e + 1 < l.len() {
                let k2 = class(l[e + 1], big);
                e += 1;
                while e + 1 < l.len() && class(l[e + 1], big) == k2 {
                    e += 1;
                }
            }
        }
        Some(((self.cy, s), (self.cy, e), Kind::Inclusive))
    }

    fn quote_object(&self, inner: bool, q: char) -> Option<(Pos, Pos, Kind)> {
        let l = self.line(self.cy);
        let qs: Vec<usize> = (0..l.len()).filter(|&i| l[i] == q && (i == 0 || l[i - 1] != '\\')).collect();
        let x = self.cx;
        let pair = qs
            .chunks(2)
            .filter(|p| p.len() == 2)
            .find(|p| p[0] <= x && x <= p[1])
            .or_else(|| qs.chunks(2).filter(|p| p.len() == 2).find(|p| p[0] > x))?;
        let (s, e) = (pair[0], pair[1]);
        if inner {
            return Some(((self.cy, s + 1), (self.cy, e), Kind::Exclusive));
        }
        let mut e2 = e;
        while e2 + 1 < l.len() && is_blank(l[e2 + 1]) {
            e2 += 1;
        }
        let mut s2 = s;
        if e2 == e {
            while s2 > 0 && is_blank(l[s2 - 1]) {
                s2 -= 1;
            }
        }
        Some(((self.cy, s2), (self.cy, e2), Kind::Inclusive))
    }

    fn bracket_object(&self, inner: bool, open: char, close: char, n: usize) -> Option<(Pos, Pos, Kind)> {
        let mut o = self.enclosing((self.cy, self.cx), open, close)?;
        for _ in 1..n {
            o = self.enclosing(self.prev_char(o)?, open, close)?;
        }
        let c = if open == '<' {
            // `<` and `>` are not in `match_from`; scan by hand.
            let mut depth = 0;
            let mut q = o;
            loop {
                match self.char_at(q) {
                    Some('<') => depth += 1,
                    Some('>') => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break q;
                }
                q = self.next_char(q)?;
            }
        } else {
            self.match_from(o)?
        };
        if !inner {
            return Some((o, c, Kind::Inclusive));
        }
        let mut a = (o.0, o.1 + 1);
        if a.1 >= self.len(o.0) && o.0 < c.0 {
            a = (o.0 + 1, 0);
        }
        let mut b = c;
        let only_blanks_before = self.line(c.0)[..c.1].iter().all(|ch| is_blank(*ch));
        if c.0 > a.0 && only_blanks_before && c.0 > o.0 {
            b = (c.0 - 1, self.len(c.0 - 1));
            if a.1 == 0 && a.0 <= b.0 {
                return Some((a, b, Kind::Linewise));
            }
        }
        if b < a {
            return None;
        }
        Some((a, b, Kind::Exclusive))
    }

    fn para_object(&self, inner: bool) -> (Pos, Pos, Kind) {
        let blank = |y: usize| self.line(y).iter().all(|c| is_blank(*c));
        let last = self.last();
        let y = self.cy;
        let b0 = blank(y);
        let mut s = y;
        while s > 0 && blank(s - 1) == b0 {
            s -= 1;
        }
        let mut e = y;
        while e < last && blank(e + 1) == b0 {
            e += 1;
        }
        if !inner {
            if e < last {
                let b1 = blank(e + 1);
                e += 1;
                while e < last && blank(e + 1) == b1 {
                    e += 1;
                }
            } else if !b0 {
                while s > 0 && blank(s - 1) {
                    s -= 1;
                }
            }
        }
        ((s, 0), (e, 0), Kind::Linewise)
    }
}
