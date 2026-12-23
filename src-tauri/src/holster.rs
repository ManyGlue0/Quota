//! Holster integration: Quota is one of the dock's tiles.
//!
//! - A loopback-only listener serves `/holster/health` and `/holster/open`
//!   (Holster POSTs there when the Quota tile is clicked).
//! - The manifest goes to `%APPDATA%\Holster\apps\quota.json` on every start,
//!   only when Holster is installed.
//! - The preview is a page on disk in `<data dir>\holster-preview\`, next to a
//!   `state.json` snapshot rewritten after every refresh, so Holster shows the
//!   last known limits even while Quota isn't running. That folder holds
//!   nothing else: Holster serves it.
//! - When a limit crosses the alert threshold, runs out or resets while the
//!   panel is closed, Holster shows a notification (an older Holster without
//!   notifications gets an activity signal: the dock's tab glows).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    body::Bytes,
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::shell::Mode;
use crate::usage::{Alert, AlertKind, Snapshot};
use crate::Core;

pub const ID: &str = "quota";
const NAME: &str = "Quota";
const PREFERRED_PORT: u16 = 47333;
/// OpenUsage's blue: the tile Quota's mark sits on.
const COLOR: &str = "#2B7EFF";
/// Quota's mark (white, transparent), drawn untinted on the tile.
const ICON_SVG: &str = include_str!("../icons/quota-glyph.svg");
const PREVIEW_HTML: &str = include_str!("../holster-preview/index.html");
/// Provider marks, the same files the panel draws, with their tints (None:
/// the text color; src/lib/providers.tsx has the same tints).
const LOGOS: &[(&str, &str, Option<&str>)] = &[
    ("antigravity", include_str!("../../src/assets/providers/antigravity.svg"), Some("#4285F4")),
    ("claude", include_str!("../../src/assets/providers/claude.svg"), Some("#DE7356")),
    ("codex", include_str!("../../src/assets/providers/codex.svg"), None),
    ("copilot", include_str!("../../src/assets/providers/copilot.svg"), None),
    ("cursor", include_str!("../../src/assets/providers/cursor.svg"), None),
    ("devin", include_str!("../../src/assets/providers/devin.svg"), None),
    ("grok", include_str!("../../src/assets/providers/grok.svg"), None),
    ("muse", include_str!("../../src/assets/providers/muse.svg"), Some("#0082FB")),
    ("ollama", include_str!("../../src/assets/providers/ollama.svg"), None),
    ("opencode", include_str!("../../src/assets/providers/opencode.svg"), None),
    ("openrouter", include_str!("../../src/assets/providers/openrouter.svg"), None),
    ("zai", include_str!("../../src/assets/providers/zai.svg"), None),
];

/// The preview page with the logo table filled in.
fn preview_html() -> String {
    let logos: serde_json::Map<String, Value> =
        LOGOS.iter().map(|(id, svg, tint)| (id.to_string(), json!({ "svg": svg.trim(), "tint": tint }))).collect();
    PREVIEW_HTML.replacen("/*QUOTA_LOGOS*/ {}", &Value::Object(logos).to_string(), 1)
}
/// Preview card layout (CSS px), mirrored by the page's CSS. The page resizes
/// itself when the row count changes; this only sizes the first showing.
const PREVIEW_WIDTH: u32 = 300;
const SIGNAL_EVERY: Duration = Duration::from_secs(10);

/// Rows the preview shows: every pinned provider that's on, else the three
/// closest to a limit.
fn preview_rows(snap: &Snapshot, pinned: &[String]) -> usize {
    let on = snap.providers.iter().filter(|p| p.enabled);
    match on.clone().filter(|p| pinned.contains(&p.id)).count() {
        0 => on.count().min(3),
        n => n,
    }
}

fn preview_height(rows: usize) -> u32 {
    // Holster's card is at most 720 px tall: 11 rows.
    let n = rows.clamp(1, 11) as u32;
    // padding 14 + head 16 + gap 10 + rows (54 each, 6 apart) + padding 14
    14 + 16 + 10 + n * 54 + (n - 1) * 6 + 14
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HolsterStatus {
    /// `%APPDATA%\Holster` exists.
    pub installed: bool,
    /// The manifest is in Holster's apps folder.
    pub registered: bool,
    /// Holster's verdict on the manifest, when it was running to give one.
    pub error: Option<String>,
    pub warnings: Vec<String>,
    /// Port of the loopback listener Holster talks to (0 if it failed).
    pub port: u16,
}

struct Holster {
    dir: PathBuf,
    status: Mutex<HolsterStatus>,
    last_signal: Mutex<Option<Instant>>,
}

static HOLSTER: OnceLock<Arc<Holster>> = OnceLock::new();

fn holster_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Holster")).filter(|d| d.is_dir())
}

/// Holster's API base from `holster.json`, read fresh every time: the port
/// changes on every Holster start.
fn holster_api() -> Option<String> {
    let text = std::fs::read_to_string(holster_dir()?.join("holster.json")).ok()?;
    let api = serde_json::from_str::<Value>(&text).ok()?.get("api")?.as_str()?.trim_end_matches('/').to_string();
    api.starts_with("http://127.0.0.1:").then_some(api)
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().timeout(Duration::from_millis(1500)).no_proxy().build().unwrap_or_default())
}

/// Temp file, then rename, so Holster never reads half a file. Skips the
/// write when nothing changed.
fn write_if_changed(file: &Path, text: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(file).ok().as_deref() == Some(text) {
        return Ok(());
    }
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = file.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

/// Starts the listener, writes the preview and registers with Holster.
/// Call once the shell and the poller exist: `/holster/open` drives them.
pub fn start(app: AppHandle, data_dir: &Path, snap: &Snapshot, pinned: &[String]) {
    let me = Arc::new(Holster {
        dir: data_dir.join("holster-preview"),
        status: Mutex::new(HolsterStatus::default()),
        last_signal: Mutex::new(None),
    });
    let _ = HOLSTER.set(me.clone());
    let _ = std::fs::create_dir_all(&me.dir);
    for (name, text) in [("index.html", preview_html().as_str()), ("icon.svg", ICON_SVG)] {
        if let Err(e) = write_if_changed(&me.dir.join(name), text) {
            eprintln!("holster: couldn't write {name}: {e}");
        }
    }
    publish(snap, pinned);
    let rows = preview_rows(snap, pinned);

    let app_for_state = app.clone();
    tauri::async_runtime::spawn(async move {
        let port = match serve(app).await {
            Ok(port) => port,
            Err(e) => {
                eprintln!("holster: couldn't listen on loopback: {e}");
                return;
            }
        };
        me.status.lock().unwrap().port = port;
        if let Some(core) = app_for_state.try_state::<Arc<Core>>() {
            core.poller.publish();
        }
        me.register(port, rows).await;
    });
}

pub fn status() -> HolsterStatus {
    let mut st = HOLSTER.get().map(|h| h.status.lock().unwrap().clone()).unwrap_or_default();
    st.installed = holster_dir().is_some();
    st
}

/// Rewrites `state.json` for the preview: per enabled provider, its fullest
/// limit (the page turns `resetsAt` into "resets in 4h" itself, so it stays
/// right while Quota is closed) and whether it's pinned there.
pub fn publish(snap: &Snapshot, pinned: &[String]) {
    let Some(me) = HOLSTER.get() else { return };
    let providers: Vec<Value> = snap
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| {
            let headline = p.headline().map(|m| {
                json!({ "label": m.label, "fill": m.fill(), "resetsAt": m.resets_at, "periodMs": m.period_ms })
            });
            // The first two plan limits (session over weekly), stacked on the right.
            let limits: Vec<Value> = p
                .metrics
                .iter()
                .filter(|m| m.primary && m.fill().is_some())
                .take(2)
                .map(|m| json!({ "label": short_label(&m.id, &m.label), "fill": m.fill(), "resetsAt": m.resets_at, "periodMs": m.period_ms }))
                .collect();
            // Days stay dated: the page picks today's by its own clock.
            let days: Vec<Value> = p
                .spend
                .as_ref()
                .map(|s| s.days.iter().rev().take(2).map(|d| json!({ "date": d.date, "cost": d.cost })).collect())
                .unwrap_or_default();
            json!({
                "id": p.id,
                "name": p.name,
                "color": p.color,
                "icon": p.icon,
                "plan": p.plan,
                "pinned": pinned.contains(&p.id),
                "status": p.status,
                "message": p.message,
                "headline": headline,
                "limits": limits,
                "days": days,
                "updatedAt": p.updated_at,
            })
        })
        .collect();
    // Where the page asks for fresh numbers when it's shown (absent until the
    // listener is up, or while Quota isn't running: the page then shows these).
    let port = me.status.lock().unwrap().port;
    let peek = (port != 0).then(|| format!("http://127.0.0.1:{port}/holster/peek"));
    let state = json!({ "version": 1, "checkedAt": snap.checked_at, "peek": peek, "providers": providers });
    let text = serde_json::to_string(&state).unwrap_or_default();
    if let Err(e) = write_if_changed(&me.dir.join("state.json"), &text) {
        eprintln!("holster: couldn't write the preview state: {e}");
    }
}

/// A limit's name, short enough to sit beside its percentage.
fn short_label(id: &str, label: &str) -> String {
    match id {
        "session" => "5h".into(),
        "weekly" => "Week".into(),
        "monthly" => "Month".into(),
        "daily" => "Day".into(),
        "total" => "Total".into(),
        _ => label.split_whitespace().next().unwrap_or(label).to_string(),
    }
}

/// The user is already looking: the panel is out.
fn panel_open(app: &AppHandle) -> bool {
    app.try_state::<Arc<Core>>().and_then(|c| c.try_shell().map(|s| s.mode() != Mode::Closed)).unwrap_or(false)
}

/// Shows each alert as a Holster notification, unless the panel is out. One
/// notification per limit: a newer alert for it (ran out, then reset)
/// replaces the card in place. A Holster without notifications glows instead.
pub fn notify(app: &AppHandle, alerts: Vec<Alert>) {
    if HOLSTER.get().is_none() || panel_open(app) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(api) = holster_api() else { return };
        let now = chrono::Local::now();
        let mut shown = true;
        for a in &alerts {
            let sent = client().post(format!("{api}/apps/{ID}/notify")).json(&notification(a, now)).send().await;
            shown &= sent.is_ok_and(|r| r.status().is_success());
        }
        if !shown {
            signal(&app);
        }
    });
}

fn notification(a: &Alert, now: chrono::DateTime<chrono::Local>) -> Value {
    let pct = a.fill.round().clamp(0.0, 100.0);
    let resets = a.resets_at.and_then(|t| clock(t, now)).map(|c| format!("Resets {c}."));
    let (title, body, timeout) = match a.kind {
        AlertKind::RanOut => (format!("{}: {} limit reached", a.name, a.label), resets, 15),
        AlertKind::Crossed => {
            let pace = a.runs_out_at.and_then(|t| clock(t, now)).map(|c| format!("At this pace it runs out {c}."));
            let body = [pace, resets].into_iter().flatten().collect::<Vec<_>>().join(" ");
            (format!("{}: {} at {pct}%", a.name, a.label), Some(body).filter(|b| !b.is_empty()), 10)
        }
        AlertKind::Reset => (format!("{}: {} reset", a.name, a.label), Some(format!("{}% left.", 100.0 - pct)), 8),
    };
    json!({
        "id": format!("{}-{}", a.provider, a.metric).chars().take(64).collect::<String>(),
        "title": title.chars().take(120).collect::<String>(),
        "body": body,
        "buttons": [{ "id": "open", "label": "Open", "primary": true, "open": true }],
        "timeout": timeout,
    })
}

/// "at 16:40", "tomorrow at 09:00", "Thu at 09:00" or "on Oct 21": a time
/// that stays right however long the notification waits to be shown.
fn clock(ms: i64, now: chrono::DateTime<chrono::Local>) -> Option<String> {
    use chrono::TimeZone;
    let t = chrono::Local.timestamp_millis_opt(ms).single()?;
    let days = (t.date_naive() - now.date_naive()).num_days();
    Some(match days {
        0 => t.format("at %H:%M").to_string(),
        1 => t.format("tomorrow at %H:%M").to_string(),
        2..=6 => t.format("%a at %H:%M").to_string(),
        _ => t.format("on %b %-d").to_string(),
    })
}

/// Makes Holster's tab glow in Quota's color, unless the panel is out (the
/// user is already looking) or a glow just happened.
pub fn signal(app: &AppHandle) {
    let Some(me) = HOLSTER.get() else { return };
    if panel_open(app) {
        return;
    }
    {
        let mut last = me.last_signal.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < SIGNAL_EVERY) {
            return;
        }
        *last = Some(Instant::now());
    }
    tauri::async_runtime::spawn(async {
        let Some(api) = holster_api() else { return };
        let _ = client().post(format!("{api}/apps/{ID}/signal")).json(&json!({ "kind": "activity" })).send().await;
    });
}

impl Holster {
    /// Writes the manifest (only if Holster is installed), then asks a running
    /// Holster to validate it so Settings can show its verdict.
    async fn register(&self, port: u16, rows: usize) {
        let Some(dir) = holster_dir() else { return };
        let apps = dir.join("apps");
        let exe = std::env::current_exe().ok();
        let base = format!("http://127.0.0.1:{port}/holster");
        let manifest = json!({
            "schema": 1,
            "id": ID,
            "name": NAME,
            "icon": { "path": self.dir.join("icon.svg"), "size": "100%" },
            "color": COLOR,
            "health": format!("{base}/health"),
            "preview": {
                "path": self.dir.join("index.html"),
                "width": PREVIEW_WIDTH,
                "height": preview_height(rows),
            },
            "open": { "mode": "panel", "url": format!("{base}/open") },
            "launch": { "exe": exe, "args": [] },
        });
        let text = serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n";
        let written = std::fs::create_dir_all(&apps).and_then(|_| write_if_changed(&apps.join(format!("{ID}.json")), &text));
        if let Err(e) = written {
            eprintln!("holster: couldn't write the manifest: {e}");
            self.status.lock().unwrap().error = Some(format!("Couldn't register with Holster: {e}"));
            return;
        }
        self.status.lock().unwrap().registered = true;

        let Some(api) = holster_api() else { return };
        let Ok(resp) = client().post(format!("{api}/apps/{ID}/reload")).send().await else { return };
        let ok = resp.status().is_success();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let mut st = self.status.lock().unwrap();
        st.warnings = body
            .get("warnings")
            .and_then(Value::as_array)
            .map(|w| w.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        st.error = if ok {
            None
        } else {
            Some(body.get("error").and_then(Value::as_str).unwrap_or("Holster rejected the manifest").to_string())
        };
        for w in &st.warnings {
            eprintln!("holster: {w}");
        }
        if let Some(e) = &st.error {
            eprintln!("holster: {e}");
        }
    }
}

// ---- loopback listener -------------------------------------------------------------

async fn serve(app: AppHandle) -> std::io::Result<u16> {
    // Loopback only. The preferred port keeps the manifest stable, so a
    // Holster that launches Quota finds health where it expects it.
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", PREFERRED_PORT)).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
    };
    let port = listener.local_addr()?.port();
    let router = Router::new()
        .route("/holster/health", get(|| async { "ok" }))
        .route("/holster/peek", post({
            // The preview is being looked at: check (unless the numbers are
            // fresh) and answer once state.json holds the result.
            let app = app.clone();
            move || async move {
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    // A click is likely next: have the panel loaded by then.
                    if let Some(shell) = core.try_shell() {
                        shell.wake();
                    }
                    let poller = core.poller.clone();
                    poller.look().await;
                }
                StatusCode::NO_CONTENT
            }
        }))
        .route(
            "/holster/open",
            post(move |body: Bytes| async move {
                let body = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
                // Open from the clicked tile, close toward Holster's tab.
                let anchor_y = body.get("anchorY").and_then(Value::as_f64);
                let tab_y = body.get("tabY").and_then(Value::as_f64);
                // Answer first; the panel opens on its own threads.
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    if let Some(shell) = core.try_shell().cloned() {
                        std::thread::spawn(move || shell.open_from_dock(anchor_y, tab_y));
                    }
                    core.poller.refresh_if_old();
                }
                Json(json!({ "ok": true }))
            }),
        )
        .fallback(|| async { (StatusCode::NOT_FOUND, "Not found") })
        .layer(middleware::from_fn_with_state(port, guard));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(port)
}

fn is_loopback_origin(origin: &str) -> bool {
    ["http://127.0.0.1", "http://localhost"].iter().any(|base| {
        origin
            .strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || (rest.starts_with(':') && rest[1..].bytes().all(|b| b.is_ascii_digit())))
    })
}

/// DNS-rebinding and cross-site guard: the Host must be this loopback port,
/// and a browser request must come from a loopback page.
async fn guard(State(port): State<u16>, req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let host_ok = host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}");
    let origin_ok = req
        .headers()
        .get(header::ORIGIN)
        .map(|o| o.to_str().is_ok_and(is_loopback_origin))
        .unwrap_or(true);
    if !host_ok || !origin_ok {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_origins() {
        assert!(is_loopback_origin("http://127.0.0.1:52710"));
        assert!(is_loopback_origin("http://localhost"));
        assert!(!is_loopback_origin("http://127.0.0.1.evil.com"));
        assert!(!is_loopback_origin("https://example.com"));
        assert!(!is_loopback_origin("null"));
    }

    #[test]
    fn preview_gets_every_logo() {
        let html = preview_html();
        assert!(!html.contains("/*QUOTA_LOGOS*/"));
        for p in crate::providers::PROVIDERS {
            assert!(LOGOS.iter().any(|(id, _, _)| *id == p.id), "{} has no logo", p.id);
        }
        // A provider's name can't break out of the script: markup is data in a JSON string.
        assert!(!html.contains("</script><svg"));
    }

    #[test]
    fn notification_text() {
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 10, 14, 15, 0, 0).unwrap();
        let at = |h: u32, d: u32| chrono::Local.with_ymd_and_hms(2026, 10, d, h, 40, 0).unwrap().timestamp_millis();
        let alert = |kind, fill| Alert {
            kind,
            provider: "claude".into(),
            name: "Claude".into(),
            metric: "session".into(),
            label: "Session".into(),
            fill,
            resets_at: Some(at(18, 14)),
            runs_out_at: Some(at(16, 14)),
        };
        let n = notification(&alert(AlertKind::Crossed, 84.6), now);
        assert_eq!(n["id"], "claude-session");
        assert_eq!(n["title"], "Claude: Session at 85%");
        assert_eq!(n["body"], "At this pace it runs out at 16:40. Resets at 18:40.");
        let n = notification(&alert(AlertKind::RanOut, 100.0), now);
        assert_eq!(n["title"], "Claude: Session limit reached");
        assert_eq!(n["body"], "Resets at 18:40.");
        assert_eq!(notification(&alert(AlertKind::Reset, 3.0), now)["body"], "97% left.");
        assert_eq!(clock(at(9, 15), now).unwrap(), "tomorrow at 09:40");
        assert_eq!(clock(at(9, 30), now).unwrap(), "on Oct 30");
    }

    #[test]
    fn preview_sizes() {
        assert_eq!(preview_height(0), 108);
        assert_eq!(preview_height(3), 228);
        assert_eq!(preview_height(11), 708);
    }
}
