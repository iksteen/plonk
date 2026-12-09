//! Request handlers: each produces a [`Resp`] from a repository and request context.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use gix::ObjectId;
use gix::bstr::ByteSlice;
use maud::{Markup, PreEscaped, html};

use crate::error::{AppError, Result};
use crate::git::{self, ChangeKind, CommitMeta, DiffLine, LogFilter, RefInfo, RefKind, Resolved, TextDiff, TreeEntry};
use crate::repos::{self, RepoEntry};
use crate::util::{self, Query};
use crate::views::{self, RepoHeader, Tab, age, breadcrumbs, raw, short};
use crate::{cache, highlight, markdown};

const LOG_PAGE: usize = 50;
const SUMMARY_COMMITS: usize = 10;
const SUMMARY_REFS: usize = 10;
const MAX_DIFF_LINES: usize = 20_000;
const MAX_DIFF_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_BLAME_BYTES: usize = 1024 * 1024;
const ATOM_ITEMS: usize = 50;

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
    /// `scheme://host` of this request: for Atom feeds, and for the summary's clone URL.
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

    fn refs(&self) -> Result<Arc<git::RefsSnapshot>> {
        git::refs_snapshot(self.repo, self.entry.uid)
    }

    fn enc_path(&self) -> String {
        util::enc_path(&self.path)
    }

    fn page(&self, title: &str, tab: Tab, body: Markup) -> String {
        let base = self.base();
        let qs = self.qs();
        let path = self.enc_path();
        let refs = self.refs().ok();
        let branches: &[String] = refs.as_ref().map_or(&[], |r| &r.branches);
        let branch = self.q.get("h").or_else(|| refs.as_ref().and_then(|r| r.head.as_deref()));
        let label = match self.q.get("id") {
            Some(id) => Some(id.chars().take(10).collect::<String>()),
            None => branch.map(str::to_owned),
        };
        // Pages that ignore `h=` switch into the log instead.
        let switch_action = match tab {
            Tab::Summary | Tab::Refs => format!("{base}/log/"),
            _ => self.uri.split('?').next().unwrap_or("").to_owned(),
        };
        let atom = matches!(tab, Tab::Summary | Tab::Log).then(|| {
            let p = if tab == Tab::Log { path.as_str() } else { "" };
            match self.q.get("h") {
                Some(h) => format!("{base}/atom/{p}?h={}", util::enc_query(h)),
                None => format!("{base}/atom/{p}"),
            }
        });
        let search = if tab == Tab::Log { (self.q.get("qt").unwrap_or("grep"), self.q.get("q").unwrap_or("")) } else { ("grep", "") };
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
                branches,
                branch,
                switch_action: &switch_action,
                h: self.q.get("h"),
                search,
                atom: atom.as_deref(),
            }),
            body,
            self.start,
        )
    }

    /// ETag for content fully determined by the URL and `v` (usually a commit id).
    fn etag_plain(&self, v: &impl std::hash::Hash) -> String {
        format!("\"{:016x}\"", util::hash64(&(settings().nonce, self.uri, v)))
    }

    /// ETag for an HTML page: also covers the refs, which the branch switcher and
    /// log decorations show.
    fn etag(&self, v: &impl std::hash::Hash) -> Result<String> {
        Ok(self.etag_plain(&(v, self.refs()?.fingerprint)))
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
            let (commits, _) = git::log(cx.repo, head, &[], b"", &LogFilter::All, 0, SUMMARY_COMMITS)?;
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
    let mut start = cx.commit_id()?;
    let mut hidden = Vec::new();
    let qt = cx.q.get("qt").unwrap_or("grep");
    let search = cx.q.get("q").map(str::trim).filter(|q| !q.is_empty());
    let filter = match (qt, search) {
        (_, None) => LogFilter::All,
        ("range", Some(q)) => {
            // `A..B`: commits reachable from B (default: the shown revision) but not from A.
            let (a, b) = q
                .split_once("..")
                .ok_or_else(|| AppError::bad_request("a range looks like A..B"))?;
            if !b.is_empty() {
                start = git::resolve_commit(cx.repo, b)?;
            }
            if !a.is_empty() {
                hidden.push(git::resolve_commit(cx.repo, a)?);
            }
            LogFilter::All
        }
        ("author", Some(q)) => LogFilter::Author(q.to_lowercase()),
        ("committer", Some(q)) => LogFilter::Committer(q.to_lowercase()),
        (_, Some(q)) => LogFilter::Message(q.to_lowercase()),
    };
    let etag = cx.etag(&(start, &hidden))?;
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let ofs: usize = cx.q.get("ofs").and_then(|o| o.parse().ok()).unwrap_or(0);
    let (commits, more) = git::log(cx.repo, start, &hidden, &cx.path, &filter, ofs, LOG_PAGE)?;
    let (branches, tags) = git::refs(cx.repo)?;
    let deco = decorations(&branches, &tags);

    let page_link = |ofs: usize| {
        let ofs = ofs.to_string();
        format!("{base}/log/{}{}", cx.enc_path(), cx.q.with(&[("ofs", (ofs != "0").then_some(ofs.as_str()))]))
    };
    let what = match qt {
        "range" => "in range",
        "author" => "by author",
        "committer" => "by committer",
        _ => "with message",
    };
    let body = html! {
        @if !cx.path.is_empty() { (breadcrumbs(&base, &cx.path, &cx.qs())) }
        @if let Some(q) = search {
            p.search-info {
                "Commits " (what) " matching " strong { (q) } " · "
                a href={ (base) "/log/" (cx.enc_path()) (cx.qs()) } { "clear" }
            }
        }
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
    let etag = cx.etag(&cid)?;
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
                        @if !util::is_binary(&data) && !mode.is_link() { a href={ (base) "/blame/" (enc) (qs) } { "blame" } }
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
                            @if e.mode.is_blob() && !e.mode.is_link() { a href={ (base) "/blame/" (full) (qs) } { "blame" } }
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
    let etag = cx.etag_plain(&cid);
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

/// Diff display options, from `context=`, `ignorews=1` and `ss=1`.
#[derive(Clone, Copy)]
struct DiffOpts {
    context: u32,
    ignore_ws: bool,
    side_by_side: bool,
}

impl DiffOpts {
    fn from(q: &Query) -> Self {
        DiffOpts {
            context: q.get("context").and_then(|c| c.parse().ok()).unwrap_or(3).min(1000),
            ignore_ws: q.get("ignorews").is_some_and(|v| v != "0"),
            side_by_side: q.get("ss").is_some_and(|v| v != "0"),
        }
    }

    fn key(&self) -> String {
        format!("{}\0{}\0{}", self.context, self.ignore_ws, self.side_by_side)
    }
}

/// Links that switch diff options, keeping everything else in the URL.
fn diff_options(cx: &Ctx, page_path: &str, opts: DiffOpts, raw: Option<String>) -> Markup {
    let link = |changes: &[(&str, Option<&str>)]| format!("{page_path}{}", cx.q.with(changes));
    html! {
        div.diff-options {
            span {
                "context: "
                @for n in [1u32, 3, 10, 25] {
                    @let v = n.to_string();
                    @if opts.context == n { strong { (n) } } @else {
                        a href=(link(&[("context", (n != 3).then_some(v.as_str()))])) { (n) }
                    }
                }
            }
            span {
                @if opts.ignore_ws { a href=(link(&[("ignorews", None)])) { "show whitespace changes" } }
                @else { a href=(link(&[("ignorews", Some("1"))])) { "ignore whitespace" } }
            }
            span {
                @if opts.side_by_side { a href=(link(&[("ss", None)])) { "unified" } " · " strong { "side-by-side" } }
                @else { strong { "unified" } " · " a href=(link(&[("ss", Some("1"))])) { "side-by-side" } }
            }
            @if let Some(r) = raw { span { a href=(r) { "raw diff" } } }
        }
    }
}

pub fn commit(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid)?;
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let c = git::commit(cx.repo, cid)?;
    let parent = c.parents.first().copied();
    let parent_tree = match parent {
        Some(p) => Some(git::commit(cx.repo, p)?.tree),
        None => None,
    };
    let opts = DiffOpts::from(cx.q);
    let key = format!("diff\0{}\0{parent_tree:?}\0{}\0{cid}\0\0{}", cx.entry.name, c.tree, opts.key());
    let diff_html = cache::get_or(key, || render_diff(cx, &base, parent_tree, c.tree, cid, b"", opts))?;
    let page_path = format!("{base}/commit/");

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
                tr { th { "parent" } td colspan="2" {
                    a href={ (base) "/commit/" (cx.id_qs(p)) } { code { (p) } }
                    " (" a href={ (base) "/diff/?id=" (c.id) "&id2=" (p) } { "diff" } ")"
                } }
            }
        }
        div.commit-msg {
            h2 { (c.summary()) }
            @if !c.body().is_empty() { pre { (c.body()) } }
        }
        (diff_options(cx, &page_path, opts, None))
        (raw(&diff_html))
    };
    Ok(Resp::Html { body: cx.page(c.summary(), Tab::Commit, body), etag: Some(etag) })
}

/// The two commits a diff page compares: `id` (default: the shown revision) against
/// `id2` (default: its first parent, or nothing for a root commit).
fn diff_endpoints(cx: &Ctx) -> Result<(Arc<CommitMeta>, Option<Arc<CommitMeta>>)> {
    let new = git::commit(cx.repo, cx.commit_id()?)?;
    let old = match cx.q.get("id2") {
        Some(spec) => Some(git::commit(cx.repo, git::resolve_commit(cx.repo, spec)?)?),
        None => match new.parents.first() {
            Some(p) => Some(git::commit(cx.repo, *p)?),
            None => None,
        },
    };
    Ok((new, old))
}

pub fn diff(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let (new, old) = diff_endpoints(cx)?;
    let etag = cx.etag(&(new.id, old.as_ref().map(|o| o.id)))?;
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let opts = DiffOpts::from(cx.q);
    let old_tree = old.as_ref().map(|o| o.tree);
    let path = cx.enc_path();
    let key = format!("diff\0{}\0{old_tree:?}\0{}\0{}\0{path}\0{}", cx.entry.name, new.tree, new.id, opts.key());
    let diff_html = cache::get_or(key, || render_diff(cx, &base, old_tree, new.tree, new.id, &cx.path, opts))?;
    let page_path = format!("{base}/diff/{path}");
    let raw_link = format!("{base}/rawdiff/{path}{}", cx.q.with(&[("context", None), ("ss", None)]));
    let commit_link = |c: &CommitMeta| html! {
        a.id href={ (base) "/commit/" (cx.id_qs(&c.id)) } title=(c.summary()) { (c.id.to_hex_with_len(10)) }
    };
    let body = html! {
        @if !cx.path.is_empty() { (breadcrumbs(&base, &cx.path, &cx.qs())) }
        form.diff-range method="get" action=(page_path) {
            label { "from " input name="id2" value=(old.as_ref().map(|o| o.id.to_string()).unwrap_or_default()) placeholder="parent of new" size="16"; }
            label { "to " input name="id" value=(new.id.to_string()) size="16"; }
            @for k in ["context", "ignorews", "ss"] {
                @if let Some(v) = cx.q.get(k) { input type="hidden" name=(k) value=(v); }
            }
            button type="submit" { "diff" }
        }
        p.diff-between {
            @if let Some(o) = &old { (commit_link(o)) " → " } @else { "root commit " }
            (commit_link(&new)) " " span.msg { (new.summary()) }
        }
        (diff_options(cx, &page_path, opts, Some(raw_link)))
        (raw(&diff_html))
    };
    Ok(Resp::Html { body: cx.page("diff", Tab::Diff, body), etag: Some(etag) })
}

/// `git diff`-style text for a diff page.
pub fn rawdiff(cx: &Ctx) -> Result<Resp> {
    let (new, old) = diff_endpoints(cx)?;
    let etag = cx.etag_plain(&(new.id, old.as_ref().map(|o| o.id)));
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let opts = DiffOpts::from(cx.q);
    let files = compute_diffs(cx.repo, old.as_ref().map(|o| o.tree), new.tree, &cx.path, opts.ignore_ws)?;
    let mut out = String::new();
    write_git_diff(&mut out, &files, opts.context);
    Ok(Resp::Bytes { body: out.into_bytes(), ctype: "text/plain; charset=utf-8".into(), etag: Some(etag), filename: None, compress: true })
}

struct FileDiff {
    change: git::FileChange,
    text: Option<TextDiff>,
    note: Option<&'static str>,
}

/// File diffs between two trees, limited to `prefix` (a path or directory) when not empty.
fn compute_diffs(
    repo: &gix::Repository,
    old_tree: Option<ObjectId>,
    new_tree: ObjectId,
    prefix: &[u8],
    ignore_ws: bool,
) -> Result<Vec<FileDiff>> {
    let mut changes = git::tree_changes(repo, old_tree, new_tree)?;
    if !prefix.is_empty() {
        let under = |p: &[u8]| p == prefix || (p.starts_with(prefix) && p.get(prefix.len()) == Some(&b'/'));
        changes.retain(|c| under(&c.old_path) || under(&c.new_path));
    }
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
            let d = TextDiff::compute_with(old, new, ignore_ws);
            out.push(FileDiff { change, text: Some(d), note: Some("diff too large, not shown") });
        } else {
            let d = TextDiff::compute_with(old, new, ignore_ws);
            budget = budget.saturating_sub((d.adds + d.dels) as usize);
            out.push(FileDiff { change, text: Some(d), note: None });
        }
    }
    Ok(out)
}

fn render_diff(
    cx: &Ctx,
    base: &str,
    old_tree: Option<ObjectId>,
    new_tree: ObjectId,
    new_commit: ObjectId,
    prefix: &[u8],
    opts: DiffOpts,
) -> Result<String> {
    let files = compute_diffs(cx.repo, old_tree, new_tree, prefix, opts.ignore_ws)?;
    let (adds, dels): (u32, u32) = files
        .iter()
        .filter_map(|f| f.text.as_ref())
        .fold((0, 0), |(a, d), t| (a + t.adds, d + t.dels));
    let max_changes = files.iter().filter_map(|f| f.text.as_ref()).map(|t| t.adds + t.dels).max().unwrap_or(1).max(1);
    let qs = format!("?id={new_commit}");

    let mut out = String::with_capacity(16 * 1024);
    if files.is_empty() {
        out.push_str("<p class=\"empty\">No changes.</p>");
        return Ok(out);
    }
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
            (Some(t), None) if t.adds + t.dels == 0 => {
                out.push_str("<p class=\"diff-note\">only whitespace changes</p>");
            }
            (Some(t), None) if opts.side_by_side => side_by_side(&mut out, t, opts.context),
            (Some(t), None) => {
                out.push_str("<pre class=\"diff\">");
                t.unified(opts.context, |l| match l {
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

/// Side-by-side rendering: removed lines on the left, added lines on the right, paired
/// up within each run of changes.
fn side_by_side(out: &mut String, t: &TextDiff, context: u32) {
    fn cell(out: &mut String, class: &str, line: Option<(u32, &[u8])>) {
        match line {
            Some((n, s)) => {
                let _ = write!(out, "<td class=\"ln\">{n}</td><td class=\"{class}\">");
                let text = s.to_str_lossy();
                util::escape_into(out, text.strip_suffix('\n').unwrap_or(&text));
                out.push_str("</td>");
            }
            None => out.push_str("<td class=\"ln\"></td><td class=\"none\"></td>"),
        }
    }
    fn flush(out: &mut String, dels: &mut Vec<(u32, &[u8])>, adds: &mut Vec<(u32, &[u8])>) {
        for i in 0..dels.len().max(adds.len()) {
            out.push_str("<tr>");
            cell(out, "del", dels.get(i).copied());
            cell(out, "add", adds.get(i).copied());
            out.push_str("</tr>");
        }
        dels.clear();
        adds.clear();
    }

    let mut lines = Vec::new();
    t.unified(context, |l| lines.push(l));
    out.push_str("<table class=\"ssdiff\">");
    let (mut old_no, mut new_no) = (0u32, 0u32);
    let (mut dels, mut adds) = (Vec::new(), Vec::new());
    for l in lines {
        match l {
            DiffLine::Hunk { old_start, old_len, new_start, new_len } => {
                flush(out, &mut dels, &mut adds);
                // An empty side's start is the line before the hunk; numbering starts after it.
                old_no = if old_len == 0 { old_start + 1 } else { old_start };
                new_no = if new_len == 0 { new_start + 1 } else { new_start };
                let _ = write!(out, "<tr class=\"hunk\"><td colspan=\"4\">{}</td></tr>", git::hunk_header(old_start, old_len, new_start, new_len));
            }
            DiffLine::Context(s) => {
                flush(out, &mut dels, &mut adds);
                out.push_str("<tr>");
                cell(out, "ctx", Some((old_no, s)));
                cell(out, "ctx", Some((new_no, s)));
                out.push_str("</tr>");
                old_no += 1;
                new_no += 1;
            }
            DiffLine::Del(s) => {
                dels.push((old_no, s));
                old_no += 1;
            }
            DiffLine::Add(s) => {
                adds.push((new_no, s));
                new_no += 1;
            }
        }
    }
    flush(out, &mut dels, &mut adds);
    out.push_str("</table>");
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

/// `diff --git` sections for each file, as `git diff` / `git format-patch` print them.
fn write_git_diff(out: &mut String, files: &[FileDiff], context: u32) {
    for f in files {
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
        t.unified(context, |l| {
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
}

// ---------------------------------------------------------------------------
// Patch

pub fn patch(cx: &Ctx) -> Result<Resp> {
    let cid = cx.commit_id()?;
    let etag = cx.etag_plain(&cid);
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let c = git::commit(cx.repo, cid)?;
    let parent_tree = match c.parents.first() {
        Some(p) => Some(git::commit(cx.repo, *p)?.tree),
        None => None,
    };
    let files = compute_diffs(cx.repo, parent_tree, c.tree, b"", false)?;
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
    write_git_diff(&mut out, &files, 3);
    out.push_str("-- \nplonk\n");
    Ok(Resp::Bytes { body: out.into_bytes(), ctype: "text/plain; charset=utf-8".into(), etag: Some(etag), filename: None, compress: true })
}

// ---------------------------------------------------------------------------
// Blame (runs on a blocking thread, see main.rs)

/// Blames running right now; capped so slow ones cannot use up the blocking pool.
static BLAMES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn blame(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let cid = cx.commit_id()?;
    let etag = cx.etag(&cid)?;
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let commit = git::commit(cx.repo, cid)?;
    let Resolved::Blob { id, mode } = git::resolve_path(cx.repo, &commit, &cx.path)? else {
        return Err(AppError::not_found("not a file"));
    };
    let qs = cx.qs();
    let enc = cx.enc_path();
    let size = git::blob_size(cx.repo, id).unwrap_or(0) as usize;
    let content = if mode.is_link() {
        html! { p.empty { "Symbolic links have no blame." } }
    } else if size > MAX_BLAME_BYTES {
        html! { p.empty { "File too large to blame (" (util::size(size as u64)) ")." } }
    } else {
        let key = format!("blame\0{}\0{cid}\0{enc}", cx.entry.name);
        let html = cache::get_or(key, || {
            let limit = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
            if BLAMES.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= limit {
                BLAMES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                return Err(AppError::unavailable("too many blames in progress, try again shortly"));
            }
            let r = render_blame(cx, &base, cid);
            BLAMES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            r
        })?;
        html! { (raw(&html)) }
    };
    let body = html! {
        (breadcrumbs(&base, &cx.path, &qs))
        (commit_strip(cx, &base, &commit))
        div.blob-head {
            span { (util::size(size as u64)) }
            span.links {
                a href={ (base) "/tree/" (enc) (qs) } { "view" }
                a href={ (base) "/log/" (enc) (qs) } { "log" }
                a href={ (base) "/raw/" (enc) (qs) } { "raw" }
            }
        }
        (content)
    };
    let title = format!("blame: {}", cx.path.to_str_lossy());
    Ok(Resp::Html { body: cx.page(&title, Tab::Tree, body), etag: Some(etag) })
}

fn render_blame(cx: &Ctx, base: &str, cid: ObjectId) -> Result<String> {
    let (entries, data) = git::blame(cx.repo, cid, &cx.path)?;
    if util::is_binary(&data) {
        return Ok("<p class=\"empty\">Binary file, no blame.</p>".into());
    }
    let lines = util::line_count(&data);

    // One annotation per hunk, on its first line; continuation lines stay empty so the
    // three columns line up like the gutter and code of the file view.
    let mut ann = String::with_capacity(lines * 16);
    let mut line = 0u32;
    for (n, e) in entries.iter().enumerate() {
        while line < e.start_in_blamed_file {
            ann.push('\n');
            line += 1;
        }
        let c = git::commit(cx.repo, e.commit_id)?;
        let date = util::fmt_time(c.author.time, c.author.offset);
        let author: String = c.author.name.chars().take(18).collect();
        let _ = write!(
            ann,
            "<span class=\"bh{}\"><a href=\"{base}/commit/?id={}\" title=\"",
            n % 2,
            c.id
        );
        util::escape_into(&mut ann, c.summary());
        let _ = write!(ann, "\">{}</a> {} ", c.id.to_hex_with_len(8), &date[..10]);
        util::escape_into(&mut ann, &format!("{author:<18}"));
        ann.push_str("</span>\n");
        for _ in 1..e.len.get() {
            ann.push('\n');
        }
        line = e.start_in_blamed_file + e.len.get();
    }
    while (line as usize) < lines {
        ann.push('\n');
        line += 1;
    }

    let (_, name) = util::split_path(&cx.path);
    let text = String::from_utf8_lossy(&data);
    let syntax = highlight::syntax_for(&name.to_str_lossy(), text.lines().next().unwrap_or(""));
    let code = highlight::highlight(&text, syntax);
    Ok(format!(
        "<div class=\"blob blame\"><table class=\"code\"><tr><td class=\"ann\"><pre>{ann}</pre></td><td class=\"ln\"><pre>{}</pre></td><td class=\"src\"><pre class=\"hl\"><code>{code}</code></pre></td></tr></table></div>",
        util::gutter(lines)
    ))
}

// ---------------------------------------------------------------------------
// Atom

pub fn atom(cx: &Ctx) -> Result<Resp> {
    let base = cx.base();
    let start = cx.commit_id()?;
    let origin = cx.origin.as_deref().unwrap_or("");
    let etag = cx.etag_plain(&(start, origin));
    if cx.fresh(&etag) {
        return Ok(Resp::NotModified(etag));
    }
    let (commits, _) = git::log(cx.repo, start, &[], &cx.path, &LogFilter::All, 0, ATOM_ITEMS)?;
    let path = cx.enc_path();
    let qs = cx.qs();
    let mut x = String::with_capacity(4096 + commits.len() * 1024);
    let text = |x: &mut String, s: &str| util::xml_escape_into(x, s);

    x.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\">\n<title>");
    let mut title = cx.entry.name.clone();
    if !cx.path.is_empty() {
        title = format!("{title}: {}", cx.path.to_str_lossy());
    }
    if let Some(h) = cx.q.get("h") {
        title = format!("{title} ({h})");
    }
    text(&mut x, &title);
    x.push_str("</title>\n");
    if !cx.entry.description.is_empty() {
        x.push_str("<subtitle>");
        text(&mut x, &cx.entry.description);
        x.push_str("</subtitle>\n");
    }
    let self_url = format!("{origin}{base}/atom/{path}{qs}");
    x.push_str("<id>");
    text(&mut x, &self_url);
    x.push_str("</id>\n<link rel=\"self\" href=\"");
    text(&mut x, &self_url);
    x.push_str("\"/>\n<link rel=\"alternate\" type=\"text/html\" href=\"");
    text(&mut x, &format!("{origin}{base}/log/{path}{qs}"));
    let _ = writeln!(x, "\"/>\n<updated>{}</updated>", util::fmt_rfc3339(commits.first().map(|c| c.committer.time).unwrap_or(0)));
    for c in &commits {
        let url = format!("{origin}{base}/commit/?id={}", c.id);
        x.push_str("<entry>\n<title>");
        text(&mut x, c.summary());
        x.push_str("</title>\n<id>");
        text(&mut x, &url);
        x.push_str("</id>\n<link rel=\"alternate\" type=\"text/html\" href=\"");
        text(&mut x, &url);
        let _ = write!(
            x,
            "\"/>\n<updated>{}</updated>\n<published>{}</published>\n<author><name>",
            util::fmt_rfc3339(c.committer.time),
            util::fmt_rfc3339(c.author.time)
        );
        text(&mut x, &c.author.name);
        x.push_str("</name><email>");
        text(&mut x, &c.author.email);
        x.push_str("</email></author>\n<content type=\"text\">");
        text(&mut x, &c.message);
        x.push_str("</content>\n</entry>\n");
    }
    x.push_str("</feed>\n");
    Ok(Resp::Bytes { body: x.into_bytes(), ctype: "application/atom+xml; charset=utf-8".into(), etag: Some(etag), filename: None, compress: true })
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
