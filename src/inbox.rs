//! Sorts whatever is dropped into the Inbox folder. Books are renamed and filed by author
//! and series, a recording and its text are put together, and voices go to the Voices folder.
//! Nothing is ever overwritten. Anything uncertain stays in Inbox until the user decides.
//! If a book is added twice, the one with the lower bit rate goes to the Recycle Bin. A book read by
//! someone else is a different book.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    App, Error,
    lookup::fill,
    shelf::{self, Details, Found, extension, main_title, plain, stem},
};

#[derive(Default)]
pub struct Inbox {
    kept: Mutex<Kept>,
    waiting: Mutex<Vec<Waiting>>,
    /// Files that are neither books nor voices.
    others: Mutex<Vec<String>>,
    busy: tokio::sync::Mutex<()>,
}

/// Remembered in inbox.json.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// Things that were put back by the user, so must not be filed again without asking.
    held: Vec<String>,
    sorted: Vec<Sorted>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Sorted {
    id: u64,
    title: String,
    /// What it was called in Inbox.
    item: String,
    folder: String,
    moves: Vec<(PathBuf, PathBuf)>,
}

/// Something that needs the user to decide.
#[derive(Clone, Serialize)]
struct Waiting {
    name: String,
    voice: bool,
    /// Whether it is an audiobook, which can be looked up.
    recording: bool,
    title: String,
    author: String,
    series: String,
    number: String,
    reason: String,
    /// Whether it may be the same as another book, so the user can keep both or the better one.
    doubt: bool,
}

/// The user's decision.
#[derive(Deserialize)]
pub struct Answer {
    name: String,
    title: String,
    author: String,
    series: String,
    number: String,
    #[serde(default)]
    choice: Choice,
}

/// What to do if it may be the same as another book.
#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Choice {
    #[default]
    Ask,
    Both,
    Better,
}

const DOUBT: &str = "This may be the same as";
const PUT_BACK: &str = "You put this back. Check the details, then choose File it.";

const BUSY: &str = "This has a higher bit rate than the one you have. It will replace it once its text has been synced.";

/// Looks in the folder every few seconds, for as long as the app is open.
pub async fn watch(app: Arc<App>) {
    let (mut before, mut done, mut synced) = (Vec::new(), None, None);
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        if !app.is_ready("audiobooks") {
            continue; // files cannot be read until the engine is here
        }
        let now = files(&app.inbox_folder());
        // Wait until everything has finished being copied in.
        if now == before
            && done.as_ref() != Some(&now)
            && now.iter().all(|f| !is_wanted(&f.0) || is_free(&f.0))
        {
            match app.sort_inbox().await {
                // Match new audiobooks to their text, so they are ready to play.
                Ok(names) => {
                    for name in names {
                        let _ = app.queue_matching(&name, false);
                    }
                }
                Err(error) => eprintln!("Inbox: {error}"),
            }
            let busy = app.inbox.waiting.lock().unwrap().iter().any(|w| w.reason == BUSY);
            done = (!busy).then(|| now.clone());
        }
        before = now;
        // The folder's time changes when a file in it is deleted. The first look also finds what went while closed.
        let changed = std::fs::metadata(app.root.join("Synced")).and_then(|m| m.modified()).ok();
        if changed.is_some() && changed != synced && app.queue_missing().is_ok() {
            synced = changed;
        }
        // Those that were waiting when Talecast was last closed.
        app.match_waiting();
    }
}

impl App {
    pub fn inbox_folder(&self) -> PathBuf {
        self.root.join("Inbox")
    }

    pub fn load_inbox(&self) {
        *self.inbox.kept.lock().unwrap() = crate::load(&self.root.join("inbox.json"));
    }

    pub fn inbox_state(&self) -> Value {
        let kept = self.inbox.kept.lock().unwrap();
        let sorted = kept.sorted.iter().rev().take(5);
        json!({
            "waiting": *self.inbox.waiting.lock().unwrap(),
            "others": *self.inbox.others.lock().unwrap(),
            "sorted": sorted.map(|s| json!({ "id": s.id, "title": s.title, "folder": s.folder, "undo": !s.moves.is_empty() })).collect::<Vec<_>>(),
        })
    }

    /// Files everything that is certain. Gives the names of the books that were added.
    async fn sort_inbox(&self) -> Result<Vec<String>, Error> {
        let _busy = self.inbox.busy.lock().await;
        let (mut waiting, mut others, mut added) = (Vec::new(), Vec::new(), Vec::new());
        let held = |name: &str| self.inbox.kept.lock().unwrap().held.iter().any(|h| h == name);
        let inbox = self.inbox_folder();
        for (path, ..) in files(&inbox) {
            let name = self.inbox_name(&path);
            if extension(&path) != "safetensors" {
                if !shelf::is_book(&path) {
                    others.push(name);
                }
                continue;
            }
            let title = stem(&path);
            let result =
                if held(&name) { Err(PUT_BACK.into()) } else { self.file_voice(&path, &title).await };
            if let Err(error) = result {
                let reason = error.to_string();
                let (author, series, number) = Default::default();
                waiting.push(Waiting { name, voice: true, recording: false, title, author, series, number, reason, doubt: false });
            }
        }
        for item in self.inbox_books().await? {
            let details = self.details(&item).unwrap_or_default();
            let problem = if held(&item.name) {
                PUT_BACK.into()
            } else if !details.problem.is_empty() {
                format!("This file could not be read. {}", details.problem)
            } else if plain(&details.title).is_empty() || plain(&details.author).is_empty() {
                "The file does not say its title and author. Please fill them in.".into()
            } else {
                match self.file_book(&item, &details, Choice::Ask).await {
                    Ok(name) => {
                        added.extend(name);
                        continue;
                    }
                    Err(error) => error.to_string(),
                }
            };
            let (series, number) = series_of(&details);
            waiting.push(Waiting {
                title: if details.title.is_empty() { item.plain_name() } else { details.title },
                name: item.name,
                voice: false,
                recording: !item.sound.is_empty(),
                author: details.author,
                series,
                number,
                doubt: problem.starts_with(DOUBT),
                reason: problem,
            });
        }
        *self.inbox.waiting.lock().unwrap() = waiting;
        *self.inbox.others.lock().unwrap() = others;
        Ok(added)
    }

    /// Files one thing using the details the user gave.
    pub async fn answer(&self, answer: Answer) -> Result<(), Error> {
        let _busy = self.inbox.busy.lock().await;
        let path = self.inbox_folder().join(&answer.name);
        let known = self.inbox.waiting.lock().unwrap().iter().find(|w| w.name == answer.name).cloned();
        let known = known.ok_or("That is no longer in the Inbox folder.")?;
        if known.voice {
            self.file_voice(&path, &answer.title).await?;
        } else {
            let item = self.inbox_books().await?.into_iter().find(|b| b.name == answer.name);
            let item = item.ok_or("That is no longer in the Inbox folder.")?;
            let details = self.details(&item).unwrap_or_default();
            if !details.problem.is_empty() {
                return Err(details.problem.into());
            }
            let Answer { title, author, series, number, choice, .. } = answer;
            if plain(&title).is_empty() || plain(&author).is_empty() {
                return Err("Please give a title and an author.".into());
            }
            let filed = self.file_book(&item, &Details { title, author, series, number, ..details }, choice).await;
            if let Err(error) = filed {
                let reason = error.to_string();
                if let Some(item) = self.inbox.waiting.lock().unwrap().iter_mut().find(|w| w.name == known.name) {
                    item.doubt = reason.starts_with(DOUBT);
                    item.reason = reason.clone();
                }
                return Err(reason.into());
            }
        }
        self.inbox.waiting.lock().unwrap().retain(|w| w.name != known.name);
        Ok(())
    }

    /// A book that is waiting for the user.
    pub async fn waiting_book(&self, name: &str) -> Result<Found, Error> {
        let _busy = self.inbox.busy.lock().await;
        let item = self.inbox_books().await?.into_iter().find(|b| b.name == name);
        item.ok_or_else(|| "That is no longer in the Inbox folder.".into())
    }

    /// Shows new details for something that is waiting.
    pub fn improve_waiting(&self, name: &str, details: &Details) {
        if let Some(item) = self.inbox.waiting.lock().unwrap().iter_mut().find(|w| w.name == name) {
            (item.series, item.number) = series_of(details);
            (item.title, item.author) = (details.title.clone(), details.author.clone());
        }
    }

    /// Puts something back in Inbox, where it waits for the user.
    pub async fn undo(&self, id: u64) -> Result<(), Error> {
        let _busy = self.inbox.busy.lock().await;
        let sorted = self.inbox.kept.lock().unwrap().sorted.iter().find(|s| s.id == id).cloned();
        let sorted = sorted.ok_or("That can no longer be undone.")?;
        let back: Vec<_> = sorted.moves.iter().map(|(a, b)| (self.root.join(b), self.root.join(a))).collect();
        // Hold it first, so that it can never be filed again before the user has looked.
        self.keep(|kept| kept.held.push(sorted.item.clone()))?;
        if let Err(error) = move_all(back.clone()).await {
            self.keep(|kept| kept.held.retain(|h| *h != sorted.item))?;
            return Err(error);
        }
        for (from, _) in &back {
            tidy(from, &[&self.books, &self.root.join("Voices")]);
        }
        self.keep(|kept| kept.sorted.retain(|s| s.id != id))
    }

    /// The books in Inbox, with their details already read.
    async fn inbox_books(&self) -> Result<Vec<Found>, Error> {
        let mut found = shelf::find(&self.inbox_folder(), &HashMap::new())?;
        if found.is_empty() {
            return Ok(found);
        }
        self.learn(self.shelf()?).await;
        self.learn(found.clone()).await;
        found.sort_by_key(|b| shelf::in_order(&b.name));
        // Loose files that are parts of the same book belong together.
        let mut books: Vec<Found> = Vec::new();
        for item in found {
            let part = |b: &Found| {
                !b.sound.is_empty() && b.sound.iter().all(|s| extension(s) != "m4b" && s.is_file())
            };
            let details = self.details(&item).unwrap_or_default();
            let whole = books.iter_mut().find(|b| {
                part(b)
                    && part(&item)
                    && b.sound[0].parent() == item.sound[0].parent()
                    && self.details(b).is_some_and(|d| d.title == details.title && same_book(&d, &details))
            });
            match whole {
                // The details of the first part still apply, apart from the lengths.
                Some(whole) if self.is_loose(&item) => {
                    let mut all = self.details(whole).unwrap_or_default();
                    all.files.extend(details.files);
                    whole.sound.extend(item.sound);
                    whole.text = whole.text.take().or(item.text);
                    self.details.lock().unwrap().insert(whole.details_mark(), all);
                }
                _ => books.push(item),
            }
        }
        books.sort_by_key(|b| b.sound.is_empty()); // recordings first, so that texts can join them
        Ok(books)
    }

    fn is_loose(&self, item: &Found) -> bool {
        self.inbox_folder().join(&item.name).is_file()
    }

    fn inbox_name(&self, path: &Path) -> String {
        path.strip_prefix(self.inbox_folder()).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }

    async fn file_voice(&self, path: &Path, title: &str) -> Result<(), Error> {
        if !is_voice(path) {
            return Err("This is not a voice made for Talecast.".into());
        }
        let title = clean(title);
        if title.is_empty() {
            return Err("Please give the voice a name.".into());
        }
        if self.voices().keys().any(|v| v.to_lowercase() == title.to_lowercase()) {
            return Err("You already have a voice with this name. Give this one another name.".into());
        }
        let to = self.root.join("Voices").join(format!("{title}.safetensors"));
        self.carry(&self.inbox_name(path), &title, "Voices", vec![(path.to_path_buf(), to)], &[]).await
    }

    /// Moves a book to its proper place, and gives its new name. There is none if a better copy is coming.
    async fn file_book(&self, item: &Found, details: &Details, choice: Choice) -> Result<Option<String>, Error> {
        // If the same recording is here twice, only the better one goes on.
        let here = shelf::find(&self.inbox_folder(), &HashMap::new())?;
        let mine = bit_rate(&item.sound, details);
        let better = here.iter().filter(|b| b.name != item.name && !b.sound.iter().any(|s| item.sound.contains(s))).find_map(|b| {
            let known = self.details(b)?;
            let rate = bit_rate(&b.sound, &known);
            let wins = is_higher(rate, mine) || !is_higher(mine, rate) && b.name < item.name;
            (wins && choice.settle(relation(b, &known, item, details)?) == Copy::Same).then_some(rate)
        });
        if let Some(rate) = better {
            self.discard(item, details, (rate, mine)).await?;
            return Ok(None);
        }
        for b in here.iter().filter(|b| b.name != item.name && !b.sound.iter().any(|s| item.sound.contains(s))) {
            let Some(known) = self.details(b) else { continue };
            if item.sound.is_empty() && b.sound.is_empty() && same_book(&known, details) {
                return Err("There is more than one of this ebook here. Remove one.".into());
            }
            if choice == Choice::Ask && relation(b, &known, item, details) == Some(Copy::Unclear) {
                return Err(format!(
                    "{DOUBT} another one here.\nThis one: {}\nThe other: {}\nIf they are parts of one book, put them all in one folder.",
                    about(item, details), about(b, &known)
                ).into());
            }
        }

        let mut owned: Vec<_> = self
            .shelf()?
            .into_iter()
            .filter(|b| {
                let mut known = self.details(b).unwrap_or_default();
                if known.title.is_empty() {
                    known.title = b.plain_name();
                }
                let pair = match (b.sound.is_empty(), item.sound.is_empty()) {
                    (true, false) => goes_with(&known, details),
                    (false, true) => goes_with(details, &known),
                    _ => false,
                };
                pair || same_book(&known, details) || relation(b, &known, item, details).is_some()
            })
            .collect();
        owned.sort_by_key(|b| b.sound.is_empty());
        let mut old = Vec::new(); // the recording that this one replaces
        let mut rates = (0, 0);
        let (mut other_reader, mut same_title) = (false, false);
        if !item.sound.is_empty() {
            let copies = owned.iter().filter(|b| !b.sound.is_empty()).filter_map(|b| {
                let known = self.details(b).unwrap_or_default();
                Some((relation(b, &known, item, details)?, b.clone(), known))
            });
            let copies: Vec<_> = copies.collect();
            let same = copies.iter().filter(|c| choice.settle(c.0) == Copy::Same).max_by_key(|c| bit_rate(&c.1.sound, &c.2));
            if let Some((_, b, known)) = copies.iter().find(|c| same.is_none() && choice.settle(c.0) == Copy::Unclear) {
                return Err(format!("{DOUBT} one you have.\nThis one: {}\nYours: {}", about(item, details), about(b, known)).into());
            }
            other_reader = same.is_none() && !copies.is_empty();
            same_title = copies.iter().any(|c| same_book(&c.2, details));
            let same = same.map(|(_, b, known)| (b.clone(), known.clone()));
            // From here on, only the one that this replaces matters.
            owned.retain(|b| b.sound.is_empty() && !other_reader || same.as_ref().is_some_and(|(s, _)| s.name == b.name));
            owned.sort_by_key(|b| b.sound.is_empty());
            if let Some((mine, known)) = same {
                rates = (bit_rate(&mine.sound, &known), bit_rate(&item.sound, details));
                if !is_higher(rates.1, rates.0) {
                    self.discard(item, details, rates).await?;
                    return Ok(Some(mine.name.clone()));
                }
                let matching = self.matching.lock().unwrap();
                if matching.running && matching.name == mine.name {
                    return Err(BUSY.into());
                }
                old = mine.sound.clone();
            }
        }
        if item.text.is_some() && owned.iter().any(|b| b.text.is_some()) {
            return Err(if item.sound.is_empty() {
                "You already have this ebook."
            } else {
                "You already have this ebook. Take it out of Inbox, and the audiobook will join the one you have."
            }.into());
        }

        let title = clean(&details.title);
        let (folder, name, own_folder) = match owned.first() {
            Some(other) => {
                let place = self.books.join(&other.name);
                if place.is_dir() {
                    // Use the same name as the file it joins.
                    let beside =
                        other.sound.first().filter(|_| other.sound.len() == 1).or(other.text.as_ref());
                    (place, beside.map_or(title, |p| stem(p)), true)
                } else if item.sound.len() > 1 {
                    if !old.is_empty() {
                        return Err("This has a higher bit rate than the one you have, but it has many files. Remove the one you have to use it.".into());
                    }
                    return Err("The ebook is already in your library, but this audiobook has many files. Move that ebook into Inbox too, and they will be filed together.".into());
                } else {
                    (place.parent().unwrap_or(&self.books).to_path_buf(), stem(&place), false)
                }
            }
            None => {
                let mut place = self.books.join(destination(details));
                if other_reader && same_title {
                    let plain = place.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let reader = clean(&first_author(&details.narrator));
                    let reader = if reader.is_empty() { "Other".into() } else { reader };
                    place.set_file_name(format!("{plain} ({reader})"));
                    for number in 2.. {
                        if !place.exists() {
                            break;
                        }
                        place.set_file_name(format!("{plain} ({reader} {number})"));
                    }
                }
                (place, title, true)
            }
        };
        if owned.is_empty()
            && !files(&folder).is_empty()
            && folder != self.books.join(clean(&first_author(&details.author)))
        {
            let used = std::fs::read_dir(&folder)?.flatten().any(|e| e.path().is_file());
            if used {
                return Err("There is already a folder for this book.".into());
            }
        }

        let named = |path: &Path| folder.join(format!("{name}.{}", extension(path)));
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for sound in &item.sound {
            // The parts of a book keep their names, which may be the names of the chapters.
            let to = if item.sound.len() == 1 {
                named(sound)
            } else {
                folder.join(sound.file_name().unwrap_or_default())
            };
            moves.push((sound.clone(), to));
        }
        if let Some(text) = &item.text {
            moves.push((text.clone(), named(text)));
        }
        let from = self.inbox_folder().join(&item.name);
        if own_folder && from.is_dir() {
            for entry in std::fs::read_dir(&from)?.flatten() {
                let (path, to) = (entry.path(), folder.join(entry.file_name()));
                let extra = path.is_file() && !is_wanted(&path);
                if extra && !to.exists() {
                    moves.push((path, to));
                }
            }
        }
        let first = moves[0].1.clone();
        let shown = folder.strip_prefix(&self.books).unwrap_or(&folder).to_string_lossy().replace('\\', "/");
        let shown = if shown.is_empty() { "Books".into() } else { format!("Books/{shown}") };
        let shown = if old.is_empty() {
            shown
        } else {
            format!("{shown}. It is {} kbps, and replaced your {} kbps one, which is in the {BIN}.", rates.1, rates.0)
        };
        self.carry(&item.name, &details.title, &shown, moves, &old).await?;

        let mut new = self.shelf()?;
        new.retain(|b| b.sound.contains(&first) || b.text.as_ref() == Some(&first));
        new.sort_by_key(|b| owned.first().is_none_or(|o| o.name != b.name)); // others may share its text
        let new = new.into_iter().next();
        let new = new.ok_or("The book was moved, but could not be found again.")?;
        match owned.first() {
            None => {
                self.details.lock().unwrap().insert(new.details_mark(), details.clone());
                self.save_details();
            }
            Some(old) => {
                let long = |d: &Details| d.files.iter().sum::<f64>();
                let known = self.details(old).filter(|_| !old.sound.is_empty() && !item.sound.is_empty());
                let same_length = known.as_ref().is_none_or(|k| (long(k) - long(details)).abs() <= 120.0);
                if let Some(mut known) = known {
                    // It is the same book, so keep what is known about it.
                    known.files = details.files.clone();
                    known.asin = details.asin.clone();
                    if !same_length || !details.lacks_chapters() {
                        known.chapters = details.chapters.clone();
                    }
                    fill(&mut known, details.clone());
                    self.details.lock().unwrap().insert(new.details_mark(), known);
                    self.save_details();
                }
                self.learn(vec![new.clone()]).await;
                // Carry on from the same place, now that the book has a recording too.
                let mut places = self.places.lock().unwrap();
                if let Some(mut place) = places.get(&old.name).cloned() {
                    if old.sound.is_empty() && !item.sound.is_empty() || !same_length {
                        place.time = place.read * long(details);
                    }
                    places.entry(new.name.clone()).or_insert(place);
                    self.save_places(&places)?;
                }
            }
        }
        Ok(Some(new.name))
    }

    /// Removes a recording from Inbox, because the one in the library is at least as good.
    async fn discard(&self, item: &Found, details: &Details, (mine, this): (u64, u64)) -> Result<(), Error> {
        recycle(item.sound.clone()).await?;
        for sound in &item.sound {
            tidy(sound, &[&self.inbox_folder()]);
        }
        let why = if is_higher(mine, this) {
            format!("{BIN}. It is {this} kbps, and the one you kept is {mine} kbps.")
        } else {
            format!("{BIN}. You already have it at the same bit rate, {mine} kbps.")
        };
        self.remember(&item.name, &details.title, &why, Vec::new())
    }

    /// Moves the files and remembers it, so that it can be undone. The old files are recycled first,
    /// but not until the new ones are safely beside them.
    async fn carry(
        &self,
        item: &str,
        title: &str,
        folder: &str,
        moves: Vec<(PathBuf, PathBuf)>,
        old: &[PathBuf],
    ) -> Result<(), Error> {
        if old.is_empty() {
            move_all(moves.clone()).await?;
        } else {
            let beside = |to: &Path| PathBuf::from(format!("{}.new", to.display()));
            let near: Vec<_> = moves.iter().map(|(from, to)| (from.clone(), beside(to))).collect();
            move_all(near.clone()).await?;
            let mut done = recycle(old.to_vec()).await;
            if done.is_ok() {
                done = move_all(moves.iter().map(|(_, to)| (beside(to), to.clone())).collect()).await;
            }
            self.places_in.lock().unwrap().retain(|file, _| !old.contains(file));
            if let Err(error) = done {
                move_all(near.into_iter().map(|(from, to)| (to, from)).collect()).await?;
                return Err(error);
            }
        }
        for (from, _) in &moves {
            tidy(from, &[&self.inbox_folder()]);
        }
        let short = |path: PathBuf| path.strip_prefix(&self.root).map(PathBuf::from).unwrap_or(path);
        self.remember(item, title, folder, moves.into_iter().map(|(a, b)| (short(a), short(b))).collect())
    }

    fn remember(&self, item: &str, title: &str, folder: &str, moves: Vec<(PathBuf, PathBuf)>) -> Result<(), Error> {
        self.keep(|kept| {
            kept.held.retain(|h| h != item);
            // Based on the time, so that a number is never used twice.
            let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as u64;
            let id = now.max(kept.sorted.last().map_or(0, |s| s.id + 1));
            kept.sorted.push(Sorted {
                id,
                title: title.into(),
                item: item.into(),
                folder: folder.into(),
                moves,
            });
            let extra = kept.sorted.len().saturating_sub(100);
            kept.sorted.drain(..extra);
        })
    }

    fn keep(&self, change: impl FnOnce(&mut Kept)) -> Result<(), Error> {
        let mut kept = self.inbox.kept.lock().unwrap();
        change(&mut kept);
        crate::save(&self.root.join("inbox.json"), &*kept)
    }
}

/// Every file in a folder and the folders inside it, except hidden system ones.
fn files(folder: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if path.is_dir() {
            found.append(&mut files(&path));
        } else if !name.starts_with('.') && name != "desktop.ini" && name != "thumbs.db" {
            let about = entry.metadata().ok();
            let changed = about.as_ref().and_then(|a| a.modified().ok()).unwrap_or(UNIX_EPOCH);
            found.push((path, about.map_or(0, |a| a.len()), changed));
        }
    }
    found.sort();
    found
}

fn is_wanted(path: &Path) -> bool {
    shelf::is_book(path) || extension(path) == "safetensors"
}

/// Whether no other program is using the file, such as while it is being copied.
fn is_free(path: &Path) -> bool {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    options.open(path).is_ok()
}

/// Whether the file says it was made for the voice model used here.
fn is_voice(path: &Path) -> bool {
    let read = || -> Result<Value, Error> {
        let mut file = std::fs::File::open(path)?;
        let mut size = [0; 8];
        file.read_exact(&mut size)?;
        let mut head = Vec::new();
        file.take(u64::from_le_bytes(size).min(10_000_000)).read_to_end(&mut head)?;
        Ok(serde_json::from_slice(&head)?)
    };
    read().is_ok_and(|head| head["__metadata__"]["base"] == "VoxCPM2" && !head["reference_audio"].is_null())
}

impl Choice {
    /// What the user said, if it was unclear.
    fn settle(self, copy: Copy) -> Copy {
        match (copy, self) {
            (Copy::Unclear, Choice::Both) => Copy::OtherReader,
            (Copy::Unclear, Choice::Better) => Copy::Same,
            (copy, _) => copy,
        }
    }
}

/// How two recordings of the same book compare.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Copy {
    Same,
    /// It is read by someone else, which makes it a different book.
    OtherReader,
    /// It may be a part of the book, a shortened one, or the same one with other details.
    Unclear,
}

/// How two recordings compare, or nothing if they are not the same book.
fn relation(a: &Found, x: &Details, b: &Found, y: &Details) -> Option<Copy> {
    if a.sound.is_empty() || b.sound.is_empty() {
        return None;
    }
    if same_book(x, y) {
        return Some(compare(a, x, b, y));
    }
    // Some books have another title in another country. The rest would then be the same.
    let author = plain(&first_author(&x.author));
    let reader = plain(&first_author(&x.narrator));
    let number = |d| series_of(d).1;
    let (one, two) = (number(x), number(y));
    let close = (x.files.iter().sum::<f64>() - y.files.iter().sum::<f64>()).abs() <= 60.0;
    let alike = !author.is_empty()
        && !reader.is_empty()
        && author == plain(&first_author(&y.author))
        && reader == plain(&first_author(&y.narrator))
        && (one.is_empty() || two.is_empty() || one == two);
    (alike && close).then_some(Copy::Unclear)
}

fn compare(a: &Found, x: &Details, b: &Found, y: &Details) -> Copy {
    // Parts of a book can have the same title, reader and length.
    let is_part = |b: &Found| {
        let name = stem(Path::new(&b.name)).to_lowercase();
        let words: Vec<_> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let numbered = |w: &str| w.starts_with(|c: char| c.is_ascii_digit());
        ["part", "pt", "cd", "disc", "disk"].iter().any(|kind| {
            words.windows(2).any(|w| w[0] == *kind && numbered(w[1]))
                || words.iter().any(|w| w.strip_prefix(kind).is_some_and(numbered))
        })
    };
    let (long, other) = (x.files.iter().sum::<f64>(), y.files.iter().sum::<f64>());
    if a.sound.is_empty() || b.sound.is_empty() || long <= 0.0 || other <= 0.0 || is_part(a) || is_part(b) {
        return Copy::Unclear;
    }
    let (reader, second) = (plain(&x.narrator), plain(&y.narrator));
    let close = (long - other).abs() <= 120.0;
    // Audible gives every recording its own number. A new release by the same reader gets a new one.
    let same_number = same_asin(x, y);
    if !same_number && (reader.is_empty() || second.is_empty()) {
        return if close { Copy::Same } else { Copy::Unclear };
    }
    // One of them may list more of the readers.
    let same = same_number
        || reader.contains(&plain(&first_author(&y.narrator))) || second.contains(&plain(&first_author(&x.narrator)));
    match same {
        // Two readers hardly ever take the same time, so the name may only be written differently.
        false if close => Copy::Unclear,
        false => Copy::OtherReader,
        true if close || long.min(other) >= long.max(other) * 0.9 => Copy::Same,
        true => Copy::Unclear,
    }
}

fn same_asin(a: &Details, b: &Details) -> bool {
    !a.asin.is_empty() && a.asin == b.asin
}

/// The average of the whole recording, in kbps. This works for every kind of file.
fn bit_rate(files: &[PathBuf], details: &Details) -> u64 {
    let size: u64 = files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
    (size as f64 * 8.0 / 1000.0 / details.files.iter().sum::<f64>().max(1.0)).round() as u64
}

/// A cover inside the file adds a little, which is not worth replacing a recording for.
fn is_higher(a: u64, b: u64) -> bool {
    a as f64 > b as f64 * 1.03
}

/// The title, length, reader and quality, to tell recordings apart.
fn about(book: &Found, details: &Details) -> String {
    let minutes = (details.files.iter().sum::<f64>() / 60.0).round() as u64;
    let reader = if details.narrator.is_empty() { String::new() } else { format!(", read by {}", details.narrator) };
    format!("\"{}\", {} h {} min{reader}, {} kbps", details.title, minutes / 60, minutes % 60, bit_rate(&book.sound, details))
}

const BIN: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };

/// Puts files in the Recycle Bin, where the user can get them back.
async fn recycle(files: Vec<PathBuf>) -> Result<(), Error> {
    #[cfg(windows)]
    let done = tokio::task::spawn_blocking(move || {
        use windows::{Win32::UI::Shell::*, core::PCWSTR};
        // Each name ends with a 0, and the list with another.
        let list: Vec<u16> = files.iter().flat_map(|f| std::os::windows::ffi::OsStrExt::encode_wide(f.as_os_str()).chain([0])).chain([0]).collect();
        // It asks before removing anything that is too large for the bin.
        let how = FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_NOERRORUI | FOF_SILENT;
        let mut act = SHFILEOPSTRUCTW { wFunc: FO_DELETE, pFrom: PCWSTR(list.as_ptr()), fFlags: how.0 as u16, ..Default::default() };
        let result = unsafe { SHFileOperationW(&mut act) };
        result == 0 && !act.fAnyOperationsAborted.as_bool() && !files.iter().any(|f| f.exists())
    })
    .await?;
    #[cfg(not(windows))]
    let done = tokio::process::Command::new("gio").arg("trash").args(&files).status().await.is_ok_and(|s| s.success());
    if done { Ok(()) } else { Err(format!("The lower bit rate copy could not be put in the {BIN}. It may be in use.").into()) }
}

/// Moves files without ever replacing one. If any cannot be moved, they are all put back.
async fn move_all(moves: Vec<(PathBuf, PathBuf)>) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || {
        if let Some((_, to)) = moves.iter().find(|(_, to)| to.exists()) {
            return Err(format!("{} already exists.", to.display()).into());
        }
        for (number, (from, to)) in moves.iter().enumerate() {
            if let Err(error) = move_one(from, to) {
                for (from, to) in moves[..number].iter().rev() {
                    let _ = move_one(to, from);
                }
                return Err(format!("{} could not be moved. {error}", from.display()).into());
            }
        }
        Ok(())
    })
    .await?
}

fn move_one(from: &Path, to: &Path) -> Result<(), Error> {
    if to.exists() {
        return Err("There is already a file with that name.".into());
    }
    std::fs::create_dir_all(to.parent().ok_or("There is no such folder.")?)?;
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Another drive: copy it completely before removing the first one.
    let mut partial = to.as_os_str().to_owned();
    partial.push(".part");
    let copied = std::fs::copy(from, &partial).map_err(Error::from).and_then(|size| {
        if size != from.metadata()?.len() {
            return Err("The copy was not complete.".into());
        }
        Ok(std::fs::rename(&partial, to)?)
    });
    if let Err(error) = copied {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }
    Ok(std::fs::remove_file(from)?)
}

/// Removes the folders a file was in, if they are now empty.
fn tidy(file: &Path, stop: &[&Path]) {
    for folder in file.ancestors().skip(1) {
        // Only empty folders can be removed this way.
        if stop.contains(&folder) || std::fs::remove_dir(folder).is_err() {
            return;
        }
    }
}

/// Author / Series / 01 - Title
fn destination(details: &Details) -> PathBuf {
    let (series, number) = series_of(details);
    let mut place = PathBuf::from(clean(&first_author(&details.author)));
    let mut title = clean(&details.title);
    if !clean(&series).is_empty() {
        place.push(clean(&series));
        if let Ok(number) = number.parse::<f64>() {
            let whole = format!("{:02}", number.trunc());
            let rest = number.to_string();
            let rest = rest.split_once('.').map(|(_, r)| format!(".{r}")).unwrap_or_default();
            title = format!("{whole}{rest} - {title}");
        }
    }
    place.join(title)
}

/// The series and number, from the details or else from words such as "Series, Book 2".
fn series_of(details: &Details) -> (String, String) {
    let all = format!("{}: {}", details.title, details.subtitle);
    let small = all.to_ascii_lowercase();
    let mut found = (String::new(), String::new());
    'search: for word in ["book ", "volume ", "vol. ", "vol ", "#"] {
        for (at, _) in small.match_indices(word) {
            let digits = small[at + word.len()..].split(|c: char| !c.is_ascii_digit() && c != '.').next();
            let digits = digits.unwrap_or_default().trim_matches('.');
            let before = all[..at].trim_end_matches([' ', ',', '-']);
            let name = before.rsplit([':', '(']).next().unwrap_or_default().trim();
            if before.len() < at && !digits.is_empty() && !name.is_empty() {
                found = (name.into(), digits.into());
                break 'search;
            }
        }
    }
    if !details.series.trim().is_empty() {
        found.0 = details.series.trim().into();
    }
    if !details.number.trim().is_empty() {
        found.1 = details.number.trim().into();
    }
    found
}

/// Whether two sets of details are about the same book, whoever reads it.
pub fn same_book(a: &Details, b: &Details) -> bool {
    if same_asin(a, b) {
        return true;
    }
    let title = main_title(&a.title);
    if title.is_empty() || title != main_title(&b.title) {
        return false;
    }
    let (x, y) = (plain(&first_author(&a.author)), plain(&first_author(&b.author)));
    if !x.is_empty() && !y.is_empty() && !x.contains(&y) && !y.contains(&x) {
        return false;
    }
    let number = |d| series_of(d).1.parse::<f64>().ok();
    let full = |d: &Details| plain(&d.title) + &plain(&d.subtitle);
    match (number(a), number(b)) {
        (Some(x), Some(y)) => x == y,
        // A first book is often just named after its series, with no number.
        (Some(n), None) | (None, Some(n)) => n == 1.0 || plain(&a.title) == plain(&b.title),
        (None, None) => full(a) == full(b) || full(a) == title || full(b) == title,
    }
}

/// Whether an ebook holds the words of a recording. The names of ebooks are often untidy, such as
/// "Saga 2 - The Dawn" or "The Dawn (A Saga Novel)", and their numbers are often wrong.
pub fn goes_with(text: &Details, spoken: &Details) -> bool {
    if same_book(text, spoken) {
        return true;
    }
    let whole = |d: &Details| plain(&d.title) + &plain(&d.subtitle);
    let (x, y) = (plain(&first_author(&text.author)), plain(&first_author(&spoken.author)));
    // Some ebooks give their title as the author too.
    if x.is_empty() || y.is_empty() || x == plain(&text.title) {
        return whole(text) == whole(spoken);
    }
    if !x.contains(&y) && !y.contains(&x) {
        return false;
    }
    if whole(text) == whole(spoken) {
        return true;
    }
    let (series, number) = series_of(spoken);
    let (series, number) = (set_name(&series), number.parse::<f64>().ok());
    // A number without a series means nothing. Many programs put a 1 there.
    let trusted = Details { number: if text.series.is_empty() { String::new() } else { text.number.clone() }, ..text.clone() };
    let (text_series, text_number) = series_of(&trusted);
    let (mut text_series, mut text_number) = (set_name(&text_series), text_number.parse::<f64>().ok());

    let title = short_title(&text.title);
    let mut parts: Vec<&str> = title.split(" - ").filter(|p| plain(&first_author(p)) != x).collect();
    if let Some((name, n)) = parts.iter().find_map(|p| numbered(p)) {
        (text_series, text_number) = (set_name(name), Some(n));
        if parts.len() > 1 {
            parts.retain(|p| numbered(p).is_none());
        } else if !series.is_empty() && text_series == series {
            return number == text_number; // it only gives the series and number
        }
    }
    if parts.len() > 1 && !series.is_empty() {
        parts.retain(|p| set_name(p) != series);
    }
    let name = title_key(&parts.join(" - "));
    if name.is_empty() || name != title_key(&spoken.title) {
        return false;
    }
    // Books that are all named after their series differ in their number or subtitle.
    if number != text_number && !series.is_empty() && (text_series == series && text_number.is_some() || set_name(&name) == series) {
        return text_number.is_none() && number == Some(1.0);
    }
    let subtitle = |d: &Details| {
        let rest = d.title.split_once(':').map_or("", |(_, rest)| rest);
        let all = format!("{rest} {}", d.subtitle).to_lowercase();
        let only_a_note = !series.is_empty() && plain(&all).contains(&series)
            || ["edition", "novel", "unabridged", "book ", "volume "].iter().any(|word| all.contains(word));
        if only_a_note { String::new() } else { plain(&all) }
    };
    let (a, b) = (subtitle(text), subtitle(spoken));
    a.is_empty() || b.is_empty() || a.contains(&b) || b.contains(&a)
}

/// The title without its subtitle, notes, number or edition.
fn short_title(title: &str) -> &str {
    let end = title.find([':', '(', '[']).filter(|&i| i > 0).unwrap_or(title.len());
    let title = title[..end].trim();
    match title.rsplit_once(',') {
        Some((before, last)) => {
            let last = last.trim().to_lowercase();
            let is_note = last.ends_with("edition") || last == "unabridged" || ["book ", "volume ", "vol"].iter().any(|w| last.starts_with(w));
            if is_note { before } else { title }
        }
        None => title,
    }
}

/// The same for every way of writing a title.
pub fn title_key(title: &str) -> String {
    // The first Harry Potter has another name in America.
    let title = short_title(title).trim().to_lowercase();
    let title = ["the ", "a ", "an "].iter().find_map(|word| title.strip_prefix(word)).unwrap_or(&title);
    plain(title).replace("sorcerersstone", "philosophersstone")
}

/// "The Saga Trilogy" and "Saga" are the same series.
fn set_name(series: &str) -> String {
    let name = series.trim().to_lowercase();
    let name = name.strip_prefix("the ").unwrap_or(&name);
    plain([" series", " trilogy", " saga"].iter().find_map(|end| name.strip_suffix(end)).unwrap_or(name))
}

/// The name and number in "Saga 02".
fn numbered(part: &str) -> Option<(&str, f64)> {
    let (name, number) = part.trim().rsplit_once(' ')?;
    let is_number = number.len() <= 4 && number.starts_with(|c: char| c.is_ascii_digit());
    Some((name.trim_end_matches([',', '#', ' ']), number.parse().ok().filter(|_| is_number)?))
}

fn first_author(author: &str) -> String {
    let first = author.split([';', '&', '/']).next().unwrap_or_default().trim();
    match first.split_once(',') {
        // "Surname, Name"
        Some((a, b)) if !a.trim().contains(' ') && !b.contains(',') => format!("{} {}", b.trim(), a.trim()),
        Some((a, _)) => a.trim().into(),
        None => first.into(),
    }
}

/// A name that is allowed on Windows and Linux.
fn clean(name: &str) -> String {
    let name = name.replace(": ", " - ");
    let name: String = name.chars().filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c)).collect();
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
    let name = name.trim_matches([' ', '.']).to_string();
    let device = name.split('.').next().unwrap_or_default().to_uppercase();
    let numbered = device.len() == 4 && (device.starts_with("COM") || device.starts_with("LPT"));
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&device.as_str()) {
        format!("{name}_")
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(title: &str, subtitle: &str, author: &str, series: &str, number: &str) -> Details {
        let [title, subtitle, author, series, number] =
            [title, subtitle, author, series, number].map(String::from);
        Details { title, subtitle, author, series, number, ..Default::default() }
    }

    #[test]
    fn chooses_the_folder() {
        let to = |d| destination(&d).to_string_lossy().replace('\\', "/");
        assert_eq!(
            to(book("Gate: of Gods?", "Carl Book 4", "Matt D", "", "")),
            "Matt D/Carl/04 - Gate - of Gods"
        );
        assert_eq!(to(book("Alone", "", "Doe, Jane", "", "")), "Jane Doe/Alone");
        assert_eq!(to(book("Half", "", "Al Bo, Cy Do", "Set", "2.5")), "Al Bo/Set/02.5 - Half");
        assert_eq!(to(book("../../x", "", "..\\con", "", "")), "con_/x");
        assert_eq!(series_of(&book("The Notebook 3", "", "", "", "")), Default::default());
    }

    #[test]
    fn compares_recordings() {
        let found = |name: &str| Found { name: name.into(), sound: vec!["a.m4b".into()], text: None, picture: None, added: 0 };
        let long = |seconds, narrator: &str| Details { files: vec![seconds], narrator: narrator.into(), ..Default::default() };
        let check = |a, x, b, y| compare(&found(a), &x, &found(b), &y);
        assert_eq!(check("Saga", long(9000.0, "Al Bo"), "Saga (1).m4b", long(9900.0, "Al Bo, Cy Do")), Copy::Same);
        assert_eq!(check("Departed", long(9000.0, ""), "Saga.m4b", long(9010.0, "Al Bo")), Copy::Same);
        assert_eq!(check("Saga", long(9000.0, "Al Bo"), "Saga.m4b", long(9900.0, "Cy Do")), Copy::OtherReader);
        assert_eq!(check("Saga", long(9000.0, "Al Bo"), "Saga.m4b", long(5000.0, "Al Bo")), Copy::Unclear);
        assert_eq!(check("Saga", long(9000.0, ""), "Saga.m4b", long(5000.0, "")), Copy::Unclear);
        assert_eq!(check("Saga Part 1.m4b", long(9000.0, ""), "Saga Part 2.m4b", long(9000.0, "")), Copy::Unclear);
        assert_eq!(check("Saga", long(9000.0, ""), "Saga CD2.m4b", long(9000.0, "")), Copy::Unclear);
        let id = |asin: &str, narrator| Details { asin: asin.into(), ..long(9000.0, narrator) };
        assert_eq!(check("Saga", id("B01", "Al Bo"), "Saga.m4b", id("B01", "A. Bo")), Copy::Same);
        assert_eq!(check("Saga", id("B01", "Al Bo"), "Saga.m4b", id("B02", "Al Bo")), Copy::Same);
        assert_eq!(check("Saga", id("B01", "Al Bo"), "Saga.m4b", id("B02", "Albert Bo")), Copy::Unclear);
        let titled = |title: &str, number: &str, seconds| Details { title: title.into(), author: "Jo R".into(), number: number.into(), ..long(seconds, "Al Bo") };
        let related = |x, y| relation(&found("a"), &x, &found("b"), &y);
        assert_eq!(related(titled("Wise Stone", "1", 9000.0), titled("Magic Stone", "1", 9020.0)), Some(Copy::Unclear));
        assert_eq!(related(titled("Wise Stone", "1", 9000.0), titled("Magic Stone", "2", 9020.0)), None);
        assert_eq!(related(titled("Wise Stone", "1", 9000.0), titled("Magic Stone", "1", 9200.0)), None);
        assert!(is_higher(126, 63) && !is_higher(127, 126));
    }

    #[test]
    fn knows_the_same_book() {
        let a = book("Carl's Doom", "Carl, Book 2", "Matt D", "Carl", "2");
        assert!(same_book(&a, &book("Carl’s Doom", "Carl Book 2", "Matt D, Jeff H", "", "")));
        assert!(!same_book(&a, &book("Carl's Doom", "", "Someone Else", "", "")));
        let first = book("Carl", "An Adventure", "Matt D", "", "");
        assert!(same_book(&first, &book("Carl", "", "Matt D", "Carl", "1")));
        assert!(!same_book(&first, &book("Carl: Book 2", "", "Matt D", "", "")));
        assert!(!same_book(&book("Saga", "Dawn", "A B", "", ""), &book("Saga", "Dusk", "A B", "", "")));
    }

    #[test]
    fn puts_ebooks_with_their_recordings() {
        let ebook = |title, author, number| book(title, "", author, "", number);
        let games = |title, subtitle, number| book(title, subtitle, "Suzanne Collins", "The Hunger Games", number);
        let fire = games("Catching Fire", "The Hunger Games, Book 2", "2");
        let last = games("Mockingjay", "The Hunger Games, Book 3", "3");
        let first = games("The Hunger Games", "Hunger Games, Book One", "1");
        let sunrise = games("Sunrise on the Reaping", "A Hunger Games Novel", "");
        let second = ebook("Hunger Games 2 - Catching Fire", "Suzanne Collins", "");
        let third = ebook("Collins, Suzanne - The Hunger Games 03", "Collins, Suzanne", "");
        let start = ebook("The Hunger Games (Hunger Games Trilogy, Book 1)", "Collins, Suzanne", "");
        let prequel = ebook("Sunrise on the Reaping (A Hunger Games Novel) (The Hunger Games)", "Suzanne Collins", "");
        let (texts, spoken) = ([&start, &second, &third, &prequel], [&first, &fire, &last, &sunrise]);
        for (i, text) in texts.iter().enumerate() {
            for (j, recording) in spoken.iter().enumerate() {
                assert_eq!(goes_with(text, recording), i == j, "{} and {}", text.title, recording.title);
            }
        }
        let ender = |title, subtitle, number| book(title, subtitle, "Orson Scott Card", "The Enderverse", number);
        let card = |title, number| ebook(title, "Card, Orson Scott", number);
        assert!(goes_with(&card("Ender in Exile", "1"), &ender("Ender in Exile", "", "11")));
        assert!(goes_with(&card("Enders Game 6 - Shadow of the Hegemon", "1"), &ender("Shadow of the Hegemon", "", "8")));
        assert!(goes_with(&card("Shadows in Flight, enhanced edition", ""), &ender("Shadows in Flight", "", "15")));
        let game = card("Enders Game 1 - Ender's Game", "1");
        assert!(goes_with(&game, &ender("Ender's Game: 20th Anniversary Edition", "", "6")));
        assert!(!goes_with(&game, &ender("Ender's Game Alive: The Full Cast Audioplay", "", "6")));
        assert!(!goes_with(&game, &ender("Ender's Shadow", "", "7")));
        let angels = book("Angels & Demons", "", "Dan Brown", "Robert Langdon Series", "1");
        let demons = ebook("Angels and Demons", "Dan Brown", "");
        assert!(goes_with(&demons, &angels) && same_book(&demons, &angels));
        assert!(goes_with(&ebook("The Folk of the Fringe", "Card, Orson Scott", ""), &book("Folk of the Fringe", "", "Orson Scott Card", "", "")));
        let meetings = ebook("First Meetings in the Enderverse", "First Meetings in the Enderverse", "");
        assert!(goes_with(&meetings, &ender("First Meetings", "In the Enderverse", "4.5")));
        let potter = |title, number| book(title, "", "J.K. Rowling", "Wizarding World", number);
        let stone = ebook("Harry Potter and the Sorcerer's Stone", "J.K. Rowling", "");
        assert!(goes_with(&stone, &potter("Harry Potter and the Philosopher's Stone, Book 1", "1")));
        assert!(goes_with(&ebook("Harry Potter 7 - Harry Potter and the Deathly Hallows", "Rowling, J.K.", "1"), &potter("Harry Potter and the Deathly Hallows (Full-Cast Edition)", "7")));
        assert!(!goes_with(&stone, &potter("Harry Potter and the Chamber of Secrets, Book 2", "2")));
        let saga = |title, subtitle, number| book(title, subtitle, "A B", "Saga", number);
        assert!(!goes_with(&ebook("Saga: Book 1", "A B", ""), &saga("Saga: Book 2", "", "2")));
        assert!(!goes_with(&ebook("Saga: Dawn", "A B", ""), &book("Saga: Dusk", "", "A B", "", "")));
        assert!(!goes_with(&ebook("The Dawn", "C D", ""), &saga("The Dawn", "", "2")));
        assert!(goes_with(&ebook("Fahrenheit 451", "A B", ""), &book("Fahrenheit 451", "A Novel", "A B", "", "")));
    }
}
