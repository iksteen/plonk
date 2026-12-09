//! Markdown rendering: GitHub-flavoured extensions, highlighted code blocks,
//! repository-relative links, and sanitised output.

use std::borrow::Cow;
use std::collections::HashMap;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};

use crate::highlight;

/// Where relative links inside a document should point.
pub struct LinkBase {
    /// URL prefix of the repository, e.g. `/group/project`.
    pub repo_url: String,
    /// Directory (URL-encoded, no leading/trailing slash) that contains the document.
    pub dir: String,
    /// Query string to carry the revision, e.g. `?h=main` or empty.
    pub qs: String,
}

pub fn render(src: &str, base: &LinkBase) -> String {
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let parser = Parser::new_ext(src, opts);

    let mut events: Vec<Event> = Vec::new();
    let mut code: Option<(String, Option<String>)> = None;
    let mut heading: Option<(usize, String)> = None;
    let mut slugs: HashMap<String, usize> = HashMap::new();

    for ev in parser {
        if let Some((buf, lang)) = code.as_mut() {
            match ev {
                Event::Text(t) => buf.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let syntax = lang.as_deref().and_then(highlight::syntax_for_token);
                    let html = highlight::highlight(buf, syntax);
                    events.push(Event::Html(CowStr::from(format!(
                        "<pre class=\"hl\"><code>{html}</code></pre>\n"
                    ))));
                    code = None;
                }
                _ => {}
            }
            continue;
        }
        match ev {
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(l) if !l.is_empty() => Some(l.into_string()),
                    _ => None,
                };
                code = Some((String::new(), lang));
            }
            Event::Start(Tag::Heading { id: None, .. }) => {
                heading = Some((events.len(), String::new()));
                events.push(ev);
            }
            Event::Text(ref t) | Event::Code(ref t) if heading.is_some() => {
                heading.as_mut().unwrap().1.push_str(t);
                events.push(ev);
            }
            Event::End(TagEnd::Heading(_)) if heading.is_some() => {
                let (idx, text) = heading.take().unwrap();
                let mut slug = slugify(&text);
                let n = slugs.entry(slug.clone()).or_insert(0);
                if *n > 0 {
                    slug = format!("{slug}-{n}");
                }
                *n += 1;
                if let Event::Start(Tag::Heading { id, .. }) = &mut events[idx] {
                    *id = Some(CowStr::from(slug));
                }
                events.push(ev);
            }
            other => events.push(other),
        }
    }

    let mut html = String::with_capacity(src.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut html, events.into_iter());
    sanitize(&html, base)
}

/// GitHub-style heading anchors.
fn slugify(s: &str) -> String {
    s.trim()
        .chars()
        .filter_map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                Some(c.to_lowercase().next().unwrap_or(c))
            } else if c == ' ' {
                Some('-')
            } else {
                None
            }
        })
        .collect()
}

/// Sanitise HTML (raw HTML in markdown is untrusted) and rewrite relative URLs into the repository.
fn sanitize(html: &str, base: &LinkBase) -> String {
    let repo_url = base.repo_url.clone();
    let dir = base.dir.clone();
    let qs = base.qs.clone();
    ammonia::Builder::default()
        .add_generic_attributes(["id", "class", "align"])
        .add_tags(["input"])
        .add_tag_attributes("input", ["type", "checked", "disabled"])
        .add_tag_attributes("th", ["style"])
        .add_tag_attributes("td", ["style"])
        .filter_style_properties(["text-align"].into_iter().collect())
        .link_rel(Some("noopener noreferrer nofollow"))
        .attribute_filter(move |element, attribute, value| {
            match (element, attribute) {
                (_, "id") => Some(Cow::Owned(format!("md-{value}"))),
                ("input", "type") => (value == "checkbox").then_some(Cow::Borrowed(value)),
                ("a", "href") => Some(rewrite(value, &repo_url, &dir, &qs, "tree")),
                ("img", "src") => Some(rewrite(value, &repo_url, &dir, &qs, "raw")),
                _ => Some(Cow::Borrowed(value)),
            }
        })
        .clean(html)
        .to_string()
}

fn rewrite<'a>(url: &'a str, repo_url: &str, dir: &str, qs: &str, action: &str) -> Cow<'a, str> {
    if let Some(frag) = url.strip_prefix('#') {
        return Cow::Owned(format!("#md-{frag}"));
    }
    if url.is_empty() || url.starts_with("//") || has_scheme(url) {
        return Cow::Borrowed(url);
    }
    let (path, frag) = match url.find('#') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    };
    let path = path.split('?').next().unwrap_or("");
    let mut parts: Vec<&str> = Vec::new();
    if !path.starts_with('/') {
        parts.extend(dir.split('/').filter(|s| !s.is_empty()));
    }
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let frag = if frag.len() > 1 && action == "tree" {
        format!("#md-{}", &frag[1..])
    } else {
        String::new()
    };
    Cow::Owned(format!("{repo_url}/{action}/{}{qs}{frag}", parts.join("/")))
}

fn has_scheme(url: &str) -> bool {
    match url.find(':') {
        Some(i) => {
            let scheme = &url[..i];
            !scheme.is_empty()
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
                && url.find(['/', '?', '#']).is_none_or(|j| j > i)
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> LinkBase {
        LinkBase { repo_url: "/r".into(), dir: "docs".into(), qs: "?h=main".into() }
    }

    #[test]
    fn links() {
        let html = render("[a](guide.md#x) [b](../README.md) [c](https://e.com) [d](#top) ![i](img/x.png)", &base());
        assert!(html.contains("href=\"/r/tree/docs/guide.md?h=main#md-x\""), "{html}");
        assert!(html.contains("href=\"/r/tree/README.md?h=main\""), "{html}");
        assert!(html.contains("href=\"https://e.com\""), "{html}");
        assert!(html.contains("href=\"#md-top\""), "{html}");
        assert!(html.contains("src=\"/r/raw/docs/img/x.png?h=main\""), "{html}");
    }

    #[test]
    fn sanitizes_and_highlights() {
        let html = render("# Hello World\n<script>alert(1)</script><img src=x onerror=alert(1)>\n\n```rust\nfn main() {}\n```\n", &base());
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("onerror"), "{html}");
        assert!(html.contains("id=\"md-hello-world\""), "{html}");
        assert!(html.contains("class=\"h-"), "{html}");
    }
}
