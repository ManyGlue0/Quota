//! Unloading a hidden page. A closed panel or window keeps its webview (six
//! WebView2 processes) for a while, then lets go of it: the window is
//! destroyed and built again the next time it's needed. The backend goes on
//! without it.
//!
//! Only when the page agrees: it's asked first (`page-rest`), and answers that
//! it's busy (it stays) or with whatever it wants back when it's loaded again
//! (`page_state`). A page that doesn't answer stays. The other half is
//! `src/lib/page.ts`. The same file in every Holster app.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow, WebviewWindowBuilder};

/// How long a hidden page stays loaded.
const UNLOAD_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long the page gets to say whether it can go.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// `HOLSTER_UNLOAD_SECS` shortens the wait for tests.
fn unload_after() -> Duration {
    let secs = std::env::var("HOLSTER_UNLOAD_SECS").ok().and_then(|s| s.parse().ok());
    secs.map(Duration::from_secs_f64).unwrap_or(UNLOAD_AFTER)
}

pub struct Config {
    /// The window's label.
    pub label: &'static str,
    /// Builds the window, hidden.
    pub build: Box<dyn Fn(&AppHandle) -> tauri::Result<WebviewWindow> + Send + Sync>,
    /// Sets a freshly built window up. On the window thread.
    pub attach: Box<dyn Fn(&WebviewWindow) + Send + Sync>,
    /// The window is about to be destroyed. On the window thread.
    pub detach: Box<dyn Fn() + Send + Sync>,
    /// Nobody can see the window.
    pub hidden: Box<dyn Fn() -> bool + Send + Sync>,
    /// Ask the page before unloading it.
    pub ask: bool,
}

/// Builds the window as `tauri.conf.json` describes it. (An app whose window
/// needs more than that brings its own.)
#[allow(dead_code)]
pub fn from_config(app: &AppHandle, label: &str) -> tauri::Result<WebviewWindow> {
    let config = app.config().app.windows.iter().find(|w| w.label == label).cloned().ok_or(tauri::Error::WindowNotFound)?;
    WebviewWindowBuilder::from_config(app, &config)?.build()
}

struct Answer {
    busy: bool,
    state: Option<Value>,
}

#[derive(Default)]
struct Inbox {
    /// The page listens; before that, events wait in `events`.
    ready: bool,
    events: Vec<(String, Value)>,
}

pub struct Page {
    app: AppHandle,
    config: Arc<Config>,
    /// Held while the window is built, claimed or destroyed. Never lock it on
    /// the window thread: building needs that thread.
    lock: Mutex<()>,
    loaded: AtomicBool,
    /// Bumped whenever the page is wanted, so an unload under way backs off.
    wanted: AtomicU64,
    due: Mutex<Option<Instant>>,
    due_changed: Condvar,
    inbox: Mutex<Inbox>,
    asked: Mutex<Option<(u64, Sender<Answer>)>>,
    kept: Mutex<Option<Value>>,
}

impl Page {
    pub fn new(app: &AppHandle, config: Config) -> Arc<Self> {
        let me = Arc::new(Self {
            app: app.clone(),
            config: Arc::new(config),
            lock: Mutex::new(()),
            loaded: AtomicBool::new(false),
            wanted: AtomicU64::new(0),
            due: Mutex::new(None),
            due_changed: Condvar::new(),
            inbox: Mutex::default(),
            asked: Mutex::new(None),
            kept: Mutex::new(None),
        });
        let watcher = me.clone();
        std::thread::Builder::new()
            .name(format!("page-{}", me.config.label))
            .spawn(move || loop {
                watcher.wait_until_due();
                watcher.unload();
            })
            .expect("page thread");
        me
    }

    /// Takes on the window built at startup. Call on the window thread.
    pub fn adopt(&self, window: &WebviewWindow) {
        (self.config.attach)(window);
        self.loaded.store(true, Ordering::SeqCst);
        self.rest();
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    /// Runs `f` (show the window) with the page loaded, building it first if
    /// it has to. On its own thread: building waits for the window thread,
    /// where the tray and a second launch call from.
    pub fn with(self: &Arc<Self>, f: impl FnOnce() + Send + 'static) {
        self.want();
        let me = self.clone();
        std::thread::spawn(move || {
            let _held = me.lock.lock().unwrap();
            if me.ensure() {
                f();
            }
        });
    }

    /// The page is likely wanted soon (the cursor is on the app's tile, or
    /// something needs it hidden): loads it. Blocks; not on the window thread.
    pub fn wake(&self) -> bool {
        self.want();
        let ok = {
            let _held = self.lock.lock().unwrap();
            self.ensure()
        };
        self.rest();
        ok
    }

    /// The window was just hidden: starts (over) the countdown to unloading.
    pub fn rest(&self) {
        *self.due.lock().unwrap() = Some(Instant::now() + unload_after());
        self.due_changed.notify_all();
    }

    /// Sends the page an event, kept for it while it isn't listening yet.
    pub fn tell(&self, event: &str, payload: impl Serialize) {
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        let mut inbox = self.inbox.lock().unwrap();
        self.wanted.fetch_add(1, Ordering::SeqCst);
        if inbox.ready {
            let _ = self.app.emit_to(self.config.label, event, payload);
        } else {
            inbox.events.push((event.to_string(), payload));
        }
    }

    fn want(&self) {
        self.wanted.fetch_add(1, Ordering::SeqCst);
        *self.due.lock().unwrap() = None;
    }

    fn wait_until_due(&self) {
        let mut due = self.due.lock().unwrap();
        loop {
            let now = Instant::now();
            due = match *due {
                None => self.due_changed.wait(due).unwrap(),
                Some(t) if t <= now => {
                    *due = None;
                    return;
                }
                Some(t) => self.due_changed.wait_timeout(due, t - now).unwrap().0,
            };
        }
    }

    /// Runs `f` on the window thread and waits for it.
    fn on_window_thread(&self, f: impl FnOnce(&Config) + Send + 'static) -> bool {
        let (config, (tx, rx)) = (self.config.clone(), channel());
        let sent = self.app.run_on_main_thread(move || {
            f(&config);
            let _ = tx.send(());
        });
        sent.is_ok() && rx.recv().is_ok()
    }

    /// Builds the window if it's gone. With `lock` held.
    fn ensure(&self) -> bool {
        if self.is_loaded() {
            return true;
        }
        let window = match (self.config.build)(&self.app) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("page {}: couldn't load: {e}", self.config.label);
                return false;
            }
        };
        let ok = self.on_window_thread(move |c| (c.attach)(&window));
        self.loaded.store(ok, Ordering::SeqCst);
        eprintln!("page {}: loaded", self.config.label);
        ok
    }

    fn unload(&self) {
        let _held = self.lock.lock().unwrap();
        if !self.is_loaded() || !(self.config.hidden)() {
            return;
        }
        let wanted = self.wanted.load(Ordering::SeqCst);
        let state = if self.config.ask {
            match self.ask() {
                Some(Answer { busy: false, state }) => state,
                _ => {
                    eprintln!("page {}: busy, stays", self.config.label);
                    return self.rest();
                }
            }
        } else {
            None
        };
        let Some(window) = self.app.get_webview_window(self.config.label) else { return };
        {
            let mut inbox = self.inbox.lock().unwrap();
            if self.wanted.load(Ordering::SeqCst) != wanted || !(self.config.hidden)() {
                drop(inbox);
                return self.rest();
            }
            inbox.ready = false;
            self.loaded.store(false, Ordering::SeqCst);
        }
        *self.kept.lock().unwrap() = state;
        self.on_window_thread(|c| (c.detach)());
        if let Err(e) = window.destroy() {
            eprintln!("page {}: couldn't unload: {e}", self.config.label);
        }
        drop(window);
        // The label is free again only once the window is really gone.
        for _ in 0..300 {
            if self.app.get_webview_window(self.config.label).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!("page {}: unloaded", self.config.label);
    }

    fn ask(&self) -> Option<Answer> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if !self.inbox.lock().unwrap().ready {
            return None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        *self.asked.lock().unwrap() = Some((id, tx));
        let _ = self.app.emit_to(self.config.label, "page-rest", id);
        let answer = rx.recv_timeout(ANSWER_WAIT).ok();
        self.asked.lock().unwrap().take();
        answer
    }
}

// ---- called by src/lib/page.ts --------------------------------------------------------

type P<'a> = State<'a, Arc<Page>>;

/// What the page asked to keep before it was unloaded, once.
#[tauri::command]
pub async fn page_state(page: P<'_>) -> Result<Option<Value>, String> {
    Ok(page.kept.lock().unwrap().take())
}

/// The page listens now: hands over the events that waited for it.
#[tauri::command]
pub async fn page_ready(page: P<'_>) -> Result<(), String> {
    let mut inbox = page.inbox.lock().unwrap();
    inbox.ready = true;
    for (event, payload) in std::mem::take(&mut inbox.events) {
        let _ = page.app.emit_to(page.config.label, &event, payload);
    }
    Ok(())
}

/// The page's answer to `page-rest`.
#[tauri::command]
pub async fn page_answer(page: P<'_>, id: u64, busy: bool, state: Option<Value>) -> Result<(), String> {
    let mut asked = page.asked.lock().unwrap();
    if asked.as_ref().is_some_and(|(n, _)| *n == id) {
        if let Some((_, tx)) = asked.take() {
            let _ = tx.send(Answer { busy, state });
        }
    }
    Ok(())
}
