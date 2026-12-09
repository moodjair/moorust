//! Small line-based syntax highlighter for the editor.

pub const PLAIN: u8 = 0;
pub const COMMENT: u8 = 1;
pub const STRING: u8 = 2;
pub const NUMBER: u8 = 3;
pub const KEYWORD: u8 = 4;
pub const NAME: u8 = 5;
pub const ADD: u8 = 6;
pub const DEL: u8 = 7;

pub fn color(class: u8) -> &'static str {
    match class {
        COMMENT => "\x1b[36m",
        STRING => "\x1b[33m",
        NUMBER => "\x1b[35m",
        KEYWORD => "\x1b[1;32m",
        NAME => "\x1b[1;34m",
        ADD => "\x1b[32m",
        DEL => "\x1b[31m",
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
    Html,
    Sql,
    Make,
    Docker,
    Diff,
}

pub fn detect(path: &str, first_line: &str) -> Lang {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map_or("", |x| x.1);
    match ext {
        "rs" => Lang::Rust,
        "c" | "h" | "cc" | "cpp" | "hpp" | "js" | "mjs" | "jsx" | "ts" | "tsx" | "go" | "java"
        | "cs" | "kt" | "swift" | "php" | "proto" | "scala" | "dart" | "zig" => Lang::C,
        "sh" | "bash" | "zsh" => Lang::Shell,
        "py" => Lang::Python,
        "toml" | "conf" | "ini" | "cfg" | "yaml" | "yml" | "env" | "service" | "timer"
        | "socket" | "target" | "mount" | "desktop" | "properties" | "rules" | "gitignore" => {
            Lang::Conf
        }
        "json" => Lang::Json,
        "md" | "markdown" => Lang::Markdown,
        "html" | "htm" | "xml" | "svg" | "xhtml" | "xsl" | "xsd" | "plist" => Lang::Html,
        "sql" => Lang::Sql,
        "mk" => Lang::Make,
        "diff" | "patch" => Lang::Diff,
        _ if matches!(name, "Makefile" | "makefile" | "GNUmakefile") => Lang::Make,
        _ if name == "Dockerfile" || name == "Containerfile" || name.starts_with("Dockerfile.") => {
            Lang::Docker
        }
        _ if first_line.starts_with("<?xml") || first_line.to_lowercase().starts_with("<!doctype html") => {
            Lang::Html
        }
        _ if first_line.starts_with("diff --git") || first_line.starts_with("--- a/") => Lang::Diff,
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
        Lang::Docker => "FROM RUN CMD LABEL EXPOSE ENV ADD COPY ENTRYPOINT VOLUME USER WORKDIR ARG ONBUILD STOPSIGNAL HEALTHCHECK SHELL AS MAINTAINER",
        Lang::Make => "ifeq ifneq ifdef ifndef else endif include define endef export override unexport vpath",
        Lang::Sql => "select from where insert into values update set delete create table drop alter add index view join left right inner outer full cross on as and or not null is in like between exists distinct group by order having limit offset union all case when then else end primary key foreign references default unique constraint database begin commit rollback grant revoke true false asc desc count sum avg min max",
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
        Lang::Diff => {
            let class = if at(0, "+++") || at(0, "---") || at(0, "diff ") || at(0, "index ") {
                KEYWORD
            } else if at(0, "@@") {
                NAME
            } else if line.first() == Some(&'+') {
                ADD
            } else if line.first() == Some(&'-') {
                DEL
            } else {
                PLAIN
            };
            out.fill(class);
            return out;
        }
        Lang::Html => {
            let mut i = 0;
            while i < n {
                if *in_block || at(i, "<!--") {
                    let mut j = if *in_block { i } else { i + 4 };
                    *in_block = true;
                    while j < n && !at(j, "-->") {
                        j += 1;
                    }
                    if j < n {
                        j += 3;
                        *in_block = false;
                    }
                    out[i..j.min(n)].fill(COMMENT);
                    i = j;
                } else if line[i] == '<' {
                    // The tag name, then attributes with quoted values.
                    let mut j = i + 1;
                    while j < n && line[j] != '>' {
                        if line[j] == '"' || line[j] == '\'' {
                            let q = line[j];
                            let start = j;
                            j += 1;
                            while j < n && line[j] != q {
                                j += 1;
                            }
                            let end = (j + 1).min(n);
                            out[start..end].fill(STRING);
                            j = end;
                        } else {
                            if out[j] == PLAIN {
                                out[j] = if j == i + 1 || line[j - 1] == '/' || line[j - 1].is_alphanumeric() && out[j - 1] == KEYWORD { KEYWORD } else { NAME };
                            }
                            j += 1;
                        }
                    }
                    let end = (j + 1).min(n);
                    for k in i..end {
                        if out[k] == PLAIN {
                            out[k] = KEYWORD;
                        }
                    }
                    i = end;
                } else if line[i] == '&' {
                    let mut j = i + 1;
                    while j < n && (line[j].is_alphanumeric() || line[j] == '#') {
                        j += 1;
                    }
                    if j < n && line[j] == ';' {
                        out[i..=j].fill(NUMBER);
                    }
                    i = j.max(i + 1);
                } else {
                    i += 1;
                }
            }
            return out;
        }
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

    if lang == Lang::Make && first == 0 && n > 0 && line[0] != '\t' && line[0] != '#' {
        if let Some(colon) = line.iter().position(|&c| c == ':') {
            // A target, not an assignment such as `A := b`.
            if !line[..colon].contains(&'=') && line.get(colon + 1) != Some(&'=') {
                out[..colon].fill(NAME);
            }
        }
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
            Lang::Shell | Lang::Python | Lang::Conf | Lang::Make | Lang::Docker => {
                c == '#' && (i == 0 || line[i - 1].is_whitespace())
            }
            Lang::Sql => at(i, "--"),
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
            '\'' => matches!(
                lang,
                Lang::C | Lang::Shell | Lang::Python | Lang::Conf | Lang::Sql | Lang::Make | Lang::Docker
            ),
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
        if lang == Lang::Make && c == '$' && matches!(line.get(i + 1), Some('(' | '{')) {
            let close = if line[i + 1] == '(' { ')' } else { '}' };
            let j = line[i..].iter().position(|&x| x == close).map_or(n, |p| i + p + 1);
            out[i..j].fill(NAME);
            i = j;
            continue;
        }
        if matches!(lang, Lang::Shell | Lang::Make) && c == '$' {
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
            } else if lang == Lang::Sql {
                if keywords(lang).split(' ').any(|k| k == word.to_lowercase()) {
                    out[i..j].fill(KEYWORD);
                }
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

    #[test]
    fn more_languages() {
        let mut b = false;
        assert_eq!(run(Lang::Diff, "+new", &mut b), "6666");
        assert_eq!(run(Lang::Diff, "-old", &mut b), "7777");
        assert_eq!(run(Lang::Diff, "--- a/f", &mut b), "4444444");
        assert_eq!(run(Lang::Diff, "@@ -1 +1 @@", &mut b), "55555555555");
        assert_eq!(run(Lang::Sql, "SELECT a -- x", &mut b), "4444440001111");
        assert_eq!(run(Lang::Sql, "where 'a'", &mut b), "444440222");
        assert_eq!(run(Lang::Docker, "FROM x # c", &mut b), "4444000111");
        assert_eq!(run(Lang::Make, "all: $(A)", &mut b), "555005555");
        assert_eq!(run(Lang::Make, "A := 1", &mut b), "000003");
        let html = run(Lang::Html, "<a href=\"x\">t</a>", &mut b);
        assert_eq!(html.chars().nth(8), Some('2'));
        assert_eq!(html.chars().nth(12), Some('0'));
        assert_eq!(run(Lang::Html, "<!-- c", &mut b), "111111");
        assert!(b);
        assert_eq!(run(Lang::Html, "d --> x", &mut b), "1111100");
        assert_eq!(detect("Makefile", ""), Lang::Make);
        assert_eq!(detect("x/Dockerfile", ""), Lang::Docker);
        assert_eq!(detect("a.service", ""), Lang::Conf);
        assert_eq!(detect("a.patch", ""), Lang::Diff);
        assert_eq!(detect("page.html", ""), Lang::Html);
    }
}
