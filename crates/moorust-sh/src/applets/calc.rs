//! `expr` and `bc`: arithmetic for shell scripts. bc works on arbitrary-precision decimals
//! (a small digit-vector bignum below), so `2^200` and `scale=50` behave like GNU bc.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{self, BufRead, IsTerminal, Write};

use crate::regex::Regex;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "expr" => Ok(expr_main(args)),
        "bc" => bc_main(args),
        _ => return None,
    })
}

// =======================================================================================
// expr

#[derive(Clone, Debug, PartialEq)]
enum EVal {
    Int(i128),
    Str(String),
}

impl EVal {
    fn text(&self) -> String {
        match self {
            EVal::Int(n) => n.to_string(),
            EVal::Str(s) => s.clone(),
        }
    }

    fn int(&self) -> Option<i128> {
        match self {
            EVal::Int(n) => Some(*n),
            EVal::Str(s) => {
                let t = s.strip_prefix('+').unwrap_or(s);
                if t.is_empty() || t.starts_with('+') {
                    return None;
                }
                t.parse().ok()
            }
        }
    }

    /// Null or zero: expr's notion of false.
    fn is_null(&self) -> bool {
        match self {
            EVal::Int(n) => *n == 0,
            EVal::Str(s) => s.is_empty() || s.parse::<i128>().is_ok_and(|n| n == 0),
        }
    }
}

struct ExprParser<'a> {
    a: &'a [String],
    i: usize,
}

impl ExprParser<'_> {
    fn peek(&self) -> Option<&str> {
        self.a.get(self.i).map(String::as_str)
    }

    fn take(&mut self) -> Result<String, String> {
        let t = self.a.get(self.i).cloned().ok_or("syntax error: missing argument")?;
        self.i += 1;
        Ok(t)
    }

    fn or(&mut self) -> Result<EVal, String> {
        let mut l = self.and()?;
        while self.peek() == Some("|") {
            self.i += 1;
            let r = self.and()?;
            if l.is_null() {
                l = if r.is_null() { EVal::Int(0) } else { r };
            }
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<EVal, String> {
        let mut l = self.cmp()?;
        while self.peek() == Some("&") {
            self.i += 1;
            let r = self.cmp()?;
            if l.is_null() || r.is_null() {
                l = EVal::Int(0);
            }
        }
        Ok(l)
    }

    fn cmp(&mut self) -> Result<EVal, String> {
        let mut l = self.add()?;
        while let Some(op) = self.peek().filter(|o| ["<", "<=", "=", "==", "!=", ">=", ">"].contains(o)) {
            let op = op.to_string();
            self.i += 1;
            let r = self.add()?;
            let ord = match (l.int(), r.int()) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => l.text().cmp(&r.text()),
            };
            let b = match op.as_str() {
                "<" => ord == Ordering::Less,
                "<=" => ord != Ordering::Greater,
                "=" | "==" => ord == Ordering::Equal,
                "!=" => ord != Ordering::Equal,
                ">=" => ord != Ordering::Less,
                _ => ord == Ordering::Greater,
            };
            l = EVal::Int(b as i128);
        }
        Ok(l)
    }

    fn nums(l: &EVal, r: &EVal) -> Result<(i128, i128), String> {
        match (l.int(), r.int()) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => Err("non-integer argument".into()),
        }
    }

    fn add(&mut self) -> Result<EVal, String> {
        let mut l = self.mul()?;
        while let Some(op) = self.peek().filter(|o| *o == "+" || *o == "-") {
            let plus = op == "+";
            self.i += 1;
            let r = self.mul()?;
            let (x, y) = Self::nums(&l, &r)?;
            l = EVal::Int(if plus { x.checked_add(y) } else { x.checked_sub(y) }.ok_or("integer overflow")?);
        }
        Ok(l)
    }

    fn mul(&mut self) -> Result<EVal, String> {
        let mut l = self.colon()?;
        while let Some(op) = self.peek().filter(|o| ["*", "/", "%"].contains(o)) {
            let op = op.to_string();
            self.i += 1;
            let r = self.colon()?;
            let (x, y) = Self::nums(&l, &r)?;
            if op != "*" && y == 0 {
                return Err("division by zero".into());
            }
            l = EVal::Int(match op.as_str() {
                "*" => x.checked_mul(y).ok_or("integer overflow")?,
                "/" => x / y,
                _ => x % y,
            });
        }
        Ok(l)
    }

    fn colon(&mut self) -> Result<EVal, String> {
        let mut l = self.primary()?;
        while self.peek() == Some(":") {
            self.i += 1;
            let r = self.primary()?;
            l = expr_match(&l.text(), &r.text())?;
        }
        Ok(l)
    }

    fn primary(&mut self) -> Result<EVal, String> {
        let t = self.take()?;
        // Keywords are only keywords when an operand follows them.
        let has_operand = self.i < self.a.len();
        Ok(match t.as_str() {
            "(" => {
                let v = self.or()?;
                if self.take()? != ")" {
                    return Err("syntax error: expecting ')'".into());
                }
                v
            }
            "+" if has_operand => EVal::Str(self.take()?),
            "length" if has_operand => EVal::Int(self.primary()?.text().chars().count() as i128),
            "match" if has_operand => {
                let s = self.primary()?;
                let r = self.primary()?;
                expr_match(&s.text(), &r.text())?
            }
            "substr" if has_operand => {
                let s: Vec<char> = self.primary()?.text().chars().collect();
                let p = self.primary()?.int().ok_or("non-integer argument")?;
                let n = self.primary()?.int().ok_or("non-integer argument")?;
                if p < 1 || n < 1 || p as usize > s.len() {
                    EVal::Str(String::new())
                } else {
                    EVal::Str(s.iter().skip(p as usize - 1).take(n as usize).collect())
                }
            }
            "index" if has_operand => {
                let s = self.primary()?.text();
                let set = self.primary()?.text();
                EVal::Int(s.chars().position(|c| set.contains(c)).map_or(0, |p| p as i128 + 1))
            }
            _ => EVal::Str(t),
        })
    }
}

/// `STRING : REGEX`, anchored at the start (BRE): the first group, or the match length.
fn expr_match(s: &str, re: &str) -> Result<EVal, String> {
    let pat = format!("^{}", re.strip_prefix('^').unwrap_or(re));
    let r = Regex::new(&pat, false, false)?;
    let t: Vec<char> = s.chars().collect();
    let caps = r.find_at(&t, 0).filter(|c| c[0].is_some_and(|(a, _)| a == 0));
    Ok(if r.ngroups > 0 {
        EVal::Str(caps.and_then(|c| c[1]).map(|(a, b)| t[a..b].iter().collect()).unwrap_or_default())
    } else {
        EVal::Int(caps.and_then(|c| c[0]).map_or(0, |(_, b)| b as i128))
    })
}

fn expr_eval(args: &[String]) -> Result<EVal, String> {
    let mut p = ExprParser { a: args, i: 0 };
    let v = p.or()?;
    if p.i < args.len() {
        return Err(format!("syntax error: unexpected argument '{}'", args[p.i]));
    }
    Ok(v)
}

fn expr_main(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("expr: missing operand");
        return 2;
    }
    match expr_eval(args) {
        Ok(v) => {
            println!("{}", v.text());
            v.is_null() as i32
        }
        Err(e) => {
            eprintln!("expr: {}", e);
            2
        }
    }
}

// =======================================================================================
// Decimal bignum for bc: value = mag / 10^scale, mag stored as little-endian base-10 digits.

#[derive(Clone, Debug, Default)]
struct Num {
    neg: bool,
    mag: Vec<u8>,
    scale: usize,
}

fn trim(v: &mut Vec<u8>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn ucmp(a: &[u8], b: &[u8]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn uadd(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0;
    for i in 0..a.len().max(b.len()) {
        let s = a.get(i).copied().unwrap_or(0) + b.get(i).copied().unwrap_or(0) + carry;
        out.push(s % 10);
        carry = s / 10;
    }
    if carry > 0 {
        out.push(carry);
    }
    out
}

/// a - b for a >= b.
fn usub(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i8;
    for (i, &x) in a.iter().enumerate() {
        let mut d = x as i8 - b.get(i).copied().unwrap_or(0) as i8 - borrow;
        borrow = 0;
        if d < 0 {
            d += 10;
            borrow = 1;
        }
        out.push(d as u8);
    }
    trim(&mut out);
    out
}

fn umul(a: &[u8], b: &[u8]) -> Vec<u8> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut acc = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        if x == 0 {
            continue;
        }
        for (j, &y) in b.iter().enumerate() {
            acc[i + j] += x as u32 * y as u32;
        }
        // Keep the accumulators small enough to never overflow.
        if i % 1000 == 999 {
            carry_out(&mut acc);
        }
    }
    carry_out(&mut acc);
    let mut out: Vec<u8> = acc.into_iter().map(|d| d as u8).collect();
    trim(&mut out);
    out
}

fn carry_out(acc: &mut Vec<u32>) {
    let mut carry = 0;
    for d in acc.iter_mut() {
        let s = *d + carry;
        *d = s % 10;
        carry = s / 10;
    }
    while carry > 0 {
        acc.push(carry % 10);
        carry /= 10;
    }
}

/// Long division: (quotient, remainder).
fn udivmod(a: &[u8], b: &[u8]) -> (Vec<u8>, Vec<u8>) {
    if ucmp(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    let mut q = vec![0u8; a.len()];
    let mut rem: Vec<u8> = Vec::new();
    for i in (0..a.len()).rev() {
        rem.insert(0, a[i]);
        trim(&mut rem);
        let mut d = 0;
        while ucmp(&rem, b) != Ordering::Less {
            rem = usub(&rem, b);
            d += 1;
        }
        q[i] = d;
    }
    trim(&mut q);
    (q, rem)
}

fn shift(v: &[u8], k: usize) -> Vec<u8> {
    if v.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0; k];
    out.extend_from_slice(v);
    out
}

impl Num {
    fn zero() -> Num {
        Num::default()
    }

    fn int(n: u64) -> Num {
        let mut mag = Vec::new();
        let mut n = n;
        while n > 0 {
            mag.push((n % 10) as u8);
            n /= 10;
        }
        Num { neg: false, mag, scale: 0 }
    }

    fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    fn norm(mut self) -> Num {
        trim(&mut self.mag);
        if self.mag.is_empty() {
            self.neg = false;
        }
        self
    }

    /// Change the scale, truncating (never rounding) like bc does.
    fn rescale(&self, s: usize) -> Num {
        let mag = if s >= self.scale {
            shift(&self.mag, s - self.scale)
        } else {
            let cut = self.scale - s;
            if cut >= self.mag.len() {
                Vec::new()
            } else {
                self.mag[cut..].to_vec()
            }
        };
        Num { neg: self.neg, mag, scale: s }.norm()
    }

    fn neg(&self) -> Num {
        Num { neg: !self.neg, ..self.clone() }.norm()
    }

    fn cmp(&self, o: &Num) -> Ordering {
        let s = self.scale.max(o.scale);
        let (a, b) = (self.rescale(s), o.rescale(s));
        match (a.neg, b.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => ucmp(&a.mag, &b.mag),
            (true, true) => ucmp(&b.mag, &a.mag),
        }
    }

    fn add(&self, o: &Num) -> Num {
        let s = self.scale.max(o.scale);
        let (a, b) = (self.rescale(s), o.rescale(s));
        let (neg, mag) = if a.neg == b.neg {
            (a.neg, uadd(&a.mag, &b.mag))
        } else if ucmp(&a.mag, &b.mag) != Ordering::Less {
            (a.neg, usub(&a.mag, &b.mag))
        } else {
            (b.neg, usub(&b.mag, &a.mag))
        };
        Num { neg, mag, scale: s }.norm()
    }

    fn sub(&self, o: &Num) -> Num {
        self.add(&o.neg())
    }

    fn mul_exact(&self, o: &Num) -> Num {
        Num { neg: self.neg != o.neg, mag: umul(&self.mag, &o.mag), scale: self.scale + o.scale }.norm()
    }

    /// bc multiplication: scale min(a+b, max(scale, a, b)).
    fn mul(&self, o: &Num, scale: usize) -> Num {
        let s = (self.scale + o.scale).min(scale.max(self.scale).max(o.scale));
        self.mul_exact(o).rescale(s)
    }

    fn div(&self, o: &Num, scale: usize) -> Result<Num, String> {
        if o.is_zero() {
            return Err("divide by zero".into());
        }
        let num = shift(&self.mag, o.scale + scale);
        let den = shift(&o.mag, self.scale);
        let (q, _) = udivmod(&num, &den);
        Ok(Num { neg: self.neg != o.neg, mag: q, scale }.norm())
    }

    fn rem(&self, o: &Num, scale: usize) -> Result<Num, String> {
        let q = self.div(o, scale)?;
        let s = (scale + o.scale).max(self.scale);
        Ok(self.sub(&q.mul_exact(o)).rescale(s))
    }

    fn to_u64(&self) -> Option<u64> {
        let i = self.rescale(0);
        if i.mag.len() > 19 {
            return None;
        }
        let mut v: u64 = 0;
        for d in i.mag.iter().rev() {
            v = v.checked_mul(10)?.checked_add(*d as u64)?;
        }
        Some(v)
    }

    fn pow(&self, e: &Num, scale: usize) -> Result<Num, String> {
        if e.scale > 0 && e.mag.iter().take(e.scale).any(|&d| d != 0) {
            return Err("non-integer exponent".into());
        }
        let n = e.to_u64().ok_or("exponent too large")?;
        if n > 1_000_000 {
            return Err("exponent too large".into());
        }
        let mut result = Num::int(1);
        let mut base = self.clone();
        let mut k = n;
        while k > 0 {
            if k & 1 == 1 {
                result = result.mul_exact(&base);
            }
            k >>= 1;
            if k > 0 {
                base = base.mul_exact(&base);
            }
        }
        if e.neg {
            return Num::int(1).div(&result, scale);
        }
        let s = (self.scale * n as usize).min(scale.max(self.scale));
        Ok(result.rescale(s))
    }

    fn sqrt(&self, scale: usize) -> Result<Num, String> {
        if self.neg {
            return Err("square root of a negative number".into());
        }
        let rs = scale.max(self.scale);
        // Integer square root of value * 10^(2 rs), by Newton's method.
        let n = self.rescale(2 * rs).mag;
        if n.is_empty() {
            return Ok(Num::zero());
        }
        let mut x = shift(&[1], n.len().div_ceil(2));
        loop {
            let (q, _) = udivmod(&n, &x);
            let (y, _) = udivmod(&uadd(&x, &q), &[2]);
            if ucmp(&y, &x) != Ordering::Less {
                break;
            }
            x = y;
        }
        Ok(Num { neg: false, mag: x, scale: rs }.norm())
    }

    /// Significant digits, as bc's length().
    fn length(&self) -> usize {
        if self.is_zero() {
            return self.scale.max(1);
        }
        self.mag.len().max(self.scale)
    }

    fn to_decimal(&self) -> String {
        if self.is_zero() {
            return "0".into();
        }
        let digits: String = self.mag.iter().rev().map(|d| (b'0' + d) as char).collect();
        let (int, frac) = if digits.len() > self.scale {
            digits.split_at(digits.len() - self.scale)
        } else {
            ("", "")
        };
        let mut s = String::new();
        if self.neg {
            s.push('-');
        }
        if digits.len() > self.scale {
            s.push_str(int);
            if self.scale > 0 {
                s.push('.');
                s.push_str(frac);
            }
        } else {
            s.push('.');
            s.push_str(&"0".repeat(self.scale - digits.len()));
            s.push_str(&digits);
        }
        s
    }

    fn to_base(&self, base: u64) -> String {
        if base == 10 {
            return self.to_decimal();
        }
        if self.is_zero() {
            return "0".into();
        }
        let big = base > 16;
        let digit = |d: u64| -> String {
            if big {
                format!(" {:0w$}", d, w = (base - 1).to_string().len())
            } else {
                char::from_digit(d as u32, 16).unwrap_or('?').to_ascii_uppercase().to_string()
            }
        };
        let mut out = String::new();
        if self.neg {
            out.push('-');
        }
        let b = Num::int(base);
        let mut int = self.rescale(0);
        int.neg = false;
        let mut ds = Vec::new();
        while !int.is_zero() {
            let (q, r) = udivmod(&int.mag, &b.mag);
            ds.push(Num { neg: false, mag: r, scale: 0 }.to_u64().unwrap_or(0));
            int = Num { neg: false, mag: q, scale: 0 };
        }
        if ds.is_empty() {
            ds.push(0);
        }
        for d in ds.iter().rev() {
            out.push_str(&digit(*d));
        }
        if self.scale > 0 {
            // Fraction digits: multiply by the base until the precision of the input is used up.
            let mut frac = Num { neg: false, ..self.clone() }.sub(&Num { neg: false, ..self.rescale(0) });
            out.push('.');
            let mut precision = Num::int(1);
            let limit = Num::int(10).pow(&Num::int(self.scale as u64), 0).unwrap_or_else(|_| Num::int(1));
            while precision.cmp(&limit) == Ordering::Less {
                frac = frac.mul_exact(&b);
                let d = frac.rescale(0);
                out.push_str(&digit(d.to_u64().unwrap_or(0)));
                frac = frac.sub(&d);
                precision = precision.mul_exact(&b);
            }
        }
        out
    }

    /// A number literal in base `ibase`.
    fn parse(lit: &str, ibase: u64) -> Num {
        let val = |c: char| c.to_digit(36).unwrap_or(0) as u64;
        let (int, frac) = lit.split_once('.').unwrap_or((lit, ""));
        if ibase == 10 || (lit.len() == 1 && frac.is_empty()) {
            let mut mag: Vec<u8> = Vec::new();
            for c in int.chars().chain(frac.chars()) {
                mag.insert(0, val(c).min(9) as u8);
            }
            if lit.len() == 1 {
                return Num::int(val(lit.chars().next().unwrap_or('0')));
            }
            return Num { neg: false, mag, scale: frac.len() }.norm();
        }
        let b = Num::int(ibase);
        let mut n = Num::zero();
        for c in int.chars() {
            n = n.mul_exact(&b).add(&Num::int(val(c).min(ibase - 1)));
        }
        let mut place = Num::int(1);
        for c in frac.chars() {
            place = place.div(&b, frac.len() + 2).unwrap_or_default();
            n = n.add(&place.mul_exact(&Num::int(val(c).min(ibase - 1))));
        }
        n.rescale(if frac.is_empty() { 0 } else { frac.len() })
    }
}

// =======================================================================================
// bc language

#[derive(Debug, Clone, PartialEq)]
enum BTok {
    Num(String),
    Name(String),
    Str(String),
    Op(&'static str),
    Newline,
    Eof,
}

const BC_OPS: &[&str] = &[
    "^=", "*=", "/=", "%=", "+=", "-=", "==", "<=", ">=", "!=", "&&", "||", "++", "--", "+", "-", "*", "/", "%",
    "^", "=", "<", ">", "!", "(", ")", "[", "]", "{", "}", ",", ";",
];

#[derive(Debug)]
enum BcErr {
    /// The input ends inside a statement: read more lines first.
    Incomplete,
    Syntax(String),
}

fn bc_lex(src: &str) -> Result<Vec<BTok>, BcErr> {
    let s: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
        } else if c == '\\' && s.get(i + 1) == Some(&'\n') {
            i += 2;
        } else if c == '#' {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && s.get(i + 1) == Some(&'*') {
            let rest: String = s[i + 2..].iter().collect();
            let end = rest.find("*/").ok_or(BcErr::Incomplete)?;
            i += 2 + rest[..end].chars().count() + 2;
        } else if c == '\n' {
            out.push(BTok::Newline);
            i += 1;
        } else if c.is_ascii_digit() || c.is_ascii_uppercase() || c == '.' {
            let start = i;
            while i < s.len() && (s[i].is_ascii_digit() || s[i].is_ascii_uppercase() || s[i] == '.') {
                i += 1;
            }
            let t: String = s[start..i].iter().collect();
            if t == "." {
                out.push(BTok::Name("last".into()));
            } else {
                out.push(BTok::Num(t));
            }
        } else if c.is_ascii_lowercase() {
            let start = i;
            while i < s.len() && (s[i].is_ascii_lowercase() || s[i].is_ascii_digit() || s[i] == '_') {
                i += 1;
            }
            out.push(BTok::Name(s[start..i].iter().collect()));
        } else if c == '"' {
            let start = i + 1;
            i = start;
            while i < s.len() && s[i] != '"' {
                i += 1;
            }
            if i >= s.len() {
                return Err(BcErr::Incomplete);
            }
            out.push(BTok::Str(s[start..i].iter().collect()));
            i += 1;
        } else {
            let two: String = s[i..(i + 2).min(s.len())].iter().collect();
            let op = BC_OPS
                .iter()
                .find(|o| two.starts_with(**o))
                .ok_or_else(|| BcErr::Syntax(format!("illegal character '{}'", c)))?;
            i += op.len();
            out.push(BTok::Op(op));
        }
    }
    out.push(BTok::Eof);
    Ok(out)
}

#[derive(Debug, Clone)]
enum BExpr {
    Num(String),
    Var(String),
    Elem(String, Box<BExpr>),
    /// A whole array passed to a function: `f(a[])`.
    ArrayArg(String),
    Neg(Box<BExpr>),
    Not(Box<BExpr>),
    Bin(&'static str, Box<BExpr>, Box<BExpr>),
    Assign(&'static str, Box<BExpr>, Box<BExpr>),
    IncDec(bool, bool, Box<BExpr>),
    Call(String, Vec<BExpr>),
}

#[derive(Debug, Clone)]
enum BStmt {
    Expr(BExpr),
    Str(String),
    Print(Vec<BExpr>, Vec<Option<String>>),
    If(BExpr, Box<BStmt>, Option<Box<BStmt>>),
    While(BExpr, Box<BStmt>),
    For(Option<BExpr>, Option<BExpr>, Option<BExpr>, Box<BStmt>),
    Block(Vec<BStmt>),
    Break,
    Continue,
    Return(Option<BExpr>),
    Quit,
    Halt,
    Define(String, Vec<(String, bool)>, Vec<(String, bool)>, Vec<BStmt>),
}

struct BParser {
    t: Vec<BTok>,
    i: usize,
}

type BRes<T> = Result<T, BcErr>;

impl BParser {
    fn peek(&self) -> &BTok {
        &self.t[self.i]
    }

    fn adv(&mut self) -> BTok {
        let t = self.t[self.i].clone();
        if self.i + 1 < self.t.len() {
            self.i += 1;
        }
        t
    }

    fn is_op(&self, o: &str) -> bool {
        matches!(self.peek(), BTok::Op(x) if *x == o)
    }

    fn eat_op(&mut self, o: &str) -> bool {
        if self.is_op(o) {
            self.adv();
            true
        } else {
            false
        }
    }

    fn fail<T>(&self, what: &str) -> BRes<T> {
        if *self.peek() == BTok::Eof {
            return Err(BcErr::Incomplete);
        }
        Err(BcErr::Syntax(format!("syntax error: {} (near {:?})", what, self.peek())))
    }

    fn expect_op(&mut self, o: &str) -> BRes<()> {
        if self.eat_op(o) {
            Ok(())
        } else {
            self.fail(&format!("expected '{}'", o))
        }
    }

    fn skip_nl(&mut self) {
        while matches!(self.peek(), BTok::Newline) || self.is_op(";") {
            self.adv();
        }
    }

    fn program(&mut self) -> BRes<Vec<BStmt>> {
        let mut v = Vec::new();
        loop {
            self.skip_nl();
            if *self.peek() == BTok::Eof {
                return Ok(v);
            }
            v.push(self.stmt()?);
            if !matches!(self.peek(), BTok::Newline | BTok::Eof) && !self.is_op(";") && !self.is_op("}") {
                return self.fail("expected end of statement");
            }
        }
    }

    fn name(&mut self) -> BRes<String> {
        match self.adv() {
            BTok::Name(n) => Ok(n),
            BTok::Eof => Err(BcErr::Incomplete),
            t => Err(BcErr::Syntax(format!("syntax error: expected a name, got {:?}", t))),
        }
    }

    fn stmt(&mut self) -> BRes<BStmt> {
        if self.eat_op("{") {
            let mut v = Vec::new();
            loop {
                self.skip_nl();
                if self.eat_op("}") {
                    return Ok(BStmt::Block(v));
                }
                if *self.peek() == BTok::Eof {
                    return Err(BcErr::Incomplete);
                }
                v.push(self.stmt()?);
            }
        }
        if let BTok::Str(s) = self.peek().clone() {
            self.adv();
            return Ok(BStmt::Str(s));
        }
        let BTok::Name(n) = self.peek().clone() else {
            return Ok(BStmt::Expr(self.expr()?));
        };
        let simple = |p: &mut BParser, s: BStmt| {
            p.adv();
            Ok(s)
        };
        match n.as_str() {
            "break" => simple(self, BStmt::Break),
            "continue" => simple(self, BStmt::Continue),
            "quit" => simple(self, BStmt::Quit),
            "halt" => simple(self, BStmt::Halt),
            "return" => {
                self.adv();
                if matches!(self.peek(), BTok::Newline | BTok::Eof) || self.is_op(";") || self.is_op("}") {
                    return Ok(BStmt::Return(None));
                }
                Ok(BStmt::Return(Some(self.expr()?)))
            }
            "if" => {
                self.adv();
                let c = self.paren()?;
                self.skip_newlines();
                let then = self.stmt()?;
                let save = self.i;
                self.skip_nl();
                if matches!(self.peek(), BTok::Name(e) if e == "else") {
                    self.adv();
                    self.skip_newlines();
                    return Ok(BStmt::If(c, Box::new(then), Some(Box::new(self.stmt()?))));
                }
                self.i = save;
                Ok(BStmt::If(c, Box::new(then), None))
            }
            "while" => {
                self.adv();
                let c = self.paren()?;
                self.skip_newlines();
                Ok(BStmt::While(c, Box::new(self.stmt()?)))
            }
            "for" => {
                self.adv();
                self.expect_op("(")?;
                let a = if self.is_op(";") { None } else { Some(self.expr()?) };
                self.expect_op(";")?;
                let b = if self.is_op(";") { None } else { Some(self.expr()?) };
                self.expect_op(";")?;
                let c = if self.is_op(")") { None } else { Some(self.expr()?) };
                self.expect_op(")")?;
                self.skip_newlines();
                Ok(BStmt::For(a, b, c, Box::new(self.stmt()?)))
            }
            "print" => {
                self.adv();
                let (mut exprs, mut strs) = (Vec::new(), Vec::new());
                loop {
                    if let BTok::Str(s) = self.peek().clone() {
                        self.adv();
                        strs.push(Some(s));
                    } else {
                        exprs.push(self.expr()?);
                        strs.push(None);
                    }
                    if !self.eat_op(",") {
                        break;
                    }
                }
                Ok(BStmt::Print(exprs, strs))
            }
            "define" => {
                self.adv();
                if matches!(self.peek(), BTok::Name(v) if v == "void") {
                    self.adv();
                }
                let name = self.name()?;
                self.expect_op("(")?;
                let params = self.names(")")?;
                self.expect_op(")")?;
                self.skip_newlines();
                self.expect_op("{")?;
                let mut autos = Vec::new();
                let mut body = Vec::new();
                loop {
                    self.skip_nl();
                    if self.eat_op("}") {
                        break;
                    }
                    if *self.peek() == BTok::Eof {
                        return Err(BcErr::Incomplete);
                    }
                    if matches!(self.peek(), BTok::Name(a) if a == "auto") {
                        self.adv();
                        autos.extend(self.names("")?);
                        continue;
                    }
                    body.push(self.stmt()?);
                }
                Ok(BStmt::Define(name, params, autos, body))
            }
            _ => Ok(BStmt::Expr(self.expr()?)),
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), BTok::Newline) {
            self.adv();
        }
    }

    /// `a, b[], *c[]` in define and auto lists.
    fn names(&mut self, end: &str) -> BRes<Vec<(String, bool)>> {
        let mut v = Vec::new();
        if !end.is_empty() && self.is_op(end) {
            return Ok(v);
        }
        loop {
            self.eat_op("*");
            let n = self.name()?;
            let arr = self.eat_op("[");
            if arr {
                self.expect_op("]")?;
            }
            v.push((n, arr));
            if !self.eat_op(",") {
                return Ok(v);
            }
        }
    }

    fn paren(&mut self) -> BRes<BExpr> {
        self.expect_op("(")?;
        let e = self.expr()?;
        self.expect_op(")")?;
        Ok(e)
    }

    fn expr(&mut self) -> BRes<BExpr> {
        let mut l = self.and()?;
        while self.eat_op("||") {
            l = BExpr::Bin("||", Box::new(l), Box::new(self.and()?));
        }
        Ok(l)
    }

    fn and(&mut self) -> BRes<BExpr> {
        let mut l = self.not()?;
        while self.eat_op("&&") {
            l = BExpr::Bin("&&", Box::new(l), Box::new(self.not()?));
        }
        Ok(l)
    }

    fn not(&mut self) -> BRes<BExpr> {
        if self.eat_op("!") {
            return Ok(BExpr::Not(Box::new(self.not()?)));
        }
        self.rel()
    }

    fn rel(&mut self) -> BRes<BExpr> {
        let l = self.assign()?;
        for op in ["==", "!=", "<=", ">=", "<", ">"] {
            if self.eat_op(op) {
                return Ok(BExpr::Bin(op, Box::new(l), Box::new(self.assign()?)));
            }
        }
        Ok(l)
    }

    fn assign(&mut self) -> BRes<BExpr> {
        let l = self.add()?;
        if matches!(l, BExpr::Var(_) | BExpr::Elem(..)) {
            for op in ["=", "+=", "-=", "*=", "/=", "%=", "^="] {
                if self.eat_op(op) {
                    return Ok(BExpr::Assign(op, Box::new(l), Box::new(self.assign()?)));
                }
            }
        }
        Ok(l)
    }

    fn add(&mut self) -> BRes<BExpr> {
        let mut l = self.mul()?;
        loop {
            let op = if self.eat_op("+") {
                "+"
            } else if self.eat_op("-") {
                "-"
            } else {
                return Ok(l);
            };
            l = BExpr::Bin(op, Box::new(l), Box::new(self.mul()?));
        }
    }

    fn mul(&mut self) -> BRes<BExpr> {
        let mut l = self.pow()?;
        loop {
            let op = if self.eat_op("*") {
                "*"
            } else if self.eat_op("/") {
                "/"
            } else if self.eat_op("%") {
                "%"
            } else {
                return Ok(l);
            };
            l = BExpr::Bin(op, Box::new(l), Box::new(self.pow()?));
        }
    }

    fn pow(&mut self) -> BRes<BExpr> {
        let base = self.unary()?;
        if self.eat_op("^") {
            return Ok(BExpr::Bin("^", Box::new(base), Box::new(self.pow()?)));
        }
        Ok(base)
    }

    fn unary(&mut self) -> BRes<BExpr> {
        // In bc unary minus binds tighter than ^: -2^2 is 4.
        if self.eat_op("-") {
            return Ok(BExpr::Neg(Box::new(self.unary()?)));
        }
        for (op, inc) in [("++", true), ("--", false)] {
            if self.eat_op(op) {
                let lv = self.primary()?;
                return Ok(BExpr::IncDec(true, inc, Box::new(lv)));
            }
        }
        let e = self.primary()?;
        if matches!(e, BExpr::Var(_) | BExpr::Elem(..)) {
            for (op, inc) in [("++", true), ("--", false)] {
                if self.eat_op(op) {
                    return Ok(BExpr::IncDec(false, inc, Box::new(e)));
                }
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> BRes<BExpr> {
        match self.adv() {
            BTok::Num(n) => Ok(BExpr::Num(n)),
            BTok::Op("(") => {
                let e = self.expr()?;
                self.expect_op(")")?;
                Ok(e)
            }
            BTok::Name(n) => {
                if self.eat_op("(") {
                    let mut args = Vec::new();
                    if !self.eat_op(")") {
                        loop {
                            if let (BTok::Name(a), BTok::Op("["), BTok::Op("]")) =
                                (self.peek().clone(), self.t[self.i + 1].clone(), self.t.get(self.i + 2).cloned().unwrap_or(BTok::Eof))
                            {
                                self.i += 3;
                                args.push(BExpr::ArrayArg(a));
                            } else {
                                args.push(self.expr()?);
                            }
                            if self.eat_op(")") {
                                break;
                            }
                            self.expect_op(",")?;
                        }
                    }
                    return Ok(BExpr::Call(n, args));
                }
                if self.eat_op("[") {
                    let i = self.expr()?;
                    self.expect_op("]")?;
                    return Ok(BExpr::Elem(n, Box::new(i)));
                }
                Ok(BExpr::Var(n))
            }
            BTok::Eof => Err(BcErr::Incomplete),
            t => Err(BcErr::Syntax(format!("syntax error: unexpected {:?}", t))),
        }
    }
}

enum BFlow {
    Normal,
    Break,
    Continue,
    Return(Num),
    Quit,
}

/// A user function: parameters and autos (name, is-array), and the body.
type BFunc = (Vec<(String, bool)>, Vec<(String, bool)>, Vec<BStmt>);

struct Bc {
    vars: HashMap<String, Num>,
    arrays: HashMap<String, HashMap<u64, Num>>,
    funcs: HashMap<String, BFunc>,
    scale: usize,
    ibase: u64,
    obase: u64,
    last: Num,
    mathlib: bool,
    depth: usize,
    out: Box<dyn Write>,
}

impl Bc {
    fn new(mathlib: bool, out: Box<dyn Write>) -> Bc {
        Bc {
            vars: HashMap::new(),
            arrays: HashMap::new(),
            funcs: HashMap::new(),
            scale: if mathlib { 20 } else { 0 },
            ibase: 10,
            obase: 10,
            last: Num::zero(),
            mathlib,
            depth: 0,
            out,
        }
    }

    fn print_num(&mut self, n: &Num, newline: bool) {
        let s = n.to_base(self.obase);
        // GNU bc wraps long numbers with a backslash at 70 columns.
        let width = std::env::var("BC_LINE_LENGTH").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(70);
        let mut out = String::new();
        if width > 2 && s.len() > width - 2 {
            let chars: Vec<char> = s.chars().collect();
            for (i, chunk) in chars.chunks(width - 2).enumerate() {
                if i > 0 {
                    out.push_str("\\\n");
                }
                out.extend(chunk);
            }
        } else {
            out = s;
        }
        if newline {
            out.push('\n');
        }
        let _ = self.out.write_all(out.as_bytes());
    }

    fn get(&self, name: &str) -> Num {
        match name {
            "scale" => Num::int(self.scale as u64),
            "ibase" => Num::int(self.ibase),
            "obase" => Num::int(self.obase),
            "last" => self.last.clone(),
            _ => self.vars.get(name).cloned().unwrap_or_default(),
        }
    }

    fn set(&mut self, name: &str, v: Num) -> Result<(), String> {
        let small = |v: &Num, lo: u64, hi: u64| -> Result<u64, String> {
            match v.to_u64() {
                Some(n) if !v.neg && (lo..=hi).contains(&n) => Ok(n),
                _ => Err(format!("{} must be between {} and {}", name, lo, hi)),
            }
        };
        match name {
            "scale" => self.scale = small(&v, 0, 10_000)? as usize,
            "ibase" => self.ibase = small(&v, 2, 16)?,
            "obase" => self.obase = small(&v, 2, 999)?,
            "last" => self.last = v,
            _ => {
                self.vars.insert(name.to_string(), v);
            }
        }
        Ok(())
    }

    fn index(&mut self, e: &BExpr) -> Result<u64, String> {
        let v = self.eval(e)?;
        if v.neg {
            return Err("negative array index".into());
        }
        v.to_u64().filter(|&n| n < 16_777_216).ok_or_else(|| "array index too big".into())
    }

    fn store(&mut self, lv: &BExpr, v: Num) -> Result<(), String> {
        match lv {
            BExpr::Var(n) => self.set(n, v),
            BExpr::Elem(n, i) => {
                let i = self.index(i)?;
                self.arrays.entry(n.clone()).or_default().insert(i, v);
                Ok(())
            }
            _ => Err("assignment to a non-variable".into()),
        }
    }

    fn eval(&mut self, e: &BExpr) -> Result<Num, String> {
        let sc = self.scale;
        Ok(match e {
            BExpr::Num(s) => Num::parse(s, self.ibase),
            BExpr::Var(n) => self.get(n),
            BExpr::ArrayArg(_) => return Err("array used as a number".into()),
            BExpr::Elem(n, i) => {
                let i = self.index(i)?;
                self.arrays.get(n).and_then(|a| a.get(&i)).cloned().unwrap_or_default()
            }
            BExpr::Neg(a) => self.eval(a)?.neg(),
            BExpr::Not(a) => Num::int(self.eval(a)?.is_zero() as u64),
            BExpr::Bin(op, a, b) => {
                if *op == "&&" {
                    let r = !self.eval(a)?.is_zero() && !self.eval(b)?.is_zero();
                    return Ok(Num::int(r as u64));
                }
                if *op == "||" {
                    let r = !self.eval(a)?.is_zero() || !self.eval(b)?.is_zero();
                    return Ok(Num::int(r as u64));
                }
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                arith(op, &x, &y, sc)?
            }
            BExpr::Assign(op, lv, rhs) => {
                let r = self.eval(rhs)?;
                let v = if *op == "=" {
                    r
                } else {
                    let l = self.eval(lv)?;
                    arith(&op[..1], &l, &r, sc)?
                };
                self.store(lv, v.clone())?;
                v
            }
            BExpr::IncDec(pre, inc, lv) => {
                let old = self.eval(lv)?;
                let new = if *inc { old.add(&Num::int(1)) } else { old.sub(&Num::int(1)) };
                self.store(lv, new.clone())?;
                if *pre {
                    new
                } else {
                    old
                }
            }
            BExpr::Call(name, args) => self.call(name, args)?,
        })
    }

    fn call(&mut self, name: &str, args: &[BExpr]) -> Result<Num, String> {
        let one = |s: &mut Bc| -> Result<Num, String> {
            match args {
                [a] => s.eval(a),
                _ => Err(format!("{}() takes one argument", name)),
            }
        };
        let sc = self.scale;
        match name {
            "sqrt" => return one(self)?.sqrt(sc),
            "length" => return Ok(Num::int(one(self)?.length() as u64)),
            "scale" if !self.funcs.contains_key("scale") => return Ok(Num::int(one(self)?.scale as u64)),
            "read" => {
                let mut l = String::new();
                io::stdin().lock().read_line(&mut l).map_err(|e| e.to_string())?;
                return Ok(Num::parse(l.trim(), self.ibase));
            }
            _ => {}
        }
        if self.mathlib && !self.funcs.contains_key(name) {
            let f = match name {
                "s" => Some(math::sin as fn(&Num, usize) -> Result<Num, String>),
                "c" => Some(math::cos as fn(&Num, usize) -> Result<Num, String>),
                "a" => Some(math::atan as fn(&Num, usize) -> Result<Num, String>),
                "l" => Some(math::ln as fn(&Num, usize) -> Result<Num, String>),
                "e" => Some(math::exp as fn(&Num, usize) -> Result<Num, String>),
                _ => None,
            };
            if let Some(f) = f {
                let x = one(self)?;
                return f(&x, sc);
            }
            if name == "j" {
                let [n, x] = args else {
                    return Err("j() takes two arguments".into());
                };
                let n = self.eval(n)?;
                let x = self.eval(x)?;
                return math::bessel(&n, &x, sc);
            }
        }
        let (params, autos, body) = self.funcs.get(name).cloned().ok_or_else(|| format!("function {}() is not defined", name))?;
        if args.len() != params.len() {
            return Err(format!("{}(): wrong number of arguments", name));
        }
        if self.depth > 2000 {
            return Err("function calls nested too deeply".into());
        }
        // bc scoping is dynamic: parameters and autos shadow the globals until return.
        let mut vals = Vec::new();
        for ((_, is_arr), a) in params.iter().zip(args) {
            vals.push(match (is_arr, a) {
                (true, BExpr::ArrayArg(src)) => Err(self.arrays.get(src).cloned().unwrap_or_default()),
                (true, _) => return Err(format!("{}(): expected an array argument", name)),
                (false, a) => Ok(self.eval(a)?),
            });
        }
        let mut saved_vars = Vec::new();
        let mut saved_arrays = Vec::new();
        for ((p, is_arr), v) in params.iter().zip(vals) {
            if *is_arr {
                saved_arrays.push((p.clone(), self.arrays.insert(p.clone(), v.err().unwrap_or_default())));
            } else {
                saved_vars.push((p.clone(), self.vars.insert(p.clone(), v.unwrap_or_default())));
            }
        }
        for (a, is_arr) in &autos {
            if *is_arr {
                saved_arrays.push((a.clone(), self.arrays.insert(a.clone(), HashMap::new())));
            } else {
                saved_vars.push((a.clone(), self.vars.insert(a.clone(), Num::zero())));
            }
        }
        self.depth += 1;
        let r = self.exec_block(&body);
        self.depth -= 1;
        for (n, old) in saved_vars.into_iter().rev() {
            match old {
                Some(v) => self.vars.insert(n, v),
                None => self.vars.remove(&n),
            };
        }
        for (n, old) in saved_arrays.into_iter().rev() {
            match old {
                Some(v) => self.arrays.insert(n, v),
                None => self.arrays.remove(&n),
            };
        }
        match r? {
            BFlow::Return(v) => Ok(v),
            BFlow::Quit => Err("quit".into()),
            _ => Ok(Num::zero()),
        }
    }

    fn exec_block(&mut self, b: &[BStmt]) -> Result<BFlow, String> {
        for s in b {
            match self.exec(s)? {
                BFlow::Normal => {}
                f => return Ok(f),
            }
        }
        Ok(BFlow::Normal)
    }

    fn truthy(&mut self, e: &BExpr) -> Result<bool, String> {
        Ok(!self.eval(e)?.is_zero())
    }

    fn exec(&mut self, s: &BStmt) -> Result<BFlow, String> {
        match s {
            BStmt::Expr(e) => {
                let v = self.eval(e)?;
                // Assignments are silent; any other expression statement prints its value.
                if !matches!(e, BExpr::Assign(..)) {
                    self.print_num(&v, true);
                    self.last = v;
                }
            }
            BStmt::Str(t) => {
                let _ = self.out.write_all(t.as_bytes());
            }
            BStmt::Print(exprs, strs) => {
                let mut ei = exprs.iter();
                for s in strs {
                    match s {
                        Some(t) => {
                            let t = t.replace("\\n", "\n").replace("\\t", "\t").replace("\\\\", "\\");
                            let _ = self.out.write_all(t.as_bytes());
                        }
                        None => {
                            if let Some(e) = ei.next() {
                                let v = self.eval(e)?;
                                self.print_num(&v, false);
                                self.last = v;
                            }
                        }
                    }
                }
            }
            BStmt::If(c, t, e) => {
                if self.truthy(c)? {
                    return self.exec(t);
                } else if let Some(e) = e {
                    return self.exec(e);
                }
            }
            BStmt::While(c, b) => {
                while self.truthy(c)? {
                    match self.exec(b)? {
                        BFlow::Break => break,
                        BFlow::Normal | BFlow::Continue => {}
                        f => return Ok(f),
                    }
                }
            }
            BStmt::For(a, c, step, b) => {
                if let Some(a) = a {
                    self.eval(a)?;
                }
                loop {
                    if let Some(c) = c {
                        if !self.truthy(c)? {
                            break;
                        }
                    }
                    match self.exec(b)? {
                        BFlow::Break => break,
                        BFlow::Normal | BFlow::Continue => {}
                        f => return Ok(f),
                    }
                    if let Some(st) = step {
                        self.eval(st)?;
                    }
                }
            }
            BStmt::Block(b) => return self.exec_block(b),
            BStmt::Break => return Ok(BFlow::Break),
            BStmt::Continue => return Ok(BFlow::Continue),
            BStmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e)?,
                    None => Num::zero(),
                };
                return Ok(BFlow::Return(v));
            }
            BStmt::Quit | BStmt::Halt => return Ok(BFlow::Quit),
            BStmt::Define(n, p, a, b) => {
                self.funcs.insert(n.clone(), (p.clone(), a.clone(), b.clone()));
            }
        }
        Ok(BFlow::Normal)
    }

    /// Run a chunk of source. `Ok(false)` means quit was executed.
    fn run_src(&mut self, src: &str) -> Result<bool, BcErr> {
        let toks = bc_lex(src)?;
        let prog = BParser { t: toks, i: 0 }.program()?;
        for s in &prog {
            match self.exec(s) {
                Ok(BFlow::Quit) => return Ok(false),
                Ok(_) => {}
                Err(e) if e == "quit" => return Ok(false),
                Err(e) => {
                    let _ = self.out.flush();
                    eprintln!("bc: runtime error: {}", e);
                }
            }
        }
        let _ = self.out.flush();
        Ok(true)
    }

    /// Feed lines one at a time so interactive use and pipes both work; a statement that
    /// spans lines (an open brace) is collected until it is complete.
    fn run_lines(&mut self, r: &mut dyn BufRead) -> bool {
        let mut pending = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            pending.push_str(&line);
            if !pending.ends_with('\n') {
                pending.push('\n');
            }
            match self.run_src(&pending) {
                Ok(true) => pending.clear(),
                Ok(false) => return false,
                Err(BcErr::Incomplete) => {}
                Err(BcErr::Syntax(e)) => {
                    eprintln!("bc: {}", e);
                    pending.clear();
                }
            }
        }
        if !pending.trim().is_empty() {
            match self.run_src(&pending) {
                Ok(false) => return false,
                Err(BcErr::Incomplete) => eprintln!("bc: syntax error: unexpected end of input"),
                Err(BcErr::Syntax(e)) => eprintln!("bc: {}", e),
                Ok(true) => {}
            }
        }
        true
    }
}

fn arith(op: &str, x: &Num, y: &Num, sc: usize) -> Result<Num, String> {
    let b = |v: bool| Num::int(v as u64);
    Ok(match op {
        "+" => x.add(y),
        "-" => x.sub(y),
        "*" => x.mul(y, sc),
        "/" => x.div(y, sc)?,
        "%" => x.rem(y, sc)?,
        "^" => x.pow(y, sc)?,
        "==" => b(x.cmp(y) == Ordering::Equal),
        "!=" => b(x.cmp(y) != Ordering::Equal),
        "<" => b(x.cmp(y) == Ordering::Less),
        "<=" => b(x.cmp(y) != Ordering::Greater),
        ">" => b(x.cmp(y) == Ordering::Greater),
        ">=" => b(x.cmp(y) != Ordering::Less),
        _ => return Err(format!("unknown operator {}", op)),
    })
}

/// The -l math library, computed with guard digits and truncated to `scale` at the end.
mod math {
    use super::Num;
    use std::cmp::Ordering;

    fn n(v: u64) -> Num {
        Num::int(v)
    }

    /// Sum a power series until the terms vanish at working scale `ws`.
    fn series(x: &Num, ws: usize, mut term_at: impl FnMut(&Num, u64) -> Result<Option<Num>, String>) -> Result<Num, String> {
        let mut sum = Num::zero();
        let mut k = 0;
        while let Some(t) = term_at(x, k)? {
            if t.is_zero() {
                break;
            }
            sum = sum.add(&t).rescale(ws);
            k += 1;
            if k > 100_000 {
                break;
            }
        }
        Ok(sum)
    }

    pub fn exp(x: &Num, scale: usize) -> Result<Num, String> {
        if x.neg {
            let ws = scale + 10;
            let e = exp(&x.neg(), ws)?;
            return Ok(n(1).div(&e, ws)?.rescale(scale));
        }
        // Halve x until it is below 1, then square the result back up.
        let mut halvings = 0;
        let mut y = x.clone();
        while y.cmp(&n(1)) == Ordering::Greater {
            y = y.div(&n(2), scale + 20 + halvings)?;
            halvings += 1;
        }
        let digits = x.rescale(0).mag.len();
        let ws = scale + 10 + halvings + digits * 2;
        let mut term = n(1);
        let mut sum = n(1);
        let mut k = 1;
        loop {
            term = term.mul(&y, ws).div(&n(k), ws)?;
            if term.is_zero() {
                break;
            }
            sum = sum.add(&term);
            k += 1;
        }
        for _ in 0..halvings {
            sum = sum.mul(&sum, ws);
        }
        Ok(sum.rescale(scale))
    }

    pub fn ln(x: &Num, scale: usize) -> Result<Num, String> {
        if x.neg || x.is_zero() {
            return Err("l() of a non-positive number".into());
        }
        let ws = scale + 12 + x.rescale(0).mag.len();
        // Bring x near 1 with square roots, then use the atanh series.
        let mut y = x.clone();
        let mut factor = 1u64;
        let lo = Num::parse("0.5", 10);
        while y.cmp(&n(2)) != Ordering::Less || y.cmp(&lo) != Ordering::Greater {
            y = y.sqrt(ws)?;
            factor *= 2;
        }
        let u = y.sub(&n(1)).div(&y.add(&n(1)), ws)?;
        let u2 = u.mul(&u, ws);
        let mut pow = u.clone();
        let s = series(&u, ws, |_, k| {
            let t = pow.div(&n(2 * k + 1), ws)?;
            pow = pow.mul(&u2, ws);
            Ok(Some(t))
        })?;
        Ok(s.mul(&n(2 * factor), ws).rescale(scale))
    }

    pub fn atan(x: &Num, scale: usize) -> Result<Num, String> {
        if x.neg {
            return Ok(atan(&x.neg(), scale)?.neg());
        }
        let ws = scale + 12;
        // a(x) = 2 a(x / (1 + sqrt(1 + x^2))) shrinks the argument quickly.
        let mut y = x.clone();
        let mut factor = 1u64;
        let small = Num::parse("0.2", 10);
        while y.cmp(&small) == Ordering::Greater {
            let d = n(1).add(&n(1).add(&y.mul(&y, ws)).sqrt(ws)?);
            y = y.div(&d, ws)?;
            factor *= 2;
        }
        let y2 = y.mul(&y, ws);
        let mut pow = y.clone();
        let s = series(&y, ws, |_, k| {
            let t = pow.div(&n(2 * k + 1), ws)?;
            pow = pow.mul(&y2, ws);
            Ok(Some(if k % 2 == 1 { t.neg() } else { t }))
        })?;
        Ok(s.mul(&n(factor), ws).rescale(scale))
    }

    fn pi(ws: usize) -> Result<Num, String> {
        Ok(atan(&n(1), ws)?.mul(&n(4), ws))
    }

    pub fn sin(x: &Num, scale: usize) -> Result<Num, String> {
        let ws = scale + 12 + x.rescale(0).mag.len();
        let two_pi = pi(ws)?.mul(&n(2), ws);
        // Reduce into [-pi, pi] first so the series converges fast.
        let k = x.div(&two_pi, 0)?;
        let mut y = x.sub(&k.mul(&two_pi, ws));
        let p = pi(ws)?;
        if y.cmp(&p) == Ordering::Greater {
            y = y.sub(&two_pi);
        } else if y.cmp(&p.neg()) == Ordering::Less {
            y = y.add(&two_pi);
        }
        let y2 = y.mul(&y, ws);
        let mut term = y.clone();
        let s = series(&y, ws, |_, k| {
            let t = term.clone();
            term = term.mul(&y2, ws).div(&n((2 * k + 2) * (2 * k + 3)), ws)?.neg();
            Ok(Some(t))
        })?;
        Ok(s.rescale(scale))
    }

    pub fn cos(x: &Num, scale: usize) -> Result<Num, String> {
        let ws = scale + 12;
        let half_pi = pi(ws)?.div(&n(2), ws)?;
        Ok(sin(&x.add(&half_pi), ws)?.rescale(scale))
    }

    pub fn bessel(order: &Num, x: &Num, scale: usize) -> Result<Num, String> {
        let ord = order.to_u64().ok_or("j(): order too large")?;
        let ws = scale + 12;
        let half = x.div(&n(2), ws)?;
        let h2 = half.mul(&half, ws).neg();
        let mut fact = n(1);
        for i in 1..=ord {
            fact = fact.mul_exact(&n(i));
        }
        let mut term = half.pow(&n(ord), ws)?.div(&fact, ws)?;
        let s = series(x, ws, |_, k| {
            let t = term.clone();
            term = term.mul(&h2, ws).div(&n((k + 1) * (k + 1 + ord)), ws)?;
            Ok(Some(t))
        })?;
        let s = if order.neg && ord % 2 == 1 { s.neg() } else { s };
        Ok(s.rescale(scale))
    }
}

const BC_USAGE: &str = "usage: bc [-lqsw] [-e EXPR] [FILE...]";

fn bc_main(args: &[String]) -> Res {
    let mut mathlib = false;
    let mut exprs = Vec::new();
    let mut files = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-l" | "--mathlib" => mathlib = true,
            "-q" | "--quiet" | "-s" | "--standard" | "-w" | "--warn" | "-i" | "--interactive" => {}
            "-e" | "--expression" => exprs.push(it.next().cloned().ok_or(BC_USAGE)?),
            "-h" | "--help" => {
                println!("{}", BC_USAGE);
                return Ok(0);
            }
            s if s.starts_with('-') && s.len() > 1 && s[1..].chars().all(|c| "lqswi".contains(c)) => {
                mathlib |= s.contains('l');
            }
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option {}\n{}", s, BC_USAGE)),
            _ => files.push(a.clone()),
        }
    }
    let out: Box<dyn Write> = if io::stdout().is_terminal() {
        Box::new(io::stdout())
    } else {
        Box::new(io::BufWriter::new(io::stdout()))
    };
    let mut bc = Bc::new(mathlib, out);
    for e in &exprs {
        let src = format!("{}\n", e);
        match bc.run_src(&src) {
            Ok(true) => {}
            Ok(false) => return Ok(0),
            Err(BcErr::Incomplete) => eprintln!("bc: syntax error: unexpected end of input"),
            Err(BcErr::Syntax(m)) => eprintln!("bc: {}", m),
        }
    }
    for f in &files {
        let file = std::fs::File::open(f).map_err(|e| format!("{}: {}", f, super::awk::errmsg(&e)))?;
        if !bc.run_lines(&mut io::BufReader::new(file)) {
            return Ok(0);
        }
    }
    // Like GNU bc: with -e only, do not wait for stdin.
    if exprs.is_empty() {
        bc.run_lines(&mut io::stdin().lock());
    }
    let _ = bc.out.flush();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn expr(a: &[&str]) -> (String, i32) {
        let v: Vec<String> = a.iter().map(|s| s.to_string()).collect();
        match expr_eval(&v) {
            Ok(r) => (r.text(), r.is_null() as i32),
            Err(e) => (e, 2),
        }
    }

    #[test]
    fn expr_cases() {
        assert_eq!(expr(&["6", "*", "7"]), ("42".into(), 0));
        assert_eq!(expr(&["10", "/", "3"]).0, "3");
        assert_eq!(expr(&["10", "%", "3"]).0, "1");
        assert_eq!(expr(&["5", "-", "7"]).0, "-2");
        assert_eq!(expr(&["(", "1", "+", "2", ")", "*", "3"]).0, "9");
        assert_eq!(expr(&["abc", ":", "a\\(.\\)"]).0, "b");
        assert_eq!(expr(&["abc", ":", "ab"]).0, "2");
        assert_eq!(expr(&["abc", ":", "x"]), ("0".into(), 1));
        assert_eq!(expr(&["length", "hello"]).0, "5");
        assert_eq!(expr(&["substr", "hello", "2", "3"]).0, "ell");
        assert_eq!(expr(&["index", "hello", "l"]).0, "3");
        assert_eq!(expr(&["match", "hello", "h.l"]).0, "3");
        assert_eq!(expr(&["1", "<", "2"]).0, "1");
        assert_eq!(expr(&["10", "<", "9"]), ("0".into(), 1));
        assert_eq!(expr(&["abc", "<", "abd"]).0, "1");
        assert_eq!(expr(&["0", "|", "5"]).0, "5");
        assert_eq!(expr(&["", "|", "0"]), ("0".into(), 1));
        assert_eq!(expr(&["3", "&", "0"]), ("0".into(), 1));
        assert_eq!(expr(&["a", "+", "1"]).1, 2);
        assert_eq!(expr(&["1", "/", "0"]).1, 2);
        assert_eq!(expr(&["+", "length"]).0, "length");
        assert_eq!(expr(&["07", "+", "1"]).0, "8");
        assert_eq!(expr(&["x", "=", "x"]).0, "1");
    }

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

    fn bc_l(src: &str, mathlib: bool) -> String {
        let buf = Rc::new(RefCell::new(Vec::new()));
        let mut bc = Bc::new(mathlib, Box::new(Shared(buf.clone())));
        bc.run_lines(&mut io::Cursor::new(src.as_bytes().to_vec()));
        let s = String::from_utf8(buf.borrow().clone()).unwrap();
        s
    }

    fn bc(src: &str) -> String {
        bc_l(src, false)
    }

    #[test]
    fn bc_arithmetic() {
        assert_eq!(bc("2^10\n"), "1024\n");
        assert_eq!(bc("1+2*3\n(1+2)*3\n"), "7\n9\n");
        assert_eq!(bc("-2^2\n2^-1\n7%3\n"), "4\n0\n1\n");
        assert_eq!(bc("scale=2; 10/3\n"), "3.33\n");
        assert_eq!(bc("scale=2; 0/1; 1/1\n"), "0\n1.00\n");
        assert_eq!(bc("0.5\n-0.5\n.000\n-0\n"), ".5\n-.5\n0\n0\n");
        assert_eq!(bc("1.50*2\n0.1+0.2\n"), "3.00\n.3\n");
        assert_eq!(bc("scale=5; 2^-2\n"), ".25000\n");
        assert_eq!(bc("scale=2; 7%3\n5.5%2\nscale=0; 5.5%2\n"), ".01\n0\n1.5\n");
        assert_eq!(bc("2^200\n"), "1606938044258990275541962092341162602522202993782792835301376\n");
        assert_eq!(bc("sqrt(2)\nscale=10; sqrt(2)\nsqrt(16)\n"), "1\n1.4142135623\n4.0000000000\n");
        assert_eq!(bc("length(123.45); scale(1.230)\n"), "5\n3\n");
        assert_eq!(bc("obase=16; 255; -255; 10.5\n"), "FF\n-FF\nA.8\n");
        assert_eq!(bc("ibase=16; FF\n"), "255\n");
        assert_eq!(bc("obase=2; 10\n"), "1010\n");
        assert_eq!(bc("obase=20; 123\n"), " 06 03\n");
        assert_eq!(bc("x=3 < 4; x\n"), "1\n3\n");
        assert_eq!(bc("1==1; 2<1; !0; 1 && 0; 0 || 2\n"), "1\n0\n1\n0\n1\n");
        assert_eq!(bc("99999999999999999999 * 99999999999999999999\n"), "9999999999999999999800000000000000000001\n");
        assert_eq!(bc("scale=20; 1/7\n"), ".14285714285714285714\n");
    }

    #[test]
    fn bc_language() {
        assert_eq!(bc("x=5; x; x+=2; x; x++; x; --x\n"), "5\n7\n7\n8\n7\n");
        assert_eq!(bc("a[3]=4; a[3]+1\n"), "5\n");
        assert_eq!(bc("\"hi\\n\"\n"), "hi\\n");
        assert_eq!(bc("define f(x) { return x*2 }; f(4)\n"), "8\n");
        assert_eq!(bc("define g(x) { x }; g(1)\n"), "1\n0\n");
        assert_eq!(bc("define f(n) {\n if (n <= 1) return (1)\n return (n * f(n-1))\n}\nf(20)\n"), "2432902008176640000\n");
        assert_eq!(bc("for (i = 0; i < 3; i++) i\n"), "0\n1\n2\n");
        assert_eq!(bc("i = 0; while (i < 10) { i = i + 3; if (i > 5) break }; i\n"), "6\n");
        assert_eq!(bc("if (1 > 2) 3 else 4\n"), "4\n");
        assert_eq!(bc("define s(a[], n) { auto i, t; for (i = 0; i < n; i++) t += a[i]; return t }\nv[0]=1; v[1]=2; s(v[], 2)\n"), "3\n");
        assert_eq!(bc("x = 1; define h() { auto x; x = 9; return x }; h(); x\n"), "9\n1\n");
        assert_eq!(bc("print 1, \" and \", 2, \"\\n\"\n"), "1 and 2\n");
        assert_eq!(bc("/* comment */ 1 # another\n2\n"), "1\n2\n");
        assert_eq!(bc("3/0\n4\n"), "4\n");
        assert_eq!(bc("1\nquit\n2\n"), "1\n");
        assert_eq!(bc("1+\\\n2\n"), "3\n");
        assert_eq!(bc("last\n7; last + 1; . + 1\n"), "0\n7\n8\n9\n");
    }

    #[test]
    fn bc_mathlib() {
        assert_eq!(
            bc_l("s(1); c(1); a(1); l(2); e(1); j(1,1); e(-1); l(0.5); s(100)\n", true),
            ".84147098480789650665\n.54030230586813971740\n.78539816339744830961\n.69314718055994530941\n2.71828182845904523536\n.44005058574493351595\n.36787944117144232159\n-.69314718055994530941\n-.50636564110975879365\n"
        );
        assert_eq!(bc_l("scale=4; 4*a(1)\n10/3\n", true), "3.1412\n3.3333\n");
    }
}
