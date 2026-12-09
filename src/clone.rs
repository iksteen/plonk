//! Read-only cloning over git's smart HTTP protocol.
//!
//! gitoxide has no server side for fetch negotiation, so this hands requests to
//! `git upload-pack --stateless-rpc`, which is what `git http-backend` does too:
//!
//! * `GET  /<repo>/info/refs?service=git-upload-pack` -> ref advertisement
//! * `POST /<repo>/git-upload-pack`                   -> negotiation + pack
//!
//! Pushing (`git-receive-pack`) is always refused. Each request runs one git
//! process; the number running at once is capped, and excess requests get a
//! 503 so that a burst of clones cannot starve page rendering.

use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use actix_web::http::StatusCode;
use actix_web::http::header::{self, ContentEncoding};
use actix_web::web::Bytes;
use actix_web::{HttpRequest, HttpResponse, dev, web};
use futures_core::Stream;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;

use crate::repos::RepoEntry;
use crate::util::Query;

/// Largest accepted negotiation request (after decompression). Requests carry
/// wants and haves only, so even big fetches stay far below this.
const MAX_REQUEST: usize = 64 * 1024 * 1024;

pub struct CloneConfig {
    pub git: PathBuf,
    slots: Arc<Semaphore>,
}

static CONFIG: OnceLock<CloneConfig> = OnceLock::new();

/// Enable cloning: check that `git` runs, then remember the settings.
pub fn init(git: PathBuf, limit: usize) -> Result<String, String> {
    let out = std::process::Command::new(&git)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", git.display()))?;
    if !out.status.success() {
        return Err(format!("{} --version failed", git.display()));
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let _ = CONFIG.set(CloneConfig { git, slots: Arc::new(Semaphore::new(limit.max(1))) });
    Ok(version)
}

pub fn enabled() -> bool {
    CONFIG.get().is_some()
}

fn text(status: StatusCode, msg: &str) -> HttpResponse {
    HttpResponse::build(status)
        .content_type("text/plain; charset=utf-8")
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .body(format!("{msg}\n"))
}

fn busy() -> HttpResponse {
    let mut r = text(StatusCode::SERVICE_UNAVAILABLE, "too many clones in progress, try again shortly");
    r.headers_mut().insert(header::RETRY_AFTER, header::HeaderValue::from_static("10"));
    r
}

/// The client's `Git-Protocol` header (e.g. `version=2`), if well-formed.
fn git_protocol(req: &HttpRequest) -> Option<String> {
    let v = req.headers().get("git-protocol")?.to_str().ok()?;
    let ok = v.len() <= 256
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"=:._-".contains(&b));
    ok.then(|| v.to_owned())
}

/// `git upload-pack --stateless-rpc` for `entry`, with a clean environment.
fn upload_pack(cfg: &CloneConfig, protocol: Option<&str>) -> Command {
    let mut cmd = Command::new(&cfg.git);
    // No user/global config (HOME is unset); system config still applies.
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    if let Some(p) = protocol {
        cmd.env("GIT_PROTOCOL", p);
    }
    cmd.args([
        // Repositories are typically owned by another user than the server.
        "-c", "safe.directory=*",
        // Allow partial clones (`--filter=blob:none`).
        "-c", "uploadpack.allowFilter=true",
        // Expose what the web UI shows: branches and tags (and HEAD), not
        // remotes, stashes, notes or other private refs of a work tree.
        "-c", "uploadpack.hideRefs=refs/",
        "-c", "uploadpack.hideRefs=!refs/heads/",
        "-c", "uploadpack.hideRefs=!refs/tags/",
        "upload-pack",
        "--stateless-rpc",
    ]);
    cmd.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    cmd
}

/// `GET /<repo>/info/refs`
pub async fn info_refs(req: &HttpRequest, entry: Arc<RepoEntry>, q: &Query) -> HttpResponse {
    let Some(cfg) = CONFIG.get() else {
        return text(StatusCode::NOT_FOUND, "cloning is not enabled on this server");
    };
    match q.get("service") {
        Some("git-upload-pack") => {}
        Some("git-receive-pack") => return text(StatusCode::FORBIDDEN, "this server is read-only"),
        _ => return text(StatusCode::FORBIDDEN, "only the smart HTTP protocol is supported"),
    }
    let Ok(_permit) = cfg.slots.clone().try_acquire_owned() else {
        return busy();
    };
    let protocol = git_protocol(req);
    let v2 = protocol.as_deref().is_some_and(|p| p.split(':').any(|kv| kv == "version=2"));
    let mut cmd = upload_pack(cfg, protocol.as_deref());
    cmd.arg("--advertise-refs").arg(&entry.path);
    let out = match cmd.output().await {
        Ok(o) if o.status.success() => o.stdout,
        Ok(o) => {
            eprintln!("plonk: upload-pack --advertise-refs failed for {}: {}", entry.name, o.status);
            return text(StatusCode::INTERNAL_SERVER_ERROR, "git upload-pack failed");
        }
        Err(e) => {
            eprintln!("plonk: cannot run git: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "cannot run git");
        }
    };

    let mut body = Vec::with_capacity(out.len() + 64);
    if !v2 {
        // Protocol v0/v1 over HTTP starts with a service announcement.
        let line = "# service=git-upload-pack\n";
        body.extend_from_slice(format!("{:04x}{line}0000", line.len() + 4).as_bytes());
    }
    body.extend_from_slice(&out);
    HttpResponse::Ok()
        .content_type("application/x-git-upload-pack-advertisement")
        .insert_header((header::CACHE_CONTROL, "no-cache, max-age=0, must-revalidate"))
        .body(body)
}

/// `POST /<repo>/git-upload-pack`
pub async fn upload_pack_rpc(req: &HttpRequest, payload: web::Payload, entry: Arc<RepoEntry>) -> HttpResponse {
    let Some(cfg) = CONFIG.get() else {
        return text(StatusCode::NOT_FOUND, "cloning is not enabled on this server");
    };
    let ctype = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    if ctype != Some("application/x-git-upload-pack-request") {
        return text(StatusCode::UNSUPPORTED_MEDIA_TYPE, "expected application/x-git-upload-pack-request");
    }
    let Ok(permit) = cfg.slots.clone().try_acquire_owned() else {
        return busy();
    };

    // Buffer the (possibly gzipped) request. Stateless upload-pack reads all of
    // it before writing anything, so this costs no latency.
    let mut body = Box::pin(dev::Decompress::from_headers(payload.into_inner(), req.headers()));
    let mut input = Vec::new();
    while let Some(chunk) = poll_fn(|cx| body.as_mut().poll_next(cx)).await {
        match chunk {
            Ok(c) if input.len() + c.len() <= MAX_REQUEST => input.extend_from_slice(&c),
            Ok(_) => return text(StatusCode::PAYLOAD_TOO_LARGE, "request too large"),
            Err(_) => return text(StatusCode::BAD_REQUEST, "malformed request body"),
        }
    }

    let protocol = git_protocol(req);
    let mut cmd = upload_pack(cfg, protocol.as_deref());
    // Own process group, so an abandoned clone can take pack-objects down too.
    cmd.arg(&entry.path).stdin(Stdio::piped()).process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("plonk: cannot run git: {e}");
            return text(StatusCode::INTERNAL_SERVER_ERROR, "cannot run git");
        }
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    actix_web::rt::spawn(async move {
        // Errors surface as a truncated response; git reports them to the client.
        let _ = stdin.write_all(&input).await;
    });

    HttpResponse::Ok()
        .content_type("application/x-git-upload-pack-result")
        .insert_header((header::CACHE_CONTROL, "no-cache, max-age=0, must-revalidate"))
        // Pack data is already compressed.
        .insert_header(ContentEncoding::Identity)
        .streaming(PackStream {
            out: ReaderStream::with_capacity(stdout, 64 * 1024),
            child,
            done: false,
            _permit: permit,
        })
}

/// Streams upload-pack's output. Owns the child, so a client that goes away
/// kills the processes, and the concurrency slot is held until then.
struct PackStream {
    out: ReaderStream<ChildStdout>,
    child: Child,
    /// Output fully sent.
    done: bool,
    _permit: OwnedSemaphorePermit,
}

impl Drop for PackStream {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Client went away mid-transfer. upload-pack is not reaped yet (only
        // done at EOF), so its pid still names our process group: kill all of
        // it, otherwise pack-objects keeps compressing until its next write.
        if let Some(pid) = self.child.id().and_then(|p| i32::try_from(p).ok()) {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Stream for PackStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = Pin::new(&mut self.out).poll_next(cx);
        if let Poll::Ready(None) = next {
            self.done = true;
            // Reap now if it has exited; otherwise tokio reaps it after drop.
            let _ = self.child.try_wait();
        }
        next
    }
}
