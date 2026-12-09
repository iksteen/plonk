//! plonk — a fast, read-only git web frontend.

mod cache;
mod clone;
mod error;
mod git;
mod highlight;
mod markdown;
mod pages;
mod repos;
mod util;
mod views;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use actix_web::http::header::{self, ContentEncoding, HeaderValue};
use actix_web::http::StatusCode;
use actix_web::middleware::{Compress, DefaultHeaders};
use actix_web::{App, HttpRequest, HttpResponse, HttpServer, web};
use clap::Parser;

use error::AppError;
use pages::{Ctx, Resp};
use util::Query;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// A fast, read-only git web frontend.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Directories to scan for repositories (or repositories themselves).
    #[arg(required = true)]
    paths: Vec<PathBuf>,

    /// Address to listen on.
    #[arg(short, long, default_value = "127.0.0.1:8080")]
    listen: String,

    /// How deep to look for repositories below each path.
    #[arg(long, default_value_t = 3)]
    max_depth: usize,

    /// Only show repositories containing a `git-daemon-export-ok` file.
    #[arg(long)]
    export_ok: bool,

    /// Clone URL template shown on the summary page; `{name}` is replaced. Repeatable.
    #[arg(long = "clone-url")]
    clone_urls: Vec<String>,

    /// Rescan for new/removed repositories every N seconds (0 disables).
    #[arg(long, default_value_t = 60)]
    rescan: u64,

    /// Memory budget for rendered fragments (highlighted files, diffs, markdown) in MiB.
    #[arg(long, default_value_t = 256)]
    cache_mb: u64,

    /// Per-thread, per-repository git object cache in MiB.
    #[arg(long, default_value_t = 16)]
    object_cache_mb: u64,

    /// Per-thread, per-repository delta-base (pack) cache in MiB.
    #[arg(long, default_value_t = 32)]
    pack_cache_mb: u64,

    /// Allow cloning over smart HTTP (runs `git upload-pack`, so needs git installed).
    #[arg(long)]
    clone: bool,

    /// Maximum number of clone requests served at once; the rest get 503.
    #[arg(long, default_value_t = 4)]
    clone_limit: usize,

    /// git executable used for cloning.
    #[arg(long, default_value = "git")]
    git: PathBuf,

    /// Worker threads (defaults to the number of CPUs).
    #[arg(long)]
    workers: Option<usize>,
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let t = Instant::now();

    cache::init(args.cache_mb * 1024 * 1024);
    repos::OBJECT_CACHE_BYTES.store(args.object_cache_mb * 1024 * 1024, Ordering::Relaxed);
    repos::PACK_CACHE_BYTES.store(args.pack_cache_mb * 1024 * 1024, Ordering::Relaxed);
    if args.clone {
        match clone::init(args.git.clone(), args.clone_limit) {
            Ok(v) => eprintln!("plonk: cloning enabled ({v}, at most {} at once)", args.clone_limit.max(1)),
            Err(e) => {
                eprintln!("plonk: --clone: {e}");
                std::process::exit(1);
            }
        }
    }
    let _ = pages::SETTINGS.set(pages::Settings {
        clone_urls: args.clone_urls.clone(),
        nonce: util::hash64(&(util::now(), std::process::id())),
    });

    let scan_opts = Arc::new(repos::ScanOptions {
        roots: args.paths.clone(),
        max_depth: args.max_depth,
        export_ok: args.export_ok,
    });
    let reg = repos::scan(&scan_opts, &repos::Registry::default());
    eprintln!("plonk: found {} repositories in {:?}", reg.list.len(), t.elapsed());
    repos::REGISTRY.store(Arc::new(reg));

    // Warm up syntax definitions and the stylesheet in the background.
    std::thread::spawn(|| {
        highlight::warm_up();
        views::stylesheet();
    });

    if args.rescan > 0 {
        let opts = scan_opts.clone();
        let every = Duration::from_secs(args.rescan);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(every);
                let prev = repos::REGISTRY.load_full();
                let next = repos::scan(&opts, &prev);
                repos::REGISTRY.store(Arc::new(next));
            }
        });
    }

    eprintln!("plonk: listening on http://{}", args.listen);
    let mut server = HttpServer::new(|| {
        App::new()
            .wrap(Compress::default())
            .wrap(
                DefaultHeaders::new()
                    .add((header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
                    .add((header::REFERRER_POLICY, "same-origin"))
                    .add((header::X_FRAME_OPTIONS, "SAMEORIGIN")),
            )
            .default_service(web::to(dispatch))
    })
    .backlog(4096);
    if let Some(w) = args.workers {
        server = server.workers(w);
    }
    server.bind(&args.listen)?.run().await
}

const CSP: &str = "default-src 'none'; style-src 'self' 'unsafe-inline'; img-src 'self' https: data:; form-action 'self'; frame-ancestors 'self'";
const FAVICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7" fill="#e8590c"/><circle cx="8" cy="8" r="3" fill="#fff"/></svg>"##;

async fn dispatch(req: HttpRequest, payload: web::Payload) -> HttpResponse {
    let start = Instant::now();
    // POST is only used by git clients (`git-upload-pack`), checked below.
    let post = req.method() == actix_web::http::Method::POST;
    if !post && !matches!(req.method().as_str(), "GET" | "HEAD") {
        return HttpResponse::MethodNotAllowed().finish();
    }
    let path = req.uri().path();

    // Static assets.
    let (css_url, css) = views::stylesheet();
    if path == css_url {
        return HttpResponse::Ok()
            .content_type("text/css; charset=utf-8")
            .insert_header((header::CACHE_CONTROL, "public, max-age=31536000, immutable"))
            .body(css.clone());
    }
    match path {
        "/favicon.svg" | "/favicon.ico" => {
            return HttpResponse::Ok()
                .content_type("image/svg+xml")
                .insert_header((header::CACHE_CONTROL, "public, max-age=604800"))
                .body(FAVICON);
        }
        "/robots.txt" => {
            return HttpResponse::Ok()
                .content_type("text/plain")
                .body("User-agent: *\nDisallow: /*/snapshot/\nDisallow: /*/patch/\nDisallow: /*/raw/\nDisallow: /*/info/\nDisallow: /*/blame/\nDisallow: /*/diff/\nDisallow: /*/rawdiff/\n");
        }
        "/" => return respond(Ok(pages::index(start)), start),
        _ => {}
    }

    // Split into decoded segments and find the longest prefix naming a repository.
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let reg = repos::REGISTRY.load();
    let mut found = None;
    let mut name = String::new();
    for (i, seg) in segs.iter().enumerate() {
        if i > 0 {
            name.push('/');
        }
        name.push_str(&String::from_utf8_lossy(&util::dec(seg)));
        // Names never end in `.git`, so `/name.git/...` (as in clone URLs) means `name`.
        let e = reg.get(&name).or_else(|| name.strip_suffix(".git").and_then(|n| reg.get(n)));
        if let Some(e) = e {
            found = Some((e.clone(), i + 1));
        }
    }
    let Some((entry, used)) = found else {
        return respond_err(AppError::not_found("no such repository"), start);
    };
    let action = segs.get(used).copied().unwrap_or("");
    if action == "git-upload-pack" && used + 1 == segs.len() {
        if !post {
            return HttpResponse::MethodNotAllowed().finish();
        }
        return clone::upload_pack_rpc(&req, payload, entry).await;
    }
    if post {
        return HttpResponse::MethodNotAllowed().finish();
    }
    if action == "info" && segs.get(used + 1) == Some(&"refs") && used + 2 == segs.len() {
        let q = Query::parse(req.uri().query().unwrap_or(""));
        return clone::info_refs(&req, entry, &q).await;
    }
    if used == segs.len() {
        // `/name` -> `/name/`
        return HttpResponse::MovedPermanently()
            .insert_header((header::LOCATION, format!("{path}/")))
            .finish();
    }
    let rest: Vec<u8> = segs[used + 1..]
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| util::dec(s))
        .collect::<Vec<_>>()
        .join(&b'/');
    let q = Query::parse(req.uri().query().unwrap_or(""));

    if action == "snapshot" {
        let name = String::from_utf8_lossy(&rest).into_owned();
        let res = web::block(move || {
            let repo = entry.shared_handle();
            pages::snapshot(&repo, &q, &name)
        })
        .await;
        return match res {
            Ok(r) => respond(r, start),
            Err(e) => respond_err(AppError::internal(e.to_string()), start),
        };
    }

    let uri = req.uri().to_string();
    // Atom feeds need absolute URLs; without configured clone URLs, the summary shows this server's own.
    let origin = (action == "atom" || (clone::enabled() && matches!(action, "" | "summary"))).then(|| {
        let ci = req.connection_info();
        format!("{}://{}", ci.scheme(), ci.host())
    });
    let if_none_match = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if action == "blame" {
        // Blame can take a while on long histories: keep it off the request workers.
        // Blocking-pool threads keep their own warm handles too.
        let res = web::block(move || {
            repos::with_repo(&entry, |repo| {
                let cx = Ctx { entry: &entry, repo, q: &q, path: rest, if_none_match, start, uri: &uri, origin };
                pages::blame(&cx)
            })
        })
        .await;
        return match res {
            Ok(r) => respond(r, start),
            Err(e) => respond_err(AppError::internal(e.to_string()), start),
        };
    }
    let result = repos::with_repo(&entry, |repo| {
        let cx = Ctx { entry: &entry, repo, q: &q, path: rest, if_none_match, start, uri: &uri, origin };
        match action {
            "" | "summary" => pages::summary(&cx),
            "refs" => pages::refs(&cx),
            "log" => pages::log(&cx),
            "tree" => pages::tree(&cx),
            "raw" => pages::raw_blob(&cx),
            "commit" => pages::commit(&cx),
            "diff" => pages::diff(&cx),
            "rawdiff" => pages::rawdiff(&cx),
            "atom" => pages::atom(&cx),
            "patch" => pages::patch(&cx),
            _ => Err(AppError::not_found("unknown page")),
        }
    });
    respond(result, start)
}

fn respond(r: error::Result<Resp>, start: Instant) -> HttpResponse {
    match r {
        Ok(Resp::Html { body, etag }) => {
            let mut b = HttpResponse::Ok();
            b.content_type("text/html; charset=utf-8")
                .insert_header((header::CONTENT_SECURITY_POLICY, CSP));
            if let Some(e) = etag {
                b.insert_header((header::ETAG, e))
                    .insert_header((header::CACHE_CONTROL, "no-cache"));
            }
            b.body(body)
        }
        Ok(Resp::Bytes { body, ctype, etag, filename, compress }) => {
            let mut b = HttpResponse::Ok();
            b.content_type(ctype)
                .insert_header((header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; sandbox"));
            if let Some(e) = etag {
                b.insert_header((header::ETAG, e))
                    .insert_header((header::CACHE_CONTROL, "no-cache"));
            }
            if let Some(f) = filename {
                let f: String = f.chars().filter(|c| !c.is_control() && *c != '"' && *c != '\\').collect();
                if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{f}\"")) {
                    b.insert_header((header::CONTENT_DISPOSITION, v));
                }
            }
            if !compress {
                b.insert_header(ContentEncoding::Identity);
            }
            b.body(body)
        }
        Ok(Resp::NotModified(etag)) => HttpResponse::NotModified()
            .insert_header((header::ETAG, etag))
            .finish(),
        Err(e) => respond_err(e, start),
    }
}

fn respond_err(e: AppError, start: Instant) -> HttpResponse {
    if e.status == StatusCode::INTERNAL_SERVER_ERROR {
        eprintln!("plonk: error: {}", e.message);
    }
    HttpResponse::build(e.status)
        .content_type("text/html; charset=utf-8")
        .insert_header((header::CONTENT_SECURITY_POLICY, CSP))
        .body(views::error_page(e.status.as_u16(), &e.message, start))
}
