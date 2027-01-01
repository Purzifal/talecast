//! The Talecast app: plays audiobooks, or reads books aloud in your own voices, and
//! highlights the words as they are spoken.
//! Nothing here contacts the internet, except setup.rs when the user chooses
//! Download, and lookup.rs when they choose Look up.

// No black text window behind the real one.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod books;
mod devices;
mod edge;
mod html;
mod inbox;
mod lookup;
mod mp3;
mod setup;
mod shelf;
mod speaker;
mod updates;
#[cfg(windows)]
mod window;
mod worker;

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path as UrlPath, Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelf::{Details, Found};
use speaker::Speaker;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use tower::ServiceExt;
use tower_http::services::ServeFile;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Everything a user can change, read from settings.json.
#[derive(Deserialize)]
struct Settings {
    unload_after_minutes: f64,
    port: u16,
    /// Whether closing the window leaves Talecast running beside the clock.
    #[serde(default)]
    close_to_tray: bool,
}

/// What the window can be told to do.
#[cfg_attr(not(windows), allow(dead_code))]
enum Call {
    Show,
    /// The tray setting has changed.
    Tray,
    /// Close, to install an update.
    Quit,
    /// Load the page without showing it, because the Xeneon Edge widget or the Stream Deck needs it.
    Wake,
}

/// Where a book was left.
#[derive(Clone, Serialize, Deserialize)]
struct Place {
    /// Seconds from the beginning.
    #[serde(default)]
    time: f64,
    /// The word in the text, if there is one: its chapter, passage and place in the passage.
    #[serde(default)]
    word: Option<[usize; 3]>,
    /// The voice that was reading, or nothing for the recording.
    #[serde(default)]
    voice: String,
    /// How much of the book has been heard, from 0 to 1.
    read: f64,
    /// When it was last heard, in seconds since 1970.
    #[serde(default)]
    when: u64,
}

/// The moment each word is spoken, in hundredths of a second. There is one list for
/// each passage, which is empty if the passage is not in the recording.
#[derive(Serialize, Deserialize)]
struct Synced {
    mark: String,
    times: Vec<Vec<u32>>,
}

/// The book being matched to its text, and those that are waiting.
#[derive(Clone, Default, Serialize)]
struct Matching {
    name: String,
    done: f64,
    running: bool,
    waiting: Vec<String>,
    /// How many have been done since there was last nothing to do.
    finished: usize,
    /// Why books could not be matched.
    problems: HashMap<String, String>,
}

impl Matching {
    /// Adds a book, or moves it to the front if it is needed first.
    fn add(&mut self, name: &str, first: bool) {
        if self.running && self.name == name || !first && self.waiting.iter().any(|n| n == name) {
            return;
        }
        self.problems.remove(name);
        self.waiting.retain(|n| n != name);
        let at = if first { 0 } else { self.waiting.len() };
        self.waiting.insert(at, name.into());
    }

    /// Begins the next one, if there is one.
    fn next(&mut self) -> Option<String> {
        self.running = !self.waiting.is_empty();
        if !self.running {
            (self.name, self.finished) = (String::new(), 0);
            return None;
        }
        (self.name, self.done) = (self.waiting.remove(0), 0.0);
        Some(self.name.clone())
    }

    /// Everything that is still to be done, for the next time Talecast opens.
    fn left(&self) -> Vec<&String> {
        self.running.then_some(&self.name).into_iter().chain(&self.waiting).collect()
    }
}

struct App {
    root: PathBuf,
    books: PathBuf,
    speaker: Arc<Speaker>,
    port: u16,
    places: Mutex<HashMap<String, Place>>,
    details: Mutex<HashMap<String, Details>>,
    looking: tokio::sync::Mutex<()>,
    inbox: inbox::Inbox,
    lookup: lookup::Lookup,
    setup: setup::Setup,
    updates: updates::Updates,
    devices: devices::Devices,
    edge: edge::Edge,
    close_to_tray: AtomicBool,
    /// Talks to the window, if there is one.
    window: OnceLock<Box<dyn Fn(Call) + Send + Sync>>,
    matching: Mutex<Matching>,
    /// Exact places in the MP3 files of the open book.
    places_in: Mutex<HashMap<PathBuf, Arc<mp3::Index>>>,
}

impl App {
    fn shelf(&self) -> Result<Vec<Found>, Error> {
        let details = self.details.lock().unwrap();
        let mut books = shelf::find(&self.books, &details)?;
        // A book read by someone else has its own folder, but its words are the same.
        let mut texts: HashMap<String, Vec<(&Details, PathBuf)>> = HashMap::new();
        for b in books.iter().filter(|b| !b.sound.is_empty()) {
            if let (Some(text), Some(about)) = (&b.text, details.get(&b.details_mark())) {
                texts.entry(inbox::title_key(&about.title)).or_default().push((about, text.clone()));
            }
        }
        for b in books.iter_mut().filter(|b| b.text.is_none()) {
            if let Some(about) = details.get(&b.details_mark()) {
                let same = texts.get(&inbox::title_key(&about.title)).into_iter().flatten();
                b.text = same.into_iter().find(|(other, _)| inbox::goes_with(other, about)).map(|(_, text)| text.clone());
            }
        }
        Ok(books)
    }

    /// Only books that were really found can be used, never a typed-in path.
    fn book(&self, name: &str) -> Result<Found, Error> {
        let found = self.shelf()?.into_iter().find(|b| b.name == name);
        found.ok_or_else(|| "That book is no longer in the Books folder.".into())
    }

    fn voices(&self) -> HashMap<String, PathBuf> {
        let mut voices = HashMap::new();
        for entry in std::fs::read_dir(self.root.join("Voices")).into_iter().flatten().flatten() {
            let path = entry.path();
            if shelf::extension(&path) == "safetensors" {
                voices.insert(shelf::stem(&path), path);
            }
        }
        voices
    }

    fn voice(&self, name: &str) -> Result<PathBuf, Error> {
        self.voices().remove(name).ok_or_else(|| format!("The voice {name} was not found.").into())
    }

    fn details(&self, book: &Found) -> Option<Details> {
        self.details.lock().unwrap().get(&book.details_mark()).cloned()
    }

    fn synced_file(&self, book: &Found) -> PathBuf {
        self.root.join("Synced").join(format!("{}.json", book.name.replace('/', " - ")))
    }

    /// The saved word times, if they still belong to these files.
    fn times(&self, book: &Found, passages: &[&String]) -> Option<Vec<Vec<u32>>> {
        let synced: Synced = serde_json::from_slice(&std::fs::read(self.synced_file(book)).ok()?).ok()?;
        let fits = synced.mark == book.mark()
            && synced.times.len() == passages.len()
            && (synced.times.iter().zip(passages))
                .all(|(t, p)| t.is_empty() || t.len() == p.split(' ').count());
        fits.then_some(synced.times)
    }

    /// Reads the title, length and chapters of new recordings in the background.
    fn look(self: &Arc<Self>, books: Vec<Found>) {
        let app = self.clone();
        tokio::spawn(async move {
            // If it is busy, the page will ask again.
            let Ok(guard) = app.looking.try_lock() else { return };
            app.read_details(guard, books).await;
        });
    }

    /// Notes how long each text is, in the background.
    fn measure(self: &Arc<Self>, books: Vec<Found>) {
        let app = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = app.looking.try_lock() else { return };
            let inside = app.clone();
            let work = move || {
                for book in books {
                    let text = book.text.as_ref().and_then(|t| books::open(t).ok());
                    let letters = text.map_or(0, |t| passages(&t).iter().map(|p| p.len()).sum::<usize>());
                    if let Some(details) = inside.details.lock().unwrap().get_mut(&book.details_mark()) {
                        details.letters = letters.max(1);
                    }
                }
            };
            if tokio::task::spawn_blocking(work).await.is_ok() {
                app.save_details();
            }
        });
    }

    /// Reads the details of any of these books that are not known yet.
    async fn learn(&self, mut books: Vec<Found>) {
        let guard = self.looking.lock().await;
        books.retain(|b| self.details(b).is_none());
        if !books.is_empty() {
            self.read_details(guard, books).await;
        }
    }

    fn cover_file(&self, book: &Found) -> PathBuf {
        let mut hash = DefaultHasher::new();
        book.details_mark().hash(&mut hash);
        self.root.join(format!("Cache/covers/{:x}.jpg", hash.finish()))
    }

    async fn read_details(&self, _guard: tokio::sync::MutexGuard<'_, ()>, books: Vec<Found>) {
        let wanted = books.iter().map(|book| {
            json!({ "files": book.sound, "text": book.text, "picture": book.picture, "cover": self.cover_file(book) })
        });
        let request = json!({ "books": wanted.collect::<Vec<_>>() });
        let result = worker::run(&self.root, "info", &request, |event| {
            let book = event["book"].as_u64().and_then(|n| books.get(n as usize));
            let details = Details::deserialize(&event["details"]);
            if let (Some(book), Ok(details)) = (book, details) {
                self.details.lock().unwrap().insert(book.details_mark(), details);
            }
        });
        if let Err(error) = result.await {
            for book in &books {
                let details = Details { problem: error.to_string(), ..Default::default() };
                self.details.lock().unwrap().entry(book.details_mark()).or_insert(details);
            }
            return;
        }
        self.save_details();
    }

    fn save_details(&self) {
        let _ = save(&self.root.join("Cache/library.json"), &*self.details.lock().unwrap());
    }

    fn save_places(&self, places: &HashMap<String, Place>) -> Result<(), Error> {
        save(&self.root.join("places.json"), places)
    }

    /// Forgets details and covers that belong to files which are gone or have changed.
    fn clear_out(&self) -> Result<(), Error> {
        let inbox = shelf::find(&self.inbox_folder(), &HashMap::new())?;
        let mut used: HashSet<_> = self.shelf()?.iter().chain(&inbox).map(Found::details_mark).collect();
        // The recordings on their own are what texts are paired with.
        used.extend(self.shelf()?.into_iter().map(|b| Found { text: None, ..b }.details_mark()));
        let mut details = self.details.lock().unwrap();
        let before = details.len();
        // A web address is not a title, so those books are read again.
        details.retain(|mark, d| used.contains(mark) && !d.title.contains("://"));
        if details.len() < before {
            save(&self.root.join("Cache/library.json"), &*details)?;
        }
        for entry in std::fs::read_dir(self.root.join("Cache/covers"))?.flatten() {
            if !details.values().any(|d| entry.file_name().to_string_lossy() == d.cover) {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Puts a book in the queue to be matched to its text, unless it never needs to be.
    fn queue_matching(self: &Arc<Self>, name: &str, first: bool) -> Result<(), Error> {
        let book = self.book(name)?;
        if self.needs_matching(&book)? {
            self.matching.lock().unwrap().add(name, first);
            self.save_queue();
            self.match_waiting();
        }
        Ok(())
    }

    fn needs_matching(&self, book: &Found) -> Result<bool, Error> {
        let Some(text) = book.text.as_ref().filter(|_| !book.sound.is_empty()) else { return Ok(false) };
        Ok(self.times(book, &passages(&books::open(text)?)).is_none())
    }

    /// Queues every book whose word times are missing. One that has already failed waits until it is opened.
    fn queue_missing(&self) -> Result<(), Error> {
        let books = self.shelf()?;
        let missing = books.iter().filter(|b| b.text.is_some() && !b.sound.is_empty() && !self.synced_file(b).exists());
        {
            let mut matching = self.matching.lock().unwrap();
            for book in missing {
                if !matching.problems.contains_key(&book.name) {
                    matching.add(&book.name, false);
                }
            }
        }
        self.save_queue();
        Ok(())
    }

    fn save_queue(&self) {
        let matching = self.matching.lock().unwrap();
        let _ = save(&self.root.join("Cache/queue.json"), &matching.left());
    }

    /// Carries on with the books that were waiting when Talecast was closed.
    fn load_queue(&self) {
        self.matching.lock().unwrap().waiting = load(&self.root.join("Cache/queue.json"));
    }

    /// Matches every waiting book in the background, one at a time.
    fn match_waiting(self: &Arc<Self>) {
        let mut next = {
            let mut matching = self.matching.lock().unwrap();
            if matching.running {
                return;
            }
            matching.next()
        };
        let app = self.clone();
        tokio::spawn(async move {
            while let Some(name) = next {
                let result = app.match_book(&name).await;
                {
                    let mut matching = app.matching.lock().unwrap();
                    matching.finished += 1;
                    if let Err(error) = result {
                        matching.problems.insert(name, error.to_string());
                    }
                    next = matching.next();
                }
                app.save_queue();
            }
        });
    }

    async fn match_book(&self, name: &str) -> Result<(), Error> {
        let book = self.book(name)?;
        if !self.needs_matching(&book)? {
            return Ok(());
        }
        self.learn(vec![book.clone()]).await;
        let details = self.details(&book).ok_or("The details are not known.")?;
        self.match_text(&book, &details).await
    }

    async fn mp3_index(&self, file: &Path) -> Result<Arc<mp3::Index>, Error> {
        if let Some(index) = self.places_in.lock().unwrap().get(file) {
            return Ok(index.clone());
        }
        let path = file.to_path_buf();
        let index = Arc::new(tokio::task::spawn_blocking(move || mp3::Index::new(&path)).await??);
        self.places_in.lock().unwrap().insert(file.to_path_buf(), index.clone());
        Ok(index)
    }

    async fn match_text(&self, book: &Found, details: &Details) -> Result<(), Error> {
        let text = books::open(book.text.as_ref().ok_or("This book has no text.")?)?;
        let request = json!({ "files": book.sound, "lengths": details.files, "passages": passages(&text) });
        let mut times = None;
        worker::run(&self.root, "match", &request, |mut event| {
            if event["event"] == "matched" {
                times = Some(event["times"].take());
            } else if let Some(done) = event["done"].as_f64() {
                self.matching.lock().unwrap().done = done;
            }
        })
        .await?;
        let times = serde_json::from_value(times.ok_or("The syncing did not finish.")?)?;
        save(&self.synced_file(book), &Synced { mark: book.mark(), times })
    }
}

fn passages(book: &books::Book) -> Vec<&String> {
    book.chapters.iter().flat_map(|c| &c.blocks).flat_map(|b| &b.passages).collect()
}

/// Shows any problem on the page as plain text.
struct Problem(Error);
impl<E: Into<Error>> From<E> for Problem {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}
impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, self.0.to_string()).into_response()
    }
}
type Reply = Result<Json<Value>, Problem>;

#[derive(Deserialize)]
struct Named {
    name: String,
}
#[derive(Deserialize)]
struct Speak {
    voice: String,
    text: String,
}
#[derive(Deserialize)]
struct Wanted {
    name: String,
    /// Which marked place to begin from, for MP3 files.
    from: Option<usize>,
}
#[derive(Deserialize)]
struct Left {
    name: String,
    #[serde(flatten)]
    place: Place,
}

fn main() {
    let hidden = std::env::args().any(|a| a == "--no-window");
    let runtime = tokio::runtime::Runtime::new().expect("could not start");
    let (app, url) = match runtime.block_on(start()) {
        Ok(Some(started)) => started,
        Ok(None) => return, // it was already open
        Err(error) => {
            #[cfg(windows)]
            if !hidden {
                window::problem(&error.to_string());
            }
            eprintln!("Could not start: {error}");
            std::process::exit(1);
        }
    };
    #[cfg(windows)]
    if !hidden {
        window::show(app, url);
    }
    println!("Ready: {url}\nPress Ctrl+C to stop.");
    if !hidden {
        open(url.as_ref());
    }
    let _ = runtime.block_on(tokio::signal::ctrl_c());
    drop(app);
}

/// Starts serving the page. Gives nothing if Talecast is already open.
async fn start() -> Result<Option<(Arc<App>, String)>, Error> {
    let root = app_folder()?;
    let text = std::fs::read_to_string(root.join("settings.json"))?;
    let settings: Settings =
        serde_json::from_str(&text).map_err(|e| format!("settings.json has a mistake: {e}"))?;
    let idle_limit = Duration::try_from_secs_f64(settings.unload_after_minutes * 60.0)
        .map_err(|_| "unload_after_minutes must be a positive number")?;
    for folder in ["Inbox", "Books", "Voices", "Synced", "Cache/covers"] {
        std::fs::create_dir_all(root.join(folder))?;
    }

    // 127.0.0.1 means only this computer can connect.
    let address = format!("127.0.0.1:{}", settings.port);
    let mut bound = tokio::net::TcpListener::bind(&address).await;
    // After an update, the old one may need a moment to close.
    if std::env::args().any(|a| a == "--updated") {
        for _ in 0..50 {
            if bound.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            bound = tokio::net::TcpListener::bind(&address).await;
        }
    }
    let listener = match bound {
        Ok(listener) => listener,
        Err(_) if show_other(&address).await.is_some() => return Ok(None),
        Err(error) => {
            return Err(format!("{address} is not available ({error}). Is an older Talecast still open?").into());
        }
    };

    let app = Arc::new(App {
        speaker: Speaker::new(root.clone(), idle_limit),
        books: root.join("Books"),
        inbox: Default::default(),
        lookup: Default::default(),
        setup: Default::default(),
        updates: Default::default(),
        devices: Default::default(),
        edge: Default::default(),
        close_to_tray: settings.close_to_tray.into(),
        window: Default::default(),
        port: settings.port,
        places: Mutex::new(load(&root.join("places.json"))),
        details: Mutex::new(load(&root.join("Cache/library.json"))),
        looking: Default::default(),
        matching: Default::default(),
        places_in: Default::default(),
        root,
    });
    app.load_inbox();
    app.load_queue();
    let _ = app.clear_out();
    app.load_devices().await;
    tokio::spawn(inbox::watch(app.clone()));
    tokio::spawn(updates::watch(app.clone()));
    let router = shared_routes()
        .route("/api/file", post(file_it))
        .route("/api/undo", post(undo))
        .route("/api/lookup/number", post(lookup::number))
        .route("/api/lookup", post(lookup::look_up))
        .route("/api/lookup/accept", post(lookup::accept))
        .route("/api/setup", get(setup_list).post(begin_setup))
        .route("/api/setup/stop", post(stop_setup))
        .route("/api/open", post(open_folder))
        .route("/api/devices", get(devices_state).post(set_devices))
        .route("/api/show", post(show))
        .route("/api/tray", post(set_tray))
        .route("/api/update", get(updates::state).post(updates::change))
        .route("/api/edge", get(edge::screen))
        .route("/api/page", get(edge::page))
        .layer(middleware::from_fn_with_state(app.clone(), local_only))
        .with_state(app.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(Some((app, format!("http://{address}"))))
}

/// What other devices may use too. Everything else is only for this computer.
fn shared_routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(|| async { Html(include_str!("page.html")) }))
        .route("/icon.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], include_bytes!("icon.png")) }))
        .route("/api/library", get(library))
        .route("/api/book", get(book))
        .route("/api/match", post(start_matching))
        .route("/api/place", post(place))
        .route("/api/rest", post(rest))
        .route("/api/speak", post(speak))
        .route("/sound/{number}", get(sound))
        .route("/cover", get(cover))
}

/// Asks a Talecast that is already open to show itself.
async fn show_other(address: &str) -> Option<()> {
    let ask = async {
        let mut other = tokio::net::TcpStream::connect(address).await.ok()?;
        let request = format!("POST /api/show HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        other.write_all(request.as_bytes()).await.ok()?;
        let mut reply = String::new();
        other.read_to_string(&mut reply).await.ok()?;
        reply.starts_with("HTTP/1.1 200").then_some(())
    };
    tokio::time::timeout(Duration::from_secs(3), ask).await.ok()?
}

async fn show(State(app): State<Arc<App>>) {
    if let Some(tell) = app.window.get() {
        tell(Call::Show);
    }
}

#[derive(Deserialize)]
struct Tray {
    on: bool,
}
impl App {
    /// Changes only this one setting in settings.json.
    fn change_setting(&self, name: &str, on: bool) -> Result<(), Error> {
        let file = self.root.join("settings.json");
        let mut settings: Value = serde_json::from_slice(&std::fs::read(&file)?)?;
        settings[name] = json!(on);
        let partial = file.with_extension("tmp");
        std::fs::write(&partial, serde_json::to_string_pretty(&settings)? + "\n")?;
        Ok(std::fs::rename(partial, file)?)
    }
}

async fn set_tray(State(app): State<Arc<App>>, Json(wish): Json<Tray>) -> Reply {
    app.change_setting("close_to_tray", wish.on)?;
    app.close_to_tray.store(wish.on, Relaxed);
    if let Some(tell) = app.window.get() {
        tell(Call::Tray);
    }
    Ok(Json(json!({})))
}

async fn devices_state(State(app): State<Arc<App>>) -> Json<Value> {
    Json(app.devices_state())
}

async fn set_devices(State(app): State<Arc<App>>, Json(wish): Json<devices::Wish>) -> Reply {
    Ok(Json(app.set_devices(wish).await?))
}

fn load<T: Default + for<'a> Deserialize<'a>>(file: &Path) -> T {
    std::fs::read(file).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
}

/// Saves to a separate file first, so that a crash or power cut cannot spoil the last one.
fn save(file: &Path, value: &impl Serialize) -> Result<(), Error> {
    let partial = file.with_extension("tmp");
    std::fs::write(&partial, serde_json::to_vec(value)?)?;
    Ok(std::fs::rename(partial, file)?)
}

async fn library(State(app): State<Arc<App>>, away: Option<Extension<devices::Away>>) -> Reply {
    let here = away.is_none();
    let shelf = app.shelf()?;
    let (mut unknown, mut unmeasured) = (Vec::new(), Vec::new());
    let mut listing = Vec::new();
    for book in shelf {
        let details = app.details(&book);
        let mut one = json!(Details { chapters: Vec::new(), ..details.clone().unwrap_or_default() });
        one["seconds"] = json!(details.as_ref().map(|d| d.files.iter().sum::<f64>()));
        one["recording"] = json!(!book.sound.is_empty());
        one["name"] = json!(book.name);
        one["text"] = json!(book.text.is_some());
        one["added"] = json!(book.added);
        one["incomplete"] = json!(details.as_ref().is_some_and(Details::is_incomplete));
        if one["title"] == "" {
            one["title"] = json!(book.plain_name());
        }
        listing.push(one);
        match details {
            None => unknown.push(book),
            // Without a recording, the text shows about how long it would take to read aloud.
            Some(details) if book.sound.is_empty() && details.letters == 0 => unmeasured.push(book),
            Some(_) => {}
        }
    }
    if !unknown.is_empty() && app.is_ready("audiobooks") {
        app.look(unknown);
    } else if !unmeasured.is_empty() {
        app.measure(unmeasured);
    }
    let mut voices: Vec<_> = app.voices().into_keys().collect();
    voices.sort_by_key(|v| v.to_lowercase());
    Ok(Json(json!({
        "voices": voices,
        "books": listing,
        "places": *app.places.lock().unwrap(),
        "matching": *app.matching.lock().unwrap(),
        "inbox": if here { app.inbox_state() } else { json!({ "waiting": [], "others": [], "sorted": [] }) },
        "here": here,
        // Nothing if there is no window to close.
        "update": app.update_to_show().filter(|_| here),
        "tray": app.window.get().filter(|_| here).map(|_| app.close_to_tray.load(Relaxed)),
        "setup": app.setup_state(),
    })))
}

async fn book(State(app): State<Arc<App>>, Query(request): Query<Named>) -> Reply {
    let book = app.book(&request.name)?;
    let mut details = app.details(&book).ok_or("Still looking at this book. Try again in a moment.")?;
    if details.title.is_empty() {
        details.title = book.plain_name();
    }
    if !details.problem.is_empty() {
        return Err(details.problem.into());
    }
    // The page needs to know the exact places it can ask for in MP3 files.
    app.places_in.lock().unwrap().retain(|file, _| book.sound.contains(file));
    let mut steps = Vec::new();
    for file in &book.sound {
        steps.push(if shelf::extension(file) == "mp3" { app.mp3_index(file).await?.step } else { 0.0 });
    }
    let mut reply = json!({ "details": details, "steps": steps });
    match book.text.as_ref().map(|t| books::open(t)) {
        Some(Ok(text)) => {
            reply["times"] = json!(app.times(&book, &passages(&text)));
            reply["text"] = json!(text);
        }
        Some(Err(error)) if book.sound.is_empty() => return Err(error.into()),
        // The recording can still be played without its text.
        Some(Err(error)) => reply["problem"] = json!(error.to_string()),
        None => {}
    }
    Ok(Json(reply))
}

async fn start_matching(State(app): State<Arc<App>>, Json(request): Json<Named>) -> Reply {
    let book = app.book(&request.name)?;
    app.queue_matching(&book.name, true)?;
    Ok(Json(json!({})))
}

async fn place(State(app): State<Arc<App>>, Json(request): Json<Left>) -> Reply {
    app.book(&request.name)?;
    let when = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
    let mut places = app.places.lock().unwrap();
    places.insert(request.name, Place { when, ..request.place });
    app.save_places(&places)?;
    Ok(Json(json!({ "when": when })))
}

/// Unloads the voice when the page has finished with it for now.
async fn rest(State(app): State<Arc<App>>, Json(_): Json<Value>) -> Json<Value> {
    app.speaker.rest();
    Json(json!({}))
}

/// Replies with speech while it is still being made.
async fn speak(State(app): State<Arc<App>>, Json(request): Json<Speak>) -> Result<Response, Problem> {
    let mut pieces = app.speaker.speak(app.voice(&request.voice)?, request.text);
    // Wait for the first piece, so that problems can still be shown properly.
    let first = match pieces.recv().await {
        Some(first) => first?,
        None => Vec::new(),
    };
    let rest = stream::unfold(pieces, |mut pieces| async { Some((pieces.recv().await?, pieces)) });
    let body = Body::from_stream(stream::iter([Ok(first)]).chain(rest));
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], body).into_response())
}

/// Sends a recording to the page, in whichever parts it asks for.
async fn sound(
    State(app): State<Arc<App>>,
    UrlPath(number): UrlPath<usize>,
    Query(wanted): Query<Wanted>,
    request: Request,
) -> Result<Response, Problem> {
    let book = app.book(&wanted.name)?;
    let file = book.sound.get(number).ok_or("There is no such recording.")?;
    let kind = match shelf::extension(file).as_str() {
        "mp3" => return Ok(mp3_from(&app, file, wanted.from.unwrap_or(0), request).await?),
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        _ => "audio/mp4",
    };
    let mut response = ServeFile::new(file).oneshot(request).await?.into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    Ok(response)
}

async fn cover(
    State(app): State<Arc<App>>,
    Query(named): Query<Named>,
    request: Request,
) -> Result<Response, Problem> {
    let details = app.details(&app.book(&named.name)?).unwrap_or_default();
    if details.cover.is_empty() {
        return Err("This book has no cover.".into());
    }
    // This also tells the browser when its own copy is still good, so that it is not sent again.
    let picture = ServeFile::new(app.root.join("Cache/covers").join(details.cover));
    Ok(picture.oneshot(request).await?.into_response())
}

/// Sends an MP3 file from an exact place, as if the file began there.
async fn mp3_from(app: &App, path: &Path, from: usize, request: Request) -> Result<Response, Error> {
    let index = app.mp3_index(path).await?;
    let start = *index.starts.get(from).ok_or("That is past the end of the recording.")?;
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len().saturating_sub(start);
    // The browser may ask to carry on from part of the way through.
    let range = request.headers().get(header::RANGE).and_then(|r| r.to_str().ok());
    let range = range.and_then(|r| r.strip_prefix("bytes=")?.split_once('-'));
    let part = range.and_then(|(a, b)| {
        let first: u64 = a.parse().ok()?;
        let last = b.parse().unwrap_or(u64::MAX).min(size.saturating_sub(1));
        (first <= last).then_some((first, last))
    });
    let (first, last) = part.unwrap_or((0, size.saturating_sub(1)));
    file.seek(SeekFrom::Start(start + first)).await?;
    let length = last - first + 1;
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length);
    if part.is_some() {
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {first}-{last}/{size}"));
    }
    Ok(response.body(Body::from_stream(ReaderStream::with_capacity(file.take(length), 1 << 16)))?)
}

async fn setup_list(State(app): State<Arc<App>>) -> Reply {
    Ok(Json(app.setup_list()))
}

async fn begin_setup(State(app): State<Arc<App>>, Json(choice): Json<setup::Choice>) -> Reply {
    app.begin_setup(choice)?;
    Ok(Json(json!({})))
}

async fn stop_setup(State(app): State<Arc<App>>, Json(_): Json<Value>) -> Reply {
    app.stop_setup();
    Ok(Json(json!({})))
}

/// Files something from Inbox using the details the user gave.
async fn file_it(State(app): State<Arc<App>>, Json(answer): Json<inbox::Answer>) -> Reply {
    app.answer(answer).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct Undo {
    id: u64,
}
async fn undo(State(app): State<Arc<App>>, Json(request): Json<Undo>) -> Reply {
    app.undo(request.id).await?;
    Ok(Json(json!({})))
}

async fn open_folder(State(app): State<Arc<App>>, Json(request): Json<Named>) -> Reply {
    match request.name.as_str() {
        "Inbox" => open(&app.inbox_folder()),
        "Books" => open(&app.books),
        "Voices" => open(&app.root.join("Voices")),
        "Talecast" => open(&app.root),
        _ => return Err("There is no such folder.".into()),
    }
    Ok(Json(json!({})))
}

/// Refuses requests that arrive under another website's name.
async fn local_only(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let port = app.port;
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}") {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Finds the folder holding settings.json, beside the program or above it.
fn app_folder() -> Result<PathBuf, Error> {
    let program = std::env::current_exe()?;
    program
        .ancestors()
        .skip(1)
        .find(|folder| folder.join("settings.json").is_file())
        .map(PathBuf::from)
        .ok_or_else(|| "settings.json was not found near the program".into())
}

/// Opens a folder or web page the way the computer normally would.
fn open(target: &Path) {
    let program = if cfg!(windows) { "explorer" } else { "xdg-open" };
    if std::process::Command::new(program).arg(target).spawn().is_err() {
        println!("Please open {}", target.display());
    }
}

#[cfg(test)]
mod tests {
    use super::Matching;

    #[test]
    fn matches_in_the_right_order() {
        let mut queue = Matching::default();
        for name in ["a", "b", "c", "b"] {
            queue.add(name, false);
        }
        assert_eq!(queue.next().as_deref(), Some("a"));
        queue.add("a", true); // it is being done already
        queue.add("c", true); // the book that was just opened goes next
        assert_eq!(queue.left(), ["a", "c", "b"]);
        queue.finished = 1;
        assert_eq!((queue.next().as_deref(), queue.next().as_deref()), (Some("c"), Some("b")));
        assert_eq!((queue.next(), queue.running, queue.finished, queue.left().len()), (None, false, 0, 0));
    }
}
