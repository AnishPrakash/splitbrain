//! A small HTTP server for the web lab.
//!
//! The browser does all the drawing; the server does all the simulating.
//! The web files are compiled into the binary (`include_str!`), so
//! `cargo run --release -- serve` is the only thing a judge has to type.
//!
//! API (JSON in, JSON out):
//!   GET  /api/bugs   the bug catalogue
//!   POST /api/run    body: SimConfig (any subset of fields) -> full Trace
//!   POST /api/hunt   body: {"config": SimConfig, "max_runs": N}
//!                    -> newline-delimited JSON: progress lines, then the report
//!
//! Each request runs on its own thread. Inputs are size-limited and
//! validated, so a malformed request gets a 400 with a message, not a crash.

use serde::Deserialize;
use splitbrain_core::bugs::Bug;
use splitbrain_core::hunt::hunt;
use splitbrain_core::sim::{run, RunOptions, SimConfig};
use std::io::Read;
use std::sync::mpsc;
use tiny_http::{Header, Method, Request, Response, Server};

const INDEX_HTML: &str = include_str!("../../../web/index.html");
const APP_JS: &str = include_str!("../../../web/app.js");
const STYLE_CSS: &str = include_str!("../../../web/style.css");
const MAX_BODY: u64 = 2 * 1024 * 1024;
const MAX_HUNT_RUNS: u64 = 1_000_000;

pub fn serve(host: &str, port: u16) -> Result<(), String> {
    let addr = format!("{host}:{port}");
    let server = Server::http(&addr).map_err(|e| format!("can't listen on {addr}: {e}"))?;
    println!("Splitbrain lab running at http://{addr}  (Ctrl+C to stop)");
    for req in server.incoming_requests() {
        std::thread::spawn(move || handle(req));
    }
    Ok(())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header is valid")
}

fn respond(req: Request, status: u16, content_type: &str, body: String) {
    let resp = Response::from_string(body).with_status_code(status).with_header(header("Content-Type", content_type));
    let _ = req.respond(resp); // the browser may have gone away; nothing to do
}

fn json_error(req: Request, status: u16, msg: &str) {
    respond(req, status, "application/json", serde_json::json!({ "error": msg }).to_string());
}

fn read_body(req: &mut Request) -> Result<String, String> {
    if req.body_length().unwrap_or(0) as u64 > MAX_BODY {
        return Err("request body too large".into());
    }
    let mut body = String::new();
    req.as_reader().take(MAX_BODY + 1).read_to_string(&mut body).map_err(|_| "body is not valid UTF-8".to_string())?;
    if body.len() as u64 > MAX_BODY {
        return Err("request body too large".into());
    }
    Ok(body)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HuntRequest {
    #[serde(default)]
    config: SimConfig,
    #[serde(default = "default_runs")]
    max_runs: u64,
}
fn default_runs() -> u64 {
    200_000
}

fn handle(mut req: Request) {
    let path = req.url().split('?').next().unwrap_or("/").to_string();
    match (req.method().clone(), path.as_str()) {
        (Method::Get, "/") | (Method::Get, "/index.html") => respond(req, 200, "text/html; charset=utf-8", INDEX_HTML.into()),
        (Method::Get, "/app.js") => respond(req, 200, "text/javascript; charset=utf-8", APP_JS.into()),
        (Method::Get, "/style.css") => respond(req, 200, "text/css; charset=utf-8", STYLE_CSS.into()),
        (Method::Get, "/api/bugs") => {
            let bugs: Vec<_> = Bug::ALL
                .iter()
                .map(|b| {
                    serde_json::json!({
                        "id": b.id(), "title": b.title(), "explanation": b.explanation(),
                        "caught_by": b.caught_by(), "suggested_nodes": b.suggested_nodes(),
                    })
                })
                .collect();
            respond(req, 200, "application/json", serde_json::Value::from(bugs).to_string());
        }
        (Method::Post, "/api/run") => {
            let cfg = match read_body(&mut req).and_then(|b| serde_json::from_str::<SimConfig>(&b).map_err(|e| format!("bad config: {e}"))) {
                Ok(c) => c,
                Err(e) => return json_error(req, 400, &e),
            };
            if let Err(e) = cfg.validate() {
                return json_error(req, 400, &e);
            }
            let r = run(&cfg, RunOptions { record: true, stop_on_violation: false });
            match serde_json::to_string(&r.trace) {
                Ok(s) => respond(req, 200, "application/json", s),
                Err(e) => json_error(req, 500, &e.to_string()),
            }
        }
        (Method::Post, "/api/hunt") => {
            let hr = match read_body(&mut req).and_then(|b| serde_json::from_str::<HuntRequest>(&b).map_err(|e| format!("bad hunt request: {e}"))) {
                Ok(h) => h,
                Err(e) => return json_error(req, 400, &e),
            };
            if let Err(e) = hr.config.validate() {
                return json_error(req, 400, &e);
            }
            if hr.max_runs == 0 || hr.max_runs > MAX_HUNT_RUNS {
                return json_error(req, 400, &format!("max_runs must be between 1 and {MAX_HUNT_RUNS}"));
            }
            stream_hunt(req, hr);
        }
        (Method::Get, _) | (Method::Post, _) => json_error(req, 404, "not found"),
        _ => json_error(req, 405, "method not allowed"),
    }
}

/// Run a hunt and stream progress to the browser as it goes. The hunt runs
/// on its own thread and pushes lines into a channel; the response body
/// reads from that channel, so tiny_http sends each line as it arrives.
fn stream_hunt(req: Request, hr: HuntRequest) {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let progress_tx = std::sync::Mutex::new(tx.clone());
        let report = hunt(&hr.config, hr.max_runs, threads, true, &|runs| {
            if runs % 512 == 0 {
                let line = format!("{{\"type\":\"progress\",\"runs\":{runs}}}\n");
                let _ = progress_tx.lock().map(|t| t.send(line.into_bytes()));
            }
        });
        let line = serde_json::json!({ "type": "result", "report": report }).to_string() + "\n";
        let _ = tx.send(line.into_bytes());
    });
    let body = ChannelReader { rx, buf: Vec::new(), pos: 0 };
    let resp = Response::new(200.into(), vec![header("Content-Type", "application/x-ndjson")], body, None, None);
    let _ = req.respond(resp);
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0), // hunt finished and dropped the sender
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
