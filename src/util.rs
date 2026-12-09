//! Small helpers: URL encoding, query parsing, time formatting, hashing.

use std::fmt::Write as _;
use std::hash::{BuildHasher, Hash};

use percent_encoding::{AsciiSet, CONTROLS, percent_decode, utf8_percent_encode};

/// Characters escaped inside a URL path segment-ish string (we keep `/`).
const PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\')
    .add(b'^')
    .add(b'|')
    .add(b'[')
    .add(b']')
    .add(b'\'');

/// Characters escaped inside a query value.
const QUERY: &AsciiSet = &PATH.add(b'&').add(b'=').add(b'+').add(b'/').add(b';');

/// Percent-encode a (possibly non-UTF-8) repository path for use in a URL path.
pub fn enc_path(path: &[u8]) -> String {
    percent_encoding::percent_encode(path, PATH).to_string()
}

/// Percent-encode a query value.
pub fn enc_query(v: &str) -> String {
    utf8_percent_encode(v, QUERY).to_string()
}

/// Decode a percent-encoded URL component into raw bytes.
pub fn dec(s: &str) -> Vec<u8> {
    percent_decode(s.as_bytes()).collect()
}

/// Minimal `application/x-www-form-urlencoded` query parser.
#[derive(Default, Debug)]
pub struct Query {
    pairs: Vec<(String, String)>,
}

impl Query {
    pub fn parse(qs: &str) -> Self {
        let pairs = qs
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                let de = |s: &str| {
                    let s = s.replace('+', " ");
                    String::from_utf8_lossy(&dec(&s)).into_owned()
                };
                (de(k), de(v))
            })
            .collect();
        Query { pairs }
    }

    /// This query with `changes` applied (`None` removes a key), as `?a=b&...` or an empty string.
    pub fn with(&self, changes: &[(&str, Option<&str>)]) -> String {
        let mut out = String::new();
        let mut push = |k: &str, v: &str| {
            out.push(if out.is_empty() { '?' } else { '&' });
            out.push_str(&enc_query(k));
            out.push('=');
            out.push_str(&enc_query(v));
        };
        for (k, v) in &self.pairs {
            if !changes.iter().any(|(ck, _)| ck == k) && !v.is_empty() {
                push(k, v);
            }
        }
        for (k, v) in changes {
            if let Some(v) = v {
                push(k, v);
            }
        }
        out
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }
}

/// Format a unix timestamp with a fixed UTC offset (in seconds) as `YYYY-MM-DD HH:MM:SS +ZZZZ`.
pub fn fmt_time(secs: i64, offset: i32) -> String {
    let local = secs + offset as i64;
    let days = local.div_euclid(86400);
    let sod = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let sign = if offset < 0 { '-' } else { '+' };
    let off = offset.unsigned_abs();
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} {sign}{:02}{:02}",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60,
        off / 3600,
        (off / 60) % 60
    )
}

/// Format a timestamp as an RFC 2822 date (for patches), honouring the offset.
pub fn fmt_rfc2822(secs: i64, offset: i32) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = secs + offset as i64;
    let days = local.div_euclid(86400);
    let sod = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let sign = if offset < 0 { '-' } else { '+' };
    let off = offset.unsigned_abs();
    format!(
        "{}, {d} {} {y} {:02}:{:02}:{:02} {sign}{:02}{:02}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        sod / 3600,
        (sod / 60) % 60,
        sod % 60,
        off / 3600,
        (off / 60) % 60
    )
}

/// Format a timestamp as RFC 3339 in UTC (for Atom feeds).
pub fn fmt_rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", sod / 3600, (sod / 60) % 60, sod % 60)
}

/// Escape text for XML, dropping characters XML 1.0 does not allow.
pub fn xml_escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Human friendly relative age, cgit style.
pub fn age(secs: i64) -> String {
    let d = (now() - secs).max(0);
    let (n, unit) = match d {
        0..120 => (d, "sec"),
        120..7200 => (d / 60, "min"),
        7200..172_800 => (d / 3600, "hour"),
        172_800..1_209_600 => (d / 86400, "day"),
        1_209_600..5_184_000 => (d / 604_800, "week"),
        5_184_000..63_072_000 => (d / 2_592_000, "month"),
        _ => (d / 31_536_000, "year"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// CSS class bucket for ages so recent activity can be highlighted.
pub fn age_class(secs: i64) -> &'static str {
    let d = now() - secs;
    if d < 3600 * 24 {
        "age-day"
    } else if d < 3600 * 24 * 7 {
        "age-week"
    } else if d < 3600 * 24 * 60 {
        "age-month"
    } else {
        "age-old"
    }
}

/// Human readable byte size.
pub fn size(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else if n < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GiB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Fast non-cryptographic hash of anything hashable, for ETags.
pub fn hash64<T: Hash + ?Sized>(v: &T) -> u64 {
    static STATE: std::sync::LazyLock<std::hash::RandomState> =
        std::sync::LazyLock::new(std::hash::RandomState::new);
    
    
    STATE.hash_one(v)
}

/// Heuristic: treat data as binary if it contains a NUL byte in the first 8000 bytes (like git).
pub fn is_binary(data: &[u8]) -> bool {
    memchr::memchr(0, &data[..data.len().min(8000)]).is_some()
}

/// Escape text for HTML into `out`.
pub fn escape_into(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'&' => "&amp;",
            b'"' => "&quot;",
            _ => continue,
        };
        out.push_str(&s[last..i]);
        out.push_str(rep);
        last = i + 1;
    }
    out.push_str(&s[last..]);
}

/// Count lines (a trailing line without newline counts as a line).
pub fn line_count(data: &[u8]) -> usize {
    let n = memchr::memchr_iter(b'\n', data).count();
    if data.last().is_some_and(|&b| b != b'\n') { n + 1 } else { n }
}

/// Write line-number gutter HTML (`<a id=Ln href=#Ln>n</a>`) for `n` lines.
pub fn gutter(n: usize) -> String {
    let mut s = String::with_capacity(n * 24);
    for i in 1..=n {
        let _ = writeln!(s, "<a id=\"L{i}\" href=\"#L{i}\">{i}</a>");
    }
    s
}

/// Split a byte path into the parent directory and the file name.
pub fn split_path(path: &[u8]) -> (&[u8], &[u8]) {
    match memchr::memrchr(b'/', path) {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(fmt_time(0, 0), "1970-01-01 00:00:00 +0000");
        assert_eq!(fmt_time(1_700_000_000, 3600), "2023-11-14 23:13:20 +0100");
        assert_eq!(fmt_time(951_782_400, -18000), "2000-02-28 19:00:00 -0500");
        assert_eq!(fmt_rfc2822(1_700_000_000, 0), "Tue, 14 Nov 2023 22:13:20 +0000");
    }

    #[test]
    fn query() {
        let q = Query::parse("h=feature%2Ffoo&ofs=50&x=a+b&empty=");
        assert_eq!(q.get("h"), Some("feature/foo"));
        assert_eq!(q.get("ofs"), Some("50"));
        assert_eq!(q.get("x"), Some("a b"));
        assert_eq!(q.get("empty"), None);
    }

    #[test]
    fn encoding() {
        assert_eq!(enc_path(b"a b/c#d"), "a%20b/c%23d");
        assert_eq!(enc_query("feature/x&y"), "feature%2Fx%26y");
        assert_eq!(dec("a%20b"), b"a b");
    }
}
