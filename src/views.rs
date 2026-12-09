//! Shared page chrome and small view helpers.

use std::sync::OnceLock;
use std::time::Instant;

use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::util;

static STYLESHEET: OnceLock<(String, String)> = OnceLock::new();

/// Build the stylesheet once; returns (url, css).
pub fn stylesheet() -> &'static (String, String) {
    STYLESHEET.get_or_init(|| {
        let css = format!("{}\n{}", include_str!("../static/style.css"), crate::highlight::css());
        let url = format!("/static/style-{:016x}.css", util::hash64(&css));
        (url, css)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Summary,
    Refs,
    Log,
    Tree,
    Commit,
    Diff,
}

/// Header information for pages inside a repository.
pub struct RepoHeader<'a> {
    pub name: &'a str,
    pub base: &'a str,
    pub description: &'a str,
    pub qs: &'a str,
    /// URL-encoded path for the log/tree tabs.
    pub path: &'a str,
    pub rev_label: Option<&'a str>,
    pub active: Tab,
    /// Local branches for the switcher, and the one currently shown.
    pub branches: &'a [String],
    pub branch: Option<&'a str>,
    /// Where the branch switcher submits to (the current page, or the log).
    pub switch_action: &'a str,
    /// `h=` to keep when searching, and the current search (`qt`, `q`).
    pub h: Option<&'a str>,
    pub search: (&'a str, &'a str),
    /// Atom feed for this page, if any.
    pub atom: Option<&'a str>,
}

pub fn page(title: &str, header: Option<RepoHeader<'_>>, body: Markup, start: Instant) -> String {
    let (css, _) = stylesheet();
    let markup = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="generator" content="plonk";
                title { (title) }
                link rel="stylesheet" href=(css);
                link rel="icon" href="/favicon.svg" type="image/svg+xml";
                @if let Some(a) = header.as_ref().and_then(|h| h.atom) {
                    link rel="alternate" type="application/atom+xml" title="Atom feed" href=(a);
                }
            }
            body {
                header.top {
                    a.logo href="/" { "plonk" }
                    @if let Some(h) = &header {
                        span.sep { "/" }
                        a.repo-name href={ (h.base) "/" } { (h.name) }
                        @if let Some(r) = h.rev_label {
                            span.rev title="current revision" { (r) }
                        }
                        @if !h.description.is_empty() {
                            span.desc { (h.description) }
                        }
                    }
                }
                @if let Some(h) = &header {
                    nav.tabs {
                        (tab(h, Tab::Summary, "summary", &format!("{}/", h.base)))
                        (tab(h, Tab::Refs, "refs", &format!("{}/refs/", h.base)))
                        (tab(h, Tab::Log, "log", &format!("{}/log/{}{}", h.base, h.path, h.qs)))
                        (tab(h, Tab::Tree, "tree", &format!("{}/tree/{}{}", h.base, h.path, h.qs)))
                        (tab(h, Tab::Commit, "commit", &format!("{}/commit/{}", h.base, h.qs)))
                        (tab(h, Tab::Diff, "diff", &format!("{}/diff/{}", h.base, h.qs)))
                        div.tools {
                            @if !h.branches.is_empty() {
                                form.switch method="get" action=(h.switch_action) {
                                    select name="h" aria-label="branch" {
                                        @if let Some(b) = h.branch {
                                            @if !h.branches.iter().any(|x| x == b) {
                                                option value=(b) selected { (b) }
                                            }
                                        }
                                        @for b in h.branches {
                                            option value=(b) selected[h.branch == Some(b.as_str())] { (b) }
                                        }
                                    }
                                    button type="submit" { "switch" }
                                }
                            }
                            form.search method="get" action={ (h.base) "/log/" (h.path) } {
                                @if let Some(v) = h.h { input type="hidden" name="h" value=(v); }
                                select name="qt" aria-label="search in" {
                                    @for (v, l) in [("grep", "message"), ("author", "author"), ("committer", "committer"), ("range", "range")] {
                                        option value=(v) selected[h.search.0 == v] { (l) }
                                    }
                                }
                                input type="search" name="q" value=(h.search.1) placeholder="search log" aria-label="search";
                                button type="submit" { "search" }
                            }
                        }
                    }
                }
                main { (body) }
                footer {
                    "plonk " (env!("CARGO_PKG_VERSION")) " · rendered in "
                    (format!("{:.2}", start.elapsed().as_secs_f64() * 1000.0)) " ms"
                }
            }
        }
    };
    markup.into_string()
}

fn tab(h: &RepoHeader<'_>, t: Tab, label: &str, href: &str) -> Markup {
    html! { a.active[h.active == t] href=(href) { (label) } }
}

pub fn error_page(status: u16, message: &str, start: Instant) -> String {
    page(
        &format!("{status} · plonk"),
        None,
        html! {
            div.error {
                h1 { (status) }
                p { (message) }
                p { a href="/" { "back to the index" } }
            }
        },
        start,
    )
}

/// Relative age with an absolute timestamp tooltip.
pub fn age(secs: i64, offset: i32) -> Markup {
    html! {
        time class=(util::age_class(secs)) title=(util::fmt_time(secs, offset)) { (util::age(secs)) }
    }
}

/// Pre-escaped HTML.
pub fn raw(s: &str) -> PreEscaped<&str> {
    PreEscaped(s)
}

/// Breadcrumb links for a path inside the tree.
pub fn breadcrumbs(base: &str, path: &[u8], qs: &str) -> Markup {
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').filter(|p| !p.is_empty()).collect();
    html! {
        div.crumbs {
            a href={ (base) "/tree/" (qs) } { "root" }
            @for (i, p) in parts.iter().enumerate() {
                span.sep { "/" }
                @let prefix = parts[..=i].join(&b'/');
                @if i + 1 == parts.len() {
                    strong { (String::from_utf8_lossy(p)) }
                } @else {
                    a href={ (base) "/tree/" (util::enc_path(&prefix)) (qs) } { (String::from_utf8_lossy(p)) }
                }
            }
        }
    }
}

/// Short hex id.
pub fn short(id: &gix::ObjectId) -> String {
    id.to_hex_with_len(10).to_string()
}
