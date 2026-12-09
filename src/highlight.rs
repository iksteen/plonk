//! Syntax highlighting via syntect with bat's extended syntax set.

use std::sync::LazyLock;

use syntect::html::{ClassStyle, ClassedHTMLGenerator, css_for_theme_with_class_style};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

use crate::util::escape_into;

const CLASS_STYLE: ClassStyle = ClassStyle::SpacedPrefixed { prefix: "h-" };

/// Files larger than this are shown without highlighting.
pub const MAX_HIGHLIGHT_BYTES: usize = 1024 * 1024;
/// Lines longer than this (minified code) disable highlighting: regex engines crawl on them.
const MAX_LINE_LEN: usize = 4096;

pub static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Load syntax definitions eagerly (call at startup so the first request is not slow).
pub fn warm_up() {
    LazyLock::force(&SYNTAXES);
}

/// Find a syntax for a file name, falling back to the first line (shebangs, modelines).
pub fn syntax_for(filename: &str, first_line: &str) -> Option<&'static SyntaxReference> {
    let ss = &*SYNTAXES;
    let ext = filename.rsplit_once('.').map(|(_, e)| e);
    ss.find_syntax_by_extension(filename)
        .or_else(|| ext.and_then(|e| ss.find_syntax_by_extension(e)))
        .or_else(|| ext.and_then(|e| ss.find_syntax_by_extension(&e.to_ascii_lowercase())))
        .or_else(|| ss.find_syntax_by_first_line(first_line))
        .filter(|s| s.name != "Plain Text")
}

/// Find a syntax by a markdown fence token such as `rust`, `py` or `c++`.
pub fn syntax_for_token(token: &str) -> Option<&'static SyntaxReference> {
    let ss = &*SYNTAXES;
    let token = token.split([',', ' ', '{']).next().unwrap_or("").trim();
    if token.is_empty() {
        return None;
    }
    ss.find_syntax_by_token(token)
        .or_else(|| ss.find_syntax_by_token(&token.to_ascii_lowercase()))
        .filter(|s| s.name != "Plain Text")
}

/// Should we attempt to highlight this text at all?
pub fn worth_highlighting(code: &str) -> bool {
    code.len() <= MAX_HIGHLIGHT_BYTES && code.lines().all(|l| l.len() <= MAX_LINE_LEN)
}

/// Highlight `code` to HTML spans (no wrapper element). Falls back to escaped text.
pub fn highlight(code: &str, syntax: Option<&SyntaxReference>) -> String {
    if let Some(syntax) = syntax.filter(|_| worth_highlighting(code)) {
        let mut g = ClassedHTMLGenerator::new_with_class_style(syntax, &SYNTAXES, CLASS_STYLE);
        let ok = LinesWithEndings::from(code).all(|line| g.parse_html_for_line_which_includes_newline(line).is_ok());
        if ok {
            return g.finalize();
        }
    }
    let mut out = String::with_capacity(code.len() + code.len() / 8);
    escape_into(&mut out, code);
    out
}

/// CSS for highlighted code: a light theme, and a dark one behind `prefers-color-scheme`.
pub fn css() -> String {
    use two_face::theme::EmbeddedThemeName as T;
    let themes = two_face::theme::extra();
    let light = css_for_theme_with_class_style(themes.get(T::Github), CLASS_STYLE).unwrap_or_default();
    let dark = css_for_theme_with_class_style(themes.get(T::OneHalfDark), CLASS_STYLE).unwrap_or_default();
    // The themes set page backgrounds on the root scope; we control those ourselves.
    let strip = |css: String| {
        css.lines()
            .filter(|l| !l.trim_start().starts_with("background-color"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "{}\n@media (prefers-color-scheme: dark) {{\n{}\n}}\n",
        strip(light),
        strip(dark)
    )
}
