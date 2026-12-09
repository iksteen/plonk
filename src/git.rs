//! Git access layer on top of gitoxide, tuned for read-only browsing.

use std::sync::{Arc, LazyLock};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::{CommitRef, Kind, TagRef, TreeRefIter};

use crate::error::{AppError, Result};

#[derive(Clone, Debug)]
pub struct Sig {
    pub name: String,
    pub email: String,
    pub time: i64,
    pub offset: i32,
}

#[derive(Debug)]
pub struct CommitMeta {
    pub id: ObjectId,
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Sig,
    pub committer: Sig,
    pub message: String,
}

impl CommitMeta {
    pub fn summary(&self) -> &str {
        self.message.lines().next().unwrap_or("").trim()
    }

    /// The message without its summary line.
    pub fn body(&self) -> &str {
        match self.message.split_once('\n') {
            Some((_, rest)) => rest.trim_matches('\n'),
            None => "",
        }
    }
}

/// Commits are immutable: cache their decoded metadata across all threads and repositories.
static COMMITS: LazyLock<quick_cache::sync::Cache<ObjectId, Arc<CommitMeta>>> =
    LazyLock::new(|| quick_cache::sync::Cache::new(200_000));

fn sig(s: gix::actor::SignatureRef<'_>) -> Sig {
    let s = s.trim();
    let t = s.time().unwrap_or_default();
    Sig {
        name: s.name.to_str_lossy().into_owned(),
        email: s.email.to_str_lossy().into_owned(),
        time: t.seconds,
        offset: t.offset,
    }
}

pub fn commit(repo: &gix::Repository, id: ObjectId) -> Result<Arc<CommitMeta>> {
    if let Some(c) = COMMITS.get(&id) {
        return Ok(c);
    }
    let obj = repo.find_object(id)?;
    if obj.kind != Kind::Commit {
        return Err(AppError::not_found(format!("{id} is not a commit")));
    }
    let c = CommitRef::from_bytes(&obj.data, repo.object_hash())?;
    let meta = Arc::new(CommitMeta {
        id,
        tree: c.tree(),
        parents: c.parents().collect(),
        author: sig(c.author()?),
        committer: sig(c.committer()?),
        message: c.message.to_str_lossy().into_owned(),
    });
    COMMITS.insert(id, meta.clone());
    Ok(meta)
}

/// Resolve a revision (branch, tag, hex id, any rev-spec) to a commit id.
pub fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<ObjectId> {
    // Fast path: full branch names avoid the general rev-spec machinery.
    let id = if let Ok(Some(r)) = repo.try_find_reference(format!("refs/heads/{spec}").as_str()) {
        r.into_fully_peeled_id()?.detach()
    } else {
        repo.rev_parse_single(spec)
            .map_err(|_| AppError::not_found(format!("unknown revision '{spec}'")))?
            .detach()
    };
    peel_to_commit(repo, id)
}

pub fn peel_to_commit(repo: &gix::Repository, mut id: ObjectId) -> Result<ObjectId> {
    for _ in 0..16 {
        let obj = repo.find_object(id)?;
        match obj.kind {
            Kind::Commit => return Ok(id),
            Kind::Tag => id = TagRef::from_bytes(&obj.data, repo.object_hash())?.target(),
            _ => break,
        }
    }
    Err(AppError::not_found(format!("{id} does not point to a commit")))
}

/// The symbolic name HEAD points to, shortened (e.g. `main`).
pub fn head_branch(repo: &gix::Repository) -> Option<String> {
    repo.head_name()
        .ok()
        .flatten()
        .map(|n| n.shorten().to_str_lossy().into_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Branch,
    Tag,
}

#[derive(Debug, Clone)]
pub struct RefInfo {
    pub name: String,
    pub kind: RefKind,
    /// Commit the ref eventually points at (if any).
    pub commit: Option<Arc<CommitMeta>>,
    /// For annotated tags: tagger and message summary.
    pub tagger: Option<Sig>,
    pub tag_message: Option<String>,
}

impl RefInfo {
    /// Time used for sorting/displaying: tagger time for annotated tags, else commit time.
    pub fn time(&self) -> i64 {
        self.tagger
            .as_ref()
            .map(|t| t.time)
            .or_else(|| self.commit.as_ref().map(|c| c.committer.time))
            .unwrap_or(0)
    }
}

/// List branches and tags, newest first.
/// What every repository page needs from the refs: the branch names (for the
/// switcher) and a fingerprint of all branches and tags (for ETags).
pub struct RefsSnapshot {
    pub branches: Vec<String>,
    /// The branch HEAD points to, if any.
    pub head: Option<String>,
    /// Changes whenever a branch or tag is created, deleted or moved. Tag objects are
    /// immutable, so their id stands in for everything they peel to.
    pub fingerprint: u64,
}

/// Snapshots by repository uid, with the time they were taken.
static REFS: LazyLock<quick_cache::sync::Cache<u64, (std::time::Instant, Arc<RefsSnapshot>)>> =
    LazyLock::new(|| quick_cache::sync::Cache::new(4096));

/// How long a snapshot is reused: ref changes show up in pages and ETags within this.
const REFS_TTL: std::time::Duration = std::time::Duration::from_secs(1);

/// The refs snapshot of the repository with the given uid, rescanned at most once per [`REFS_TTL`].
pub fn refs_snapshot(repo: &gix::Repository, uid: u64) -> Result<Arc<RefsSnapshot>> {
    if let Some((at, snap)) = REFS.get(&uid)
        && at.elapsed() < REFS_TTL
    {
        return Ok(snap);
    }
    use std::hash::Hasher;
    let mut h = std::hash::DefaultHasher::new();
    let mut branches = Vec::new();
    let platform = repo.references()?;
    for (iter, is_branch) in [(platform.local_branches()?, true), (platform.tags()?, false)] {
        for r in iter.flatten() {
            h.write(r.name().as_bstr());
            h.write_u8(0);
            if let Some(id) = r.try_id() {
                h.write(id.as_bytes());
            }
            h.write_u8(0xff);
            if is_branch {
                branches.push(r.name().shorten().to_str_lossy().into_owned());
            }
        }
    }
    branches.sort();
    let head = head_branch(repo);
    if let Some(b) = &head {
        h.write(b.as_bytes());
    }
    let snap = Arc::new(RefsSnapshot { branches, head, fingerprint: h.finish() });
    REFS.insert(uid, (std::time::Instant::now(), snap.clone()));
    Ok(snap)
}

pub fn refs(repo: &gix::Repository) -> Result<(Vec<RefInfo>, Vec<RefInfo>)> {
    let mut branches = Vec::new();
    let mut tags = Vec::new();
    let platform = repo.references()?;
    for (iter, kind) in [
        (platform.local_branches()?, RefKind::Branch),
        (platform.tags()?, RefKind::Tag),
    ] {
        for r in iter {
            let Ok(r) = r else { continue };
            let name = r.name().shorten().to_str_lossy().into_owned();
            let Some(target) = r.try_id().map(|i| i.detach()) else { continue };
            let mut info = RefInfo {
                name,
                kind,
                commit: None,
                tagger: None,
                tag_message: None,
            };
            let mut id = target;
            for _ in 0..16 {
                let Ok(obj) = repo.find_object(id) else { break };
                match obj.kind {
                    Kind::Commit => {
                        info.commit = commit(repo, id).ok();
                        break;
                    }
                    Kind::Tag => {
                        let Ok(t) = TagRef::from_bytes(&obj.data, repo.object_hash()) else {
                            break;
                        };
                        if info.tagger.is_none() {
                            info.tagger = t.tagger().ok().flatten().map(sig);
                            info.tag_message = Some(
                                t.message.to_str_lossy().lines().next().unwrap_or("").to_owned(),
                            );
                        }
                        id = t.target();
                    }
                    _ => break,
                }
            }
            match kind {
                RefKind::Branch => branches.push(info),
                RefKind::Tag => tags.push(info),
            }
        }
    }
    branches.sort_by_key(|r| std::cmp::Reverse(r.time()));
    tags.sort_by_key(|r| std::cmp::Reverse(r.time()));
    Ok((branches, tags))
}

/// Newest commit time over all branches, used for the repository index.
pub fn last_change(repo: &gix::Repository) -> Option<i64> {
    let platform = repo.references().ok()?;
    let mut best = None;
    for r in platform.local_branches().ok()?.flatten() {
        let Some(id) = r.try_id() else { continue };
        if let Ok(c) = commit(repo, id.detach()) {
            best = best.max(Some(c.committer.time));
        }
    }
    if best.is_none()
        && let Ok(id) = repo.head_id() {
            best = commit(repo, id.detach()).ok().map(|c| c.committer.time);
        }
    best
}

#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub name: BString,
    pub mode: gix::objs::tree::EntryMode,
    pub id: ObjectId,
}

/// What a path inside a commit resolves to.
pub enum Resolved {
    Tree(ObjectId),
    Blob { id: ObjectId, mode: gix::objs::tree::EntryMode },
    Submodule(ObjectId),
}

/// Look up the tree entry for `path` (components separated by `/`) starting at tree `root`.
pub fn entry_at(repo: &gix::Repository, root: ObjectId, path: &[u8]) -> Result<Option<(gix::objs::tree::EntryMode, ObjectId)>> {
    let mut cur = root;
    let mut mode = gix::objs::tree::EntryKind::Tree.into();
    let mut comps = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).peekable();
    while let Some(comp) = comps.next() {
        let obj = repo.find_object(cur)?;
        if obj.kind != Kind::Tree {
            return Ok(None);
        }
        let found = TreeRefIter::from_bytes(&obj.data, repo.object_hash())
            .filter_map(|e| e.ok())
            .find(|e| e.filename == comp)
            .map(|e| (e.mode, e.oid.to_owned()));
        match found {
            Some((m, id)) => {
                if comps.peek().is_some() && !m.is_tree() {
                    return Ok(None);
                }
                mode = m;
                cur = id;
            }
            None => return Ok(None),
        }
    }
    Ok(Some((mode, cur)))
}

pub fn resolve_path(repo: &gix::Repository, commit: &CommitMeta, path: &[u8]) -> Result<Resolved> {
    match entry_at(repo, commit.tree, path)? {
        None => Err(AppError::not_found(format!(
            "path '{}' not found",
            path.to_str_lossy()
        ))),
        Some((m, id)) if m.is_tree() => Ok(Resolved::Tree(id)),
        Some((m, id)) if m.is_commit() => Ok(Resolved::Submodule(id)),
        Some((mode, id)) => Ok(Resolved::Blob { id, mode }),
    }
}

/// List a tree, directories first, then files, each sorted by name.
pub fn list_tree(repo: &gix::Repository, id: ObjectId) -> Result<Vec<TreeEntry>> {
    let obj = repo.find_object(id)?;
    let mut entries: Vec<TreeEntry> = TreeRefIter::from_bytes(&obj.data, repo.object_hash())
        .filter_map(|e| e.ok())
        .map(|e| TreeEntry {
            name: e.filename.to_owned(),
            mode: e.mode,
            id: e.oid.to_owned(),
        })
        .collect();
    entries.sort_by(|a, b| {
        b.mode
            .is_tree()
            .cmp(&a.mode.is_tree())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

pub fn blob_size(repo: &gix::Repository, id: ObjectId) -> Option<u64> {
    repo.find_header(id).ok().map(|h| h.size())
}

pub fn blob(repo: &gix::Repository, id: ObjectId) -> Result<Vec<u8>> {
    let obj = repo.find_object(id)?;
    if obj.kind != Kind::Blob {
        return Err(AppError::not_found(format!("{id} is not a blob")));
    }
    Ok(obj.detach().data)
}

/// Which commits a log shows. Needles are lowercase; matching ignores case.
pub enum LogFilter {
    All,
    Message(String),
    Author(String),
    Committer(String),
}

impl LogFilter {
    fn matches(&self, c: &CommitMeta) -> bool {
        let has = |hay: &str, needle: &str| hay.to_lowercase().contains(needle);
        match self {
            LogFilter::All => true,
            LogFilter::Message(n) => has(&c.message, n),
            LogFilter::Author(n) => has(&c.author.name, n) || has(&c.author.email, n),
            LogFilter::Committer(n) => has(&c.committer.name, n) || has(&c.committer.email, n),
        }
    }
}

/// Walk history from `start`, newest first, leaving out `hidden` and their ancestors, and
/// optionally only commits touching `path` and matching `filter`.
/// Returns up to `limit` commits after skipping `skip` matching ones, plus whether more exist.
pub fn log(
    repo: &gix::Repository,
    start: ObjectId,
    hidden: &[ObjectId],
    path: &[u8],
    filter: &LogFilter,
    skip: usize,
    limit: usize,
) -> Result<(Vec<Arc<CommitMeta>>, bool)> {
    use gix::revision::walk::Sorting;
    use gix::traverse::commit::simple::CommitTimeOrder;

    let walk = repo
        .rev_walk([start])
        .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
        .with_hidden(hidden.iter().copied())
        .all()?;
    let mut out = Vec::with_capacity(limit);
    let mut skipped = 0;
    let mut path_filter = (!path.is_empty()).then(|| PathFilter::new(path));
    for info in walk {
        let info = info?;
        if let Some(f) = path_filter.as_mut() {
            let parents: smallvec::SmallVec<[ObjectId; 2]> = info.parent_ids().map(|p| p.detach()).collect();
            if !f.touches(repo, info.id, &parents)? {
                continue;
            }
        }
        let meta = match filter {
            LogFilter::All => None,
            _ => {
                let c = commit(repo, info.id)?;
                if !filter.matches(&c) {
                    continue;
                }
                Some(c)
            }
        };
        if skipped < skip {
            skipped += 1;
            continue;
        }
        if out.len() == limit {
            return Ok((out, true));
        }
        out.push(match meta {
            Some(c) => c,
            None => commit(repo, info.id)?,
        });
    }
    Ok((out, false))
}

/// commit -> root tree. Immutable, so shared by all requests.
static TREE_OF: LazyLock<quick_cache::sync::Cache<ObjectId, ObjectId>> =
    LazyLock::new(|| quick_cache::sync::Cache::new(500_000));

/// (tree, hash of remaining path) -> id of the entry at the end of that path. Immutable too.
static PATH_LOOKUP: LazyLock<quick_cache::sync::Cache<(ObjectId, u64), Option<ObjectId>>> =
    LazyLock::new(|| quick_cache::sync::Cache::new(1_000_000));

/// Decides whether commits change a path. Lookups are memoised per (tree, sub-path) across
/// requests: consecutive commits share most subtrees, and loading large trees from deltified
/// packs is by far the dominant cost of path-limited history.
struct PathFilter<'p> {
    comps: Vec<&'p [u8]>,
    /// Hash of `comps[depth..]` for each depth.
    suffix_hash: Vec<u64>,
}

impl<'p> PathFilter<'p> {
    fn new(path: &'p [u8]) -> Self {
        let comps: Vec<&[u8]> = path.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
        let suffix_hash = (0..comps.len()).map(|d| crate::util::hash64(&comps[d..])).collect();
        PathFilter { comps, suffix_hash }
    }

    fn tree_of(&mut self, repo: &gix::Repository, commit: ObjectId) -> Result<ObjectId> {
        if let Some(t) = TREE_OF.get(&commit) {
            return Ok(t);
        }
        let obj = repo.find_object(commit)?;
        let tree = gix::objs::CommitRefIter::from_bytes(&obj.data, repo.object_hash())
            .tree_id()
            .map_err(|e| AppError::internal(e.to_string()))?;
        TREE_OF.insert(commit, tree);
        Ok(tree)
    }

    fn lookup(&mut self, repo: &gix::Repository, tree: ObjectId, depth: usize) -> Result<Option<ObjectId>> {
        let remaining = self.comps.len() - depth;
        if remaining == 0 {
            return Ok(Some(tree));
        }
        let key = (tree, self.suffix_hash[depth]);
        if let Some(v) = PATH_LOOKUP.get(&key) {
            return Ok(v);
        }
        let obj = repo.find_object(tree)?;
        let comp = self.comps[depth];
        let found = if obj.kind == Kind::Tree {
            TreeRefIter::from_bytes(&obj.data, repo.object_hash())
                .filter_map(|e| e.ok())
                .find(|e| e.filename == comp)
                .map(|e| (e.mode, e.oid.to_owned()))
        } else {
            None
        };
        drop(obj);
        let res = match found {
            Some((_, id)) if remaining == 1 => Some(id),
            Some((m, id)) if m.is_tree() => self.lookup(repo, id, depth + 1)?,
            _ => None,
        };
        PATH_LOOKUP.insert(key, res);
        Ok(res)
    }

    /// A commit identical at the path to any parent is skipped, like git's default history simplification.
    fn touches(&mut self, repo: &gix::Repository, id: ObjectId, parents: &[ObjectId]) -> Result<bool> {
        let tree = self.tree_of(repo, id)?;
        let mine = self.lookup(repo, tree, 0)?;
        if parents.is_empty() {
            return Ok(mine.is_some());
        }
        for p in parents {
            let pt = self.tree_of(repo, *p)?;
            if self.lookup(repo, pt, 0)? == mine {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Diffs

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
    Renamed,
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub kind: ChangeKind,
    pub old_path: BString,
    pub new_path: BString,
    pub old_id: ObjectId,
    pub new_id: ObjectId,
    pub old_mode: Option<gix::objs::tree::EntryMode>,
    pub new_mode: Option<gix::objs::tree::EntryMode>,
}

impl FileChange {
    pub fn path(&self) -> &BStr {
        if self.kind == ChangeKind::Deleted {
            self.old_path.as_ref()
        } else {
            self.new_path.as_ref()
        }
    }
}

/// Changes between two trees (old may be `None` for root commits), with exact rename detection.
pub fn tree_changes(repo: &gix::Repository, old: Option<ObjectId>, new: ObjectId) -> Result<Vec<FileChange>> {
    use gix::diff::tree::recorder::Change;

    let old_data = match old {
        Some(id) => repo.find_object(id)?.detach().data,
        None => Vec::new(),
    };
    let new_data = repo.find_object(new)?.detach().data;
    let mut rec = gix::diff::tree::Recorder::default();
    let mut state = gix::diff::tree::State::default();
    gix::diff::tree(
        TreeRefIter::from_bytes(&old_data, repo.object_hash()),
        TreeRefIter::from_bytes(&new_data, repo.object_hash()),
        &mut state,
        &repo.objects,
        &mut rec,
    )
    .map_err(|e| AppError::internal(e.to_string()))?;

    let null = ObjectId::null(repo.object_hash());
    let mut out: Vec<FileChange> = Vec::with_capacity(rec.records.len());
    for ch in rec.records {
        match ch {
            Change::Addition { entry_mode, oid, path, .. } if !entry_mode.is_tree() => out.push(FileChange {
                kind: ChangeKind::Added,
                old_path: path.clone(),
                new_path: path,
                old_id: null,
                new_id: oid,
                old_mode: None,
                new_mode: Some(entry_mode),
            }),
            Change::Deletion { entry_mode, oid, path, .. } if !entry_mode.is_tree() => out.push(FileChange {
                kind: ChangeKind::Deleted,
                old_path: path.clone(),
                new_path: path,
                old_id: oid,
                new_id: null,
                old_mode: Some(entry_mode),
                new_mode: None,
            }),
            Change::Modification {
                previous_entry_mode,
                previous_oid,
                entry_mode,
                oid,
                path,
            } if !entry_mode.is_tree() || !previous_entry_mode.is_tree() => {
                if entry_mode.is_tree() || previous_entry_mode.is_tree() {
                    // file <-> directory: show as delete + add of the file side
                    if previous_entry_mode.is_tree() {
                        out.push(FileChange {
                            kind: ChangeKind::Added,
                            old_path: path.clone(),
                            new_path: path,
                            old_id: null,
                            new_id: oid,
                            old_mode: None,
                            new_mode: Some(entry_mode),
                        });
                    } else {
                        out.push(FileChange {
                            kind: ChangeKind::Deleted,
                            old_path: path.clone(),
                            new_path: path,
                            old_id: previous_oid,
                            new_id: null,
                            old_mode: Some(previous_entry_mode),
                            new_mode: None,
                        });
                    }
                } else {
                    out.push(FileChange {
                        kind: ChangeKind::Modified,
                        old_path: path.clone(),
                        new_path: path,
                        old_id: previous_oid,
                        new_id: oid,
                        old_mode: Some(previous_entry_mode),
                        new_mode: Some(entry_mode),
                    })
                }
            }
            _ => {}
        }
    }

    // Exact rename detection: pair deletions and additions with identical blob ids.
    let empty_blob = ObjectId::empty_blob(repo.object_hash());
    let mut deleted: std::collections::HashMap<ObjectId, Vec<usize>> = Default::default();
    for (i, c) in out.iter().enumerate() {
        if c.kind == ChangeKind::Deleted && c.old_id != empty_blob {
            deleted.entry(c.old_id).or_default().push(i);
        }
    }
    if !deleted.is_empty() {
        let mut remove = vec![false; out.len()];
        for i in 0..out.len() {
            if out[i].kind != ChangeKind::Added {
                continue;
            }
            if let Some(v) = deleted.get_mut(&out[i].new_id)
                && let Some(d) = v.pop() {
                    let (old_path, old_mode) = (out[d].old_path.clone(), out[d].old_mode);
                    let c = &mut out[i];
                    c.kind = ChangeKind::Renamed;
                    c.old_path = old_path;
                    c.old_id = c.new_id;
                    c.old_mode = old_mode;
                    remove[d] = true;
                }
        }
        let mut i = 0;
        out.retain(|_| {
            i += 1;
            !remove[i - 1]
        });
    }
    out.sort_by(|a, b| a.path().cmp(b.path()));
    Ok(out)
}

/// One line of a unified diff.
pub enum DiffLine<'a> {
    Hunk { old_start: u32, old_len: u32, new_start: u32, new_len: u32 },
    Context(&'a [u8]),
    Add(&'a [u8]),
    Del(&'a [u8]),
}

/// A computed text diff between two blobs.
pub struct TextDiff {
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    pub adds: u32,
    pub dels: u32,
    hunks: Vec<gix::diff::blob::Hunk>,
}

impl TextDiff {
    #[cfg(test)]
    pub fn compute(old: Vec<u8>, new: Vec<u8>) -> TextDiff {
        Self::compute_with(old, new, false)
    }

    /// With `ignore_ws`, lines that differ only in whitespace compare equal (like `git diff -w`);
    /// output still shows the original lines.
    pub fn compute_with(old: Vec<u8>, new: Vec<u8>, ignore_ws: bool) -> TextDiff {
        use gix::diff::blob::{Algorithm, Diff, InternedInput, sources::byte_lines};
        let diff = if ignore_ws {
            let squash = |d: &[u8]| -> Vec<Vec<u8>> {
                split_lines(d)
                    .into_iter()
                    .map(|l| l.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect())
                    .collect()
            };
            let (a, b) = (squash(&old), squash(&new));
            let mut input: InternedInput<&[u8]> = InternedInput::default();
            input.update_before(a.iter().map(Vec::as_slice));
            input.update_after(b.iter().map(Vec::as_slice));
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_lines(&input);
            diff
        } else {
            let input = InternedInput::new(byte_lines(&old), byte_lines(&new));
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_lines(&input);
            diff
        };
        let hunks: Vec<_> = diff.hunks().collect();
        TextDiff {
            adds: diff.count_additions(),
            dels: diff.count_removals(),
            hunks,
            old,
            new,
        }
    }

    /// Emit unified diff lines with `context` lines around changes.
    pub fn unified<'s>(&'s self, context: u32, mut emit: impl FnMut(DiffLine<'s>)) {
        let old_lines: Vec<&'s [u8]> = split_lines(&self.old);
        let new_lines: Vec<&'s [u8]> = split_lines(&self.new);
        let mut i = 0;
        while i < self.hunks.len() {
            // Group hunks whose context overlaps.
            let mut j = i;
            while j + 1 < self.hunks.len()
                && self.hunks[j + 1].before.start - self.hunks[j].before.end <= 2 * context
            {
                j += 1;
            }
            let first = &self.hunks[i];
            let last = &self.hunks[j];
            let old_start = first.before.start.saturating_sub(context);
            let old_end = (last.before.end + context).min(old_lines.len() as u32);
            let lead = first.before.start - old_start;
            let new_start = first.after.start - lead;
            let trail = old_end - last.before.end;
            let new_end = last.after.end + trail;
            emit(DiffLine::Hunk {
                old_start: if old_end > old_start { old_start + 1 } else { old_start },
                old_len: old_end - old_start,
                new_start: if new_end > new_start { new_start + 1 } else { new_start },
                new_len: new_end - new_start,
            });
            let mut pos = old_start;
            for h in &self.hunks[i..=j] {
                for l in pos..h.before.start {
                    emit(DiffLine::Context(old_lines[l as usize]));
                }
                for l in h.before.clone() {
                    emit(DiffLine::Del(old_lines[l as usize]));
                }
                for l in h.after.clone() {
                    emit(DiffLine::Add(new_lines[l as usize]));
                }
                pos = h.before.end;
            }
            for l in pos..old_end {
                emit(DiffLine::Context(old_lines[l as usize]));
            }
            i = j + 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Blame

/// Blame `path` as of commit `start`: entries in file order, plus the file's content.
pub fn blame(repo: &gix::Repository, start: ObjectId, path: &[u8]) -> Result<(Vec<gix::blame::BlameEntry>, Vec<u8>)> {
    // `Repository::blame_file` builds an index from HEAD's tree first (to read
    // .gitattributes), which is slow in large bare repositories. Blob diffs here
    // need no attributes, so use an empty index instead.
    let index = gix::index::State::new(repo.object_hash());
    let attrs = repo.attributes_only(&index, gix::worktree::stack::state::attributes::Source::IdMapping)?;
    let mut resources = gix::diff::resource_cache(
        repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        (*attrs).clone(),
        Default::default(),
    )?;
    let outcome = gix::blame::file(
        &repo.objects,
        gix::blame::Start::Commit(start),
        repo.commit_graph_if_enabled()?,
        &mut resources,
        path.as_bstr(),
        gix::blame::Options {
            diff_algorithm: gix::diff::blob::Algorithm::Histogram,
            ranges: Default::default(),
            since: None,
            // Follow renames, like `git blame`.
            rewrites: Some(Default::default()),
            debug_track_path: false,
        },
    )?;
    let mut entries = outcome.entries;
    entries.sort_by_key(|e| e.start_in_blamed_file);
    Ok((entries, outcome.blob))
}

/// Format a hunk header the way git does (`,1` lengths are omitted).
pub fn hunk_header(old_start: u32, old_len: u32, new_start: u32, new_len: u32) -> String {
    let range = |s: u32, l: u32| if l == 1 { s.to_string() } else { format!("{s},{l}") };
    format!("@@ -{} +{} @@", range(old_start, old_len), range(new_start, new_len))
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&b| b == b'\n').collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(old: &str, new: &str) -> String {
        let d = TextDiff::compute(old.as_bytes().to_vec(), new.as_bytes().to_vec());
        let mut s = String::new();
        d.unified(3, |l| match l {
            DiffLine::Hunk { old_start, old_len, new_start, new_len } => {
                s.push_str(&(hunk_header(old_start, old_len, new_start, new_len) + "\n"))
            }
            DiffLine::Context(t) => s.push_str(&format!(" {}", t.to_str_lossy())),
            DiffLine::Add(t) => s.push_str(&format!("+{}", t.to_str_lossy())),
            DiffLine::Del(t) => s.push_str(&format!("-{}", t.to_str_lossy())),
        });
        s
    }

    #[test]
    fn unified_matches_git() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n";
        let new = "1\n2\nthree\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\nfourteen\n15\n";
        assert_eq!(
            render(old, new),
            "@@ -1,6 +1,6 @@\n 1\n 2\n-3\n+three\n 4\n 5\n 6\n@@ -11,5 +11,5 @@\n 11\n 12\n 13\n-14\n+fourteen\n 15\n"
        );
        assert_eq!(render("", "a\n"), "@@ -0,0 +1 @@\n+a\n");
        assert_eq!(render("a\n", ""), "@@ -1 +0,0 @@\n-a\n");
    }
}

