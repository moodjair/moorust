//! Small line-based syntax highlighter for the editor.

pub const PLAIN: u8 = 0;
pub const COMMENT: u8 = 1;
pub const STRING: u8 = 2;
pub const NUMBER: u8 = 3;
pub const KEYWORD: u8 = 4;
pub const NAME: u8 = 5;

pub fn color(class: u8) -> &'static str {
    match class {
        COMMENT => "\x1b[36m",
        STRING => "\x1b[33m",
        NUMBER => "\x1b[35m",
        KEYWORD => "\x1b[1;32m",
        NAME => "\x1b[1;34m",
        _ => "",
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Lang {
    None,
    Rust,
    C,
    Shell,
    Python,
    Conf,
    Json,
    Markdown,
}

pub fn detect(path: &str, first_line: &str) -> Lang {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map_or("", |x| x.1);
    match ext {
        "rs" => Lang::Rust,
        "c" | "h" | "cc" | "cpp" | "hpp" | "js" | "ts" | "go" | "java" => Lang::C,
        "sh" | "bash" => Lang::Shell,
        "py" => Lang::Python,
        "toml" | "conf" | "ini" | "cfg" | "yaml" | "yml" | "env" => Lang::Conf,
        "json" => Lang::Json,
        "md" => Lang::Markdown,
        _ if first_line.starts_with("#!") && first_line.contains("python") => Lang::Python,
        _ if first_line.starts_with("#!") && first_line.contains("sh") => Lang::Shell,
        _ if matches!(name, ".profile" | ".bashrc" | "profile" | "rc") => Lang::Shell,
        _ if path.starts_with("/etc/") => Lang::Conf,
        _ => Lang::None,
    }
}

fn keywords(lang: Lang) -> &'static str {
    match lang {
        Lang::Rust => "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while",
        Lang::C => "auto bool break case catch char class const continue default defer delete do double else enum export extern false float for func function go goto if import int interface let long new null package private public return short signed sizeof static struct switch this throw true try typedef union unsigned var void volatile while",
        Lang::Shell => "if then else elif fi for while until do done case esac in function select return break continue exit export local readonly set unset shift source echo read cd test",
        Lang::Python => "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield self",
        Lang::Json => "true false null",
        _ => "",
    }
}

/// Class of every character in `line`. `in_block` carries a block comment,
/// triple-quoted string or fenced code block over to the next line.
pub fn highlight(lang: Lang, line: &[char], in_block: &mut bool) -> Vec<u8> {
    let n = line.len();
    let mut out = vec![PLAIN; n];
    let at = |i: usize, s: &str| s.chars().enumerate().all(|(k, c)| line.get(i + k) == Some(&c));
    let first = line.iter().position(|c| !c.is_whitespace()).unwrap_or(n);

    match lang {
        Lang::None => return out,
        Lang::Markdown => {
            if at(first, "```") {
                *in_block = !*in_block;
                out.fill(STRING);
            } else if *in_block {
                out.fill(STRING);
            } else if at(0, "#") {
                out.fill(NAME);
            } else {
                let mut code = false;
                for i in 0..n {
                    let tick = line[i] == '`';
                    if code || tick {
                        out[i] = STRING;
                    }
                    code ^= tick;
                }
            }
            return out;
        }
        Lang::Conf => {
            if first < n && matches!(line[first], '#' | ';') {
                out.fill(COMMENT);
                return out;
            }
            if first < n && line[first] == '[' {
                out.fill(NAME);
                return out;
            }
            if let Some(eq) = line.iter().position(|&c| c == '=' || c == ':') {
                out[..eq].fill(NAME);
            }
        }
        _ => {}
    }

    // Opening and closing marks of the construct that may span lines.
    let block = match lang {
        Lang::Rust | Lang::C => Some(("/*", "*/", COMMENT)),
        Lang::Python => Some(("\"\"\"", "\"\"\"", STRING)),
        _ => None,
    };
    let mut i = 0;
    while i < n {
        let c = line[i];
        if let Some((open, close, class)) = block {
            if *in_block || at(i, open) {
                let mut j = if *in_block { i } else { i + open.len() };
                *in_block = true;
                while j < n && !at(j, close) {
                    j += 1;
                }
                if j < n {
                    j += close.len();
                    *in_block = false;
                }
                out[i..j.min(n)].fill(class);
                i = j;
                continue;
            }
        }
        let comment = match lang {
            Lang::Rust | Lang::C => at(i, "//"),
            Lang::Shell | Lang::Python | Lang::Conf => {
                c == '#' && (i == 0 || line[i - 1].is_whitespace())
            }
            _ => false,
        };
        if comment {
            out[i..].fill(COMMENT);
            break;
        }
        // In Rust a lone apostrophe is a lifetime, not the start of a string.
        let quote = match c {
            '"' => true,
            '\'' if lang == Lang::Rust => {
                line.get(i + 1) == Some(&'\\') || line.get(i + 2) == Some(&'\'')
            }
            '\'' => matches!(lang, Lang::C | Lang::Shell | Lang::Python | Lang::Conf),
            _ => false,
        };
        if quote {
            let mut j = i + 1;
            while j < n && line[j] != c {
                j += if line[j] == '\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(n);
            out[i..end].fill(STRING);
            i = end;
            continue;
        }
        if lang == Lang::Shell && c == '$' {
            let mut j = i + 1;
            while j < n && (line[j].is_alphanumeric() || "_{}?#@".contains(line[j])) {
                j += 1;
            }
            out[i..j].fill(NAME);
            i = j;
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            let mut j = i;
            while j < n && (line[j].is_alphanumeric() || line[j] == '_') {
                j += 1;
            }
            let word: String = line[i..j].iter().collect();
            if c.is_ascii_digit() {
                out[i..j].fill(NUMBER);
            } else if keywords(lang).split(' ').any(|k| k == word) {
                out[i..j].fill(KEYWORD);
            } else if lang == Lang::Rust && c.is_uppercase() {
                out[i..j].fill(NAME);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lang: Lang, s: &str, block: &mut bool) -> String {
        let l: Vec<char> = s.chars().collect();
        highlight(lang, &l, block)
            .iter()
            .map(|c| char::from(b'0' + c))
            .collect()
    }

    #[test]
    fn classes_and_block_state() {
        let mut b = false;
        assert_eq!(run(Lang::Rust, "fn a<'x>() // c", &mut b), "440000000001111");
        assert_eq!(run(Lang::Rust, "x /* y", &mut b), "001111");
        assert!(b);
        assert_eq!(run(Lang::Rust, "z */ 12", &mut b), "1111033");
        assert!(!b);
        assert_eq!(run(Lang::Shell, "a=$# \"#\"", &mut b), "00550222");
        assert_eq!(run(Lang::C, "\"a\\", &mut b), "222");
    }
}
