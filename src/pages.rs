//! Request handlers: each produces a [`Resp`] from a repository and request context.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use gix::ObjectId;
use gix::bstr::ByteSlice;
use maud::{Markup, PreEscaped, html};

use crate::error::{AppError, Result};
use crate::git::{self, ChangeKind, CommitMeta, DiffLine, RefInfo, RefKind, Resolved, TextDiff, TreeEntry};
use crate::repos::{self, RepoEntry};
use crate::util::{self, Query};
use crate::views::{self, RepoHeader, Tab, age, breadcrumbs, raw, short};
use crate::{cache, highlight, markdown};

const LOG_PAGE: usize = 50;
const SUMMARY_COMMITS: usize = 10;
const SUMMARY_REFS: usize = 10;
const MAX_DIFF_LINES: usize = 20_000;
const MAX_DIFF_FILE_BYTES: usize = 2 * 1024 * 1024;

/// A response produced by a handler.
pub enum Resp {
    Html { body: String, etag: Option<String> },
    Bytes { body: Vec<u8>, ctype: String, etag: Option<String>, filename: Option<String>, compress: bool },
    NotModified(String),
}

/// Global settings that affect rendering.
pub struct Settings {
    pub clone_urls: Vec<String>,
    /// Changes on every start so cached ETags from older builds/configs are invalidated.
    pub nonce: u64,
}

pub static SETTINGS: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();

fn settings() -> &'static Settings {
    SETTINGS.get().expect("settings initialised")
}

/// Per-request context for repository pages.
pub struct Ctx<'a> {
    pub entry: &'a RepoEntry,
    pub repo: &'a gix::Repository,
    pub q: &'a Query,
    /// Decoded path within the tree (no leading slash).
    pub path: Vec<u8>,
    pub if_none_match: Option<String>,
    pub start: Instant,
    pub uri: &'a str,
    /// `scheme://host` of this request, when the summary should offer a clone URL for it.
    pub origin: Option<String>,
}

impl Ctx<'_> {
    fn base(&self) -> String {
        format!("/{}", util::enc_path(self.entry.name.as_bytes()))
    }

    /// Query string carrying the selected revision.
    fn qs(&self) -> String {
        let mut parts = Vec::new();
        if let Some(h) = self.q.get("h") {
            parts.push(format!("h={}", util::enc_query(h)));
        }
        if let Some(id) = self.q.get("id") {
            parts.push(format!("id={}", util::enc_query(id)));
        }
        if parts.is_empty() { String::new() } else { format!("?{}", parts.join("&")) }
    }

    /// Add `id=` for a specific commit while keeping `h=`.
    fn id_qs(&self, id: &ObjectId) -> String {
        match self.q.get("h") {
            Some(h) => format!("?h={}&id={id}", util::enc_query(h)),
            None => format!("?id={id}"),
        }
    }

    fn commit_id(&self) -> Result<ObjectId> {
        match self.q.get("id").or(self.q.get("h")) {
            Some(spec) => git::resolve_commit(self.repo, spec),
            None => {
                let id = self
                    .repo
                    .head_id()
                    .map_err(|_| AppError::not_found("repository is empty"))?;
                Ok(id.detach())
            }
        }
    }

    fn rev_label(&self) -> Option<String> {
        if let Some(id) = self.q.get("id") {
            return Some(id.chars().take(10).collect());
        }
        self.q.get("h").map(str::to_owned).or_else(|| git::head_branch(self.repo))
    }

    fn enc_path(&self) -> String {
        util::enc_path(&self.path)
    }

    fn page(&self, title: &str, tab: Tab, body: Markup) -> String {
        let base = self.base();
        let qs = self.qs();
        let path = self.enc_path();
        let label = self.rev_label();
        views::page(
            &format!("{title} · {}", self.entry.name),
            Some(RepoHeader {
                name: &self.entry.name,
                base: &base,
                description: &self.entry.description,
                qs: &qs,
                path: if matches!(tab, Tab::Log | Tab::Tree) { &path } else { "" },
                rev_label: label.as_deref(),
                active: tab,
            }),
            body,
            self.start,
        )
    }

    /// ETag for content fully determined by the URL and `v` (usually a commit id).
    fn etag(&self, v: &impl std::hash::Hash) -> String {
        format!("\"{:016x}\"", util::hash64(&(settings().nonce, self.uri, v)))
    }

    fn fresh(&self, etag: &str) -> bool {
        self.if_none_match.as_deref().is_some_and(|inm| inm.split(',').any(|t| t.trim() == etag))
    }
}

// ---------------------------------------------------------------------------
// Index

/// repo uid -> (when computed, newest commit time)
type LastChangeCache = Mutex<HashMap<u64, (Instant, Option<i64>)>>;
static LAST_CHANGE: LazyLock<LastChangeCache> = LazyLock::new(Default::default);

fn last_change(e: &RepoEntry) -> Option<i64> {
    if let Some((at, v)) = LAST_CHANGE.lock().unwrap().get(&e.uid)
        && at.elapsed() < Duration::from_secs(10) {
            return *v;
        }
    let v = repos::with_repo(e, git::last_change);
    LAST_CHANGE.lock().unwrap().insert(e.uid, (Instant::now(), v));
    v
}

pub fn index(start: Instant) -> Resp {
    let reg = repos::REGISTRY.load();
    let rows: Vec<(&Arc<RepoEntry>, Option<i64>)> = reg.list.iter().map(|e| (e, last_change(e))).collect();
    let show_owner = rows.iter().any(|(e, _)| !e.owner.is_empty());
    let mut section = String::new();
    let body = html! {
        @if rows.is_empty() {
            p.empty { "No repositories found." }
        } @else {
            table.list.repos {
                thead { tr {
                    th { "Name" } th { "Description" }
                    @if show_owner { th { "Owner" } }
                    th.r { "Idle" }
                } }
                tbody {
                    @for (e, t) in &rows {
                        @let dir = e.name.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                        @if dir != section {
                            ({ section = dir.to_owned(); html! {
                                tr.section { td colspan=(if show_owner { 4 } else { 3 }) { (dir) } }
                            } })
                        }
                        tr {
                            td.name { a href={ "/" (util::enc_path(e.name.as_bytes())) "/" } {
                                (e.name.rsplit_once('/').map(|(_, n)| n).unwrap_or(&e.name))
                            } }
                            td.desc { (e.description) }
                            @if show_owner { td { (e.owner) } }
                            td.r { @if let Some(t) = t { (age(*t, 0)) } @else { span.dim { "empty" } } }
                        }
                    }
                }
            }
        }
    };
    Resp::Html { body: views::page("plonk", None, body, start), etag: None }
}

// ---------------------------------------------------------------------------
// Summary

pub fn summary(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let (branches, tags) = git::refs(cx.repo)?;
    let head = cx.repo.head_id().ok().map(|i| i.detach());
    let decorations = decorations(&branches, &tags);

    let (commits, readme) = match head {
        Some(head) => {
            let (commits, _) = git::log(cx.repo, head, b"", 0, SUMMARY_COMMITS)?;
            let c = git::commit(cx.repo, head)?;
            let readme = readme_for_tree(cx, &base, c.tree, b"", "")?;
            (commits, readme)
        }
        None => (Vec::new(), None),
    };

    let body = html! {
        @if !settings().clone_urls.is_empty() {
            div.clone {
                span.label { "clone" }
                @for u in &settings().clone_urls {
                    code { (u.replace("{name}", &cx.entry.name)) }
                }
            }
        } @else if let Some(origin) = &cx.origin {
            div.clone {
                span.label { "clone" }
                code { (origin) (base) ".git" }
            }
        }
        @if head.is_none() {
            p.empty { "This repository is empty." }
        }
        @if !commits.is_empty() {
            h2 { "Recent commits" }
            (log_table(cx, &base, &commits, &decorations))
            p.more { a href={ (base) "/log/" } { "full log →" } }
        }
        div.cols {
            @if !branches.is_empty() {
                div { h2 { "Branches" } (refs_table(cx, &base, &branches[..branches.len().min(SUMMARY_REFS)], false)) }
            }
            @if !tags.is_empty() {
                div { h2 { "Tags" } (refs_table(cx, &base, &tags[..tags.len().min(SUMMARY_REFS)], true)) }
            }
        }
        @if branches.len() > SUMMARY_REFS || tags.len() > SUMMARY_REFS {
            p.more { a href={ (base) "/refs/" } { "all refs →" } }
        }
        @if let Some(r) = readme { (r) }
    };
    Ok(Resp::Html { body: cx.page("summary", Tab::Summary, body), etag: None })
}

fn decorations(branches: &[RefInfo], tags: &[RefInfo]) -> HashMap<ObjectId, Vec<(RefKind, String)>> {
    let mut map: HashMap<ObjectId, Vec<(RefKind, String)>> = HashMap::new();
    for r in branches.iter().chain(tags) {
        if let Some(c) = &r.commit {
            map.entry(c.id).or_default().push((r.kind, r.name.clone()));
        }
    }
    map
}

fn refs_table(cx: &Ctx, base: &str, refs: &[RefInfo], tags: bool) -> Markup {
    let prefix = cx.entry.name.rsplit('/').next().unwrap_or("repo");
    html! {
        table.list.refs {
            tbody {
                @for r in refs {
                    tr {
                        td.name { a href={ (base) "/log/?h=" (util::enc_query(&r.name)) } { (r.name) } }
                        td.msg {
                            @if let Some(m) = &r.tag_message { (m) }
                            @else if let Some(c) = &r.commit {
                                a href={ (base) "/commit/?id=" (c.id) } { (c.summary()) }
                            }
                        }
                        td.author {
                            @if let Some(t) = &r.tagger { (t.name) }
                            @else if let Some(c) = &r.commit { (c.author.name) }
                        }
                        td.r { (age(r.time(), 0)) }
                        @if tags {
                            td.r { @if let Some(c) = &r.commit {
                                a.dl href={ (base) "/snapshot/" (util::enc_path(format!("{prefix}-{}", r.name).as_bytes())) ".tar.gz?id=" (c.id) } { "tar.gz" }
                            } }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Refs

pub fn refs(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let (branches, tags) = git::refs(cx.repo)?;
    let body = html! {
        h2 { "Branches" }
        @if branches.is_empty() { p.empty { "No branches." } } @else { (refs_table(cx, &base, &branches, false)) }
        h2 { "Tags" }
        @if tags.is_empty() { p.empty { "No tags." } } @else { (refs_table(cx, &base, &tags, true)) }
    };
    Ok(Resp::Html { body: cx.page("refs", Tab::Refs, body), etag: None })
}

// ---------------------------------------------------------------------------
// Log

fn log_table(cx: &Ctx, base: &str, commits: &[Arc<CommitMeta>], deco: &HashMap<ObjectId, Vec<(RefKind, String)>>) -> Markup {
    html! {
        table.list.log {
            thead { tr { th { "Age" } th { "Message" } th { "Author" } th.r { "Commit" } } }
            tbody {
                @for c in commits {
                    tr {
                        td.age { (age(c.committer.time, c.committer.offset)) }
                        td.msg {
                            a href={ (base) "/commit/" (cx.id_qs(&c.id)) } { (c.summary()) }
                            @if let Some(refs) = deco.get(&c.id) {
                                @for (kind, name) in refs {
                                    a.deco.tag[*kind == RefKind::Tag].branch[*kind == RefKind::Branch]
                                        href={ (base) "/log/?h=" (util::enc_query(name)) } { (name) }
                                }
                            }
                        }
                        td.author title=(c.author.email) { (c.author.name) }
                        td.r { a.id href={ (base) "/commit/" (cx.id_qs(&c.id)) } { (c.id.to_hex_with_len(8)) } }
                    }
                }
            }
        }
    }
}

pub fn log(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let start = cx.commit_id()?;
    // Ref decorations are part of the page, so the refs fingerprint goes into the ETag.
    let etag = cx.etag(&(start, git::refs_fingerprint(cx.repo)?));
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let ofs: usize = cx.q.get("ofs").and_then(|o| o.parse().ok()).unwrap_or(0);
    let (commits, more) = git::log(cx.repo, start, &cx.path, ofs, LOG_PAGE)?;
    let (branches, tags) = git::refs(cx.repo)?;
    let deco = decorations(&branches, &tags);

    let page_link = |ofs: usize| {
        let mut qs = cx.qs();
        qs.push(if qs.is_empty() { '?' } else { '&' });
        let _ = write!(qs, "ofs={ofs}");
        format!("{base}/log/{}{qs}", cx.enc_path())
    };
    let body = html! {
        @if !cx.path.is_empty() { (breadcrumbs(&base, &cx.path, &cx.qs())) }
        @if commits.is_empty() {
            p.empty { "No commits." }
        } @else {
            (log_table(cx, &base, &commits, &deco))
        }
        div.pager {
            @if ofs > 0 { a href=(page_link(ofs.saturating_sub(LOG_PAGE))) { "← newer" } }
            @if more { a href=(page_link(ofs + LOG_PAGE)) { "older →" } }
        }
    };
    let title = if cx.path.is_empty() { "log".to_owned() } else { format!("log: {}", cx.path.to_str_lossy()) };
    Ok(Resp::Html { body: cx.page(&title, Tab::Log, body), etag: Some(etag) })
}

// ---------------------------------------------------------------------------
// Tree & blob

pub fn tree(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid);
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let commit = git::commit(cx.repo, cid)?;
    let qs = cx.qs();
    let resolved = git::resolve_path(cx.repo, &commit, &cx.path)?;
    let crumbs = breadcrumbs(&base, &cx.path, &qs);
    let last = commit_strip(cx, &base, &commit);
    let body = match resolved {
        Resolved::Tree(tid) => {
            let key = format!("tree\0{}\0{tid}\0{}\0{qs}", cx.entry.name, cx.enc_path());
            let listing = cache::get_or(key, || Ok(tree_listing(cx, &base, tid, &qs)?.into_string()))?;
            let readme = readme_for_tree(cx, &base, tid, &cx.path, &qs)?;
            html! {
                (crumbs)
                (last)
                (raw(&listing))
                @if let Some(r) = readme { (r) }
            }
        }
        Resolved::Submodule(id) => html! {
            (crumbs)
            p.empty { "Submodule at commit " code { (id) } }
        },
        Resolved::Blob { id, mode } => {
            let data = git::blob(cx.repo, id)?;
            let (dir, name) = util::split_path(&cx.path);
            let name = name.to_str_lossy();
            let enc = cx.enc_path();
            let lines = util::line_count(&data);
            let is_md = is_markdown(&name);
            let plain = cx.q.get("plain").is_some();
            let content = if mode.is_link() {
                html! { p { "Symbolic link to " code { (data.to_str_lossy()) } } }
            } else if let Some(mime) = image_mime(&name) {
                let _ = mime;
                html! { div.image { img src={ (base) "/raw/" (enc) (qs) } alt=(name); } }
            } else if util::is_binary(&data) {
                html! { p.empty { "Binary file not shown. " a href={ (base) "/raw/" (enc) (qs) } { "Download" } " (" (util::size(data.len() as u64)) ")" } }
            } else if is_md && !plain {
                let html = render_markdown(cx, &base, id, &data, dir, &qs)?;
                html! { div.markdown { (raw(&html)) } }
            } else {
                let key = format!("blob\0{id}\0{name}");
                let html = cache::get_or(key, || Ok(highlighted_blob(&name, &data)))?;
                html! { (raw(&html)) }
            };
            let sep = if qs.is_empty() { '?' } else { '&' };
            html! {
                (crumbs)
                (last)
                div.blob-head {
                    span { (util::size(data.len() as u64)) }
                    @if !util::is_binary(&data) { span { (lines) " lines" } }
                    span.mode { (mode_str(mode)) }
                    span.links {
                        @if is_md {
                            @if plain { a href={ (base) "/tree/" (enc) (qs) } { "rendered" } }
                            @else { a href={ (base) "/tree/" (enc) (qs) (sep) "plain=1" } { "source" } }
                        }
                        a href={ (base) "/log/" (enc) (qs) } { "log" }
                        a href={ (base) "/raw/" (enc) (qs) } { "raw" }
                    }
                }
                (content)
            }
        }
    };
    let title = if cx.path.is_empty() { "tree".to_owned() } else { cx.path.to_str_lossy().into_owned() };
    Ok(Resp::Html { body: cx.page(&title, Tab::Tree, body), etag: Some(etag) })
}

/// One-line summary of the commit a tree view is based on.
fn commit_strip(cx: &Ctx, base: &str, c: &CommitMeta) -> Markup {
    html! {
        div.strip {
            a.id href={ (base) "/commit/" (cx.id_qs(&c.id)) } { (c.id.to_hex_with_len(8)) }
            span.msg { (c.summary()) }
            span.author { (c.author.name) }
            (age(c.committer.time, c.committer.offset))
        }
    }
}

fn tree_listing(cx: &Ctx, base: &str, tid: ObjectId, qs: &str) -> Result<Markup> {
    let entries = git::list_tree(cx.repo, tid)?;
    let prefix = if cx.path.is_empty() { Vec::new() } else { [cx.path.as_slice(), b"/"].concat() };
    Ok(html! {
        table.list.tree {
            tbody {
                @if !cx.path.is_empty() {
                    @let (parent, _) = util::split_path(&cx.path);
                    tr { td.mode {} td.name { a.dir href={ (base) "/tree/" (util::enc_path(parent)) (qs) } { ".." } } td {} td {} }
                }
                @for e in &entries {
                    @let full = util::enc_path(&[prefix.as_slice(), e.name.as_slice()].concat());
                    @let name = e.name.to_str_lossy();
                    tr {
                        td.mode { (mode_str(e.mode)) }
                        td.name {
                            @if e.mode.is_tree() {
                                a.dir href={ (base) "/tree/" (full) (qs) } { (name) "/" }
                            } @else if e.mode.is_commit() {
                                span.submodule title=(e.id) { (name) " @ " (short(&e.id)) }
                            } @else {
                                a.file href={ (base) "/tree/" (full) (qs) } { (name) }
                            }
                        }
                        td.r.size {
                            @if e.mode.is_blob() { @if let Some(s) = git::blob_size(cx.repo, e.id) { (util::size(s)) } }
                        }
                        td.r.links {
                            a href={ (base) "/log/" (full) (qs) } { "log" }
                            @if e.mode.is_blob() { a href={ (base) "/raw/" (full) (qs) } { "raw" } }
                        }
                    }
                }
            }
        }
    })
}

fn mode_str(m: gix::objs::tree::EntryMode) -> &'static str {
    if m.is_tree() {
        "d---------"
    } else if m.is_commit() {
        "m---------"
    } else if m.is_link() {
        "l---------"
    } else if m.is_executable() {
        "-rwxr-xr-x"
    } else {
        "-rw-r--r--"
    }
}

fn highlighted_blob(name: &str, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let first = text.lines().next().unwrap_or("");
    let syntax = highlight::syntax_for(name, first);
    let code = highlight::highlight(&text, syntax);
    let lines = util::line_count(data);
    format!(
        "<div class=\"blob\"><table class=\"code\"><tr><td class=\"ln\"><pre>{}</pre></td><td class=\"src\"><pre class=\"hl\"><code>{code}</code></pre></td></tr></table></div>",
        util::gutter(lines)
    )
}

fn is_markdown(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    [".md", ".markdown", ".mkd", ".mdown"].iter().any(|e| l.ends_with(e))
}

fn image_mime(name: &str) -> Option<&'static str> {
    let l = name.to_ascii_lowercase();
    let ext = l.rsplit_once('.')?.1;
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        _ => return None,
    })
}

fn render_markdown(cx: &Ctx, base: &str, id: ObjectId, data: &[u8], dir: &[u8], qs: &str) -> Result<Arc<str>> {
    let dir_enc = util::enc_path(dir);
    let key = format!("md\0{}\0{id}\0{dir_enc}\0{qs}", cx.entry.name);
    cache::get_or(key, || {
        let text = String::from_utf8_lossy(data);
        Ok(markdown::render(&text, &markdown::LinkBase { repo_url: base.to_owned(), dir: dir_enc, qs: qs.to_owned() }))
    })
}

/// Find and render a README in the given tree.
fn readme_for_tree(cx: &Ctx, base: &str, tid: ObjectId, dir: &[u8], qs: &str) -> Result<Option<Markup>> {
    let entries = git::list_tree(cx.repo, tid)?;
    let Some(e) = find_readme(&entries) else { return Ok(None) };
    let data = git::blob(cx.repo, e.id)?;
    if util::is_binary(&data) {
        return Ok(None);
    }
    let name = e.name.to_str_lossy();
    let inner = if is_markdown(&name) {
        let html = render_markdown(cx, base, e.id, &data, dir, qs)?;
        html! { div.markdown { (PreEscaped(&*html)) } }
    } else {
        html! { pre.readme-plain { (data.to_str_lossy()) } }
    };
    let path = if dir.is_empty() { e.name.to_vec() } else { [dir, b"/", e.name.as_slice()].concat() };
    Ok(Some(html! {
        section.readme {
            div.readme-head { a href={ (base) "/tree/" (util::enc_path(&path)) (qs) } { (name) } }
            (inner)
        }
    }))
}

fn find_readme(entries: &[TreeEntry]) -> Option<&TreeEntry> {
    const PRIORITY: [&str; 7] = ["readme.md", "readme.markdown", "readme.mkd", "readme.txt", "readme", "readme.rst", "readme.org"];
    PRIORITY.iter().find_map(|want| {
        entries
            .iter()
            .find(|e| e.mode.is_blob() && e.name.to_ascii_lowercase() == want.as_bytes())
    })
}

// ---------------------------------------------------------------------------
// Raw

pub fn raw_blob(cx: &Ctx) -> Result<Resp> {
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid);
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let commit = git::commit(cx.repo, cid)?;
    let Resolved::Blob { id, .. } = git::resolve_path(cx.repo, &commit, &cx.path)? else {
        return Err(AppError::not_found("not a file"));
    };
    let data = git::blob(cx.repo, id)?;
    let (_, name) = util::split_path(&cx.path);
    let name = name.to_str_lossy().into_owned();
    // Never serve repository content as HTML from our origin: images keep their type,
    // everything else is plain text or an opaque download.
    let (ctype, compress) = match image_mime(&name) {
        Some(m) => (m.to_owned(), m == "image/svg+xml"),
        None if !util::is_binary(&data) && std::str::from_utf8(&data).is_ok() => ("text/plain; charset=utf-8".to_owned(), true),
        None => ("application/octet-stream".to_owned(), false),
    };
    let filename = (ctype == "application/octet-stream").then_some(name);
    Ok(Resp::Bytes { body: data, ctype, etag: Some(etag), filename, compress })
}

// ---------------------------------------------------------------------------
// Commit

pub fn commit(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid);
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let c = git::commit(cx.repo, cid)?;
    let parent = c.parents.first().copied();
    let parent_tree = match parent {
        Some(p) => Some(git::commit(cx.repo, p)?.tree),
        None => None,
    };
    let key = format!("diff\0{}\0{cid}", cx.entry.name);
    let diff_html = cache::get_or(key, || render_diff(cx, &base, &c, parent_tree))?;

    let body = html! {
        table.commit-info {
            tr { th { "author" } td { (c.author.name) " <" (c.author.email) ">" } td.r { (util::fmt_time(c.author.time, c.author.offset)) } }
            tr { th { "committer" } td { (c.committer.name) " <" (c.committer.email) ">" } td.r { (util::fmt_time(c.committer.time, c.committer.offset)) } }
            tr { th { "commit" } td colspan="2" {
                code { (c.id) }
                " (" a href={ (base) "/patch/?id=" (c.id) } { "patch" } ")"
            } }
            tr { th { "tree" } td colspan="2" { a href={ (base) "/tree/" (cx.id_qs(&c.id)) } { code { (c.tree) } } } }
            @for p in &c.parents {
                tr { th { "parent" } td colspan="2" { a href={ (base) "/commit/" (cx.id_qs(p)) } { code { (p) } } } }
            }
        }
        div.commit-msg {
            h2 { (c.summary()) }
            @if !c.body().is_empty() { pre { (c.body()) } }
        }
        (raw(&diff_html))
    };
    Ok(Resp::Html { body: cx.page(c.summary(), Tab::Commit, body), etag: Some(etag) })
}

struct FileDiff {
    change: git::FileChange,
    text: Option<TextDiff>,
    note: Option<&'static str>,
}

fn compute_diffs(repo: &gix::Repository, c: &CommitMeta, parent_tree: Option<ObjectId>) -> Result<Vec<FileDiff>> {
    let changes = git::tree_changes(repo, parent_tree, c.tree)?;
    let mut out = Vec::with_capacity(changes.len());
    let mut budget = MAX_DIFF_LINES;
    for change in changes {
        let is_blob = |m: Option<gix::objs::tree::EntryMode>| m.is_none_or(|m| m.is_blob() || m.is_link());
        if !is_blob(change.old_mode) || !is_blob(change.new_mode) {
            out.push(FileDiff { change, text: None, note: Some("submodule change") });
            continue;
        }
        if change.kind == ChangeKind::Renamed && change.old_id == change.new_id {
            out.push(FileDiff { change, text: None, note: None });
            continue;
        }
        let load = |id: ObjectId| -> Result<Vec<u8>> {
            if id.is_null() { Ok(Vec::new()) } else { git::blob(repo, id) }
        };
        let (old, new) = (load(change.old_id)?, load(change.new_id)?);
        if util::is_binary(&old) || util::is_binary(&new) {
            out.push(FileDiff { change, text: None, note: Some("binary file") });
        } else if old.len() + new.len() > MAX_DIFF_FILE_BYTES {
            out.push(FileDiff { change, text: None, note: Some("file too large to diff") });
        } else if budget == 0 {
            // Still compute counts for the stat, but don't render lines.
            let d = TextDiff::compute(old, new);
            out.push(FileDiff { change, text: Some(d), note: Some("diff too large, not shown") });
        } else {
            let d = TextDiff::compute(old, new);
            budget = budget.saturating_sub((d.adds + d.dels) as usize);
            out.push(FileDiff { change, text: Some(d), note: None });
        }
    }
    Ok(out)
}

fn render_diff(cx: &Ctx, base: &str, c: &CommitMeta, parent_tree: Option<ObjectId>) -> Result<String> {
    let files = compute_diffs(cx.repo, c, parent_tree)?;
    let (adds, dels): (u32, u32) = files
        .iter()
        .filter_map(|f| f.text.as_ref())
        .fold((0, 0), |(a, d), t| (a + t.adds, d + t.dels));
    let max_changes = files.iter().filter_map(|f| f.text.as_ref()).map(|t| t.adds + t.dels).max().unwrap_or(1).max(1);
    let qs = format!("?id={}", c.id);

    let mut out = String::with_capacity(16 * 1024);
    let stat = html! {
        table.diffstat {
            @for (i, f) in files.iter().enumerate() {
                @let ch = &f.change;
                tr {
                    td.status.(status_class(ch.kind)) { (status_letter(ch.kind)) }
                    td.path {
                        a href={ "#d" (i) } {
                            @if ch.kind == ChangeKind::Renamed { (ch.old_path.to_str_lossy()) " → " }
                            (ch.path().to_str_lossy())
                        }
                    }
                    @if let Some(t) = &f.text {
                        td.r.num { (t.adds + t.dels) }
                        td.bar {
                            @let w = |n: u32| (n as f64 / max_changes as f64 * 100.0).ceil() as u32;
                            span.add style={ "width:" (w(t.adds)) "px" } {}
                            span.del style={ "width:" (w(t.dels)) "px" } {}
                        }
                    } @else {
                        td.r.num {} td.bar { span.dim { (f.note.unwrap_or("")) } }
                    }
                }
            }
        }
        p.stat-summary {
            (files.len()) " files changed, "
            span.add-text { (adds) " insertions(+)" } ", "
            span.del-text { (dels) " deletions(-)" }
        }
    };
    out.push_str(&stat.into_string());

    for (i, f) in files.iter().enumerate() {
        let ch = &f.change;
        let path = ch.path();
        let _ = write!(out, "<div class=\"diff-file\" id=\"d{i}\"><div class=\"diff-head\"><span class=\"status {}\">{}</span> ",
            status_class(ch.kind), status_letter(ch.kind));
        if ch.kind == ChangeKind::Renamed {
            util::escape_into(&mut out, &ch.old_path.to_str_lossy());
            out.push_str(" → ");
        }
        if ch.kind == ChangeKind::Deleted {
            util::escape_into(&mut out, &path.to_str_lossy());
        } else {
            let _ = write!(out, "<a href=\"{base}/tree/{}{qs}\">", util::enc_path(path));
            util::escape_into(&mut out, &path.to_str_lossy());
            out.push_str("</a>");
        }
        if let (Some(o), Some(n)) = (ch.old_mode, ch.new_mode)
            && o != n {
                let _ = write!(out, " <span class=\"dim\">mode {:o} → {:o}</span>", o, n);
            }
        out.push_str("</div>");
        match (&f.text, f.note) {
            (Some(t), None) => {
                out.push_str("<pre class=\"diff\">");
                t.unified(3, |l| match l {
                    DiffLine::Hunk { old_start, old_len, new_start, new_len } => {
                        let _ = writeln!(out, "<span class=\"hunk\">{}</span>", git::hunk_header(old_start, old_len, new_start, new_len));
                    }
                    DiffLine::Context(s) => diff_line(&mut out, "ctx", ' ', s),
                    DiffLine::Add(s) => diff_line(&mut out, "add", '+', s),
                    DiffLine::Del(s) => diff_line(&mut out, "del", '-', s),
                });
                out.push_str("</pre>");
            }
            (_, Some(note)) => {
                let _ = write!(out, "<p class=\"diff-note\">{note}</p>");
            }
            (None, None) => {
                if ch.kind == ChangeKind::Renamed {
                    out.push_str("<p class=\"diff-note\">renamed without changes</p>");
                }
            }
        }
        out.push_str("</div>");
    }
    Ok(out)
}

fn diff_line(out: &mut String, class: &str, sign: char, line: &[u8]) {
    let _ = write!(out, "<span class=\"{class}\">{sign}");
    let text = line.to_str_lossy();
    let text = text.strip_suffix('\n').unwrap_or(&text);
    util::escape_into(out, text);
    out.push_str("\n</span>");
}

fn status_letter(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "A",
        ChangeKind::Deleted => "D",
        ChangeKind::Modified => "M",
        ChangeKind::Renamed => "R",
    }
}

fn status_class(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "added",
        ChangeKind::Deleted => "deleted",
        ChangeKind::Modified => "modified",
        ChangeKind::Renamed => "renamed",
    }
}

// ---------------------------------------------------------------------------
// Patch

pub fn patch(cx: &Ctx) -> Result<Resp> {
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid);
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let c = git::commit(cx.repo, cid)?;
    let parent_tree = match c.parents.first() {
        Some(p) => Some(git::commit(cx.repo, *p)?.tree),
        None => None,
    };
    let files = compute_diffs(cx.repo, &c, parent_tree)?;
    let mut out = String::new();
    let _ = writeln!(out, "From {} Mon Sep 17 00:00:00 2001", c.id);
    let _ = writeln!(out, "From: {} <{}>", c.author.name, c.author.email);
    let _ = writeln!(out, "Date: {}", util::fmt_rfc2822(c.author.time, c.author.offset));
    let _ = writeln!(out, "Subject: [PATCH] {}\n", c.summary());
    if !c.body().is_empty() {
        let _ = writeln!(out, "{}\n", c.body());
    }
    out.push_str("---\n");
    for f in &files {
        if let Some(t) = &f.text {
            let _ = writeln!(out, " {} | {} {}{}", f.change.path(), t.adds + t.dels,
                "+".repeat(t.adds.min(40) as usize), "-".repeat(t.dels.min(40) as usize));
        } else {
            let _ = writeln!(out, " {} | Bin", f.change.path());
        }
    }
    let (adds, dels) = files.iter().filter_map(|f| f.text.as_ref()).fold((0, 0), |(a, d), t| (a + t.adds, d + t.dels));
    let _ = writeln!(
        out,
        " {} file{} changed, {adds} insertion{}(+), {dels} deletion{}(-)\n",
        files.len(),
        if files.len() == 1 { "" } else { "s" },
        if adds == 1 { "" } else { "s" },
        if dels == 1 { "" } else { "s" },
    );
    for f in &files {
        let ch = &f.change;
        let _ = writeln!(out, "diff --git a/{} b/{}", ch.old_path, ch.new_path);
        match ch.kind {
            ChangeKind::Added => { let _ = writeln!(out, "new file mode {:o}", ch.new_mode.map(|m| m.value()).unwrap_or(0o100644)); }
            ChangeKind::Deleted => { let _ = writeln!(out, "deleted file mode {:o}", ch.old_mode.map(|m| m.value()).unwrap_or(0o100644)); }
            ChangeKind::Renamed => { let _ = writeln!(out, "rename from {}\nrename to {}", ch.old_path, ch.new_path); }
            ChangeKind::Modified => {}
        }
        let Some(t) = &f.text else {
            if f.note.is_some() {
                out.push_str("Binary files differ\n");
            }
            continue;
        };
        if t.adds + t.dels == 0 {
            continue;
        }
        let a = if ch.kind == ChangeKind::Added { "/dev/null".to_owned() } else { format!("a/{}", ch.old_path) };
        let b = if ch.kind == ChangeKind::Deleted { "/dev/null".to_owned() } else { format!("b/{}", ch.new_path) };
        let _ = writeln!(out, "--- {a}\n+++ {b}");
        t.unified(3, |l| {
            let (sign, s) = match l {
                DiffLine::Hunk { old_start, old_len, new_start, new_len } => {
                    out.push_str(&git::hunk_header(old_start, old_len, new_start, new_len));
                    out.push('\n');
                    return;
                }
                DiffLine::Context(s) => (' ', s),
                DiffLine::Add(s) => ('+', s),
                DiffLine::Del(s) => ('-', s),
            };
            out.push(sign);
            out.push_str(&s.to_str_lossy());
            if !s.ends_with(b"\n") {
                out.push_str("\n\\ No newline at end of file\n");
            }
        });
    }
    out.push_str("-- \nplonk\n");
    Ok(Resp::Bytes { body: out.into_bytes(), ctype: "text/plain; charset=utf-8".into(), etag: Some(etag), filename: None, compress: true })
}

// ---------------------------------------------------------------------------
// Snapshot (runs on a blocking thread, see main.rs)

pub fn snapshot(repo: &gix::Repository, q: &Query, name: &str) -> Result<Resp> {
    let prefix = name
        .strip_suffix(".tar.gz")
        .ok_or_else(|| AppError::not_found("unsupported snapshot format (only .tar.gz)"))?;
    if prefix.is_empty() || prefix.contains('/') {
        return Err(AppError::bad_request("bad snapshot name"));
    }
    let cid = match q.get("id").or(q.get("h")) {
        Some(spec) => git::resolve_commit(repo, spec)?,
        None => repo.head_id().map_err(|_| AppError::not_found("repository is empty"))?.detach(),
    };
    let c = git::commit(repo, cid)?;
    let (stream, _index) = repo.worktree_stream(c.tree)?;
    let mut out = std::io::Cursor::new(Vec::new());
    repo.worktree_archive(
        stream,
        &mut out,
        gix::progress::Discard,
        &std::sync::atomic::AtomicBool::new(false),
        gix_archive::Options {
            format: gix_archive::Format::TarGz { compression_level: Some(6) },
            tree_prefix: Some(format!("{prefix}/").into()),
            modification_time: c.committer.time,
        },
    )?;
    Ok(Resp::Bytes {
        body: out.into_inner(),
        ctype: "application/gzip".into(),
        etag: None,
        filename: Some(name.to_owned()),
        compress: false,
    })
}
