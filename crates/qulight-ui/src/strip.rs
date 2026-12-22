//! Makes the assets smaller at build time. `build.rs` uses this file; the crate itself only
//! compiles it for its tests.

/// Leaves out indentation, empty lines and comments that have lines of their own. Nothing
/// inside a line is touched, so strings, regular expressions and addresses stay as written.
///
/// # Panics
///
/// On what it cannot read line by line, so the build stops instead of changing the code:
/// code after a comment on its line, a comment that starts after code and goes on over the
/// next lines, and strings over several lines (their indentation is part of the text).
pub(crate) fn strip(file: &str, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_comment = false;
    for line in text.lines().map(str::trim) {
        let comment = if in_comment {
            Some(line)
        } else {
            line.strip_prefix("/*")
        };
        if let Some(comment) = comment {
            let after = comment.split_once("*/").map(|(_, after)| after);
            assert!(
                after.is_none_or(str::is_empty),
                "{file}: code after a comment: {line}"
            );
            in_comment = after.is_none();
        } else if !line.is_empty() && !line.starts_with("//") {
            assert!(
                line.rsplit_once("/*")
                    .is_none_or(|(_, after)| after.contains("*/")),
                "{file}: a comment after code that goes on over the next line: {line}"
            );
            assert!(
                line.matches('`').count() % 2 == 0 && !line.ends_with('\\'),
                "{file}: a string over several lines: {line}"
            );
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::strip;

    #[test]
    fn leaves_out_comments_and_indentation() {
        let js =
            "/** Doc\n * more // text\n */\nif (a) {\n  // why\n\n  b(); // kept\n}\n/* one */\n";
        assert_eq!(strip("t", js), "if (a) {\nb(); // kept\n}\n");
    }

    #[test]
    fn keeps_every_line_of_code_as_written() {
        for line in [
            "const u = 'https://example.com//a  b';",
            "const s = ' // not a comment ', t = \"/* nor this */\";",
            "const t = `a  // ${b}  /* c */ `;",
            r"const r = /^\s*\/\/ +[/*]*/g;",
            "/^#\\/?/.test(x);",
            "a { background: url(//x/y.png); content: '  '; }",
            "x /* inside */ + y;",
        ] {
            assert_eq!(strip("t", &format!("  {line}\n")), format!("{line}\n"));
        }
    }

    #[test]
    #[should_panic(expected = "code after a comment")]
    fn refuses_code_after_a_comment() {
        strip("t", "/* a */ b(); /* c */");
    }

    #[test]
    #[should_panic(expected = "goes on over the next line")]
    fn refuses_a_long_comment_after_code() {
        strip("t", "a(); /* b\n// c */\nd();");
    }

    #[test]
    #[should_panic(expected = "a string over several lines")]
    fn refuses_a_template_over_several_lines() {
        strip("t", "const a = `b\n  c`;");
    }

    #[test]
    #[should_panic(expected = "a string over several lines")]
    fn refuses_a_continued_string() {
        strip("t", "const a = 'b\\\n  c';");
    }
}
