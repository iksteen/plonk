//! Repository discovery and per-thread repository handles.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;

pub struct RepoEntry {
    /// URL name, e.g. `group/project`.
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub owner: String,
    /// Unique id, changes when the repo is re-opened during a rescan.
    pub uid: u64,
    /// Modification time and size of `config` when the repo was opened.
    config_stamp: Option<(std::time::SystemTime, u64)>,
    shared: gix::ThreadSafeRepository,
}

impl RepoEntry {
    /// A fresh handle, for use on threads outside the request workers.
    pub fn shared_handle(&self) -> gix::Repository {
        self.shared.to_thread_local()
    }
}

#[derive(Default)]
pub struct Registry {
    pub list: Vec<Arc<RepoEntry>>,
    map: HashMap<String, Arc<RepoEntry>>,
}

impl Registry {
    pub fn get(&self, name: &str) -> Option<&Arc<RepoEntry>> {
        self.map.get(name)
    }
}

pub static REGISTRY: std::sync::LazyLock<ArcSwap<Registry>> =
    std::sync::LazyLock::new(|| ArcSwap::from_pointee(Registry::default()));

static NEXT_UID: AtomicU64 = AtomicU64::new(1);

pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub max_depth: usize,
    pub export_ok: bool,
}

/// Scan all roots and build a new registry, reusing already-open repositories when unchanged.
pub fn scan(opts: &ScanOptions, prev: &Registry) -> Registry {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for root in &opts.roots {
        let Ok(root) = root.canonicalize() else {
            eprintln!("plonk: cannot access {}", root.display());
            continue;
        };
        if let Some(git_dir) = git_dir_of(&root) {
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".into());
            let bare = git_dir == root;
            found.push((strip_git(&name).to_owned(), git_dir));
            // A work tree may still contain other repositories (e.g. a checkout of many projects).
            if !bare {
                walk(&root, &root, 0, opts.max_depth, &mut found);
            }
        } else {
            walk(&root, &root, 0, opts.max_depth, &mut found);
        }
    }

    let mut list = Vec::with_capacity(found.len());
    let mut map = HashMap::with_capacity(found.len());
    for (name, git_dir) in found {
        if map.contains_key(&name) {
            continue;
        }
        if opts.export_ok && !git_dir.join("git-daemon-export-ok").exists() {
            continue;
        }
        let description = read_description(&git_dir);
        let config_stamp = config_stamp(&git_dir);
        let entry = match prev.get(&name) {
            // Same repository with unchanged config: keep the open handle (and its caches).
            // A changed config (e.g. gitweb.owner) re-opens it, picking up every setting.
            Some(e) if e.path == git_dir && e.config_stamp == config_stamp => Arc::new(RepoEntry {
                name: name.clone(),
                path: git_dir,
                description,
                owner: e.owner.clone(),
                uid: e.uid,
                config_stamp,
                shared: e.shared.clone(),
            }),
            _ => match open(&git_dir) {
                Ok(shared) => {
                    let owner = shared
                        .to_thread_local()
                        .config_snapshot()
                        .string("gitweb.owner")
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    Arc::new(RepoEntry {
                        name: name.clone(),
                        path: git_dir,
                        description,
                        owner,
                        uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
                        config_stamp,
                        shared,
                    })
                }
                Err(e) => {
                    eprintln!("plonk: skipping {}: {e}", git_dir.display());
                    continue;
                }
            },
        };
        map.insert(name, entry.clone());
        list.push(entry);
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Registry { list, map }
}

/// Per-thread, per-repository delta-base (pack) cache size.
pub static PACK_CACHE_BYTES: AtomicU64 = AtomicU64::new(32 * 1024 * 1024);

fn open(git_dir: &Path) -> gix::Result<gix::ThreadSafeRepository> {
    let opts = gix::open::Options::isolated()
        .open_path_as_is(true)
        .config_overrides([format!("core.deltaBaseCacheLimit={}", PACK_CACHE_BYTES.load(Ordering::Relaxed))]);
    gix::ThreadSafeRepository::open_opts(git_dir, opts)
}

fn config_stamp(git_dir: &Path) -> Option<(std::time::SystemTime, u64)> {
    let md = std::fs::metadata(git_dir.join("config")).ok()?;
    Some((md.modified().ok()?, md.len()))
}

fn strip_git(name: &str) -> &str {
    name.strip_suffix(".git").filter(|s| !s.is_empty()).unwrap_or(name)
}

/// If `dir` is a repository, return its git dir.
fn git_dir_of(dir: &Path) -> Option<PathBuf> {
    let dotgit = dir.join(".git");
    if dotgit.join("HEAD").is_file() {
        return Some(dotgit);
    }
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir() {
        return Some(dir.to_path_buf());
    }
    None
}

fn walk(root: &Path, dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut dirs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir() || t.is_symlink()).unwrap_or(false))
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for d in dirs {
        if let Some(git_dir) = git_dir_of(&d) {
            let rel = d.strip_prefix(root).unwrap_or(&d).to_string_lossy();
            let name = rel.split('/').map(strip_git).collect::<Vec<_>>().join("/");
            out.push((name, git_dir));
        } else if depth + 1 < max_depth {
            walk(root, &d, depth + 1, max_depth, out);
        }
    }
}

fn read_description(git_dir: &Path) -> String {
    let d = std::fs::read_to_string(git_dir.join("description")).unwrap_or_default();
    let d = d.trim();
    if d.starts_with("Unnamed repository;") {
        String::new()
    } else {
        d.to_owned()
    }
}

thread_local! {
    static HANDLES: RefCell<HashMap<u64, gix::Repository>> = RefCell::new(HashMap::new());
}

/// Per-thread object cache size for repository handles.
pub static OBJECT_CACHE_BYTES: AtomicU64 = AtomicU64::new(16 * 1024 * 1024);

/// Run `f` with a thread-local repository handle (keeps object/pack caches warm across requests).
pub fn with_repo<R>(entry: &RepoEntry, f: impl FnOnce(&gix::Repository) -> R) -> R {
    HANDLES.with(|h| {
        let mut h = h.borrow_mut();
        if !h.contains_key(&entry.uid) {
            if h.len() >= 64 {
                h.clear();
            }
            let mut repo = entry.shared.to_thread_local();
            repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES.load(Ordering::Relaxed) as usize);
            h.insert(entry.uid, repo);
        }
        f(&h[&entry.uid])
    })
}
