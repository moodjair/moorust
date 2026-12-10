//! Editing-core tests: a buffer plus typed keys must give the expected text and cursor.

use super::editor::{Editor, Mode};
use crate::term::Key;

/// Keys in vim notation: `<Esc>`, `<CR>`, `<BS>`, `<C-r>`, `<Up>`... everything else literal.
fn keys(s: &str) -> Vec<Key> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let name = &rest[1..end];
                let k = match name {
                    "Esc" => Some(Key::Esc),
                    "CR" => Some(Key::Enter),
                    "BS" => Some(Key::Backspace),
                    "Del" => Some(Key::Delete),
                    "Tab" => Some(Key::Tab),
                    "Up" => Some(Key::Up),
                    "Down" => Some(Key::Down),
                    "Left" => Some(Key::Left),
                    "Right" => Some(Key::Right),
                    "lt" => Some(Key::Char('<')),
                    n if n.starts_with("C-") && n.len() == 3 => Some(Key::Ctrl(n.as_bytes()[2] as char)),
                    _ => None,
                };
                if let Some(k) = k {
                    out.push(k);
                    rest = &rest[end + 1..];
                    continue;
                }
            }
        }
        out.push(Key::Char(c));
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn ed(text: &str) -> Editor {
    let mut e = Editor::new();
    e.set_text(text);
    e.rows = 10;
    e
}

fn run(text: &str, k: &str) -> Editor {
    let mut e = ed(text);
    e.feed(&keys(k));
    e
}

#[track_caller]
fn check(text: &str, k: &str, want: &str) {
    let e = run(text, k);
    assert_eq!(e.text(), want, "keys {:?} on {:?}", k, text);
}

fn cur(text: &str, k: &str) -> (usize, usize) {
    let e = run(text, k);
    (e.cy, e.cx)
}

#[test]
fn insert_commands() {
    check("", "ihello<Esc>", "hello\n");
    check("abc\n", "ax<Esc>", "axbc\n");
    check("abc\n", "AX<Esc>", "abcX\n");
    check("  abc\n", "$I-<Esc>", "  -abc\n");
    check("a\nb\n", "onew<Esc>", "a\nnew\nb\n");
    check("a\nb\n", "jOnew<Esc>", "a\nnew\nb\n");
    check("ab\n", "a<CR>x<Esc>", "a\nxb\n");
    check("abc\n", "A<BS><BS>z<Esc>", "az\n");
    check("a\nb\n", "ji<BS>X<Esc>", "aXb\n");
    check("", "3ia<Esc>", "aaa\n");
    check("x\n", "2oyo<Esc>", "x\nyo\nyo\n");
    check("foo bar\n", "A baz<C-w>qux<Esc>", "foo bar qux\n");
    assert_eq!(cur("abc\n", "A<Esc>"), (0, 2));
}

#[test]
fn empty_buffer_stays_empty() {
    check("", "i<Esc>", "");
    check("", "dd", "");
    check("a\n", "dd", "");
    let e = run("a\nb\n", "dddd");
    assert_eq!(e.text(), "");
    assert!(e.msg.contains("No lines"));
}

#[test]
fn basic_motions() {
    let t = "one two three\nfour five\n\nsix\n";
    assert_eq!(cur(t, "w"), (0, 4));
    assert_eq!(cur(t, "ww"), (0, 8));
    assert_eq!(cur(t, "3w"), (1, 0));
    assert_eq!(cur(t, "e"), (0, 2));
    assert_eq!(cur(t, "$b"), (0, 8));
    assert_eq!(cur(t, "jb"), (0, 8));
    assert_eq!(cur(t, "j$"), (1, 8));
    assert_eq!(cur(t, "$0"), (0, 0));
    assert_eq!(cur(t, "G"), (3, 0));
    assert_eq!(cur(t, "Ggg"), (0, 0));
    assert_eq!(cur(t, "2G"), (1, 0));
    assert_eq!(cur(t, ":2<CR>"), (1, 0));
    assert_eq!(cur(t, "jjw"), (3, 0));
    assert_eq!(cur(t, "}"), (2, 0));
    assert_eq!(cur(t, "G{"), (2, 0));
    assert_eq!(cur(t, "fe"), (0, 2));
    assert_eq!(cur(t, "te"), (0, 1));
    assert_eq!(cur(t, "fe;"), (0, 11));
    assert_eq!(cur(t, "2fe"), (0, 11));
    assert_eq!(cur(t, "$Fo,"), (0, 6));
    assert_eq!(cur(t, "l"), (0, 1));
    assert_eq!(cur(t, "jl3h"), (1, 0));
    assert_eq!(cur(t, "wwge"), (0, 6));
    assert_eq!(cur("a.b c\n", "W"), (0, 4));
    assert_eq!(cur("a.b c\n", "w"), (0, 1));
    assert_eq!(cur("  x\n", "$^"), (0, 2));
    assert_eq!(cur("x (a [b] c) y\n", "f(%"), (0, 10));
    assert_eq!(cur("x (a [b] c) y\n", "f)%"), (0, 2));
    assert_eq!(cur("if {\n  a\n}\n", "%"), (2, 0));
    // j/k keep the wanted column across a short line.
    assert_eq!(cur("abcdef\nab\nabcdef\n", "$jj"), (2, 5));
    assert_eq!(cur("abcdef\nab\nabcdef\n", "4ljj"), (2, 4));
    assert_eq!(cur("a\nb\nc\n", "Gma gg'a"), (2, 0));
}

#[test]
fn screen_motions() {
    let text: String = (1..=50).map(|i| format!("line {}\n", i)).collect();
    let mut e = ed(&text);
    e.rows = 10;
    e.feed(&keys("L"));
    assert_eq!(e.cy, 9);
    e.feed(&keys("H"));
    assert_eq!(e.cy, 0);
    e.feed(&keys("M"));
    assert_eq!(e.cy, 4);
    e.feed(&keys("<C-f>"));
    assert_eq!(e.top, 8);
    assert_eq!(e.cy, 8);
    e.feed(&keys("<C-d>"));
    assert_eq!(e.cy, 13);
    e.feed(&keys("<C-u>"));
    assert_eq!(e.cy, 8);
    e.feed(&keys("<C-b>"));
    assert_eq!(e.top, 0);
}

#[test]
fn operators_and_counts() {
    let t = "one two three four\n";
    check(t, "dw", "two three four\n");
    check(t, "d2w", "three four\n");
    check(t, "2dw", "three four\n");
    check(t, "wd$", "one \n");
    check(t, "wD", "one \n");
    check(t, "x", "ne two three four\n");
    check(t, "3x", " two three four\n");
    check(t, "$X", "one two three for\n");
    check(t, "de", " two three four\n");
    check(t, "wdb", "two three four\n");
    check(t, "dtr", "ree four\n");
    check(t, "dfr", "ee four\n");
    check(t, "cwONE<Esc>", "ONE two three four\n");
    check(t, "c2wX<Esc>", "X three four\n");
    check(t, "wCend<Esc>", "one end\n");
    check(t, "sZ<Esc>", "Zne two three four\n");
    check("a\nb\nc\nd\n", "dd", "b\nc\nd\n");
    check("a\nb\nc\nd\n", "3dd", "d\n");
    check("a\nb\nc\nd\n", "jdj", "a\nd\n");
    check("a\nb\nc\nd\n", "Gdk", "a\nb\n");
    check("a\nb\nc\nd\n", "jdG", "a\n");
    check("a\nb\nc\nd\n", "Gdgg", "");
    check("a\nb\n", "ccnew<Esc>", "new\nb\n");
    check("a\nb\n", "Snew<Esc>", "new\nb\n");
    // `dw` on the last word of a line does not join lines.
    check("foo bar\nbaz\n", "wdw", "foo \nbaz\n");
    check("ab\n", "lx", "a\n");
    // `d}` from the start of a paragraph is linewise.
    check("a\nb\n\nc\n", "d}", "\nc\n");
    check("abc\n", "~~", "ABc\n");
    check("abc\n", "3~", "ABC\n");
    check("hello world\n", "gUiw", "HELLO world\n");
    check("Hello\n", "g~~", "hELLO\n");
    check("HeLLo\n", "guu", "hello\n");
    check("abc\n", "rx", "xbc\n");
    check("abc\n", "2rx", "xxc\n");
    check("abc\n", "lr<CR>", "a\nc\n");
    check("abc\n", "Rxy<Esc>", "xyc\n");
    check("abc\n", "lRxyz<Esc>", "axyz\n");
    check("abc\n", "Rxy<BS><BS><Esc>", "abc\n");
}

#[test]
fn yank_put_and_registers() {
    check("a\nb\n", "yyp", "a\na\nb\n");
    check("a\nb\n", "yyP", "a\na\nb\n");
    check("a\nb\n", "yy3p", "a\na\na\na\nb\n");
    check("a\nb\n", "ddp", "b\na\n");
    check("one two\n", "ywP", "one one two\n");
    check("one two\n", "yw$p", "one twoone \n");
    check("abc\n", "xp", "bac\n");
    check("a\nb\nc\n", "\"ayyj\"byy\"ap\"bp", "a\nb\na\nb\nc\n");
    check("a\nb\n", "\"ayyj\"Ayy\"ap", "a\nb\na\nb\n");
    // Deleting into the black hole keeps the unnamed register.
    check("a\nb\n", "yyj\"_ddP", "a\na\n");
    let e = run("1\n2\n3\n4\n", "3yy");
    assert_eq!(e.msg, "3 lines yanked");
    check("ab\ncd\n", "lvjy$p", "abb\ncd\ncd\n");
}

#[test]
fn join_shift_and_dot() {
    check("a\n  b\nc\n", "J", "a b\nc\n");
    check("a\nb\nc\n", "3J", "a b c\n");
    check("a\nb\n", "gJ", "ab\n");
    check("a\n", ">>", "\ta\n");
    check("\t\ta\n", "<<", "\ta\n");
    check("a\nb\n", "2>>", "\ta\n\tb\n");
    check("a\nb\nc\n", ">j", "\ta\n\tb\nc\n");
    check("one two three\n", "dw.", "three\n");
    check("a\nb\nc\nd\n", "dd..", "d\n");
    check("a b c d\n", "cwX<Esc>w.w.", "X X X d\n");
    check("x\ny\n", "A;<Esc>j.", "x;\ny;\n");
    check("abcdef\n", "2x.", "ef\n");
    check("abcdef\n", "2x3.", "f\n");
    check("a\nb\nc\n", "ox<Esc>j.", "a\nx\nb\nx\nc\n");
    check("a\n", "yyp>>.", "a\n\t\ta\n");
    check("foo foo foo\n", "/foo<CR>cwbar<Esc>n.", "foo bar bar\n");
}

#[test]
fn undo_redo() {
    check("abc\n", "xxu", "bc\n");
    check("abc\n", "xxuu", "abc\n");
    check("abc\n", "xxuu<C-r>", "bc\n");
    check("abc\n", "xxuu<C-r><C-r>", "c\n");
    check("abc\n", "ihello <Esc>u", "abc\n");
    check("abc\n", "cwx<Esc>u", "abc\n");
    check("a\nb\n", "ddpu", "b\n");
    check("abc\n", "xx2u", "abc\n");
    let e = run("abc\n", "xu");
    assert!(!e.modified());
    let e = run("abc\n", "u");
    assert_eq!(e.msg, "Already at oldest change");
    // A new change after undo drops the redo history.
    check("abc\n", "xuxx<C-r>", "c\n");
    let e = run("a\nb\n", "ddu");
    assert_eq!((e.cy, e.text().as_str()), (0, "a\nb\n"));
}

#[test]
fn search() {
    let t = "alpha\nbeta\ngamma alpha\n";
    assert_eq!(cur(t, "/alpha<CR>"), (2, 6));
    assert_eq!(cur(t, "/alpha<CR>n"), (0, 0));
    assert_eq!(cur(t, "/alpha<CR>nN"), (2, 6));
    assert_eq!(cur(t, "?gam<CR>"), (2, 0));
    assert_eq!(cur(t, "/^b<CR>"), (1, 0));
    assert_eq!(cur(t, "j/a$<CR>"), (1, 3));
    assert_eq!(cur(t, "/g.m<CR>"), (2, 0));
    assert_eq!(cur(t, "*"), (2, 6));
    assert_eq!(cur(t, "G$#"), (0, 0));
    let e = run(t, "/zzz<CR>");
    assert_eq!(e.msg, "E486: Pattern not found: zzz");
    assert!(e.msg_err);
    let e = run(t, "G$/alpha<CR>");
    assert_eq!((e.cy, e.cx), (0, 0));
    assert!(e.msg.contains("hit BOTTOM"));
    check(t, "d/gam<CR>", "gamma alpha\n");
    // ignorecase / smartcase
    assert_eq!(cur("x\nAbc\n", ":set ic<CR>/abc<CR>"), (1, 0));
    assert_eq!(cur("abc ABC\n", ":set ic scs<CR>/ABC<CR>"), (0, 4));
    assert_eq!(cur("x\nAbc\n", "/\\cabc<CR>"), (1, 0));
    // Command-line history and Backspace on an empty line cancels.
    assert_eq!(cur(t, "/beta<CR>gg/<Up><CR>"), (1, 0));
    let e = run(t, "/<BS>");
    assert_eq!(e.mode, Mode::Normal);
}

#[test]
fn substitute() {
    check("a a\na\n", ":s/a/b/<CR>", "b a\na\n");
    check("a a\na\n", ":s/a/b/g<CR>", "b b\na\n");
    check("a a\na\n", ":%s/a/b/g<CR>", "b b\nb\n");
    check("a a\na\nx\n", ":%s/a/b/<CR>", "b a\nb\nx\n");
    check("foo\nbar\nbaz\n", ":2,3s/^/# /<CR>", "foo\n# bar\n# baz\n");
    check("key=value\n", ":s/\\(.*\\)=\\(.*\\)/\\2=\\1/<CR>", "value=key\n");
    check("hello\n", ":s/l\\+/[&]/<CR>", "he[ll]o\n");
    check("a,b\n", ":s/,/\\r/<CR>", "a\nb\n");
    check("path/to\n", ":s#/#::#<CR>", "path::to\n");
    check("hello\n", ":s/hello/\\u&/<CR>", "Hello\n");
    check("abc\n", ":s/x*/-/g<CR>", "-a-b-c-\n");
    check("a a\n", ":s/A/b/gi<CR>", "b b\n");
    check("a\nb\n", ":%s/$/;/<CR>", "a;\nb;\n");
    // Confirm: yes, no, then all.
    check("a a a a\n", ":s/a/b/gc<CR>ynyy", "b a b b\n");
    check("a\na\na\n", ":%s/a/b/c<CR>nq", "a\na\na\n");
    check("a\na\na\n", ":%s/a/b/c<CR>na", "a\nb\nb\n");
    check("a a\n", ":s/a/b/gc<CR>l", "b a\n");
    let e = run("x\n", ":s/q/r/<CR>");
    assert_eq!(e.msg, "E486: Pattern not found: q");
    check("aaa\n", ":s/a/b/<CR>:s<CR>", "bba\n");
    check("a\na\n", ":s/a/b/<CR>j&", "b\nb\n");
    check("a\nb\n", ":%s/a/b/<CR>u", "a\nb\n");
    let e = run("a\na\na\n", ":%s/a/b/<CR>");
    assert_eq!(e.msg, "3 substitutions on 3 lines");
}

#[test]
fn visual_mode() {
    check("one two\n", "vey", "one two\n");
    check("one two\n", "ved", " two\n");
    check("one two\n", "wvex", "one \n");
    check("one two\n", "vecX<Esc>", "X two\n");
    check("a\nb\nc\n", "Vjd", "c\n");
    check("a\nb\nc\n", "Vjyjjp", "a\nb\nc\na\nb\n");
    check("a\nb\nc\n", "Vj>", "\ta\n\tb\nc\n");
    check("\ta\n\tb\n", "Vj<lt>", "a\nb\n");
    check("abc\n", "vl~", "ABc\n");
    check("abc\n", "vlU", "ABc\n");
    check("ab\ncd\n", "lvjd", "a\n");
    check("ab\ncd\n", "lvjhd", "ad\n");
    check("abc\n", "lvd", "ac\n");
    check("abc\n", "vlrx", "xxc\n");
    check("a\nb\nc\n", "VjJ", "a b\nc\n");
    check("one two\n", "viwd", " two\n");
    check("one two\n", "yiwwviwp", "one one\n");
    check("a\nb\nc\nd\n", "Vj:s/$/!/<CR>", "a!\nb!\nc\nd\n");
    let e = run("abc\n", "v<Esc>");
    assert_eq!(e.mode, Mode::Normal);
    // Reselect with gv.
    check("abc\nd\n", "vl<Esc>gvd", "c\nd\n");
}

#[test]
fn text_objects() {
    check("call(a, b)\n", "f(ldi(", "call()\n");
    check("call(a, b)\n", "f(lda(", "call\n");
    check("call(a, b)\n", "f(lci(x<Esc>", "call(x)\n");
    check("say \"hi there\" now\n", "fhdi\"", "say \"\" now\n");
    check("say \"hi there\" now\n", "fhda\"", "say now\n");
    check("say \"hi\"\n", "ci\"yo<Esc>", "say \"yo\"\n");
    check("one two three\n", "wdaw", "one three\n");
    check("one two three\n", "wdiw", "one  three\n");
    check("f {\n  a;\n  b;\n}\n", "jdi{", "f {\n}\n");
    check("f {\n  a;\n}\n", "jda{", "f \n");
    check("x [1, [2]] y\n", "f2di[", "x [1, []] y\n");
    check("a\nb\n\nc\n", "dap", "c\n");
    check("a\nb\n\nc\n", "dip", "\nc\n");
}

#[test]
fn ex_commands() {
    check("a\nb\nc\n", ":2d<CR>", "a\nc\n");
    check("a\nb\nc\n", ":1,2d<CR>", "c\n");
    check("a\nb\nc\n", ":%d<CR>", "");
    check("a\nb\nc\n", ":2,$d<CR>", "a\n");
    check("a\nb\nc\n", ":.,+1d<CR>", "c\n");
    check("a\nb\nc\n", ":1m$<CR>", "b\nc\na\n");
    check("a\nb\nc\n", ":3m0<CR>", "c\na\nb\n");
    check("a\nb\n", ":1t.<CR>", "a\na\nb\n");
    check("a\nb\nc\n", ":%j<CR>", "a b c\n");
    check("a\nx1\nb\nx2\n", ":g/x/d<CR>", "a\nb\n");
    check("a\nx1\nb\nx2\n", ":v/x/d<CR>", "x1\nx2\n");
    check("a=1\nb=2\n", ":g/=/s/=/: /<CR>", "a: 1\nb: 2\n");
    check("a\nb\n", ":%norm A;<CR>", "a;\nb;\n");
    check("a\nb\n", ":2>><CR>", "a\n\t\tb\n");
    check("c\nb\na\n", ":%!sort<CR>", "a\nb\nc\n");
    check("a\n", ":r !echo hi<CR>", "a\nhi\n");
    check("a\nb\n", "yy:2pu<CR>", "a\nb\na\n");
    let e = run("a\n", ":bogus<CR>");
    assert_eq!(e.msg, "E492: Not an editor command: bogus");
    let e = run("a\n", ":set nu<CR>");
    assert!(e.opts.number);
    let e = run("a\n", ":set nu<CR>:set nonu<CR>");
    assert!(!e.opts.number);
    let e = run("a\n", ":set ts=4 sw=2 et<CR>>>");
    assert_eq!(e.text(), "  a\n");
    let e = run("a\n", ":set foo<CR>");
    assert_eq!(e.msg, "E518: Unknown option: foo");
    let e = run("a\n", ":set ic?<CR>");
    assert_eq!(e.msg.trim(), "noignorecase");
}

#[test]
fn quitting_rules() {
    let e = run("a\n", "x:q<CR>");
    assert!(!e.quit);
    assert_eq!(e.msg, "E37: No write since last change (add ! to override)");
    let e = run("a\n", "x:q!<CR>");
    assert!(e.quit);
    let e = run("a\n", ":q<CR>");
    assert!(e.quit);
    let e = run("a\n", "ZQ");
    assert!(e.quit);
    let e = run("a\n", "x:w<CR>");
    assert_eq!(e.msg, "E32: No file name");
    let e = run("a\n", "<C-c>");
    assert!(e.msg.contains(":q!"));
}

fn tempdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("moorust-vi-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn files_write_and_read() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempdir("files");
    let p = d.join("conf");
    std::fs::write(&p, "one\ntwo").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    let path = p.to_str().unwrap();
    let mut e = Editor::new();
    e.open(path).unwrap();
    assert!(e.msg.contains("[noeol]"), "{}", e.msg);
    assert!(e.msg.ends_with("2L, 7B"), "{}", e.msg);
    e.feed(&keys("Azero<Esc>:wq<CR>"));
    assert!(e.quit);
    // No trailing newline stays that way; permissions are kept.
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "onezero\ntwo");
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
    assert!(e.msg.contains("written"), "{}", e.msg);

    // Invalid UTF-8 and CRLF survive an edit byte for byte.
    let q = d.join("latin");
    std::fs::write(&q, b"caf\xe9\r\nx\r\n").unwrap();
    let mut e = Editor::new();
    e.open(q.to_str().unwrap()).unwrap();
    assert!(e.msg.contains("[dos]"));
    e.feed(&keys("jAy<Esc>:w<CR>"));
    assert_eq!(std::fs::read(&q).unwrap(), b"caf\xe9\r\nxy\r\n");

    // A symlink is followed, not replaced.
    let link = d.join("link");
    std::os::unix::fs::symlink(&p, &link).unwrap();
    let mut e = Editor::new();
    e.open(link.to_str().unwrap()).unwrap();
    e.feed(&keys("ggdd:w<CR>"));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");

    // New file, :w FILE refusing to clobber, :r, :e!
    let n = d.join("new.txt");
    let mut e = Editor::new();
    e.open(n.to_str().unwrap()).unwrap();
    assert!(e.msg.ends_with("[New]"));
    e.feed(&keys("ihi<Esc>:w<CR>"));
    assert!(e.msg.contains("[New] 1L, 3B written"), "{}", e.msg);
    assert_eq!(std::fs::read_to_string(&n).unwrap(), "hi\n");
    e.ex(&format!("w {}", path));
    assert_eq!(e.msg, "E13: File exists (add ! to override)");
    e.ex(&format!("r {}", path));
    assert_eq!(e.text(), "hi\ntwo\n");
    e.feed(&keys(":e<CR>"));
    assert!(e.msg.starts_with("E37"));
    e.feed(&keys(":e!<CR>"));
    assert_eq!(e.text(), "hi\n");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn readonly_file_warns() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        return; // root may write anything, so nothing is read-only
    }
    let d = tempdir("ro");
    let p = d.join("ro");
    std::fs::write(&p, "x\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    let mut e = Editor::new();
    e.open(p.to_str().unwrap()).unwrap();
    assert!(e.readonly && e.msg.contains("[readonly]"));
    e.feed(&keys("x"));
    assert!(e.msg.starts_with("W10"));
    e.feed(&keys(":w<CR>"));
    assert_eq!(e.msg, "E45: 'readonly' option is set (add ! to override)");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn rendering() {
    let mut e = ed("a\tb\nwide 日本\n");
    let (rows, cursor) = e.render(20, 5);
    assert_eq!(rows.len(), 5);
    assert!(rows[0].starts_with("a       b"), "{:?}", rows[0]);
    assert!(rows[1].contains("日本"));
    assert!(rows[2].contains('~'));
    assert_eq!(cursor, (1, 1));
    e.feed(&keys("jA<Esc>"));
    let (rows, cursor) = e.render(40, 5);
    assert_eq!(cursor, (2, 8));
    assert!(rows[4].contains("2,7-8"), "{:?}", rows[4]);
    // Long lines scroll sideways.
    let mut e = ed(&format!("{}END\n", "x".repeat(100)));
    e.feed(&keys("$"));
    let (rows, cursor) = e.render(40, 5);
    assert!(rows[0].contains("END"));
    assert!(cursor.1 <= 40);
    e.feed(&keys("i"));
    let (rows, _) = e.render(40, 5);
    assert!(rows[4].contains("-- INSERT --"));
}
