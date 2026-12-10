//! `awk`: a POSIX awk — patterns, fields, associative arrays, user functions, printf,
//! getline and pipes to and from commands. Regular expressions use the shell's own engine
//! (`crate::regex`) so the binary does not carry a second regex implementation.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, IsTerminal, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;

use crate::regex::{Caps, Regex};

pub fn run(name: &str, args: &[String]) -> Option<Result<i32, String>> {
    if name != "awk" {
        return None;
    }
    let args = args.to_vec();
    // Recursive awk functions recurse in the interpreter too; a roomy stack (only touched
    // pages are ever allocated) keeps deep but legitimate recursion from crashing.
    let worker = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || awk_main(&args, None, None));
    Some(match worker {
        Ok(h) => Ok(h.join().unwrap_or(2)),
        Err(e) => Err(e.to_string()),
    })
}

// ---------------------------------------------------------------------------------------
// Values

#[derive(Clone, Debug)]
enum Value {
    Uninit,
    Num(f64),
    Str(String),
    /// Text from input (fields, getline, split, -v): numeric if it looks like a number.
    StrNum(String),
}

impl Value {
    fn num(&self) -> f64 {
        match self {
            Value::Uninit => 0.0,
            Value::Num(n) => *n,
            Value::Str(s) | Value::StrNum(s) => str_to_num(s),
        }
    }

    /// Whether comparisons treat this value as a number.
    fn is_num(&self) -> bool {
        match self {
            Value::Uninit | Value::Num(_) => true,
            Value::StrNum(s) => looks_numeric(s),
            Value::Str(_) => false,
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Value::Uninit => false,
            Value::Num(n) => *n != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::StrNum(s) if looks_numeric(s) => str_to_num(s) != 0.0,
            Value::StrNum(s) => !s.is_empty(),
        }
    }

    fn into_str(self, conv: &str) -> String {
        match self {
            Value::Uninit => String::new(),
            Value::Num(n) => num_str(n, conv),
            Value::Str(s) | Value::StrNum(s) => s,
        }
    }
}

fn bool_val(b: bool) -> Value {
    Value::Num(if b { 1.0 } else { 0.0 })
}

/// Length of the numeric prefix of `b` (sign, digits, fraction, exponent) and whether it
/// contained any digit at all.
fn num_prefix(b: &[u8]) -> (usize, bool) {
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return (0, false);
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if b.get(j).is_some_and(u8::is_ascii_digit) {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    (i, true)
}

/// strtod-like: the leading number of `s`, 0 if there is none.
fn str_to_num(s: &str) -> f64 {
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    match num_prefix(t.as_bytes()) {
        (n, true) => t[..n].parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn looks_numeric(s: &str) -> bool {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    let (n, ok) = num_prefix(t.as_bytes());
    ok && n == t.len()
}

/// Number to string: integers print exactly, everything else through CONVFMT/OFMT.
fn num_str(n: f64, conv: &str) -> String {
    if n == n.trunc() && n.abs() < 1e18 {
        format!("{}", n as i64)
    } else if n.is_nan() {
        "nan".into()
    } else if n.is_infinite() {
        (if n < 0.0 { "-inf" } else { "inf" }).into()
    } else {
        sprintf(conv, &[Value::Num(n)], "%.6g")
    }
}

// ---------------------------------------------------------------------------------------
// printf formatting (shared by printf, sprintf, CONVFMT and OFMT)

#[derive(Default)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    prec: Option<usize>,
}

fn pad(s: String, spec: &Spec) -> String {
    let len = s.chars().count();
    if len >= spec.width {
        return s;
    }
    let fill = " ".repeat(spec.width - len);
    if spec.left {
        s + &fill
    } else {
        fill + &s
    }
}

/// Pad a number; zero padding goes between the sign (or 0x) and the digits.
fn pad_num(sign: &str, digits: &str, spec: &Spec, zero_ok: bool) -> String {
    let len = sign.len() + digits.chars().count();
    if spec.zero && zero_ok && !spec.left && len < spec.width {
        format!("{}{}{}", sign, "0".repeat(spec.width - len), digits)
    } else {
        pad(format!("{}{}", sign, digits), spec)
    }
}

fn exp_fmt(a: f64, p: usize, upper: bool) -> String {
    let s = format!("{:.*e}", p, a);
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    format!("{}{}{}{:02}", m, if upper { 'E' } else { 'e' }, if e < 0 { '-' } else { '+' }, e.abs())
}

fn g_fmt(a: f64, p: usize, alt: bool, upper: bool) -> String {
    let p = p.max(1);
    let x: i32 = if a == 0.0 {
        0
    } else {
        let s = format!("{:.*e}", p - 1, a);
        s.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0)
    };
    let s = if x < -4 || x >= p as i32 {
        exp_fmt(a, p - 1, upper)
    } else {
        format!("{:.*}", (p as i32 - 1 - x) as usize, a)
    };
    if alt || !s.contains('.') {
        return s;
    }
    // %g drops trailing zeros of the fraction (and a bare decimal point).
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => s.split_at(i),
        None => (s.as_str(), ""),
    };
    format!("{}{}", mant.trim_end_matches('0').trim_end_matches('.'), exp)
}

fn float_conv(n: f64, c: char, spec: &Spec) -> String {
    let p = spec.prec.unwrap_or(6);
    let neg = n.is_sign_negative() && !n.is_nan();
    let sign = if neg {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    };
    let a = n.abs();
    let upper = c.is_ascii_uppercase();
    if !a.is_finite() {
        let body = if a.is_nan() { "nan" } else { "inf" };
        let body = if upper { body.to_uppercase() } else { body.to_string() };
        return pad_num(sign, &body, spec, false);
    }
    let body = match c {
        'e' | 'E' => exp_fmt(a, p, upper),
        'g' | 'G' => g_fmt(a, p, spec.alt, upper),
        _ => format!("{:.*}", p, a),
    };
    pad_num(sign, &body, spec, true)
}

fn int_conv(n: f64, c: char, spec: &Spec) -> String {
    if !n.is_finite() {
        return float_conv(n, 'f', spec);
    }
    let t = n.trunc();
    let signed = matches!(c, 'd' | 'i');
    let mag: u64 = if signed || t >= 0.0 { t.abs() as u64 } else { (t as i64) as u64 };
    let mut digits = match c {
        'o' => format!("{:o}", mag),
        'x' => format!("{:x}", mag),
        'X' => format!("{:X}", mag),
        _ => mag.to_string(),
    };
    if let Some(p) = spec.prec {
        if p == 0 && mag == 0 {
            digits.clear();
        }
        while digits.len() < p {
            digits.insert(0, '0');
        }
    }
    let mut sign = if signed && t < 0.0 {
        "-"
    } else if signed && spec.plus {
        "+"
    } else if signed && spec.space {
        " "
    } else {
        ""
    };
    if spec.alt && c == 'o' && !digits.starts_with('0') {
        digits.insert(0, '0');
    }
    if spec.alt && mag != 0 && (c == 'x' || c == 'X') {
        sign = if c == 'x' { "0x" } else { "0X" };
    }
    pad_num(sign, &digits, spec, spec.prec.is_none())
}

fn sprintf(fmt: &str, args: &[Value], conv: &str) -> String {
    let f: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut args = args.iter();
    let mut next = || args.next().cloned().unwrap_or(Value::Uninit);
    let mut i = 0;
    while i < f.len() {
        if f[i] != '%' {
            out.push(f[i]);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if f.get(i) == Some(&'%') {
            out.push('%');
            i += 1;
            continue;
        }
        let mut spec = Spec::default();
        while let Some(&c) = f.get(i) {
            match c {
                '-' => spec.left = true,
                '+' => spec.plus = true,
                ' ' => spec.space = true,
                '#' => spec.alt = true,
                '0' => spec.zero = true,
                _ => break,
            }
            i += 1;
        }
        let number = |i: &mut usize, next: &mut dyn FnMut() -> Value| -> Option<i64> {
            if f.get(*i) == Some(&'*') {
                *i += 1;
                return Some(next().num() as i64);
            }
            let mut n: Option<i64> = None;
            while let Some(d) = f.get(*i).and_then(|c| c.to_digit(10)) {
                n = Some(n.unwrap_or(0).saturating_mul(10).saturating_add(d as i64));
                *i += 1;
            }
            n
        };
        if let Some(w) = number(&mut i, &mut next) {
            spec.left |= w < 0;
            spec.width = (w.unsigned_abs() as usize).min(1 << 20);
        }
        if f.get(i) == Some(&'.') {
            i += 1;
            let p = number(&mut i, &mut next).unwrap_or(0);
            spec.prec = (p >= 0).then_some((p as usize).min(1 << 20));
        }
        while matches!(f.get(i), Some('h' | 'l' | 'L' | 'q' | 'j' | 'z' | 't')) {
            i += 1;
        }
        let Some(&c) = f.get(i) else {
            out.extend(&f[start..]);
            break;
        };
        i += 1;
        let body = match c {
            'd' | 'i' | 'o' | 'x' | 'X' | 'u' => int_conv(next().num(), c, &spec),
            'e' | 'E' | 'f' | 'F' | 'g' | 'G' => float_conv(next().num(), c, &spec),
            'c' => {
                let v = next();
                let s = match &v {
                    Value::Uninit => String::new(),
                    Value::Num(_) | Value::StrNum(_) if v.is_num() => {
                        char::from_u32(v.num() as u32).map(String::from).unwrap_or_default()
                    }
                    _ => v.into_str(conv).chars().take(1).collect(),
                };
                pad(s, &spec)
            }
            's' => {
                let s = next().into_str(conv);
                let s = match spec.prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                };
                pad(s, &spec)
            }
            _ => f[start..i].iter().collect(),
        };
        out.push_str(&body);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Lexer

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Bi {
    Length,
    Substr,
    Index,
    Split,
    Sub,
    Gsub,
    Gensub,
    Match,
    Sprintf,
    Tolower,
    Toupper,
    Int,
    Sqrt,
    Exp,
    Log,
    Sin,
    Cos,
    Atan2,
    Rand,
    Srand,
    System,
    Close,
    Fflush,
    Systime,
    Strftime,
}

const BUILTINS: &[(&str, Bi, usize, usize)] = &[
    ("length", Bi::Length, 0, 1),
    ("substr", Bi::Substr, 2, 3),
    ("index", Bi::Index, 2, 2),
    ("split", Bi::Split, 2, 3),
    ("sub", Bi::Sub, 2, 3),
    ("gsub", Bi::Gsub, 2, 3),
    ("gensub", Bi::Gensub, 3, 4),
    ("match", Bi::Match, 2, 3),
    ("sprintf", Bi::Sprintf, 1, usize::MAX),
    ("tolower", Bi::Tolower, 1, 1),
    ("toupper", Bi::Toupper, 1, 1),
    ("int", Bi::Int, 1, 1),
    ("sqrt", Bi::Sqrt, 1, 1),
    ("exp", Bi::Exp, 1, 1),
    ("log", Bi::Log, 1, 1),
    ("sin", Bi::Sin, 1, 1),
    ("cos", Bi::Cos, 1, 1),
    ("atan2", Bi::Atan2, 2, 2),
    ("rand", Bi::Rand, 0, 0),
    ("srand", Bi::Srand, 0, 1),
    ("system", Bi::System, 1, 1),
    ("close", Bi::Close, 1, 2),
    ("fflush", Bi::Fflush, 0, 1),
    ("systime", Bi::Systime, 0, 0),
    ("strftime", Bi::Strftime, 0, 3),
];

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ere(String),
    Name(String),
    /// A name immediately followed by `(`: a user function call.
    Func(String),
    Builtin(Bi),
    Begin,
    End,
    Function,
    If,
    Else,
    While,
    For,
    Do,
    Break,
    Continue,
    Next,
    NextFile,
    Exit,
    Return,
    Delete,
    In,
    Getline,
    Print,
    Printf,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Newline,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Not,
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
    Tilde,
    NoMatch,
    And,
    Or,
    Question,
    Colon,
    Assign(Option<Op>),
    Incr,
    Decr,
    Dollar,
    Append,
    Pipe,
    Eof,
}

/// Process one backslash escape of a string literal (`s[*i]` is the char after `\`).
/// Unknown escapes keep their backslash, so "\." still means a literal dot in a regex.
fn escape(s: &[char], i: &mut usize, out: &mut String) {
    let Some(&c) = s.get(*i) else {
        out.push('\\');
        return;
    };
    *i += 1;
    let e = match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '\\' => '\\',
        '"' => '"',
        '/' => '/',
        'a' => '\x07',
        'b' => '\x08',
        'f' => '\x0c',
        'v' => '\x0b',
        '\n' => return,
        '0'..='7' => {
            let mut v = c.to_digit(8).unwrap_or(0);
            for _ in 0..2 {
                match s.get(*i).and_then(|d| d.to_digit(8)) {
                    Some(d) => {
                        v = v * 8 + d;
                        *i += 1;
                    }
                    None => break,
                }
            }
            char::from_u32(v).unwrap_or('\0')
        }
        other => {
            out.push('\\');
            other
        }
    };
    out.push(e);
}

/// Escapes in -v values, command-line assignments and -F.
fn unescape(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\\' {
            i += 1;
            escape(&c, &mut i, &mut out);
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// After these tokens a `/` divides; anywhere else it starts a regex literal.
fn div_ok(prev: Option<&Tok>) -> bool {
    matches!(
        prev,
        Some(
            Tok::Num(_)
                | Tok::Str(_)
                | Tok::Name(_)
                | Tok::Builtin(_)
                | Tok::RParen
                | Tok::RBracket
                | Tok::Dollar
                | Tok::Incr
                | Tok::Decr
        )
    )
}

fn lex(src: &str) -> Result<(Vec<Tok>, Vec<usize>), String> {
    let s: Vec<char> = src.chars().collect();
    let (mut toks, mut lines) = (Vec::new(), Vec::new());
    let mut i = 0;
    let mut line = 1;
    while i < s.len() {
        let c = s[i];
        let next = s.get(i + 1).copied();
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
            continue;
        }
        if c == '\\' && next == Some('\n') {
            i += 2;
            line += 1;
            continue;
        }
        if c == '\\' && next == Some('\r') && s.get(i + 2) == Some(&'\n') {
            i += 3;
            line += 1;
            continue;
        }
        if c == '#' {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '\n' {
            i += 1;
            line += 1;
            // A newline ends a statement unless the previous token obviously continues it.
            if !matches!(
                toks.last(),
                None | Some(Tok::Newline | Tok::LBrace | Tok::And | Tok::Or | Tok::Comma | Tok::Do | Tok::Else)
            ) {
                toks.push(Tok::Newline);
                lines.push(line - 1);
            }
            continue;
        }
        let tok = if c.is_ascii_digit() || (c == '.' && next.is_some_and(|d| d.is_ascii_digit())) {
            let start = i;
            if c == '0' && matches!(next, Some('x' | 'X')) && s.get(i + 2).is_some_and(|d| d.is_ascii_hexdigit()) {
                i += 2;
                let hs = i;
                while i < s.len() && s[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let h: String = s[hs..i].iter().collect();
                Tok::Num(u64::from_str_radix(&h, 16).unwrap_or(0) as f64)
            } else {
                while i < s.len() && s[i].is_ascii_digit() {
                    i += 1;
                }
                if i < s.len() && s[i] == '.' {
                    i += 1;
                    while i < s.len() && s[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < s.len() && (s[i] == 'e' || s[i] == 'E') {
                    let mut j = i + 1;
                    if matches!(s.get(j), Some('+' | '-')) {
                        j += 1;
                    }
                    if s.get(j).is_some_and(|d| d.is_ascii_digit()) {
                        while j < s.len() && s[j].is_ascii_digit() {
                            j += 1;
                        }
                        i = j;
                    }
                }
                let t: String = s[start..i].iter().collect();
                Tok::Num(t.parse().map_err(|_| format!("line {}: bad number '{}'", line, t))?)
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < s.len() && (s[i].is_ascii_alphanumeric() || s[i] == '_') {
                i += 1;
            }
            let w: String = s[start..i].iter().collect();
            match w.as_str() {
                "BEGIN" => Tok::Begin,
                "END" => Tok::End,
                "function" | "func" => Tok::Function,
                "if" => Tok::If,
                "else" => Tok::Else,
                "while" => Tok::While,
                "for" => Tok::For,
                "do" => Tok::Do,
                "break" => Tok::Break,
                "continue" => Tok::Continue,
                "next" => Tok::Next,
                "nextfile" => Tok::NextFile,
                "exit" => Tok::Exit,
                "return" => Tok::Return,
                "delete" => Tok::Delete,
                "in" => Tok::In,
                "getline" => Tok::Getline,
                "print" => Tok::Print,
                "printf" => Tok::Printf,
                _ => match BUILTINS.iter().find(|b| b.0 == w) {
                    Some(b) => Tok::Builtin(b.1),
                    None if s.get(i) == Some(&'(') => Tok::Func(w),
                    None => Tok::Name(w),
                },
            }
        } else if c == '"' {
            i += 1;
            let mut out = String::new();
            loop {
                match s.get(i) {
                    None | Some('\n') => return Err(format!("line {}: unterminated string", line)),
                    Some('"') => {
                        i += 1;
                        break;
                    }
                    Some('\\') => {
                        i += 1;
                        escape(&s, &mut i, &mut out);
                    }
                    Some(&ch) => {
                        out.push(ch);
                        i += 1;
                    }
                }
            }
            Tok::Str(out)
        } else if c == '/' && !div_ok(toks.last()) {
            i += 1;
            let mut out = String::new();
            let mut in_set = false;
            loop {
                match s.get(i) {
                    None | Some('\n') => return Err(format!("line {}: unterminated regexp", line)),
                    Some('/') if !in_set => {
                        i += 1;
                        break;
                    }
                    Some('\\') if s.get(i + 1) == Some(&'/') => {
                        out.push('/');
                        i += 2;
                    }
                    Some('\\') => {
                        out.push('\\');
                        if let Some(&n) = s.get(i + 1) {
                            out.push(n);
                        }
                        i += 2;
                    }
                    Some('[') if !in_set => {
                        in_set = true;
                        out.push('[');
                        i += 1;
                        if s.get(i) == Some(&'^') {
                            out.push('^');
                            i += 1;
                        }
                        if s.get(i) == Some(&']') {
                            out.push(']');
                            i += 1;
                        }
                    }
                    Some(']') if in_set => {
                        in_set = false;
                        out.push(']');
                        i += 1;
                    }
                    Some(&ch) => {
                        out.push(ch);
                        i += 1;
                    }
                }
            }
            Tok::Ere(out)
        } else {
            let n2 = next.unwrap_or('\0');
            let (t, n) = match (c, n2) {
                ('*', '*') if s.get(i + 2) == Some(&'=') => (Tok::Assign(Some(Op::Pow)), 3),
                ('&', '&') => (Tok::And, 2),
                ('|', '|') => (Tok::Or, 2),
                ('=', '=') => (Tok::Eq, 2),
                ('!', '=') => (Tok::Ne, 2),
                ('<', '=') => (Tok::Le, 2),
                ('>', '=') => (Tok::Ge, 2),
                ('>', '>') => (Tok::Append, 2),
                ('!', '~') => (Tok::NoMatch, 2),
                ('+', '+') => (Tok::Incr, 2),
                ('-', '-') => (Tok::Decr, 2),
                ('+', '=') => (Tok::Assign(Some(Op::Add)), 2),
                ('-', '=') => (Tok::Assign(Some(Op::Sub)), 2),
                ('*', '=') => (Tok::Assign(Some(Op::Mul)), 2),
                ('/', '=') => (Tok::Assign(Some(Op::Div)), 2),
                ('%', '=') => (Tok::Assign(Some(Op::Mod)), 2),
                ('^', '=') => (Tok::Assign(Some(Op::Pow)), 2),
                ('*', '*') => (Tok::Caret, 2),
                ('{', _) => (Tok::LBrace, 1),
                ('}', _) => (Tok::RBrace, 1),
                ('(', _) => (Tok::LParen, 1),
                (')', _) => (Tok::RParen, 1),
                ('[', _) => (Tok::LBracket, 1),
                (']', _) => (Tok::RBracket, 1),
                (',', _) => (Tok::Comma, 1),
                (';', _) => (Tok::Semi, 1),
                ('+', _) => (Tok::Plus, 1),
                ('-', _) => (Tok::Minus, 1),
                ('*', _) => (Tok::Star, 1),
                ('/', _) => (Tok::Slash, 1),
                ('%', _) => (Tok::Percent, 1),
                ('^', _) => (Tok::Caret, 1),
                ('!', _) => (Tok::Not, 1),
                ('>', _) => (Tok::Gt, 1),
                ('<', _) => (Tok::Lt, 1),
                ('|', _) => (Tok::Pipe, 1),
                ('?', _) => (Tok::Question, 1),
                (':', _) => (Tok::Colon, 1),
                ('~', _) => (Tok::Tilde, 1),
                ('$', _) => (Tok::Dollar, 1),
                ('=', _) => (Tok::Assign(None), 1),
                _ => return Err(format!("line {}: unexpected character '{}'", line, c)),
            };
            i += n;
            t
        };
        toks.push(tok);
        lines.push(line);
    }
    toks.push(Tok::Eof);
    lines.push(line);
    Ok((toks, lines))
}

// ---------------------------------------------------------------------------------------
// Syntax tree

#[derive(Clone, Copy, Debug, PartialEq)]
enum Var {
    G(usize),
    L(usize),
}

#[derive(Clone, Copy, Debug)]
enum CmpOp {
    Lt,
    Le,
    Eq,
    Ne,
    Gt,
    Ge,
}

#[derive(Debug)]
enum Src {
    Main,
    File(Box<Expr>),
    Cmd(Box<Expr>),
}

#[derive(Debug)]
enum Expr {
    Num(f64),
    Str(String),
    /// A regex literal; on its own it means `$0 ~ /re/`.
    Re(usize),
    Var(Var),
    Field(Box<Expr>),
    Index(Var, Vec<Expr>),
    In(Vec<Expr>, Var),
    Assign(Option<Op>, Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Arith(Op, Box<Expr>, Box<Expr>),
    Neg(Box<Expr>),
    Plus(Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Match(bool, Box<Expr>, Box<Expr>),
    Concat(Box<Expr>, Box<Expr>),
    IncDec(bool, f64, Box<Expr>),
    Call(usize, Vec<Expr>),
    Builtin(Bi, Vec<Expr>),
    Getline(Src, Option<Box<Expr>>),
}

#[derive(Debug, Clone, Copy)]
enum Redir {
    File,
    Append,
    Pipe,
}

#[derive(Debug)]
enum Stmt {
    Expr(Expr),
    Print(Vec<Expr>, Option<(Redir, Expr)>),
    Printf(Vec<Expr>, Option<(Redir, Expr)>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    Do(Box<Stmt>, Expr),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Box<Stmt>>, Box<Stmt>),
    ForIn(Var, Var, Box<Stmt>),
    Block(Vec<Stmt>),
    Next,
    NextFile,
    Exit(Option<Expr>),
    Return(Option<Expr>),
    Break,
    Continue,
    Delete(Var, Option<Vec<Expr>>),
}

enum Pattern {
    All,
    Expr(Expr),
    Range(Expr, Expr, usize),
}

struct Rule {
    pattern: Pattern,
    /// `None` is the default action, `print $0`.
    action: Option<Vec<Stmt>>,
}

struct Func {
    name: String,
    nparams: usize,
    body: Vec<Stmt>,
}

struct Program {
    begin: Vec<Vec<Stmt>>,
    rules: Vec<Rule>,
    end: Vec<Vec<Stmt>>,
    funcs: Vec<Func>,
    regexes: Vec<Rc<Regex>>,
    globals: HashMap<String, usize>,
    nranges: usize,
}

const NR: usize = 0;
const NF: usize = 1;
const FNR: usize = 2;
const FS: usize = 3;
const OFS: usize = 4;
const ORS: usize = 5;
const RS: usize = 6;
const SUBSEP: usize = 7;
const CONVFMT: usize = 8;
const OFMT: usize = 9;
const RSTART: usize = 10;
const RLENGTH: usize = 11;
const FILENAME: usize = 12;
const ENVIRON: usize = 13;
const ARGC: usize = 14;
const ARGV: usize = 15;
const SPECIALS: [&str; 16] = [
    "NR", "NF", "FNR", "FS", "OFS", "ORS", "RS", "SUBSEP", "CONVFMT", "OFMT", "RSTART", "RLENGTH", "FILENAME",
    "ENVIRON", "ARGC", "ARGV",
];

// ---------------------------------------------------------------------------------------
// Parser (recursive descent, one function per precedence level)

struct Parser {
    toks: Vec<Tok>,
    lines: Vec<usize>,
    pos: usize,
    globals: HashMap<String, usize>,
    locals: Option<HashMap<String, usize>>,
    func_ids: HashMap<String, usize>,
    funcs: Vec<Option<Func>>,
    calls: Vec<(usize, usize, usize)>,
    regexes: Vec<Rc<Regex>>,
    /// Inside an unparenthesised print list `>` is redirection, not comparison.
    no_gt: bool,
    nranges: usize,
}

type PResult<T> = Result<T, String>;

fn is_lvalue(e: &Expr) -> bool {
    matches!(e, Expr::Var(_) | Expr::Field(_) | Expr::Index(..))
}

impl Parser {
    fn new(src: &str) -> PResult<Parser> {
        let (toks, lines) = lex(src)?;
        let globals = SPECIALS.iter().enumerate().map(|(i, n)| (n.to_string(), i)).collect();
        Ok(Parser {
            toks,
            lines,
            pos: 0,
            globals,
            locals: None,
            func_ids: HashMap::new(),
            funcs: Vec::new(),
            calls: Vec::new(),
            regexes: Vec::new(),
            no_gt: false,
            nranges: 0,
        })
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.pos]
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)]
    }

    fn adv(&mut self) -> Tok {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.adv();
            true
        } else {
            false
        }
    }

    fn err<T>(&self, what: &str) -> PResult<T> {
        let near = match self.peek() {
            Tok::Eof => "end of program".to_string(),
            Tok::Newline => "end of line".to_string(),
            t => format!("{:?}", t),
        };
        Err(format!("line {}: syntax error: {} (near {})", self.lines[self.pos], what, near))
    }

    fn expect(&mut self, t: Tok, what: &str) -> PResult<()> {
        if self.eat(&t) {
            Ok(())
        } else {
            self.err(&format!("expected {}", what))
        }
    }

    fn skip_nl(&mut self) {
        while self.eat(&Tok::Newline) {}
    }

    fn skip_terms(&mut self) {
        while matches!(self.peek(), Tok::Newline | Tok::Semi) {
            self.adv();
        }
    }

    fn var(&mut self, name: &str) -> Var {
        if let Some(i) = self.locals.as_ref().and_then(|l| l.get(name)) {
            return Var::L(*i);
        }
        let n = self.globals.len();
        Var::G(*self.globals.entry(name.to_string()).or_insert(n))
    }

    fn func_id(&mut self, name: &str) -> usize {
        if let Some(&i) = self.func_ids.get(name) {
            return i;
        }
        self.funcs.push(None);
        self.func_ids.insert(name.to_string(), self.funcs.len() - 1);
        self.funcs.len() - 1
    }

    fn program(mut self) -> PResult<Program> {
        let (mut begin, mut rules, mut end) = (Vec::new(), Vec::new(), Vec::new());
        self.skip_terms();
        while *self.peek() != Tok::Eof {
            match self.peek() {
                Tok::Function => self.function()?,
                Tok::Begin => {
                    self.adv();
                    begin.push(self.block()?);
                }
                Tok::End => {
                    self.adv();
                    end.push(self.block()?);
                }
                Tok::LBrace => rules.push(Rule { pattern: Pattern::All, action: Some(self.block()?) }),
                _ => {
                    let first = self.expr()?;
                    let pattern = if self.eat(&Tok::Comma) {
                        self.skip_nl();
                        let second = self.expr()?;
                        self.nranges += 1;
                        Pattern::Range(first, second, self.nranges - 1)
                    } else {
                        Pattern::Expr(first)
                    };
                    let action = if *self.peek() == Tok::LBrace { Some(self.block()?) } else { None };
                    rules.push(Rule { pattern, action });
                }
            }
            if !matches!(self.peek(), Tok::Newline | Tok::Semi | Tok::Eof | Tok::LBrace | Tok::Function | Tok::Begin | Tok::End)
                && !matches!(self.toks.get(self.pos.wrapping_sub(1)), Some(Tok::RBrace))
            {
                return self.err("unexpected token after rule");
            }
            self.skip_terms();
        }
        let mut funcs = Vec::new();
        for (i, f) in self.funcs.into_iter().enumerate() {
            match f {
                Some(f) => funcs.push(f),
                None => {
                    let name = self.func_ids.iter().find(|(_, &v)| v == i).map(|(k, _)| k.clone()).unwrap_or_default();
                    return Err(format!("function '{}' is not defined", name));
                }
            }
        }
        for (fi, nargs, line) in self.calls {
            if nargs > funcs[fi].nparams {
                return Err(format!("line {}: function '{}' called with too many arguments", line, funcs[fi].name));
            }
        }
        Ok(Program { begin, rules, end, funcs, regexes: self.regexes, globals: self.globals, nranges: self.nranges })
    }

    fn function(&mut self) -> PResult<()> {
        self.adv();
        let name = match self.adv() {
            Tok::Name(n) | Tok::Func(n) => n,
            _ => return self.err("expected function name"),
        };
        if self.globals.contains_key(&name) && SPECIALS.contains(&name.as_str()) {
            return self.err("function name is a built-in variable");
        }
        self.expect(Tok::LParen, "'('")?;
        let mut params = HashMap::new();
        while let Tok::Name(p) = self.peek().clone() {
            self.adv();
            let n = params.len();
            params.insert(p, n);
            if !self.eat(&Tok::Comma) {
                break;
            }
            self.skip_nl();
        }
        self.expect(Tok::RParen, "')'")?;
        self.skip_nl();
        let id = self.func_id(&name);
        if self.funcs[id].is_some() {
            return self.err(&format!("function '{}' defined twice", name));
        }
        let nparams = params.len();
        self.locals = Some(params);
        let body = self.block();
        self.locals = None;
        self.funcs[id] = Some(Func { name, nparams, body: body? });
        Ok(())
    }

    fn block(&mut self) -> PResult<Vec<Stmt>> {
        self.expect(Tok::LBrace, "'{'")?;
        let mut v = Vec::new();
        loop {
            self.skip_terms();
            if self.eat(&Tok::RBrace) {
                return Ok(v);
            }
            v.push(self.stmt()?);
        }
    }

    /// The body of if/while/for: a statement, or `;` alone for an empty one.
    fn body(&mut self) -> PResult<Stmt> {
        self.skip_nl();
        if self.eat(&Tok::Semi) {
            return Ok(Stmt::Block(Vec::new()));
        }
        self.stmt()
    }

    fn cond(&mut self) -> PResult<Expr> {
        self.expect(Tok::LParen, "'('")?;
        let e = self.expr()?;
        self.expect(Tok::RParen, "')'")?;
        Ok(e)
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        match self.peek() {
            Tok::LBrace => Ok(Stmt::Block(self.block()?)),
            Tok::If => {
                self.adv();
                let c = self.cond()?;
                let then = self.body()?;
                let save = self.pos;
                self.skip_terms();
                if self.eat(&Tok::Else) {
                    let other = self.body()?;
                    return Ok(Stmt::If(c, Box::new(then), Some(Box::new(other))));
                }
                self.pos = save;
                Ok(Stmt::If(c, Box::new(then), None))
            }
            Tok::While => {
                self.adv();
                let c = self.cond()?;
                if *self.peek() == Tok::Semi {
                    self.adv();
                    return Ok(Stmt::While(c, Box::new(Stmt::Block(Vec::new()))));
                }
                Ok(Stmt::While(c, Box::new(self.body()?)))
            }
            Tok::Do => {
                self.adv();
                let body = self.body()?;
                self.skip_terms();
                self.expect(Tok::While, "'while' after do body")?;
                let c = self.cond()?;
                self.end_simple()?;
                Ok(Stmt::Do(Box::new(body), c))
            }
            Tok::For => {
                self.adv();
                self.expect(Tok::LParen, "'('")?;
                if let (Tok::Name(k), Tok::In, Tok::Name(a), Tok::RParen) =
                    (self.peek().clone(), self.peek_at(1).clone(), self.peek_at(2).clone(), self.peek_at(3).clone())
                {
                    self.pos += 4;
                    let (k, a) = (self.var(&k), self.var(&a));
                    return Ok(Stmt::ForIn(k, a, Box::new(self.body()?)));
                }
                let init = if *self.peek() == Tok::Semi { None } else { Some(Box::new(self.simple()?)) };
                self.expect(Tok::Semi, "';'")?;
                self.skip_nl();
                let c = if *self.peek() == Tok::Semi { None } else { Some(self.expr()?) };
                self.expect(Tok::Semi, "';'")?;
                self.skip_nl();
                let step = if *self.peek() == Tok::RParen { None } else { Some(Box::new(self.simple()?)) };
                self.expect(Tok::RParen, "')'")?;
                Ok(Stmt::For(init, c, step, Box::new(self.body()?)))
            }
            Tok::Semi => {
                self.adv();
                Ok(Stmt::Block(Vec::new()))
            }
            _ => {
                let s = self.simple()?;
                self.end_simple()?;
                Ok(s)
            }
        }
    }

    fn end_simple(&mut self) -> PResult<()> {
        match self.peek() {
            Tok::Semi | Tok::Newline => {
                self.adv();
                Ok(())
            }
            Tok::RBrace | Tok::Eof => Ok(()),
            _ => self.err("expected end of statement"),
        }
    }

    fn at_stmt_end(&self) -> bool {
        matches!(self.peek(), Tok::Semi | Tok::Newline | Tok::RBrace | Tok::Eof)
    }

    fn simple(&mut self) -> PResult<Stmt> {
        Ok(match self.peek().clone() {
            Tok::Print | Tok::Printf => return self.print(),
            Tok::Next => {
                self.adv();
                Stmt::Next
            }
            Tok::NextFile => {
                self.adv();
                Stmt::NextFile
            }
            Tok::Break => {
                self.adv();
                Stmt::Break
            }
            Tok::Continue => {
                self.adv();
                Stmt::Continue
            }
            Tok::Exit => {
                self.adv();
                Stmt::Exit(if self.at_stmt_end() { None } else { Some(self.expr()?) })
            }
            Tok::Return => {
                self.adv();
                Stmt::Return(if self.at_stmt_end() { None } else { Some(self.expr()?) })
            }
            Tok::Delete => {
                self.adv();
                let Tok::Name(n) = self.adv() else {
                    return self.err("expected array name after delete");
                };
                let v = self.var(&n);
                if self.eat(&Tok::LBracket) {
                    let subs = self.nested(|p| p.expr_list())?;
                    self.expect(Tok::RBracket, "']'")?;
                    Stmt::Delete(v, Some(subs))
                } else {
                    Stmt::Delete(v, None)
                }
            }
            _ => Stmt::Expr(self.expr()?),
        })
    }

    fn at_print_end(&self) -> bool {
        matches!(self.peek(), Tok::Semi | Tok::Newline | Tok::RBrace | Tok::Eof | Tok::Gt | Tok::Append | Tok::Pipe)
    }

    fn print(&mut self) -> PResult<Stmt> {
        let is_printf = self.adv() == Tok::Printf;
        let mut args = Vec::new();
        if !self.at_print_end() {
            let mut done = false;
            if *self.peek() == Tok::LParen {
                // `print (a, b) > "f"`: a parenthesised list, unless more expression follows.
                let save = self.pos;
                self.adv();
                if let Ok(list) = self.nested(|p| p.expr_list()) {
                    if self.eat(&Tok::RParen) && self.at_print_end() {
                        args = list;
                        done = true;
                    }
                }
                if !done {
                    self.pos = save;
                }
            }
            if !done {
                let old = std::mem::replace(&mut self.no_gt, true);
                let r = self.expr_list();
                self.no_gt = old;
                args = r?;
            }
        }
        let redir = match self.peek() {
            Tok::Gt => Some(Redir::File),
            Tok::Append => Some(Redir::Append),
            Tok::Pipe => Some(Redir::Pipe),
            _ => None,
        };
        let redir = match redir {
            Some(r) => {
                self.adv();
                Some((r, self.concat()?))
            }
            None => None,
        };
        if is_printf && args.is_empty() {
            return self.err("printf needs a format");
        }
        Ok(if is_printf { Stmt::Printf(args, redir) } else { Stmt::Print(args, redir) })
    }

    /// Parse with `>` meaning comparison again (inside brackets and parentheses).
    fn nested<T>(&mut self, f: impl FnOnce(&mut Parser) -> PResult<T>) -> PResult<T> {
        let old = std::mem::replace(&mut self.no_gt, false);
        let r = f(self);
        self.no_gt = old;
        r
    }

    fn expr_list(&mut self) -> PResult<Vec<Expr>> {
        let mut v = vec![self.expr()?];
        while self.eat(&Tok::Comma) {
            self.skip_nl();
            v.push(self.expr()?);
        }
        Ok(v)
    }

    fn expr(&mut self) -> PResult<Expr> {
        let lhs = self.ternary()?;
        if let Tok::Assign(op) = *self.peek() {
            if is_lvalue(&lhs) {
                self.adv();
                self.skip_nl();
                let rhs = self.expr()?;
                return Ok(Expr::Assign(op, Box::new(lhs), Box::new(rhs)));
            }
        }
        Ok(lhs)
    }

    fn ternary(&mut self) -> PResult<Expr> {
        let c = self.or()?;
        if !self.eat(&Tok::Question) {
            return Ok(c);
        }
        self.skip_nl();
        let a = self.expr()?;
        self.skip_nl();
        self.expect(Tok::Colon, "':'")?;
        self.skip_nl();
        let b = self.expr()?;
        Ok(Expr::Cond(Box::new(c), Box::new(a), Box::new(b)))
    }

    fn or(&mut self) -> PResult<Expr> {
        let mut l = self.and()?;
        while self.eat(&Tok::Or) {
            self.skip_nl();
            l = Expr::Or(Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }

    fn and(&mut self) -> PResult<Expr> {
        let mut l = self.in_()?;
        while self.eat(&Tok::And) {
            self.skip_nl();
            l = Expr::And(Box::new(l), Box::new(self.in_()?));
        }
        Ok(l)
    }

    fn in_(&mut self) -> PResult<Expr> {
        let mut l = self.matching()?;
        while *self.peek() == Tok::In {
            self.adv();
            let Tok::Name(n) = self.adv() else {
                return self.err("expected array name after 'in'");
            };
            l = Expr::In(vec![l], self.var(&n));
        }
        Ok(l)
    }

    fn matching(&mut self) -> PResult<Expr> {
        let mut l = self.comparison()?;
        loop {
            let neg = match self.peek() {
                Tok::Tilde => false,
                Tok::NoMatch => true,
                _ => return Ok(l),
            };
            self.adv();
            l = Expr::Match(neg, Box::new(l), Box::new(self.comparison()?));
        }
    }

    fn comparison(&mut self) -> PResult<Expr> {
        let l = self.piped_getline()?;
        let op = match self.peek() {
            Tok::Lt => CmpOp::Lt,
            Tok::Le => CmpOp::Le,
            Tok::Eq => CmpOp::Eq,
            Tok::Ne => CmpOp::Ne,
            Tok::Gt if !self.no_gt => CmpOp::Gt,
            Tok::Ge => CmpOp::Ge,
            _ => return Ok(l),
        };
        self.adv();
        Ok(Expr::Cmp(op, Box::new(l), Box::new(self.piped_getline()?)))
    }

    /// `"cmd" | getline [var]` binds tighter than comparison and looser than concatenation.
    fn piped_getline(&mut self) -> PResult<Expr> {
        let mut l = self.concat()?;
        while *self.peek() == Tok::Pipe && *self.peek_at(1) == Tok::Getline {
            self.pos += 2;
            let var = self.opt_lvalue()?;
            l = Expr::Getline(Src::Cmd(Box::new(l)), var);
        }
        Ok(l)
    }

    fn concat(&mut self) -> PResult<Expr> {
        let mut l = self.additive()?;
        while matches!(
            self.peek(),
            Tok::Num(_)
                | Tok::Str(_)
                | Tok::Ere(_)
                | Tok::Name(_)
                | Tok::Func(_)
                | Tok::Builtin(_)
                | Tok::Dollar
                | Tok::Not
                | Tok::LParen
                | Tok::Minus
                | Tok::Plus
                | Tok::Incr
                | Tok::Decr
        ) {
            // `a -1` is subtraction (handled in additive), so a sign here can only follow
            // something that is not an operand; stay conservative and stop.
            if matches!(self.peek(), Tok::Minus | Tok::Plus | Tok::Not) {
                break;
            }
            l = Expr::Concat(Box::new(l), Box::new(self.additive()?));
        }
        Ok(l)
    }

    fn additive(&mut self) -> PResult<Expr> {
        let mut l = self.mul()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => Op::Add,
                Tok::Minus => Op::Sub,
                _ => return Ok(l),
            };
            self.adv();
            l = Expr::Arith(op, Box::new(l), Box::new(self.mul()?));
        }
    }

    fn mul(&mut self) -> PResult<Expr> {
        let mut l = self.unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => Op::Mul,
                Tok::Slash => Op::Div,
                Tok::Percent => Op::Mod,
                _ => return Ok(l),
            };
            self.adv();
            l = Expr::Arith(op, Box::new(l), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> PResult<Expr> {
        match self.peek() {
            Tok::Not => {
                self.adv();
                Ok(Expr::Not(Box::new(self.unary()?)))
            }
            Tok::Minus => {
                self.adv();
                Ok(Expr::Neg(Box::new(self.unary()?)))
            }
            Tok::Plus => {
                self.adv();
                Ok(Expr::Plus(Box::new(self.unary()?)))
            }
            _ => self.power(),
        }
    }

    fn power(&mut self) -> PResult<Expr> {
        let base = self.postfix()?;
        if self.eat(&Tok::Caret) {
            // Right associative, and the exponent may carry its own sign: 2^-1.
            return Ok(Expr::Arith(Op::Pow, Box::new(base), Box::new(self.unary()?)));
        }
        Ok(base)
    }

    fn postfix(&mut self) -> PResult<Expr> {
        let e = self.primary()?;
        if is_lvalue(&e) {
            let d = match self.peek() {
                Tok::Incr => 1.0,
                Tok::Decr => -1.0,
                _ => return Ok(e),
            };
            self.adv();
            return Ok(Expr::IncDec(false, d, Box::new(e)));
        }
        Ok(e)
    }

    /// The operand of `$`: a primary, possibly with a pre-increment or sign.
    fn field_operand(&mut self) -> PResult<Expr> {
        match self.peek() {
            Tok::Incr | Tok::Decr | Tok::Minus | Tok::Plus | Tok::Not => self.unary_pre(),
            _ => self.primary(),
        }
    }

    fn unary_pre(&mut self) -> PResult<Expr> {
        match self.peek() {
            Tok::Incr | Tok::Decr => {
                let d = if self.adv() == Tok::Incr { 1.0 } else { -1.0 };
                let lv = self.primary()?;
                if !is_lvalue(&lv) {
                    return self.err("++ or -- needs a variable");
                }
                Ok(Expr::IncDec(true, d, Box::new(lv)))
            }
            _ => self.unary(),
        }
    }

    fn opt_lvalue(&mut self) -> PResult<Option<Box<Expr>>> {
        match self.peek() {
            Tok::Dollar => {
                self.adv();
                Ok(Some(Box::new(Expr::Field(Box::new(self.field_operand()?)))))
            }
            Tok::Name(_) => Ok(Some(Box::new(self.primary()?))),
            _ => Ok(None),
        }
    }

    fn primary(&mut self) -> PResult<Expr> {
        let line = self.lines[self.pos];
        match self.peek().clone() {
            Tok::Num(n) => {
                self.adv();
                Ok(Expr::Num(n))
            }
            Tok::Str(s) => {
                self.adv();
                Ok(Expr::Str(s))
            }
            Tok::Ere(r) => {
                self.adv();
                let re = Regex::new(&r, true, false).map_err(|e| format!("line {}: regex /{}/: {}", line, r, e))?;
                self.regexes.push(Rc::new(re));
                Ok(Expr::Re(self.regexes.len() - 1))
            }
            Tok::Dollar => {
                self.adv();
                Ok(Expr::Field(Box::new(self.field_operand()?)))
            }
            Tok::Incr | Tok::Decr | Tok::Not | Tok::Minus | Tok::Plus => self.unary_pre(),
            Tok::LParen => {
                self.adv();
                let list = self.nested(|p| p.expr_list())?;
                self.expect(Tok::RParen, "')'")?;
                let mut list = list;
                if list.len() > 1 {
                    // `(i, j) in arr`
                    if !self.eat(&Tok::In) {
                        return self.err("expected 'in' after a parenthesised list");
                    }
                    let Tok::Name(n) = self.adv() else {
                        return self.err("expected array name after 'in'");
                    };
                    return Ok(Expr::In(list, self.var(&n)));
                }
                Ok(list.pop().unwrap_or(Expr::Num(0.0)))
            }
            Tok::Func(name) => {
                self.adv();
                let args = self.call_args()?;
                let id = self.func_id(&name);
                self.calls.push((id, args.len(), line));
                Ok(Expr::Call(id, args))
            }
            Tok::Builtin(b) => {
                self.adv();
                let args = if b == Bi::Length && *self.peek() != Tok::LParen { Vec::new() } else { self.call_args()? };
                let (name, _, min, max) = BUILTINS.iter().find(|x| x.1 == b).copied().unwrap_or(("?", b, 0, 0));
                if args.len() < min || args.len() > max {
                    return Err(format!("line {}: wrong number of arguments to {}", line, name));
                }
                Ok(Expr::Builtin(b, args))
            }
            Tok::Name(n) => {
                self.adv();
                let v = self.var(&n);
                if self.eat(&Tok::LBracket) {
                    let subs = self.nested(|p| p.expr_list())?;
                    self.expect(Tok::RBracket, "']'")?;
                    return Ok(Expr::Index(v, subs));
                }
                Ok(Expr::Var(v))
            }
            Tok::Getline => {
                self.adv();
                let var = self.opt_lvalue()?;
                if self.eat(&Tok::Lt) {
                    let file = self.primary()?;
                    return Ok(Expr::Getline(Src::File(Box::new(file)), var));
                }
                Ok(Expr::Getline(Src::Main, var))
            }
            _ => self.err("expected an expression"),
        }
    }

    fn call_args(&mut self) -> PResult<Vec<Expr>> {
        self.expect(Tok::LParen, "'('")?;
        if self.eat(&Tok::RParen) {
            return Ok(Vec::new());
        }
        let args = self.nested(|p| p.expr_list())?;
        self.skip_nl();
        self.expect(Tok::RParen, "')'")?;
        Ok(args)
    }
}

// ---------------------------------------------------------------------------------------
// Interpreter

/// An associative array that remembers insertion order, so `for (k in a)` is predictable.
#[derive(Default)]
struct Array {
    map: HashMap<String, Value>,
    order: Vec<String>,
}

impl Array {
    fn get(&mut self, k: &str) -> Value {
        if let Some(v) = self.map.get(k) {
            return v.clone();
        }
        // Referencing an element creates it, as in every awk.
        self.set(k.to_string(), Value::Uninit);
        Value::Uninit
    }

    fn set(&mut self, k: String, v: Value) {
        if !self.map.contains_key(&k) {
            self.order.push(k.clone());
        }
        self.map.insert(k, v);
    }

    fn remove(&mut self, k: &str) {
        self.map.remove(k);
        if self.order.len() > 64 && self.order.len() > 2 * self.map.len() {
            self.order = self.keys();
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn keys(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.order.iter().filter(|k| self.map.contains_key(*k) && seen.insert(k.as_str())).cloned().collect()
    }
}

type ArrRef = Rc<RefCell<Array>>;

enum Cell {
    Val(Value),
    Arr(ArrRef),
    /// An untyped variable passed to a function: an array if the callee uses it as one.
    Pending(ArrRef),
}

enum Stop {
    Err(String),
    Exit,
    Next,
    NextFile,
}

impl From<String> for Stop {
    fn from(s: String) -> Stop {
        Stop::Err(s)
    }
}

impl From<&str> for Stop {
    fn from(s: &str) -> Stop {
        Stop::Err(s.to_string())
    }
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Stop {
        Stop::Err(e.to_string())
    }
}

type R<T> = Result<T, Stop>;

enum Flow {
    Normal,
    Break,
    Continue,
    Return(Value),
}

enum Reader {
    Stdin,
    Mem(Cursor<Vec<u8>>),
    File(BufReader<File>),
    Cmd(BufReader<ChildStdout>, Child),
}

enum Output {
    File(BufWriter<File>),
    Pipe(BufWriter<ChildStdin>, Child),
}

/// Read one record. `rs` is "\n" normally, "" for paragraph mode, or a literal separator.
fn read_rec(r: &mut dyn BufRead, rs: &str) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    if rs.is_empty() {
        loop {
            let b = r.fill_buf()?;
            if b.is_empty() {
                return Ok(None);
            }
            if b[0] != b'\n' {
                break;
            }
            r.consume(1);
        }
        let mut line = Vec::new();
        loop {
            line.clear();
            if r.read_until(b'\n', &mut line)? == 0 || line == b"\n" {
                break;
            }
            buf.extend_from_slice(&line);
        }
        while buf.last() == Some(&b'\n') {
            buf.pop();
        }
        return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
    }
    let sep = rs.as_bytes();
    let last = sep[sep.len() - 1];
    loop {
        let n = r.read_until(last, &mut buf)?;
        if n == 0 {
            return Ok(if buf.is_empty() { None } else { Some(String::from_utf8_lossy(&buf).into_owned()) });
        }
        if buf.ends_with(sep) {
            buf.truncate(buf.len() - sep.len());
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        if buf.last() != Some(&last) {
            // End of input without a final separator.
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
    }
}

fn read_from(r: &mut Reader, rs: &str) -> io::Result<Option<String>> {
    match r {
        // Lock per read: several readers may share stdin, and the lock is not reentrant.
        Reader::Stdin => read_rec(&mut io::stdin().lock(), rs),
        Reader::Mem(c) => read_rec(c, rs),
        Reader::File(b) => read_rec(b, rs),
        Reader::Cmd(b, _) => read_rec(b, rs),
    }
}

fn exit_code(st: io::Result<std::process::ExitStatus>) -> f64 {
    use std::os::unix::process::ExitStatusExt;
    match st {
        Ok(s) => match (s.code(), s.signal()) {
            (Some(c), _) => c as f64,
            (None, Some(sig)) => 256.0 + sig as f64,
            _ => 0.0,
        },
        Err(_) => -1.0,
    }
}

fn sh(cmd: &str) -> Command {
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(cmd);
    c
}

/// Split `s` at the non-empty matches of `re`.
fn split_re(re: &Regex, s: &str) -> Vec<String> {
    let t: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let (mut start, mut pos) = (0, 0);
    while pos <= t.len() {
        let Some(caps) = re.find_at(&t, pos) else { break };
        let (a, b) = caps[0].unwrap_or((pos, pos));
        if a == b {
            pos = a + 1;
            continue;
        }
        out.push(t[start..a].iter().collect());
        start = b;
        pos = b;
    }
    out.push(t[start..].iter().collect());
    out
}

/// sub/gsub/gensub. `nth` picks one match (1 = first) unless `global`.
fn substitute(re: &Regex, s: &str, repl: &str, global: bool, nth: usize, gensub: bool) -> (String, usize) {
    let t: Vec<char> = s.chars().collect();
    let r: Vec<char> = repl.chars().collect();
    let mut out = String::new();
    let (mut pos, mut count, mut seen) = (0, 0, 0);
    let mut last_end = None;
    while pos <= t.len() {
        let Some(caps) = re.find_at(&t, pos) else { break };
        let (s0, e0) = caps[0].unwrap_or((pos, pos));
        if s0 == e0 && last_end == Some(s0) {
            // An empty match right where the previous match ended is not a new match.
            out.extend(&t[pos..s0]);
            if s0 < t.len() {
                out.push(t[s0]);
            }
            pos = s0 + 1;
            continue;
        }
        seen += 1;
        out.extend(&t[pos..s0]);
        if global || seen == nth {
            expand(&r, &t, &caps, gensub, &mut out);
            count += 1;
        } else {
            out.extend(&t[s0..e0]);
        }
        if s0 == e0 {
            if s0 < t.len() {
                out.push(t[s0]);
            }
            pos = s0 + 1;
        } else {
            pos = e0;
        }
        last_end = Some(e0);
        if !global && seen >= nth {
            break;
        }
    }
    if pos < t.len() {
        out.extend(&t[pos..]);
    }
    (out, count)
}

fn expand(r: &[char], t: &[char], caps: &Caps, gensub: bool, out: &mut String) {
    let group = |n: usize, out: &mut String| {
        if let Some(Some((a, b))) = caps.get(n) {
            out.extend(&t[*a..*b]);
        }
    };
    let mut i = 0;
    while i < r.len() {
        let c = r[i];
        let n = r.get(i + 1).copied();
        if c == '\\' && n == Some('\\') && r.get(i + 2) == Some(&'&') && !gensub {
            out.push('\\');
            group(0, out);
            i += 3;
        } else if c == '\\' && n == Some('&') {
            out.push('&');
            i += 2;
        } else if c == '\\' && gensub && n.is_some_and(|d| d.is_ascii_digit()) {
            group(n.and_then(|d| d.to_digit(10)).unwrap_or(0) as usize, out);
            i += 2;
        } else if c == '\\' && gensub && n == Some('\\') {
            out.push('\\');
            i += 2;
        } else if c == '&' {
            group(0, out);
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
}

fn substr(s: &str, m: f64, n: Option<f64>) -> String {
    // POSIX: characters from position round(m) for round(n) characters, clipped to the string.
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len() as f64;
    let start = if m.is_nan() { 1.0 } else { m.round() };
    let end = match n {
        Some(n) if n.is_nan() => return String::new(),
        Some(n) => start + n.round(),
        None => len + 1.0,
    };
    let (a, b) = (start.max(1.0), end.min(len + 1.0));
    if b <= a {
        return String::new();
    }
    chars[(a as usize - 1)..(b as usize - 1)].iter().collect()
}

fn is_assignment(arg: &str) -> Option<(&str, &str)> {
    let (name, val) = arg.split_once('=')?;
    let mut c = name.chars();
    let ok = c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_');
    ok.then_some((name, val))
}

struct Interp<'p> {
    prog: &'p Program,
    globals: Vec<Cell>,
    frames: Vec<Vec<Cell>>,
    record: String,
    fields: Vec<String>,
    split_done: bool,
    /// FS as it was when the current record was read (a new FS applies to the next one).
    rec_fs: String,
    dyn_re: HashMap<String, Rc<Regex>>,
    out: Box<dyn Write>,
    outputs: HashMap<String, Output>,
    inputs: HashMap<String, Reader>,
    main_in: Option<Reader>,
    argi: usize,
    used_file: bool,
    test_input: Option<Vec<u8>>,
    ranges: Vec<bool>,
    seed: f64,
    rng: u64,
    exit_code: i32,
}

impl<'p> Interp<'p> {
    fn new(prog: &'p Program, operands: &[String], out: Box<dyn Write>, test_input: Option<Vec<u8>>) -> Interp<'p> {
        let mut globals: Vec<Cell> = (0..prog.globals.len()).map(|_| Cell::Val(Value::Uninit)).collect();
        let s = |v: &str| Cell::Val(Value::Str(v.to_string()));
        globals[NR] = Cell::Val(Value::Num(0.0));
        globals[FNR] = Cell::Val(Value::Num(0.0));
        globals[FS] = s(" ");
        globals[OFS] = s(" ");
        globals[ORS] = s("\n");
        globals[RS] = s("\n");
        globals[SUBSEP] = s("\x1c");
        globals[CONVFMT] = s("%.6g");
        globals[OFMT] = s("%.6g");
        globals[RSTART] = Cell::Val(Value::Num(0.0));
        globals[RLENGTH] = Cell::Val(Value::Num(-1.0));
        let mut env = Array::default();
        for (k, v) in std::env::vars() {
            env.set(k, Value::StrNum(v));
        }
        globals[ENVIRON] = Cell::Arr(Rc::new(RefCell::new(env)));
        let mut argv = Array::default();
        argv.set("0".into(), Value::Str("awk".into()));
        for (i, a) in operands.iter().enumerate() {
            argv.set((i + 1).to_string(), Value::StrNum(a.clone()));
        }
        globals[ARGV] = Cell::Arr(Rc::new(RefCell::new(argv)));
        globals[ARGC] = Cell::Val(Value::Num(operands.len() as f64 + 1.0));
        Interp {
            prog,
            globals,
            frames: Vec::new(),
            record: String::new(),
            fields: Vec::new(),
            split_done: true,
            rec_fs: " ".into(),
            dyn_re: HashMap::new(),
            out,
            outputs: HashMap::new(),
            inputs: HashMap::new(),
            main_in: None,
            argi: 1,
            used_file: false,
            test_input,
            ranges: vec![false; prog.nranges],
            seed: 0.0,
            rng: 0x2545_F491_4F6C_DD1D,
            exit_code: 0,
        }
    }

    // --- variables ---

    fn cell(&mut self, v: Var) -> &mut Cell {
        match v {
            Var::G(i) => &mut self.globals[i],
            Var::L(i) => &mut self.frames.last_mut().expect("local outside function")[i],
        }
    }

    fn get_var(&mut self, v: Var) -> R<Value> {
        if v == Var::G(NF) {
            self.ensure_split()?;
            return Ok(Value::Num(self.fields.len() as f64));
        }
        match self.cell(v) {
            Cell::Val(x) => Ok(x.clone()),
            Cell::Pending(_) => Ok(Value::Uninit),
            Cell::Arr(_) => Err("attempt to use an array in a scalar context".into()),
        }
    }

    fn set_var(&mut self, v: Var, val: Value) -> R<()> {
        if v == Var::G(NF) {
            let n = val.num();
            if n < 0.0 {
                return Err("NF set to a negative value".into());
            }
            self.ensure_split()?;
            self.fields.resize(n as usize, String::new());
            self.rebuild();
            return Ok(());
        }
        let c = self.cell(v);
        if let Cell::Arr(_) = c {
            return Err("attempt to use an array in a scalar context".into());
        }
        *c = Cell::Val(val);
        Ok(())
    }

    fn array(&mut self, v: Var) -> R<ArrRef> {
        let c = self.cell(v);
        match c {
            Cell::Arr(a) => Ok(a.clone()),
            Cell::Pending(a) => {
                let a = a.clone();
                *c = Cell::Arr(a.clone());
                Ok(a)
            }
            Cell::Val(Value::Uninit) => {
                let a: ArrRef = Rc::default();
                *c = Cell::Arr(a.clone());
                Ok(a)
            }
            Cell::Val(_) => Err("attempt to use a scalar as an array".into()),
        }
    }

    fn sv(&self, i: usize) -> String {
        match &self.globals[i] {
            Cell::Val(v) => v.clone().into_str("%.6g"),
            _ => String::new(),
        }
    }

    fn conv(&self) -> String {
        self.sv(CONVFMT)
    }

    fn to_s(&self, v: Value) -> String {
        match v {
            Value::Num(n) if n != n.trunc() || n.abs() >= 1e18 => num_str(n, &self.conv()),
            other => other.into_str("%.6g"),
        }
    }

    fn out_s(&self, v: Value) -> String {
        match v {
            Value::Num(n) if n != n.trunc() || n.abs() >= 1e18 => num_str(n, &self.sv(OFMT)),
            other => other.into_str("%.6g"),
        }
    }

    fn str_of(&mut self, e: &Expr) -> R<String> {
        let v = self.eval(e)?;
        Ok(self.to_s(v))
    }

    fn num_of(&mut self, e: &Expr) -> R<f64> {
        Ok(self.eval(e)?.num())
    }

    fn bump(&mut self, i: usize) {
        let n = match &self.globals[i] {
            Cell::Val(v) => v.num(),
            _ => 0.0,
        };
        self.globals[i] = Cell::Val(Value::Num(n + 1.0));
    }

    // --- record and fields ---

    fn set_record(&mut self, s: String) {
        self.record = s;
        self.split_done = false;
        self.rec_fs = self.sv(FS);
    }

    fn ensure_split(&mut self) -> R<()> {
        if self.split_done {
            return Ok(());
        }
        let fs = std::mem::take(&mut self.rec_fs);
        let rec = std::mem::take(&mut self.record);
        let r = if self.sv(RS).is_empty() && fs != " " {
            // Paragraph mode: newline always separates fields too.
            let mut v = Vec::new();
            for line in rec.split('\n') {
                v.extend(self.split_str(line, &fs)?);
            }
            Ok(v)
        } else {
            self.split_str(&rec, &fs)
        };
        self.record = rec;
        self.rec_fs = fs;
        self.fields = r?;
        self.split_done = true;
        Ok(())
    }

    fn split_str(&mut self, s: &str, fs: &str) -> R<Vec<String>> {
        if s.is_empty() {
            return Ok(Vec::new());
        }
        if fs == " " {
            return Ok(s.split([' ', '\t', '\n']).filter(|x| !x.is_empty()).map(String::from).collect());
        }
        let mut it = fs.chars();
        match (it.next(), it.next()) {
            (None, _) => Ok(s.chars().map(String::from).collect()),
            (Some(c), None) if c != '\\' => Ok(s.split(c).map(String::from).collect()),
            _ => {
                let re = self.regex_str(fs)?;
                Ok(split_re(&re, s))
            }
        }
    }

    fn rebuild(&mut self) {
        self.record = self.fields.join(&self.sv(OFS));
    }

    fn get_field(&mut self, n: usize) -> R<Value> {
        if n == 0 {
            return Ok(Value::StrNum(self.record.clone()));
        }
        self.ensure_split()?;
        Ok(self.fields.get(n - 1).map_or(Value::Uninit, |f| Value::StrNum(f.clone())))
    }

    fn set_field(&mut self, n: usize, v: Value) -> R<()> {
        let s = self.to_s(v);
        if n == 0 {
            self.set_record(s);
            return Ok(());
        }
        self.ensure_split()?;
        if n > self.fields.len() {
            self.fields.resize(n, String::new());
        }
        self.fields[n - 1] = s;
        self.rebuild();
        Ok(())
    }

    fn field_num(&mut self, e: &Expr) -> R<usize> {
        let n = self.num_of(e)?;
        if n < 0.0 {
            return Err(format!("attempt to access field {}", n).into());
        }
        Ok(n as usize)
    }

    // --- regexes ---

    fn regex_str(&mut self, s: &str) -> R<Rc<Regex>> {
        if let Some(r) = self.dyn_re.get(s) {
            return Ok(r.clone());
        }
        let re = Rc::new(Regex::new(s, true, false).map_err(|e| format!("regex /{}/: {}", s, e))?);
        if self.dyn_re.len() > 500 {
            self.dyn_re.clear();
        }
        self.dyn_re.insert(s.to_string(), re.clone());
        Ok(re)
    }

    fn regex(&mut self, e: &Expr) -> R<Rc<Regex>> {
        if let Expr::Re(i) = e {
            return Ok(self.prog.regexes[*i].clone());
        }
        let s = self.str_of(e)?;
        self.regex_str(&s)
    }

    // --- evaluation ---

    fn key(&mut self, subs: &[Expr]) -> R<String> {
        if subs.len() == 1 {
            return self.str_of(&subs[0]);
        }
        let sep = self.sv(SUBSEP);
        let mut k = String::new();
        for (i, e) in subs.iter().enumerate() {
            if i > 0 {
                k.push_str(&sep);
            }
            k.push_str(&self.str_of(e)?);
        }
        Ok(k)
    }

    fn assign(&mut self, lv: &Expr, v: Value) -> R<()> {
        match lv {
            Expr::Var(var) => self.set_var(*var, v),
            Expr::Field(i) => {
                let n = self.field_num(i)?;
                self.set_field(n, v)
            }
            Expr::Index(var, subs) => {
                let k = self.key(subs)?;
                let a = self.array(*var)?;
                a.borrow_mut().set(k, v);
                Ok(())
            }
            _ => Err("assignment to something that is not a variable".into()),
        }
    }

    fn truthy(&mut self, e: &Expr) -> R<bool> {
        Ok(self.eval(e)?.truthy())
    }

    fn compare(&self, a: Value, b: Value) -> Option<std::cmp::Ordering> {
        if a.is_num() && b.is_num() {
            a.num().partial_cmp(&b.num())
        } else {
            Some(self.to_s(a).cmp(&self.to_s(b)))
        }
    }

    fn eval(&mut self, e: &Expr) -> R<Value> {
        use std::cmp::Ordering::*;
        Ok(match e {
            Expr::Num(n) => Value::Num(*n),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Re(i) => {
                let re = self.prog.regexes[*i].clone();
                bool_val(re.is_match(&self.record))
            }
            Expr::Var(v) => self.get_var(*v)?,
            Expr::Field(i) => {
                let n = self.field_num(i)?;
                self.get_field(n)?
            }
            Expr::Index(v, subs) => {
                let k = self.key(subs)?;
                let a = self.array(*v)?;
                let x = a.borrow_mut().get(&k);
                x
            }
            Expr::In(subs, v) => {
                let k = self.key(subs)?;
                let a = self.array(*v)?;
                let has = a.borrow().map.contains_key(&k);
                bool_val(has)
            }
            Expr::Assign(op, lv, rhs) => {
                let r = self.eval(rhs)?;
                let val = match op {
                    Some(op) => {
                        let l = self.eval(lv)?.num();
                        Value::Num(arith(*op, l, r.num())?)
                    }
                    None => r,
                };
                self.assign(lv, val.clone())?;
                val
            }
            Expr::Cond(c, a, b) => {
                if self.truthy(c)? {
                    self.eval(a)?
                } else {
                    self.eval(b)?
                }
            }
            Expr::And(a, b) => bool_val(self.truthy(a)? && self.truthy(b)?),
            Expr::Or(a, b) => bool_val(self.truthy(a)? || self.truthy(b)?),
            Expr::Not(a) => bool_val(!self.truthy(a)?),
            Expr::Arith(op, a, b) => {
                let x = self.num_of(a)?;
                let y = self.num_of(b)?;
                Value::Num(arith(*op, x, y)?)
            }
            Expr::Neg(a) => Value::Num(-self.num_of(a)?),
            Expr::Plus(a) => Value::Num(self.num_of(a)?),
            Expr::Cmp(op, a, b) => {
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                let o = self.compare(x, y);
                bool_val(match op {
                    CmpOp::Lt => o == Some(Less),
                    CmpOp::Le => matches!(o, Some(Less | Equal)),
                    CmpOp::Eq => o == Some(Equal),
                    CmpOp::Ne => o != Some(Equal),
                    CmpOp::Gt => o == Some(Greater),
                    CmpOp::Ge => matches!(o, Some(Greater | Equal)),
                })
            }
            Expr::Match(neg, a, re) => {
                let s = self.str_of(a)?;
                let r = self.regex(re)?;
                bool_val(r.is_match(&s) != *neg)
            }
            Expr::Concat(a, b) => {
                let mut s = self.str_of(a)?;
                s.push_str(&self.str_of(b)?);
                Value::Str(s)
            }
            Expr::IncDec(pre, d, lv) => {
                let old = self.num_of(lv)?;
                self.assign(lv, Value::Num(old + d))?;
                Value::Num(if *pre { old + d } else { old })
            }
            Expr::Call(f, args) => self.call(*f, args)?,
            Expr::Builtin(b, args) => self.builtin(*b, args)?,
            Expr::Getline(src, var) => self.getline(src, var.as_deref())?,
        })
    }

    fn call(&mut self, fi: usize, args: &[Expr]) -> R<Value> {
        let prog = self.prog;
        let f = &prog.funcs[fi];
        let mut frame = Vec::with_capacity(f.nparams);
        let mut pending = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let cell = match a {
                Expr::Var(v) if *v != Var::G(NF) => match self.cell(*v) {
                    Cell::Arr(rc) => Cell::Arr(rc.clone()),
                    Cell::Pending(rc) => {
                        pending.push((i, *v, rc.clone()));
                        Cell::Pending(rc.clone())
                    }
                    Cell::Val(Value::Uninit) => {
                        let rc: ArrRef = Rc::default();
                        pending.push((i, *v, rc.clone()));
                        Cell::Pending(rc)
                    }
                    Cell::Val(x) => Cell::Val(x.clone()),
                },
                _ => Cell::Val(self.eval(a)?),
            };
            frame.push(cell);
        }
        while frame.len() < f.nparams {
            frame.push(Cell::Val(Value::Uninit));
        }
        if self.frames.len() >= 3000 {
            return Err(format!("function '{}' nested too deeply", f.name).into());
        }
        self.frames.push(frame);
        let res = self.exec_block(&f.body);
        let frame = self.frames.pop().unwrap_or_default();
        // An untyped argument that the callee turned into an array becomes that array.
        for (i, v, rc) in pending {
            if let Some(Cell::Arr(got)) = frame.get(i) {
                if Rc::ptr_eq(got, &rc) {
                    let c = self.cell(v);
                    if matches!(c, Cell::Val(Value::Uninit) | Cell::Pending(_)) {
                        *c = Cell::Arr(rc);
                    }
                }
            }
        }
        match res? {
            Flow::Return(v) => Ok(v),
            _ => Ok(Value::Uninit),
        }
    }

    fn set_num(&mut self, i: usize, n: f64) {
        self.globals[i] = Cell::Val(Value::Num(n));
    }

    fn builtin(&mut self, b: Bi, a: &[Expr]) -> R<Value> {
        let num = |s: &mut Self, i: usize| -> R<f64> { s.num_of(&a[i]) };
        Ok(match b {
            Bi::Length => match a.first() {
                None => Value::Num(self.record.chars().count() as f64),
                Some(Expr::Var(v)) if matches!(self.cell(*v), Cell::Arr(_)) => {
                    let arr = self.array(*v)?;
                    let n = arr.borrow().map.len();
                    Value::Num(n as f64)
                }
                Some(e) => Value::Num(self.str_of(e)?.chars().count() as f64),
            },
            Bi::Substr => {
                let s = self.str_of(&a[0])?;
                let m = num(self, 1)?;
                let n = if a.len() > 2 { Some(num(self, 2)?) } else { None };
                Value::Str(substr(&s, m, n))
            }
            Bi::Index => {
                let s = self.str_of(&a[0])?;
                let t = self.str_of(&a[1])?;
                Value::Num(s.find(&t).map_or(0, |i| s[..i].chars().count() + 1) as f64)
            }
            Bi::Split => {
                let s = self.str_of(&a[0])?;
                let Expr::Var(v) = a[1] else {
                    return Err("split: second argument must be an array".into());
                };
                let parts = match a.get(2) {
                    None => {
                        let fs = self.sv(FS);
                        self.split_str(&s, &fs)?
                    }
                    Some(Expr::Re(i)) if s.is_empty() => {
                        let _ = i;
                        Vec::new()
                    }
                    Some(Expr::Re(i)) => split_re(&self.prog.regexes[*i].clone(), &s),
                    Some(e) => {
                        let fs = self.str_of(e)?;
                        self.split_str(&s, &fs)?
                    }
                };
                let arr = self.array(v)?;
                let mut arr = arr.borrow_mut();
                arr.clear();
                for (i, p) in parts.iter().enumerate() {
                    arr.set((i + 1).to_string(), Value::StrNum(p.clone()));
                }
                Value::Num(parts.len() as f64)
            }
            Bi::Sub | Bi::Gsub => {
                let re = self.regex(&a[0])?;
                let repl = self.str_of(&a[1])?;
                let target = match a.get(2) {
                    Some(t) => self.str_of(t)?,
                    None => self.record.clone(),
                };
                let (res, n) = substitute(&re, &target, &repl, b == Bi::Gsub, 1, false);
                if n > 0 {
                    match a.get(2) {
                        Some(t) if is_lvalue(t) => self.assign(t, Value::Str(res))?,
                        Some(_) => {}
                        None => self.set_record(res),
                    }
                }
                Value::Num(n as f64)
            }
            Bi::Gensub => {
                let re = self.regex(&a[0])?;
                let repl = self.str_of(&a[1])?;
                let how = self.eval(&a[2])?;
                let target = match a.get(3) {
                    Some(t) => self.str_of(t)?,
                    None => self.record.clone(),
                };
                let hs = self.to_s(how.clone());
                let global = hs.starts_with(['g', 'G']);
                let nth = if global { 1 } else { (how.num() as usize).max(1) };
                Value::Str(substitute(&re, &target, &repl, global, nth, true).0)
            }
            Bi::Match => {
                let s = self.str_of(&a[0])?;
                let re = self.regex(&a[1])?;
                let t: Vec<char> = s.chars().collect();
                let caps = re.find_at(&t, 0);
                let (start, len) = match caps.as_ref().and_then(|c| c[0]) {
                    Some((x, y)) => (x as f64 + 1.0, (y - x) as f64),
                    None => (0.0, -1.0),
                };
                self.set_num(RSTART, start);
                self.set_num(RLENGTH, len);
                if let Some(Expr::Var(v)) = a.get(2) {
                    let arr = self.array(*v)?;
                    let mut arr = arr.borrow_mut();
                    arr.clear();
                    for (i, c) in caps.iter().flatten().enumerate() {
                        if let Some((x, y)) = c {
                            arr.set(i.to_string(), Value::StrNum(t[*x..*y].iter().collect()));
                        }
                    }
                }
                Value::Num(start)
            }
            Bi::Sprintf => {
                let fmt = self.str_of(&a[0])?;
                let mut vals = Vec::with_capacity(a.len());
                for e in &a[1..] {
                    vals.push(self.eval(e)?);
                }
                Value::Str(sprintf(&fmt, &vals, &self.conv()))
            }
            Bi::Tolower => Value::Str(self.str_of(&a[0])?.to_lowercase()),
            Bi::Toupper => Value::Str(self.str_of(&a[0])?.to_uppercase()),
            Bi::Int => Value::Num(num(self, 0)?.trunc()),
            Bi::Sqrt => Value::Num(num(self, 0)?.sqrt()),
            Bi::Exp => Value::Num(num(self, 0)?.exp()),
            Bi::Log => Value::Num(num(self, 0)?.ln()),
            Bi::Sin => Value::Num(num(self, 0)?.sin()),
            Bi::Cos => Value::Num(num(self, 0)?.cos()),
            Bi::Atan2 => {
                let y = num(self, 0)?;
                Value::Num(y.atan2(num(self, 1)?))
            }
            Bi::Rand => {
                // xorshift64*: small, fast and good enough for scripts.
                let mut x = self.rng;
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                self.rng = x;
                Value::Num((x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64)
            }
            Bi::Srand => {
                let prev = self.seed;
                self.seed = match a.first() {
                    Some(e) => self.num_of(e)?,
                    None => now() as f64,
                };
                self.rng = (self.seed.to_bits() ^ 0x9E37_79B9_7F4A_7C15).max(1);
                Value::Num(prev)
            }
            Bi::System => {
                let cmd = self.str_of(&a[0])?;
                self.flush_all();
                Value::Num(exit_code(sh(&cmd).status()))
            }
            Bi::Close => {
                let name = self.str_of(&a[0])?;
                Value::Num(self.close(&name))
            }
            Bi::Fflush => {
                match a.first() {
                    Some(e) => {
                        let name = self.str_of(e)?;
                        match self.outputs.get_mut(&name) {
                            Some(Output::File(w)) => w.flush()?,
                            Some(Output::Pipe(w, _)) => w.flush()?,
                            None => self.out.flush()?,
                        }
                    }
                    None => self.flush_all(),
                }
                Value::Num(0.0)
            }
            Bi::Systime => Value::Num(now() as f64),
            Bi::Strftime => {
                let fmt = match a.first() {
                    Some(e) => self.str_of(e)?,
                    None => "%a %b %e %H:%M:%S %Z %Y".into(),
                };
                let t = match a.get(1) {
                    Some(e) => self.num_of(e)? as i64,
                    None => now(),
                };
                Value::Str(super::fmt_time(t, &fmt))
            }
        })
    }

    // --- input ---

    fn stdin_reader(&mut self) -> Reader {
        match self.test_input.take() {
            Some(v) => Reader::Mem(Cursor::new(v)),
            None => Reader::Stdin,
        }
    }

    /// Advance to the next input file named in ARGV, running `var=value` operands on the way.
    fn open_next(&mut self) -> R<bool> {
        loop {
            let argc = match &self.globals[ARGC] {
                Cell::Val(v) => v.num() as usize,
                _ => 0,
            };
            if self.argi >= argc {
                if !self.used_file {
                    self.used_file = true;
                    self.main_in = Some(self.stdin_reader());
                    self.set_num(FNR, 0.0);
                    return Ok(true);
                }
                return Ok(false);
            }
            let argv = self.array(Var::G(ARGV))?;
            let arg = argv.borrow().map.get(&self.argi.to_string()).cloned();
            self.argi += 1;
            let arg = match arg {
                Some(v) => self.to_s(v),
                None => continue,
            };
            if arg.is_empty() {
                continue;
            }
            if let Some((name, val)) = is_assignment(&arg) {
                if let Some(&g) = self.prog.globals.get(name) {
                    self.set_var(Var::G(g), Value::StrNum(unescape(val)))?;
                }
                continue;
            }
            self.used_file = true;
            self.globals[FILENAME] = Cell::Val(Value::Str(arg.clone()));
            self.set_num(FNR, 0.0);
            self.main_in = Some(if arg == "-" || arg == "/dev/stdin" {
                self.stdin_reader()
            } else {
                match File::open(&arg) {
                    Ok(f) => Reader::File(BufReader::new(f)),
                    Err(e) => {
                        eprintln!("awk: cannot open {} ({})", arg, errmsg(&e));
                        self.exit_code = 2;
                        continue;
                    }
                }
            });
            return Ok(true);
        }
    }

    fn next_main(&mut self) -> R<Option<String>> {
        loop {
            if self.main_in.is_none() && !self.open_next()? {
                return Ok(None);
            }
            let rs = self.sv(RS);
            let Some(r) = self.main_in.as_mut() else { continue };
            match read_from(r, &rs) {
                Ok(Some(rec)) => {
                    self.bump(NR);
                    self.bump(FNR);
                    return Ok(Some(rec));
                }
                Ok(None) => self.main_in = None,
                Err(e) => {
                    self.main_in = None;
                    return Err(format!("read error: {}", e).into());
                }
            }
        }
    }

    fn getline(&mut self, src: &Src, var: Option<&Expr>) -> R<Value> {
        let rs = self.sv(RS);
        let (rec, counts) = match src {
            Src::Main => match self.next_main()? {
                Some(r) => (r, false),
                None => return Ok(Value::Num(0.0)),
            },
            Src::File(f) | Src::Cmd(f) => {
                let name = self.str_of(f)?;
                let is_cmd = matches!(src, Src::Cmd(_));
                if !self.inputs.contains_key(&name) {
                    let r = if is_cmd {
                        self.flush_all();
                        match sh(&name).stdout(Stdio::piped()).spawn() {
                            Ok(mut c) => match c.stdout.take() {
                                Some(o) => Reader::Cmd(BufReader::new(o), c),
                                None => return Ok(Value::Num(-1.0)),
                            },
                            Err(_) => return Ok(Value::Num(-1.0)),
                        }
                    } else if name == "-" || name == "/dev/stdin" {
                        self.stdin_reader()
                    } else {
                        match File::open(&name) {
                            Ok(f) => Reader::File(BufReader::new(f)),
                            Err(_) => return Ok(Value::Num(-1.0)),
                        }
                    };
                    self.inputs.insert(name.clone(), r);
                }
                let r = self.inputs.get_mut(&name).expect("just inserted");
                match read_from(r, &rs) {
                    Ok(Some(rec)) => (rec, is_cmd),
                    Ok(None) => return Ok(Value::Num(0.0)),
                    Err(_) => return Ok(Value::Num(-1.0)),
                }
            }
        };
        // Plain getline already counted NR/FNR; `cmd | getline` counts NR only.
        if counts {
            self.bump(NR);
        }
        match var {
            Some(v) => self.assign(v, Value::StrNum(rec))?,
            None => self.set_record(rec),
        }
        Ok(Value::Num(1.0))
    }

    // --- output ---

    fn write_out(&mut self, redir: &Option<(Redir, Expr)>, text: &str) -> R<()> {
        let Some((kind, target)) = redir else {
            self.out.write_all(text.as_bytes())?;
            return Ok(());
        };
        let name = self.str_of(target)?;
        match name.as_str() {
            "/dev/stdout" | "-" => {
                self.out.write_all(text.as_bytes())?;
                return Ok(());
            }
            "/dev/stderr" => {
                self.out.flush()?;
                io::stderr().write_all(text.as_bytes())?;
                return Ok(());
            }
            _ => {}
        }
        if !self.outputs.contains_key(&name) {
            let o = match kind {
                Redir::Pipe => {
                    self.flush_all();
                    let mut c = sh(&name)
                        .stdin(Stdio::piped())
                        .spawn()
                        .map_err(|e| format!("can't run '{}': {}", name, e))?;
                    let w = c.stdin.take().ok_or("pipe")?;
                    Output::Pipe(BufWriter::new(w), c)
                }
                _ => {
                    let f = OpenOptions::new()
                        .write(true)
                        .create(true)
                        .append(matches!(kind, Redir::Append))
                        .truncate(matches!(kind, Redir::File))
                        .open(&name)
                        .map_err(|e| format!("can't redirect to '{}': {}", name, errmsg(&e)))?;
                    Output::File(BufWriter::new(f))
                }
            };
            self.outputs.insert(name.clone(), o);
        }
        match self.outputs.get_mut(&name) {
            Some(Output::File(w)) => w.write_all(text.as_bytes())?,
            Some(Output::Pipe(w, _)) => w.write_all(text.as_bytes())?,
            None => {}
        }
        Ok(())
    }

    fn flush_all(&mut self) {
        let _ = self.out.flush();
        for o in self.outputs.values_mut() {
            let _ = match o {
                Output::File(w) => w.flush(),
                Output::Pipe(w, _) => w.flush(),
            };
        }
    }

    fn close(&mut self, name: &str) -> f64 {
        if let Some(o) = self.outputs.remove(name) {
            return match o {
                Output::File(mut w) => {
                    if w.flush().is_ok() {
                        0.0
                    } else {
                        -1.0
                    }
                }
                Output::Pipe(w, mut c) => {
                    drop(w.into_inner());
                    exit_code(c.wait())
                }
            };
        }
        if let Some(r) = self.inputs.remove(name) {
            return match r {
                Reader::Cmd(b, mut c) => {
                    drop(b);
                    exit_code(c.wait())
                }
                _ => 0.0,
            };
        }
        -1.0
    }

    fn close_all(&mut self) {
        let _ = self.out.flush();
        let names: Vec<String> = self.outputs.keys().chain(self.inputs.keys()).cloned().collect();
        for n in names {
            self.close(&n);
        }
    }

    // --- statements ---

    fn exec_block(&mut self, b: &[Stmt]) -> R<Flow> {
        for s in b {
            match self.exec(s)? {
                Flow::Normal => {}
                f => return Ok(f),
            }
        }
        Ok(Flow::Normal)
    }

    /// Run a loop body; `Some` means the loop must stop and hand this flow upwards.
    fn body(&mut self, s: &Stmt) -> R<Option<Flow>> {
        Ok(match self.exec(s)? {
            Flow::Break => Some(Flow::Normal),
            Flow::Return(v) => Some(Flow::Return(v)),
            Flow::Normal | Flow::Continue => None,
        })
    }

    fn print_text(&mut self, args: &[Expr]) -> R<String> {
        if args.is_empty() {
            let mut s = self.record.clone();
            s.push_str(&self.sv(ORS));
            return Ok(s);
        }
        let ofs = self.sv(OFS);
        let mut s = String::new();
        for (i, e) in args.iter().enumerate() {
            if i > 0 {
                s.push_str(&ofs);
            }
            let v = self.eval(e)?;
            s.push_str(&self.out_s(v));
        }
        s.push_str(&self.sv(ORS));
        Ok(s)
    }

    fn exec(&mut self, s: &Stmt) -> R<Flow> {
        match s {
            Stmt::Expr(e) => {
                self.eval(e)?;
            }
            Stmt::Print(args, redir) => {
                let text = self.print_text(args)?;
                self.write_out(redir, &text)?;
            }
            Stmt::Printf(args, redir) => {
                let fmt = self.str_of(&args[0])?;
                let mut vals = Vec::with_capacity(args.len());
                for e in &args[1..] {
                    vals.push(self.eval(e)?);
                }
                let text = sprintf(&fmt, &vals, &self.conv());
                self.write_out(redir, &text)?;
            }
            Stmt::If(c, t, e) => {
                if self.truthy(c)? {
                    return self.exec(t);
                } else if let Some(e) = e {
                    return self.exec(e);
                }
            }
            Stmt::While(c, b) => {
                while self.truthy(c)? {
                    if let Some(f) = self.body(b)? {
                        return Ok(f);
                    }
                }
            }
            Stmt::Do(b, c) => loop {
                if let Some(f) = self.body(b)? {
                    return Ok(f);
                }
                if !self.truthy(c)? {
                    break;
                }
            },
            Stmt::For(init, c, step, b) => {
                if let Some(i) = init {
                    self.exec(i)?;
                }
                loop {
                    if let Some(c) = c {
                        if !self.truthy(c)? {
                            break;
                        }
                    }
                    if let Some(f) = self.body(b)? {
                        return Ok(f);
                    }
                    if let Some(st) = step {
                        self.exec(st)?;
                    }
                }
            }
            Stmt::ForIn(k, arr, b) => {
                let a = self.array(*arr)?;
                let keys = a.borrow().keys();
                for key in keys {
                    // Elements deleted by the body are skipped.
                    if !a.borrow().map.contains_key(&key) {
                        continue;
                    }
                    self.set_var(*k, Value::StrNum(key))?;
                    if let Some(f) = self.body(b)? {
                        return Ok(f);
                    }
                }
            }
            Stmt::Block(b) => return self.exec_block(b),
            Stmt::Next => return Err(Stop::Next),
            Stmt::NextFile => return Err(Stop::NextFile),
            Stmt::Exit(e) => {
                if let Some(e) = e {
                    self.exit_code = self.num_of(e)? as i32;
                }
                return Err(Stop::Exit);
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Value::Uninit,
                };
                return Ok(Flow::Return(v));
            }
            Stmt::Break => return Ok(Flow::Break),
            Stmt::Continue => return Ok(Flow::Continue),
            Stmt::Delete(v, subs) => {
                let a = self.array(*v)?;
                match subs {
                    None => a.borrow_mut().clear(),
                    Some(subs) => {
                        let k = self.key(subs)?;
                        a.borrow_mut().remove(&k);
                    }
                }
            }
        }
        Ok(Flow::Normal)
    }

    fn rule_matches(&mut self, ri: usize, rule: &Rule) -> R<bool> {
        Ok(match &rule.pattern {
            Pattern::All => true,
            Pattern::Expr(e) => self.truthy(e)?,
            Pattern::Range(a, b, idx) => {
                let _ = ri;
                if !self.ranges[*idx] {
                    if !self.truthy(a)? {
                        return Ok(false);
                    }
                    self.ranges[*idx] = true;
                }
                if self.truthy(b)? {
                    self.ranges[*idx] = false;
                }
                true
            }
        })
    }

    fn run_rules(&mut self) -> R<()> {
        let prog = self.prog;
        'records: while let Some(rec) = self.next_main()? {
            self.set_record(rec);
            for (ri, rule) in prog.rules.iter().enumerate() {
                let r = (|| -> R<()> {
                    if !self.rule_matches(ri, rule)? {
                        return Ok(());
                    }
                    match &rule.action {
                        None => {
                            let text = self.print_text(&[])?;
                            self.out.write_all(text.as_bytes())?;
                        }
                        Some(b) => {
                            self.exec_block(b)?;
                        }
                    }
                    Ok(())
                })();
                match r {
                    Ok(()) => {}
                    Err(Stop::Next) => continue 'records,
                    Err(Stop::NextFile) => {
                        self.main_in = None;
                        continue 'records;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    fn run(&mut self) -> i32 {
        let prog = self.prog;
        let report = |e: Stop| match e {
            Stop::Err(m) => {
                eprintln!("awk: {}", m);
                Some(2)
            }
            _ => None,
        };
        let mut exiting = false;
        for b in &prog.begin {
            match self.exec_block(b) {
                Ok(_) | Err(Stop::Next | Stop::NextFile) => {}
                Err(Stop::Exit) => {
                    exiting = true;
                    break;
                }
                Err(e) => {
                    self.close_all();
                    return report(e).unwrap_or(2);
                }
            }
        }
        if !exiting && (!prog.rules.is_empty() || !prog.end.is_empty()) {
            match self.run_rules() {
                Ok(()) | Err(Stop::Exit) => {}
                Err(e) => {
                    self.close_all();
                    return report(e).unwrap_or(2);
                }
            }
        }
        for b in &prog.end {
            match self.exec_block(b) {
                Ok(_) | Err(Stop::Next | Stop::NextFile) => {}
                Err(Stop::Exit) => break,
                Err(e) => {
                    self.close_all();
                    return report(e).unwrap_or(2);
                }
            }
        }
        self.close_all();
        self.exit_code
    }
}

fn arith(op: Op, a: f64, b: f64) -> Result<f64, String> {
    Ok(match op {
        Op::Add => a + b,
        Op::Sub => a - b,
        Op::Mul => a * b,
        Op::Div if b == 0.0 => return Err("division by zero".into()),
        Op::Div => a / b,
        Op::Mod if b == 0.0 => return Err("division by zero in %".into()),
        Op::Mod => a % b,
        Op::Pow => a.powf(b),
    })
}

/// An I/O error without Rust's " (os error N)" suffix, as the C tools print it.
pub(super) fn errmsg(e: &io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error") {
        Some(p) => s[..p].to_string(),
        None => s,
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

const USAGE: &str = "usage: awk [-F fs] [-v var=value] [-f progfile | 'program'] [file ...]";

/// Parse the command line and run. `input` and `out` replace stdin/stdout in tests.
fn awk_main(args: &[String], input: Option<Vec<u8>>, out: Option<Box<dyn Write>>) -> i32 {
    let mut fs: Option<String> = None;
    let mut assigns = Vec::new();
    let mut progfiles = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-" || !a.starts_with('-') {
            break;
        }
        let mut value = |flag: &str| -> Option<String> {
            if a.len() > flag.len() {
                Some(a[flag.len()..].to_string())
            } else {
                i += 1;
                args.get(i).cloned()
            }
        };
        if a.starts_with("-F") {
            match value("-F") {
                Some(v) => fs = Some(if v == "t" { "\t".into() } else { unescape(&v) }),
                None => {
                    eprintln!("{}", USAGE);
                    return 2;
                }
            }
        } else if a.starts_with("-v") {
            match value("-v").as_deref().and_then(is_assignment) {
                Some((n, v)) => assigns.push((n.to_string(), unescape(v))),
                None => {
                    eprintln!("awk: -v needs var=value");
                    return 2;
                }
            }
        } else if a.starts_with("-f") {
            match value("-f") {
                Some(f) => progfiles.push(f),
                None => {
                    eprintln!("{}", USAGE);
                    return 2;
                }
            }
        } else if a == "--version" || a == "-V" {
            println!("awk (MooRust) {}", env!("CARGO_PKG_VERSION"));
            return 0;
        } else {
            eprintln!("awk: unknown option {}\n{}", a, USAGE);
            return 2;
        }
        i += 1;
    }
    let src = if progfiles.is_empty() {
        let Some(p) = args.get(i) else {
            eprintln!("{}", USAGE);
            return 2;
        };
        i += 1;
        p.clone()
    } else {
        let mut s = String::new();
        for f in &progfiles {
            let text = if f == "-" {
                let mut t = String::new();
                let _ = io::Read::read_to_string(&mut io::stdin(), &mut t);
                Ok(t)
            } else {
                std::fs::read_to_string(f)
            };
            match text {
                Ok(t) => {
                    s.push_str(&t);
                    s.push('\n');
                }
                Err(e) => {
                    eprintln!("awk: can't open {}: {}", f, errmsg(&e));
                    return 2;
                }
            }
        }
        s
    };
    let prog = match Parser::new(&src).and_then(Parser::program) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("awk: {}", e);
            return 2;
        }
    };
    let out: Box<dyn Write> = match out {
        Some(o) => o,
        // A terminal sees each line at once; a pipe gets big efficient writes.
        None if io::stdout().is_terminal() => Box::new(io::stdout()),
        None => Box::new(BufWriter::with_capacity(64 * 1024, io::stdout())),
    };
    let mut it = Interp::new(&prog, &args[i..], out, input);
    if let Some(fs) = fs {
        it.globals[FS] = Cell::Val(Value::Str(fs));
    }
    for (n, v) in assigns {
        if let Some(&g) = prog.globals.get(&n) {
            if let Err(Stop::Err(e)) = it.set_var(Var::G(g), Value::StrNum(v)) {
                eprintln!("awk: {}", e);
                return 2;
            }
        }
    }
    it.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Shared(Rc<RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn awk_rc(args: &[&str], input: &str) -> (String, i32) {
        let buf = Rc::new(RefCell::new(Vec::new()));
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let rc = awk_main(&args, Some(input.as_bytes().to_vec()), Some(Box::new(Shared(buf.clone()))));
        let s = String::from_utf8(buf.borrow().clone()).unwrap();
        (s, rc)
    }

    fn awk(args: &[&str], input: &str) -> String {
        awk_rc(args, input).0
    }

    #[test]
    fn sums_and_fields() {
        assert_eq!(awk(&["{s+=$2} END{print s}"], "a 1\nb 2\n"), "3\n");
        assert_eq!(awk(&["-F:", "$3>=1000{print $1}"], "root:x:0\nbob:x:1000\neve:x:1001\n"), "bob\neve\n");
        assert_eq!(awk(&["{print $NF, NF}"], "a b c\n\nx\n"), "c 3\n 0\nx 1\n");
        assert_eq!(awk(&["{print $(NF-1)}"], "a b c\n"), "b\n");
        assert_eq!(awk(&["END{print NR}"], "1\n2\n3"), "3\n");
        assert_eq!(awk(&["NR==2"], "a\nb\nc\n"), "b\n");
        assert_eq!(awk(&["-F", ",", "-v", "OFS=-", "{$1=$1; print}"], "a,b,c\n"), "a-b-c\n");
        assert_eq!(awk(&["{$3=\"X\"; print; print NF}"], "a\n"), "a  X\n3\n");
        assert_eq!(awk(&["{NF=2; print}"], "a b c d\n"), "a b\n");
        assert_eq!(awk(&["-F\\t", "{print $2}"], "a b\tc d\n"), "c d\n");
        assert_eq!(awk(&["BEGIN{FS=\",\"} {print $2}"], "1,2\n"), "2\n");
        assert_eq!(awk(&["-F", "[:,]+", "{print $3}"], "a:b,,c\n"), "c\n");
    }

    #[test]
    fn patterns() {
        assert_eq!(awk(&["/b/"], "abc\nxyz\nbb\n"), "abc\nbb\n");
        assert_eq!(awk(&["!/b/"], "abc\nxyz\n"), "xyz\n");
        assert_eq!(awk(&["/2/,/4/"], "1\n2\n3\n4\n5\n"), "2\n3\n4\n");
        assert_eq!(awk(&["$1 ~ /^[0-9]+$/ {print \"n\"} $1 !~ \"^[0-9]+$\" {print \"s\"}"], "12\nab\n"), "n\ns\n");
        assert_eq!(awk(&["!seen[$0]++"], "a\nb\na\nc\nb\n"), "a\nb\nc\n");
        assert_eq!(awk(&["length > 2"], "ab\nabc\n"), "abc\n");
        assert_eq!(awk(&["NF"], "a\n\nb\n"), "a\nb\n");
        assert_eq!(awk(&["$2 == \"x\" && $1 > 1 {print}"], "1 x\n2 x\n3 y\n"), "2 x\n");
    }

    #[test]
    fn arrays_and_loops() {
        assert_eq!(awk(&["{c[$1]++} END{for (k in c) print k, c[k]}"], "a\nb\na\n"), "a 2\nb 1\n");
        assert_eq!(awk(&["BEGIN{a[1,2]=3; for (k in a) {split(k, p, SUBSEP); print p[1], p[2]}; if ((1,2) in a) print \"yes\"}"], ""), "1 2\nyes\n");
        assert_eq!(awk(&["BEGIN{a[\"x\"]; delete a[\"x\"]; print length(a); a[1]; a[2]; delete a; print length(a)}"], ""), "0\n0\n");
        assert_eq!(awk(&["BEGIN{n=split(\"a:b:c\", p, \":\"); for (i=n; i>0; i--) printf \"%s \", p[i]; print \"\"}"], ""), "c b a \n");
        assert_eq!(awk(&["BEGIN{i=0; while (i<3) {i++; if (i==2) continue; print i}}"], ""), "1\n3\n");
        assert_eq!(awk(&["BEGIN{do {print \"once\"} while (0)}"], ""), "once\n");
        assert_eq!(awk(&["BEGIN{for (;;) {if (++n > 3) break}; print n}"], ""), "4\n");
        assert_eq!(awk(&["BEGIN{print (\"x\" in a); a[\"x\"]; print (\"x\" in a)}"], ""), "0\n1\n");
        assert_eq!(awk(&["BEGIN{split(\"\", e); print length(e); print split(\"a b  c\", w), w[3]}"], ""), "0\n3 c\n");
    }

    #[test]
    fn strings_and_builtins() {
        assert_eq!(awk(&["{gsub(/o/, \"0\"); print}"], "foo boo\n"), "f00 b00\n");
        assert_eq!(awk(&["{n = sub(/o+/, \"[&]\"); print n, $0}"], "foo boo\n"), "1 f[oo] boo\n");
        assert_eq!(awk(&["{gsub(/x*/, \"-\"); print}"], "abc\n"), "-a-b-c-\n");
        assert_eq!(awk(&["{gsub(/a/, \"\\\\&\"); print}"], "banana\n"), "b&n&n&\n");
        assert_eq!(awk(&["{sub(/b/, \"X\", $2); print}"], "abc abc\n"), "abc aXc\n");
        assert_eq!(awk(&["BEGIN{print substr(\"hello\", 2, 3), substr(\"hello\", 0), substr(\"hello\", 4)}"], ""), "ell hello lo\n");
        assert_eq!(awk(&["BEGIN{print index(\"hello\", \"ll\"), length(\"héllo\"), toupper(\"ab\") tolower(\"CD\")}"], ""), "3 5 ABcd\n");
        assert_eq!(awk(&["{if (match($0, /[0-9]+/)) print RSTART, RLENGTH, substr($0, RSTART, RLENGTH)}"], "ab123cd\n"), "3 3 123\n");
        assert_eq!(awk(&["BEGIN{print int(3.9), int(-3.9), sqrt(16), 2^10, 2**3, 7%3, -2^2}"], ""), "3 -3 4 1024 8 1 -4\n");
        assert_eq!(awk(&["BEGIN{print 1/3, 0.1+0.2, 1e6, 1e20, 100000 * 100000}"], ""), "0.333333 0.3 1000000 1e+20 10000000000\n");
        assert_eq!(awk(&["BEGIN{x = \"3x\"; print x+0, \"a\" 1 2, 1 \" \" 2}"], ""), "3 a12 1 2\n");
        assert_eq!(awk(&["BEGIN{print gensub(/(a)(b)/, \"\\\\2\\\\1\", \"g\", \"abab\")}"], ""), "baba\n");
        assert_eq!(awk(&["BEGIN{print length()}"], ""), "0\n");
        assert_eq!(awk(&["BEGIN{srand(1); a=rand(); srand(1); b=rand(); print (a==b), (a>=0 && a<1)}"], ""), "1 1\n");
        assert_eq!(awk(&["BEGIN{s = sprintf(\"%s=%d\", \"x\", 42); print s}"], ""), "x=42\n");
    }

    #[test]
    fn printf_formats() {
        let p = |f: &str| awk(&[&format!("BEGIN{{printf {}}}", f)], "");
        assert_eq!(p("\"%5.2f|%-5d|%05d|%x|%X|%o|%c|%c\\n\", 3.14159, 42, 42, 255, 255, 8, 65, \"hi\""), " 3.14|42   |00042|ff|FF|10|A|h\n");
        assert_eq!(p("\"%s|%10s|%-10s|%.2s\\n\", \"abc\", \"abc\", \"abc\", \"abc\""), "abc|       abc|abc       |ab\n");
        assert_eq!(p("\"%e|%E|%g|%g|%g|%G\\n\", 1234.5, 0.00012, 100000, 1000000, 0.0001, 1e-10"), "1.234500e+03|1.200000E-04|100000|1e+06|0.0001|1E-10\n");
        assert_eq!(p("\"%+d|% d|%+.1f|%.3d|%i\\n\", 5, 5, -2.55, 7, \"12abc\""), "+5| 5|-2.5|007|12\n");
        assert_eq!(p("\"%*d|%-*d|%.*f\\n\", 4, 1, 3, 2, 2, 3.14159"), "   1|2  |3.14\n");
        assert_eq!(p("\"%d%%\\n\", 50"), "50%\n");
        assert_eq!(p("\"%#x|%#o|%08.3f\\n\", 255, 8, -3.5"), "0xff|010|-003.500\n");
    }

    #[test]
    fn functions() {
        assert_eq!(awk(&["function f(n) { return n <= 1 ? 1 : n * f(n-1) } BEGIN{print f(10)}"], ""), "3628800\n");
        assert_eq!(awk(&["function fill(a) { a[\"k\"] = 1 } BEGIN{fill(x); print length(x), x[\"k\"]}"], ""), "1 1\n");
        assert_eq!(awk(&["function g(s,   t) { t = s s; return t } BEGIN{t = \"keep\"; print g(\"ab\"), t}"], ""), "abab keep\n");
        assert_eq!(awk(&["function max(a, b) { return a > b ? a : b }\n{ m = max(m, $1) } END { print m }"], "3\n10\n7\n"), "10\n");
    }

    #[test]
    fn control_and_io() {
        assert_eq!(awk_rc(&["{print; exit 3} END{print \"end\"}"], "a\nb\n"), ("a\nend\n".into(), 3));
        assert_eq!(awk(&["NR==1{next} {print}"], "a\nb\n"), "b\n");
        assert_eq!(awk(&["NR==1{getline; print \"got\", $0}"], "a\nb\nc\n"), "got b\n");
        assert_eq!(awk(&["NR==1{getline x; print x, $0, NR}"], "a\nb\n"), "b a 2\n");
        assert_eq!(awk(&["BEGIN{while ((\"echo x; echo y\" | getline l) > 0) n = n l; print n}"], ""), "xy\n");
        assert_eq!(awk(&["BEGIN { RS = \"\" } { print NR \": \" $1 \"/\" NF }"], "a b\nc\n\n\nd\n"), "1: a/3\n2: d/1\n");
        assert_eq!(awk(&["BEGIN{RS=\";\"} {print}"], "a;b;c"), "a\nb\nc\n");
        assert_eq!(awk(&["{print FILENAME == \"\" ? \"stdin\" : FILENAME}", "-"], "x\n"), "-\n");
        assert_eq!(awk(&["{print v, $0}", "v=1", "-"], "x\n"), "1 x\n");
        assert_eq!(awk(&["BEGIN{printf \"%s\", \"a\" > \"/dev/stdout\"; print \"b\"}"], ""), "ab\n");
        assert_eq!(awk(&["BEGIN{print ARGC, ARGV[1]}", "foo"], ""), "2 foo\n");
        let dir = std::env::temp_dir().join(format!("awk-test-{}", std::process::id()));
        let f = dir.to_string_lossy().to_string();
        let prog = format!("BEGIN{{print \"l1\" > \"{0}\"; print \"l2\" > \"{0}\"; close(\"{0}\"); while ((getline l < \"{0}\") > 0) print \"r\", l}}", f);
        assert_eq!(awk(&[&prog], ""), "r l1\nr l2\n");
        let _ = std::fs::remove_file(&dir);
        assert_eq!(awk_rc(&["BEGIN{print 1/0}"], "").1, 2);
        assert_eq!(awk_rc(&["{print"], "").1, 2);
    }

    #[test]
    fn syntax_corners() {
        assert_eq!(awk(&["BEGIN { if (1)\n print \"a\"\n else\n print \"b\" }"], ""), "a\n");
        assert_eq!(awk(&["BEGIN { if (0) print \"a\"; else print \"b\" }"], ""), "b\n");
        assert_eq!(awk(&["BEGIN { x = 1; x += 2; x *= 3; x /= 9; x ^= 2; print x; print 10 / 4 }"], ""), "1\n2.5\n");
        assert_eq!(awk(&["BEGIN { a = \"x\"; a = a ? a \",\" \"y\" : \"y\"; print a }"], ""), "x,y\n");
        assert_eq!(awk(&["BEGIN { print (1 > 2) ? \"yes\" : \"no\" }"], ""), "no\n");
        assert_eq!(awk(&["BEGIN { print 1==1, \"10\" < \"9\", 10 < 9 }"], ""), "1 1 0\n");
        assert_eq!(awk(&["{ print ($1 < $2) }"], "10 9\n"), "0\n");
        assert_eq!(awk(&["BEGIN { print -1 \" \" -1 }"], ""), "-1-1\n");
        assert_eq!(awk(&["{ i = 1; print $i++; print i; print }"], "a b\n"), "0\n1\n1 b\n");
        assert_eq!(awk(&["BEGIN { printf(\"%d-%d\\n\", 1, 2) }"], ""), "1-2\n");
        assert_eq!(awk(&["# comment\nBEGIN { # inside\n  print \"ok\" # trailing\n}"], ""), "ok\n");
        assert_eq!(awk(&["BEGIN { s = \"a.b.c\"; gsub(\"\\\\.\", \"-\", s); print s }"], ""), "a-b-c\n");
        assert_eq!(awk(&["BEGIN { n = split(\"2024-01-15\", d, /-/); print n, d[2] + 0 }"], ""), "3 1\n");
        assert_eq!(awk(&["BEGIN { x[\"a\"] = 1; for (k in x) delete x[k]; print length(x) }"], ""), "0\n");
        assert_eq!(awk(&["BEGIN { print length(\"abc\") length(\"de\") }"], ""), "32\n");
        assert_eq!(awk(&["BEGIN { CONVFMT = \"%.2f\"; a = 3.14159; b = a \"\"; print b; OFMT=\"%.1f\"; print a }"], ""), "3.14\n3.1\n");
    }
}
