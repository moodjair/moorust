//! Tiny backtracking regex engine (BRE/ERE subset) used by grep, sed, find and the shell.

#[derive(Debug, Clone)]
enum Re {
    Empty,
    Lit(char),
    Any,
    Set(Vec<(char, char)>, bool),
    Bol,
    Eol,
    WordB,
    Cat(Vec<Re>),
    Alt(Vec<Re>),
    Rep(Box<Re>, usize, usize),
    Group(Box<Re>, usize),
    Backref(usize),
}

pub type Caps = Vec<Option<(usize, usize)>>;

pub struct Regex {
    re: Re,
    pub ngroups: usize,
    icase: bool,
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
    ere: bool,
    ngroups: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn at_alt(&self) -> bool {
        if self.ere {
            self.peek() == Some('|')
        } else {
            self.peek() == Some('\\') && self.s.get(self.i + 1) == Some(&'|')
        }
    }

    fn at_close(&self) -> bool {
        if self.ere {
            self.peek() == Some(')')
        } else {
            self.peek() == Some('\\') && self.s.get(self.i + 1) == Some(&')')
        }
    }

    fn parse_alt(&mut self, depth: usize) -> Result<Re, String> {
        let mut alts = vec![self.parse_cat(depth)?];
        while self.at_alt() {
            self.i += if self.ere { 1 } else { 2 };
            alts.push(self.parse_cat(depth)?);
        }
        Ok(if alts.len() == 1 { alts.pop().unwrap() } else { Re::Alt(alts) })
    }

    fn parse_cat(&mut self, depth: usize) -> Result<Re, String> {
        let mut items = Vec::new();
        while self.i < self.s.len() && !self.at_alt() && !(depth > 0 && self.at_close()) {
            let atom = self.parse_atom(items.is_empty())?;
            let atom = self.parse_quant(atom)?;
            items.push(atom);
        }
        Ok(if items.len() == 1 { items.pop().unwrap() } else if items.is_empty() { Re::Empty } else { Re::Cat(items) })
    }

    fn parse_quant(&mut self, mut atom: Re) -> Result<Re, String> {
        loop {
            let c = match self.peek() {
                Some(c) => c,
                None => break,
            };
            let (min, max, adv) = if c == '*' {
                (0, usize::MAX, 1)
            } else if self.ere && c == '+' {
                (1, usize::MAX, 1)
            } else if self.ere && c == '?' {
                (0, 1, 1)
            } else if !self.ere && c == '\\' && self.s.get(self.i + 1) == Some(&'+') {
                (1, usize::MAX, 2)
            } else if !self.ere && c == '\\' && self.s.get(self.i + 1) == Some(&'?') {
                (0, 1, 2)
            } else if (self.ere && c == '{') || (!self.ere && c == '\\' && self.s.get(self.i + 1) == Some(&'{')) {
                let start = self.i + if self.ere { 1 } else { 2 };
                let mut j = start;
                let mut body = String::new();
                let mut closed = false;
                while j < self.s.len() {
                    if self.ere && self.s[j] == '}' {
                        closed = true;
                        j += 1;
                        break;
                    }
                    if !self.ere && self.s[j] == '\\' && self.s.get(j + 1) == Some(&'}') {
                        closed = true;
                        j += 2;
                        break;
                    }
                    body.push(self.s[j]);
                    j += 1;
                }
                if !closed {
                    if self.ere {
                        break; // treat '{' as literal handled by atom
                    }
                    return Err("unmatched \\{".into());
                }
                let (a, b) = match body.split_once(',') {
                    Some((a, b)) => (a.trim().parse().unwrap_or(0), if b.trim().is_empty() { usize::MAX } else { b.trim().parse().unwrap_or(usize::MAX) }),
                    None => {
                        let n = body.trim().parse().unwrap_or(1);
                        (n, n)
                    }
                };
                self.i = j;
                atom = Re::Rep(Box::new(atom), a, b);
                continue;
            } else {
                break;
            };
            self.i += adv;
            atom = Re::Rep(Box::new(atom), min, max);
        }
        Ok(atom)
    }

    fn parse_atom(&mut self, first: bool) -> Result<Re, String> {
        let c = self.peek().ok_or("unexpected end")?;
        self.i += 1;
        match c {
            '.' => Ok(Re::Any),
            '^' if self.ere || first => Ok(Re::Bol),
            '$' if self.ere || self.i >= self.s.len() || self.at_alt() || self.at_close() => Ok(Re::Eol),
            '*' if first && !self.ere => Ok(Re::Lit('*')),
            '[' => self.parse_set(),
            '(' if self.ere => {
                self.ngroups += 1;
                let idx = self.ngroups;
                let inner = self.parse_alt(1)?;
                if self.peek() != Some(')') {
                    return Err("unmatched (".into());
                }
                self.i += 1;
                Ok(Re::Group(Box::new(inner), idx))
            }
            '\\' => {
                let n = self.peek().ok_or("trailing backslash")?;
                self.i += 1;
                match n {
                    '(' if !self.ere => {
                        self.ngroups += 1;
                        let idx = self.ngroups;
                        let inner = self.parse_alt(1)?;
                        if !self.at_close() {
                            return Err("unmatched \\(".into());
                        }
                        self.i += 2;
                        Ok(Re::Group(Box::new(inner), idx))
                    }
                    'd' => Ok(Re::Set(vec![('0', '9')], false)),
                    'D' => Ok(Re::Set(vec![('0', '9')], true)),
                    'w' => Ok(Re::Set(vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')], false)),
                    'W' => Ok(Re::Set(vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')], true)),
                    's' => Ok(Re::Set(vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')], false)),
                    'S' => Ok(Re::Set(vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')], true)),
                    'b' => Ok(Re::WordB),
                    'n' => Ok(Re::Lit('\n')),
                    't' => Ok(Re::Lit('\t')),
                    '1'..='9' => Ok(Re::Backref(n as usize - '0' as usize)),
                    other => Ok(Re::Lit(other)),
                }
            }
            other => Ok(Re::Lit(other)),
        }
    }

    fn parse_set(&mut self) -> Result<Re, String> {
        let mut neg = false;
        if self.peek() == Some('^') {
            neg = true;
            self.i += 1;
        }
        let mut ranges = Vec::new();
        let mut first = true;
        loop {
            let c = self.peek().ok_or("unmatched [")?;
            self.i += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '[' && self.peek() == Some(':') {
                let rest: String = self.s[self.i + 1..].iter().collect();
                if let Some(end) = rest.find(":]") {
                    let name = &rest[..end];
                    match name {
                        "alpha" => ranges.extend([('a', 'z'), ('A', 'Z')]),
                        "digit" => ranges.push(('0', '9')),
                        "alnum" => ranges.extend([('a', 'z'), ('A', 'Z'), ('0', '9')]),
                        "upper" => ranges.push(('A', 'Z')),
                        "lower" => ranges.push(('a', 'z')),
                        "space" => ranges.extend([(' ', ' '), ('\t', '\r')]),
                        "punct" => ranges.extend([('!', '/'), (':', '@'), ('[', '`'), ('{', '~')]),
                        "xdigit" => ranges.extend([('0', '9'), ('a', 'f'), ('A', 'F')]),
                        _ => {}
                    }
                    self.i += 1 + end + 2;
                    continue;
                }
            }
            let lo = if c == '\\' && self.ere {
                let n = self.peek().ok_or("unmatched [")?;
                self.i += 1;
                n
            } else {
                c
            };
            if self.peek() == Some('-') && self.s.get(self.i + 1).map(|&x| x != ']').unwrap_or(false) {
                self.i += 1;
                let hi = self.peek().unwrap();
                self.i += 1;
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        Ok(Re::Set(ranges, neg))
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Regex {
    pub fn new(pat: &str, ere: bool, icase: bool) -> Result<Regex, String> {
        let chars: Vec<char> = pat.chars().collect();
        let mut p = Parser { s: &chars, i: 0, ere, ngroups: 0 };
        let re = p.parse_alt(0)?;
        if p.i < chars.len() {
            return Err("unmatched )".into());
        }
        Ok(Regex { re, ngroups: p.ngroups, icase })
    }

    fn eq(&self, a: char, b: char) -> bool {
        if self.icase {
            a.to_lowercase().eq(b.to_lowercase())
        } else {
            a == b
        }
    }

    fn m(&self, node: &Re, t: &[char], pos: usize, caps: &mut Caps, k: &mut dyn FnMut(usize, &mut Caps) -> bool) -> bool {
        match node {
            Re::Empty => k(pos, caps),
            Re::Lit(c) => pos < t.len() && self.eq(t[pos], *c) && k(pos + 1, caps),
            Re::Any => pos < t.len() && k(pos + 1, caps),
            Re::Set(r, neg) => {
                if pos >= t.len() {
                    return false;
                }
                let ch = t[pos];
                let mut hit = r.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                if !hit && self.icase {
                    let lc = ch.to_ascii_lowercase();
                    let uc = ch.to_ascii_uppercase();
                    hit = r.iter().any(|&(lo, hi)| (lc >= lo && lc <= hi) || (uc >= lo && uc <= hi));
                }
                hit != *neg && k(pos + 1, caps)
            }
            Re::Bol => pos == 0 && k(pos, caps),
            Re::Eol => pos == t.len() && k(pos, caps),
            Re::WordB => {
                let before = pos > 0 && is_word(t[pos - 1]);
                let after = pos < t.len() && is_word(t[pos]);
                before != after && k(pos, caps)
            }
            Re::Cat(items) => self.cat(items, t, pos, caps, k),
            Re::Alt(alts) => {
                for a in alts {
                    if self.m(a, t, pos, caps, k) {
                        return true;
                    }
                }
                false
            }
            Re::Group(inner, idx) => {
                let idx = *idx;
                let old = caps[idx];
                let r = self.m(inner, t, pos, caps, &mut |e, c: &mut Caps| {
                    let prev = c[idx];
                    c[idx] = Some((pos, e));
                    if k(e, c) {
                        true
                    } else {
                        c[idx] = prev;
                        false
                    }
                });
                if !r {
                    caps[idx] = old;
                }
                r
            }
            Re::Backref(n) => {
                if let Some(Some((s, e))) = caps.get(*n).copied() {
                    let len = e - s;
                    if pos + len <= t.len() && (0..len).all(|i| self.eq(t[s + i], t[pos + i])) {
                        return k(pos + len, caps);
                    }
                }
                false
            }
            Re::Rep(inner, min, max) => self.rep(inner, *min, *max, 0, t, pos, caps, k),
        }
    }

    fn cat(&self, items: &[Re], t: &[char], pos: usize, caps: &mut Caps, k: &mut dyn FnMut(usize, &mut Caps) -> bool) -> bool {
        match items.split_first() {
            None => k(pos, caps),
            Some((first, rest)) => self.m(first, t, pos, caps, &mut |p, c: &mut Caps| self.cat(rest, t, p, c, k)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rep(&self, inner: &Re, min: usize, max: usize, count: usize, t: &[char], pos: usize, caps: &mut Caps, k: &mut dyn FnMut(usize, &mut Caps) -> bool) -> bool {
        if count < max {
            let matched = self.m(inner, t, pos, caps, &mut |p, c: &mut Caps| {
                if p == pos && count >= min {
                    return false; // empty iteration guard
                }
                self.rep(inner, min, max, count + 1, t, p, c, k)
            });
            if matched {
                return true;
            }
        }
        count >= min && k(pos, caps)
    }

    /// Find leftmost match at or after `start`. Returns capture vector (index 0 = whole match).
    pub fn find_at(&self, t: &[char], start: usize) -> Option<Caps> {
        for s in start..=t.len() {
            let mut caps: Caps = vec![None; self.ngroups + 1];
            let mut end = None;
            if self.m(&self.re, t, s, &mut caps, &mut |e, _c: &mut Caps| {
                end = Some(e);
                true
            }) {
                caps[0] = Some((s, end.unwrap()));
                return Some(caps);
            }
        }
        None
    }

    pub fn is_match(&self, s: &str) -> bool {
        let t: Vec<char> = s.chars().collect();
        self.find_at(&t, 0).is_some()
    }
}

/// Shell-style glob matching (`*`, `?`, `[...]`).
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|i| go(&p[1..], &t[i..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => {
                if t.is_empty() {
                    return false;
                }
                let mut i = 1;
                let mut neg = false;
                if i < p.len() && (p[i] == '!' || p[i] == '^') {
                    neg = true;
                    i += 1;
                }
                let mut hit = false;
                let mut first = true;
                while i < p.len() && (p[i] != ']' || first) {
                    first = false;
                    if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                        if t[0] >= p[i] && t[0] <= p[i + 2] {
                            hit = true;
                        }
                        i += 3;
                    } else {
                        if t[0] == p[i] {
                            hit = true;
                        }
                        i += 1;
                    }
                }
                if i >= p.len() {
                    return t[0] == '[' && go(&p[1..], &t[1..]);
                }
                hit != neg && go(&p[i + 1..], &t[1..])
            }
            Some('\\') if p.len() > 1 => !t.is_empty() && t[0] == p[1] && go(&p[2..], &t[1..]),
            Some(c) => !t.is_empty() && t[0] == *c && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}
