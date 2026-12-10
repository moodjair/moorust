//! Turns the keys typed in normal and visual mode into commands.
//!
//! Keys are collected one at a time; after each key the whole pending sequence is parsed
//! again. That keeps the grammar (`"a3d2w`, `gUiw`, `d/foo<CR>`) in one place and gives
//! dot-repeat the exact keys of the last change for free.

use crate::term::Key;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Delete,
    Yank,
    Change,
    Indent,
    Outdent,
    Toggle,
    Lower,
    Upper,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordFwd(bool),
    WordBack(bool),
    WordEnd(bool),
    WordEndBack(bool),
    LineStart,
    FirstNonBlank,
    LineEnd,
    Column,
    FirstLine,
    LastLine,
    ScreenTop,
    ScreenMid,
    ScreenBottom,
    /// f / t / F / T and the character to look for.
    Find(char, char),
    /// `;` (false) and `,` (true).
    RepeatFind(bool),
    MatchPair,
    ParaFwd,
    ParaBack,
    /// `n` (false) and `N` (true).
    SearchNext(bool),
    /// `/pat` (true) and `?pat` (false).
    Search(bool, String),
    /// `*` (true) and `#` (false).
    Star(bool),
    NextLine,
    PrevLine,
    CurLine,
    /// `'x` (false: linewise) and `` `x `` (true: exact position).
    Mark(bool, char),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ins {
    Before,
    After,
    LineStart,
    LineEnd,
    Below,
    Above,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scroll {
    PageDown,
    PageUp,
    HalfDown,
    HalfUp,
    LineDown,
    LineUp,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Simple {
    Insert(Ins),
    Put(bool),
    Join(bool),
    Replace(char),
    ReplaceMode,
    Tilde,
    Undo,
    Redo,
    Dot,
    Visual(bool),
    SwapEnds,
    Reselect,
    Colon,
    Scroll(Scroll),
    Z(char),
    WriteQuit,
    ForceQuit,
    SetMark(char),
    FileInfo,
    Redraw,
    Interrupt,
    Escape,
    RepeatSubst,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Act {
    Motion(Motion),
    /// The operator doubled (`dd`, `>>`, `gUU`): whole lines.
    Line,
    /// Text object: inner?, kind character (`w`, `"`, `(`...).
    Object(bool, char),
    Simple(Simple),
    /// Operator applied to the visual selection.
    Visual,
    /// Operator applied to the visual selection made linewise (`D`, `Y`, `X` in visual mode).
    VisualLine,
}

#[derive(Clone, Debug)]
pub struct Cmd {
    pub reg: Option<char>,
    pub count: Option<usize>,
    pub op: Option<Op>,
    pub act: Act,
    /// The command without register prefix and counts, replayed by `.`.
    pub keys: Vec<Key>,
}

impl Cmd {
    /// Changes are what `.` repeats.
    pub fn is_change(&self) -> bool {
        match (&self.op, &self.act) {
            (_, Act::Visual) | (_, Act::VisualLine) => false,
            (Some(op), _) => *op != Op::Yank,
            (None, Act::Simple(s)) => matches!(
                s,
                Simple::Insert(_)
                    | Simple::Put(_)
                    | Simple::Join(_)
                    | Simple::Replace(_)
                    | Simple::ReplaceMode
                    | Simple::Tilde
            ),
            _ => false,
        }
    }
}

pub enum Parse {
    More,
    Bad,
    /// A `/` or `?` motion started: the caller opens the command line for the pattern.
    Pattern(bool),
    Done(Cmd),
}

enum Mp {
    Got(Motion, usize),
    More,
    Bad,
    Pattern(bool),
}

fn count_at(keys: &[Key], start: usize) -> (Option<usize>, usize) {
    let mut i = start;
    let mut n: usize = 0;
    while let Some(Key::Char(c)) = keys.get(i) {
        if !c.is_ascii_digit() || (*c == '0' && i == start) {
            break;
        }
        n = n.saturating_mul(10).saturating_add(*c as usize - '0' as usize);
        i += 1;
    }
    if i == start {
        (None, 0)
    } else {
        // A huge count would make `999999999x` spin; nobody needs more than this.
        (Some(n.min(100_000)), i - start)
    }
}

fn char_arg(k: Option<&Key>) -> Result<char, Parse> {
    match k {
        None => Err(Parse::More),
        Some(Key::Char(c)) => Ok(*c),
        Some(Key::Tab) => Ok('\t'),
        _ => Err(Parse::Bad),
    }
}

fn parse_motion(keys: &[Key], i: usize) -> Mp {
    use Key::*;
    use Motion as M;
    let one = |m| Mp::Got(m, 1);
    let Some(&k) = keys.get(i) else {
        return Mp::More;
    };
    match k {
        Char('h') | Left | Backspace | Ctrl('h') => one(M::Left),
        Char('l') | Right | Char(' ') => one(M::Right),
        Char('j') | Down | Ctrl('n') | Ctrl('j') => one(M::Down),
        Char('k') | Up | Ctrl('p') => one(M::Up),
        Char('w') => one(M::WordFwd(false)),
        Char('W') => one(M::WordFwd(true)),
        Char('b') | CtrlLeft => one(M::WordBack(false)),
        Char('B') => one(M::WordBack(true)),
        Char('e') => one(M::WordEnd(false)),
        Char('E') => one(M::WordEnd(true)),
        CtrlRight => one(M::WordFwd(false)),
        Char('0') | Home => one(M::LineStart),
        Char('^') => one(M::FirstNonBlank),
        Char('$') | End => one(M::LineEnd),
        Char('|') => one(M::Column),
        Char('G') | CtrlEnd => one(M::LastLine),
        CtrlHome => one(M::FirstLine),
        Char('H') => one(M::ScreenTop),
        Char('M') => one(M::ScreenMid),
        Char('L') => one(M::ScreenBottom),
        Char(c @ ('f' | 't' | 'F' | 'T')) => match char_arg(keys.get(i + 1)) {
            Ok(ch) => Mp::Got(M::Find(c, ch), 2),
            Err(Parse::More) => Mp::More,
            Err(_) => Mp::Bad,
        },
        Char(';') => one(M::RepeatFind(false)),
        Char(',') => one(M::RepeatFind(true)),
        Char('%') => one(M::MatchPair),
        Char('}') => one(M::ParaFwd),
        Char('{') => one(M::ParaBack),
        Char('n') => one(M::SearchNext(false)),
        Char('N') => one(M::SearchNext(true)),
        Char('*') => one(M::Star(true)),
        Char('#') => one(M::Star(false)),
        Char('+') | Enter => one(M::NextLine),
        Char('-') => one(M::PrevLine),
        Char('_') => one(M::CurLine),
        Char(c @ ('\'' | '`')) => match char_arg(keys.get(i + 1)) {
            Ok(ch) => Mp::Got(M::Mark(c == '`', ch), 2),
            Err(Parse::More) => Mp::More,
            Err(_) => Mp::Bad,
        },
        Char('g') => match keys.get(i + 1) {
            None => Mp::More,
            Some(Char('g')) => Mp::Got(M::FirstLine, 2),
            Some(Char('e')) => Mp::Got(M::WordEndBack(false), 2),
            Some(Char('E')) => Mp::Got(M::WordEndBack(true), 2),
            Some(Char('j')) | Some(Down) => Mp::Got(M::Down, 2),
            Some(Char('k')) | Some(Up) => Mp::Got(M::Up, 2),
            Some(Char('0')) => Mp::Got(M::LineStart, 2),
            Some(Char('$')) => Mp::Got(M::LineEnd, 2),
            Some(Char('_')) => Mp::Got(M::CurLine, 2),
            _ => Mp::Bad,
        },
        Char(c @ ('/' | '?')) => {
            let fwd = c == '/';
            let mut pat = String::new();
            let mut j = i + 1;
            loop {
                match keys.get(j) {
                    None if j == i + 1 => return Mp::Pattern(fwd),
                    None => return Mp::More,
                    Some(Enter) => return Mp::Got(M::Search(fwd, pat), j - i + 1),
                    Some(Char(ch)) => pat.push(*ch),
                    Some(Tab) => pat.push('\t'),
                    Some(_) => return Mp::Bad,
                }
                j += 1;
            }
        }
        _ => Mp::Bad,
    }
}

/// Commands that are not motions. Returns the command, operator shortcut and keys used.
fn parse_simple(keys: &[Key], i: usize, visual: bool) -> Result<(Option<Op>, Act, usize), Parse> {
    use Key::*;
    use Simple as S;
    let k = keys[i];
    let s = |x| Ok((None, Act::Simple(x), 1));
    let op = |o, a| Ok((Some(o), a, 1));
    if visual {
        match k {
            Char('x') | Delete => return op(Op::Delete, Act::Visual),
            Char('s') => return op(Op::Change, Act::Visual),
            Char('X') | Char('D') => return op(Op::Delete, Act::VisualLine),
            Char('Y') => return op(Op::Yank, Act::VisualLine),
            Char('C') | Char('S') | Char('R') => return op(Op::Change, Act::VisualLine),
            Char('~') => return op(Op::Toggle, Act::Visual),
            Char('u') => return op(Op::Lower, Act::Visual),
            Char('U') => return op(Op::Upper, Act::Visual),
            Char('o') | Char('O') => return s(S::SwapEnds),
            Char('r') => {
                return match keys.get(i + 1) {
                    None => Err(Parse::More),
                    Some(Char(c)) => Ok((None, Act::Simple(S::Replace(*c)), 2)),
                    Some(Tab) => Ok((None, Act::Simple(S::Replace('\t')), 2)),
                    _ => Err(Parse::Bad),
                }
            }
            Char(c @ ('i' | 'a')) => {
                return match char_arg(keys.get(i + 1)) {
                    Ok(o) => Ok((None, Act::Object(c == 'i', o), 2)),
                    Err(e) => Err(e),
                }
            }
            _ => {}
        }
    }
    match k {
        Char('i') | Insert => s(S::Insert(Ins::Before)),
        Char('a') => s(S::Insert(Ins::After)),
        Char('I') => s(S::Insert(Ins::LineStart)),
        Char('A') => s(S::Insert(Ins::LineEnd)),
        Char('o') => s(S::Insert(Ins::Below)),
        Char('O') => s(S::Insert(Ins::Above)),
        Char('p') => s(S::Put(false)),
        Char('P') => s(S::Put(true)),
        Char('J') => s(S::Join(true)),
        Char('r') => match keys.get(i + 1) {
            None => Err(Parse::More),
            Some(Char(c)) => Ok((None, Act::Simple(S::Replace(*c)), 2)),
            Some(Tab) => Ok((None, Act::Simple(S::Replace('\t')), 2)),
            Some(Enter) => Ok((None, Act::Simple(S::Replace('\n')), 2)),
            _ => Err(Parse::Bad),
        },
        Char('R') => s(S::ReplaceMode),
        Char('~') => s(S::Tilde),
        Char('u') => s(S::Undo),
        Ctrl('r') => s(S::Redo),
        Char('.') => s(S::Dot),
        Char('v') => s(S::Visual(false)),
        Char('V') => s(S::Visual(true)),
        Char(':') => s(S::Colon),
        Char('&') => s(S::RepeatSubst),
        Char('x') | Delete => op(Op::Delete, Act::Motion(Motion::Right)),
        Char('X') => op(Op::Delete, Act::Motion(Motion::Left)),
        Char('D') => op(Op::Delete, Act::Motion(Motion::LineEnd)),
        Char('C') => op(Op::Change, Act::Motion(Motion::LineEnd)),
        Char('s') => op(Op::Change, Act::Motion(Motion::Right)),
        Char('S') => op(Op::Change, Act::Line),
        Char('Y') => op(Op::Yank, Act::Line),
        Ctrl('f') | PageDown => s(S::Scroll(Scroll::PageDown)),
        Ctrl('b') | PageUp => s(S::Scroll(Scroll::PageUp)),
        Ctrl('d') => s(S::Scroll(Scroll::HalfDown)),
        Ctrl('u') => s(S::Scroll(Scroll::HalfUp)),
        Ctrl('e') => s(S::Scroll(Scroll::LineDown)),
        Ctrl('y') => s(S::Scroll(Scroll::LineUp)),
        Ctrl('g') => s(S::FileInfo),
        Ctrl('l') => s(S::Redraw),
        Ctrl('c') => s(S::Interrupt),
        Esc => s(S::Escape),
        Char('Z') => match keys.get(i + 1) {
            None => Err(Parse::More),
            Some(Char('Z')) => Ok((None, Act::Simple(S::WriteQuit), 2)),
            Some(Char('Q')) => Ok((None, Act::Simple(S::ForceQuit), 2)),
            _ => Err(Parse::Bad),
        },
        Char('m') => match char_arg(keys.get(i + 1)) {
            Ok(c) if c.is_ascii_alphabetic() || c == '\'' || c == '`' => {
                Ok((None, Act::Simple(S::SetMark(c)), 2))
            }
            Ok(_) => Err(Parse::Bad),
            Err(e) => Err(e),
        },
        Char('z') => match keys.get(i + 1) {
            None => Err(Parse::More),
            Some(Char(c @ ('z' | 't' | 'b' | '.' | '-'))) => Ok((None, Act::Simple(S::Z(*c)), 2)),
            Some(Enter) => Ok((None, Act::Simple(S::Z('\n')), 2)),
            _ => Err(Parse::Bad),
        },
        Char('g') => match keys.get(i + 1) {
            None => Err(Parse::More),
            Some(Char('J')) => Ok((None, Act::Simple(S::Join(false)), 2)),
            Some(Char('v')) => Ok((None, Act::Simple(S::Reselect), 2)),
            // Everything else starting with g is a motion.
            _ => Err(Parse::Bad),
        },
        _ => Err(Parse::Bad),
    }
}

/// Parse the pending keys of normal (`visual` false) or visual mode.
pub fn parse(keys: &[Key], visual: bool) -> Parse {
    let mut i = 0;
    let mut reg = None;
    if keys.first() == Some(&Key::Char('"')) {
        match keys.get(1) {
            None => return Parse::More,
            Some(Key::Char(c)) if c.is_ascii_alphanumeric() || "\"-_+*".contains(*c) => reg = Some(*c),
            _ => return Parse::Bad,
        }
        i = 2;
    }
    let body = i;
    let (c1, n1) = count_at(keys, i);
    let mut skip = vec![(i, i + n1)];
    i += n1;
    let Some(&k) = keys.get(i) else {
        return Parse::More;
    };
    let (op, oplen) = match k {
        Key::Char('d') => (Some(Op::Delete), 1),
        Key::Char('y') => (Some(Op::Yank), 1),
        Key::Char('c') => (Some(Op::Change), 1),
        Key::Char('<') => (Some(Op::Outdent), 1),
        Key::Char('>') => (Some(Op::Indent), 1),
        Key::Char('g') => match keys.get(i + 1) {
            None => return Parse::More,
            Some(Key::Char('~')) => (Some(Op::Toggle), 2),
            Some(Key::Char('u')) => (Some(Op::Lower), 2),
            Some(Key::Char('U')) => (Some(Op::Upper), 2),
            _ => (None, 0),
        },
        _ => (None, 0),
    };
    let mut c2 = None;
    let (op, act) = if let Some(op) = op {
        if visual {
            i += oplen;
            (Some(op), Act::Visual)
        } else {
            let last = keys[i + oplen - 1];
            i += oplen;
            let (n, len) = count_at(keys, i);
            c2 = n;
            skip.push((i, i + len));
            i += len;
            let Some(&m) = keys.get(i) else {
                return Parse::More;
            };
            if m == last {
                i += 1;
                (Some(op), Act::Line)
            } else if oplen == 2 && m == Key::Char('g') && keys.get(i + 1) == Some(&last) {
                i += 2;
                (Some(op), Act::Line)
            } else if oplen == 2 && m == Key::Char('g') && keys.get(i + 1).is_none() {
                return Parse::More;
            } else if m == Key::Char('i') || m == Key::Char('a') {
                match char_arg(keys.get(i + 1)) {
                    Ok(o) => {
                        i += 2;
                        (Some(op), Act::Object(m == Key::Char('i'), o))
                    }
                    Err(e) => return e,
                }
            } else {
                match parse_motion(keys, i) {
                    Mp::Got(mo, n) => {
                        i += n;
                        (Some(op), Act::Motion(mo))
                    }
                    Mp::More => return Parse::More,
                    Mp::Bad => return Parse::Bad,
                    Mp::Pattern(f) => return Parse::Pattern(f),
                }
            }
        }
    } else {
        match parse_simple(keys, i, visual) {
            Ok((o, a, n)) => {
                i += n;
                (o, a)
            }
            Err(Parse::More) => return Parse::More,
            Err(_) => match parse_motion(keys, i) {
                Mp::Got(mo, n) => {
                    i += n;
                    (None, Act::Motion(mo))
                }
                Mp::More => return Parse::More,
                Mp::Bad => return Parse::Bad,
                Mp::Pattern(f) => return Parse::Pattern(f),
            },
        }
    };
    let count = match (c1, c2) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(1).saturating_mul(b.unwrap_or(1)).min(100_000)),
    };
    let stripped = (body..i)
        .filter(|j| !skip.iter().any(|&(a, b)| *j >= a && *j < b))
        .map(|j| keys[j])
        .collect();
    Parse::Done(Cmd {
        reg,
        count,
        op,
        act,
        keys: stripped,
    })
}
