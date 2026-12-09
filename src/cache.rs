//! Rendered-fragment cache. Git objects are immutable, so anything keyed on
//! object ids never needs invalidation; we only bound memory.

use std::sync::{Arc, OnceLock};

use quick_cache::Weighter;
use quick_cache::sync::Cache;

use crate::error::Result;

#[derive(Clone)]
struct ByteWeighter;

impl Weighter<String, Arc<str>> for ByteWeighter {
    fn weight(&self, key: &String, val: &Arc<str>) -> u64 {
        (key.len() + val.len() + 64) as u64
    }
}

static RENDERED: OnceLock<Cache<String, Arc<str>, ByteWeighter>> = OnceLock::new();

pub fn init(bytes: u64) {
    let _ = RENDERED.set(Cache::with_weighter((bytes / 16384).max(64) as usize, bytes, ByteWeighter));
}

/// Fetch `key` from the cache or render it with `f`.
pub fn get_or(key: String, f: impl FnOnce() -> Result<String>) -> Result<Arc<str>> {
    let Some(cache) = RENDERED.get() else {
        return f().map(Arc::from);
    };
    if let Some(v) = cache.get(&key) {
        return Ok(v);
    }
    let v: Arc<str> = Arc::from(f()?);
    cache.insert(key, v.clone());
    Ok(v)
}
