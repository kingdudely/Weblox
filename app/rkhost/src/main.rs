// rkhost — standard-browser static host for development.
use std::path::{Path, PathBuf};

const DEFAULT_PORT: u16 = 8770;

const CSP: &str = "base-uri 'none'; default-src 'self'; object-src 'none'; \
frame-src 'self' https: blob: data:; connect-src 'self' https: wss: blob: data:; \
script-src 'self' https: 'wasm-unsafe-eval'; img-src 'self' https: blob: data:; \
media-src 'self' https: blob: data:; font-src 'self' blob: data:; \
style-src 'self' 'unsafe-inline'; require-trusted-types-for 'script'; \
frame-ancestors 'none'";

fn main() {
    let mut port = DEFAULT_PORT;
    let mut root = PathBuf::from("iwa");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port),
            "--root" => root = PathBuf::from(args.next().unwrap_or_default()),
            "-h" | "--help" => { println!("rkhost [--root iwa] [--port {DEFAULT_PORT}]"); return; }
            other => eprintln!("unknown arg {other}"),
        }
    }
    if !root.is_dir() { eprintln!("no app root at {}", root.display()); std::process::exit(1); }
    println!("serving {} on http://127.0.0.1:{port}/", root.display());
    serve(root, port);
}

fn serve(root: PathBuf, port: u16) -> ! {
    let server = tiny_http::Server::http(("127.0.0.1", port)).expect("bind http");
    for request in server.incoming_requests() {
        let root = root.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(&root, request) { eprintln!("request failed: {e}"); }
        });
    }
    unreachable!("the accept loop returned unexpectedly")
}

fn handle(root: &Path, request: tiny_http::Request) -> std::io::Result<()> {
    let method = request.method().clone();
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("/");
    if method != tiny_http::Method::Get { return respond(request, 405, "text/plain", b"method not allowed".to_vec()); }

    let relative = path.trim_start_matches('/');
    if relative.split('/').any(|segment| segment == "..") { return respond(request, 400, "text/plain", b"bad path".to_vec()); }
    let file = if relative.is_empty() || relative.ends_with('/') { root.join(relative).join("index.html") } else { root.join(relative) };

    match std::fs::read(&file) {
        Ok(body) => respond(request, 200, content_type(&file), body),
        Err(_) if relative.starts_with("engine/") => respond(request, 404, "text/plain", b"not found".to_vec()),
        Err(_) => respond(request, 404, "text/plain", b"not found".to_vec()),
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "js" | "mjs" => "text/javascript",
        "wasm" => "application/wasm",
        "json" | "webmanifest" => "application/json",
        "html" => "text/html; charset=utf-8",
        "css" => "text/css",
        "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "svg" => "image/svg+xml",
        "otf" => "font/otf", "ttf" => "font/ttf", "mp3" => "audio/mpeg", "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

fn respond(request: tiny_http::Request, status: u16, content_type: &str, body: Vec<u8>) -> std::io::Result<()> {
    use tiny_http::{Header, Response};
    let mut response = Response::from_data(body)
        .with_status_code(status)
        .with_header(Header::from_bytes("content-type", content_type).unwrap());
    for (name, value) in [
        ("content-security-policy", CSP),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-embedder-policy", "require-corp"),
        ("cross-origin-resource-policy", "cross-origin"),
        ("cache-control", "no-store"),
    ] { response = response.with_header(Header::from_bytes(name, value).unwrap()); }
    request.respond(response)
}
