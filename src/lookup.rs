//! Fills in what a book does not say about itself. It only goes online when the user presses Look up,
//! and each time is noted in downloads.log.
//!   Audiobooks: Audnexus (audnex.us), run by volunteers. Only the ASIN is sent, which is the number
//!   Audible gives a book.
//!   Ebooks: Open Library (openlibrary.org), run by the Internet Archive. Only the title and author
//!   are sent.

use std::{path::Path, sync::{Arc, Mutex}};

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::{
    App, Error, Reply,
    html::{Token, decode, tokens},
    shelf::{Chapter, Details, Found, main_title, plain},
    worker::{self, Helper},
};

/// What was found last, waiting for the user to accept it.
#[derive(Default)]
pub struct Lookup(Mutex<Option<Match>>);

struct Match {
    mark: String,
    details: Details,
    picture: String,
}

#[derive(Deserialize)]
pub struct Wish {
    name: String,
    /// Whether it is still in Inbox.
    inbox: bool,
    /// An ASIN, or a link to the book on Audible.
    #[serde(default)]
    asin: String,
    #[serde(default)]
    region: String,
    /// What to look for, if it is an ebook.
    #[serde(default)]
    title: String,
    #[serde(default)]
    author: String,
}

/// Gives the ASIN written in the file. This does not go online.
pub async fn number(State(app): State<Arc<App>>, Json(wish): Json<Wish>) -> Reply {
    let book = app.any_book(&wish).await?;
    let about = app.ask_file(&book, None, None).await?;
    Ok(Json(json!({ "asin": about["asin"], "region": about["region"] })))
}

/// What a service says about a book.
struct Answer {
    details: Details,
    picture: String,
    /// How long the recording is, in seconds, if it is one.
    length: f64,
}

/// Asks about a book, and gives what would be added. Nothing is changed yet.
pub async fn look_up(State(app): State<Arc<App>>, Json(wish): Json<Wish>) -> Reply {
    let book = app.any_book(&wish).await?;
    let mine = app.details(&book).unwrap_or_default();
    let found = if book.sound.is_empty() { app.ask_open_library(&wish).await? } else { app.ask_audnexus(&wish, &mine).await? };
    let (title, author) = (found.details.title.clone(), found.details.author.clone());
    let mut details = mine.clone();
    fill(&mut details, found.details);
    let picture = if mine.cover.is_empty() { found.picture } else { String::new() };
    let count = details.chapters.len().to_string();
    let mut added: Vec<_> = fields(&mine).into_iter().zip(fields(&details)).filter(|(a, b)| a != b).map(|(_, b)| b).collect();
    if details.chapters.len() != mine.chapters.len() {
        added.push(("Chapters", &count));
    }
    let length: f64 = mine.files.iter().sum();
    let reply = json!({
        "title": title, "author": author, "seconds": found.length, "length": length,
        "fits": is_same_length(length, found.length), "added": added, "picture": !picture.is_empty(),
    });
    *app.lookup.0.lock().unwrap() = Some(Match { mark: book.details_mark(), picture, details });
    Ok(Json(reply))
}

/// Keeps what was found. The files of the book are not changed.
pub async fn accept(State(app): State<Arc<App>>, Json(wish): Json<Wish>) -> Reply {
    let book = app.any_book(&wish).await?;
    let found = app.lookup.0.lock().unwrap().take_if(|m| m.mark == book.details_mark());
    let Match { mark, mut details, picture } = found.ok_or("Please look it up again.")?;
    if !picture.is_empty() {
        app.note(&format!("Downloaded a cover from {picture}"))?;
        let data = fetch(&picture, &[]).await?.ok_or("The cover could not be downloaded.")?;
        let file = app.root.join("Cache/found.jpg");
        std::fs::write(&file, data)?;
        let about = app.ask_file(&book, Some(&file), Some(&app.cover_file(&book))).await;
        let _ = std::fs::remove_file(file);
        details.cover = about?["cover"].as_str().unwrap_or_default().into();
    }
    if wish.inbox {
        app.improve_waiting(&wish.name, &details);
    }
    app.details.lock().unwrap().insert(mark, details);
    app.save_details();
    Ok(Json(json!({})))
}

impl App {
    async fn any_book(&self, wish: &Wish) -> Result<Found, Error> {
        if wish.inbox { self.waiting_book(&wish.name).await } else { self.book(&wish.name) }
    }

    async fn ask_audnexus(&self, wish: &Wish, mine: &Details) -> Result<Answer, Error> {
        let asin = asin_in(&wish.asin).ok_or("That does not have an ASIN in it. It is 10 letters and numbers, such as B08V87F4GS.")?;
        let mut regions = vec![region_of(&wish.asin).unwrap_or(&wish.region), "us", "uk"];
        regions.retain(|r| r.len() == 2 && r.chars().all(|c| c.is_ascii_lowercase()));
        for (at, region) in regions.iter().enumerate() {
            if regions[..at].contains(region) {
                continue;
            }
            self.note(&format!("Looked up {asin} ({region}) at api.audnex.us"))?;
            let address = format!("https://api.audnex.us/books/{asin}");
            let Some(found) = fetch(&address, &[("region", region)]).await? else { continue };
            let found: Value = serde_json::from_slice(&found)?;
            let mut details = read(&found);
            let length = found["runtimeLengthMin"].as_f64().unwrap_or(0.0) * 60.0;
            let mine_length: f64 = mine.files.iter().sum();
            // Chapters would be in the wrong places if the recording were not the same.
            if mine.lacks_chapters() && is_same_length(mine_length, length) {
                let page = fetch(&format!("{address}/chapters"), &[("region", region)]).await?;
                let page: Value = page.and_then(|p| serde_json::from_slice(&p).ok()).unwrap_or_default();
                if (page["runtimeLengthMs"].as_f64().unwrap_or(0.0) / 1000.0 - mine_length).abs() < 5.0 {
                    details.chapters = chapters(&page);
                }
            }
            let picture = found["image"].as_str().filter(|p| is_picture(p)).unwrap_or_default().into();
            return Ok(Answer { details, picture, length });
        }
        Err("Audnexus does not know this book.".into())
    }

    async fn ask_open_library(&self, wish: &Wish) -> Result<Answer, Error> {
        // Subtitles are often written differently.
        let title = wish.title.split(':').next().unwrap_or_default().trim();
        if plain(title).is_empty() {
            return Err("Please give the title.".into());
        }
        self.note(&format!("Looked up \"{title}\" by {} at openlibrary.org", wish.author))?;
        let wanted = "key,title,subtitle,author_name,first_publish_year,subject,cover_i,series_name,series_position";
        let mut ask = vec![("fields", wanted), ("limit", "10"), ("title", title)];
        if !wish.author.trim().is_empty() {
            ask.push(("author", &wish.author));
        }
        let page = fetch("https://openlibrary.org/search.json", &ask).await?.ok_or("Open Library is not answering. Please try again later.")?;
        let page: Value = serde_json::from_slice(&page)?;
        let same = |b: &&Value| main_title(b["title"].as_str().unwrap_or_default()) == main_title(title);
        let found = page["docs"].as_array().into_iter().flatten().find(same);
        let found = found.ok_or("Open Library does not know this book. Check that the title and author are right.")?;
        let mut details = read_work(found);
        if let Some(key) = found["key"].as_str().filter(|k| k.starts_with("/works/")) {
            let work = fetch(&format!("https://openlibrary.org{key}.json"), &[]).await?;
            let work: Value = work.and_then(|w| serde_json::from_slice(&w).ok()).unwrap_or_default();
            let text = &work["description"];
            details.description = description_of(text.as_str().or(text["value"].as_str()).unwrap_or_default());
        }
        let picture = found["cover_i"].as_u64().map(|id| format!("https://covers.openlibrary.org/b/id/{id}-L.jpg"));
        Ok(Answer { details, picture: picture.unwrap_or_default(), length: 0.0 })
    }

    /// Reads a recording again, and can save a picture as its cover.
    async fn ask_file(&self, book: &Found, picture: Option<&Path>, cover: Option<&Path>) -> Result<Value, Error> {
        let _busy = self.looking.lock().await;
        let request = json!({ "books": [{ "files": book.sound, "picture": picture, "cover": cover }] });
        let mut about = Value::Null;
        worker::run(&self.root, "info", &request, |mut event| about = event["details"].take()).await?;
        match about["problem"].as_str() {
            Some(problem) => Err(problem.into()),
            None => Ok(about),
        }
    }
}

/// Fetches a page, or nothing if it does not exist.
async fn fetch(address: &str, about: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Error> {
    // curl is part of Windows. It is told to use secure connections only.
    let mut command = Command::new("curl");
    command
        .args(["--fail", "--silent", "--location", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--max-time", "25", "--max-filesize", "20000000", "--get", address])
        .args(about.iter().flat_map(|(name, value)| ["--data-urlencode".into(), format!("{name}={value}")]))
        .stdout(std::process::Stdio::piped());
    let result = Helper::launch(command)?.child.wait_with_output().await?;
    match result.status.code() {
        Some(0) => Ok(Some(result.stdout)),
        Some(22) => Ok(None),
        _ => Err("There was no answer. Is this PC connected to the internet?".into()),
    }
}

/// Finds an ASIN, on its own or in a link.
fn asin_in(text: &str) -> Option<String> {
    let words = text.split(|c: char| !c.is_ascii_alphanumeric()).map(str::to_uppercase);
    words.into_iter().find(|w| w.len() == 10 && (w.starts_with("B0") || w[..9].bytes().all(|b| b.is_ascii_digit())))
}

/// The country of a link to Audible.
fn region_of(link: &str) -> Option<&'static str> {
    const SITES: [(&str, &str); 10] = [
        ("co.uk", "uk"), ("com.au", "au"), ("co.jp", "jp"), ("com", "us"), ("ca", "ca"),
        ("de", "de"), ("es", "es"), ("fr", "fr"), ("in", "in"), ("it", "it"),
    ];
    let site = link.split("audible.").nth(1)?.split('/').next()?;
    SITES.iter().find(|(end, _)| *end == site).map(|(_, region)| *region)
}

/// Covers are only fetched from where Audible keeps them.
fn is_picture(address: &str) -> bool {
    address.starts_with("https://m.media-amazon.com/images/")
}

fn names(list: &Value) -> String {
    let names = list.as_array().into_iter().flatten().filter_map(|n| n["name"].as_str());
    // Others who helped are listed like "Name - translator".
    names.filter(|n| !n.contains(" - ")).collect::<Vec<_>>().join(", ")
}

/// Whether two recordings are likely to be the same, in seconds. Ebooks have no length.
fn is_same_length(a: f64, b: f64) -> bool {
    (a - b).abs() <= 120.0 + b * 0.01
}

/// Turns a book from Open Library into details. Its publishers are left out, as they are for every edition.
fn read_work(work: &Value) -> Details {
    let first = |name: &str| work[name][0].as_str().unwrap_or_default().to_string();
    let subjects: Vec<_> = work["subject"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let stated = subjects.iter().filter_map(|s| s.strip_prefix("genre:")).take(3).collect::<Vec<_>>().join(", ");
    let likely = || subjects.iter().find(|s| !s.contains([':', '=', '(']) && s.len() < 40).map(|s| s.to_string());
    let authors = work["author_name"].as_array().into_iter().flatten().filter_map(Value::as_str);
    Details {
        title: work["title"].as_str().unwrap_or_default().into(),
        subtitle: work["subtitle"].as_str().unwrap_or_default().into(),
        author: authors.take(3).collect::<Vec<_>>().join(", "),
        series: first("series_name"),
        number: first("series_position"),
        year: work["first_publish_year"].as_u64().map(|y| y.to_string()).unwrap_or_default(),
        genre: if stated.is_empty() { likely().unwrap_or_default() } else { stated },
        ..Default::default()
    }
}

/// Descriptions there can end with links and notes about where they came from.
fn description_of(text: &str) -> String {
    let text = text.split("\n---").next().unwrap_or_default().replace("\r", "").replace("**", "");
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('[') && !l.starts_with("([source"));
    lines.collect::<Vec<_>>().join("\n")
}

/// Turns an answer from Audnexus into details.
fn read(answer: &Value) -> Details {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_string();
    let genres = answer["genres"].as_array().into_iter().flatten().filter(|g| g["type"] == "genre");
    Details {
        title: text(&answer["title"]),
        subtitle: text(&answer["subtitle"]),
        author: names(&answer["authors"]),
        narrator: names(&answer["narrators"]),
        series: text(&answer["seriesPrimary"]["name"]),
        number: text(&answer["seriesPrimary"]["position"]),
        year: answer["releaseDate"].as_str().unwrap_or_default().chars().take(4).collect(),
        genre: genres.filter_map(|g| g["name"].as_str()).collect::<Vec<_>>().join(", "),
        publisher: text(&answer["publisherName"]),
        description: words_of(answer["summary"].as_str().unwrap_or_default()),
        ..Default::default()
    }
}

/// The words of a small web page, with a new line after each paragraph.
fn words_of(page: &str) -> String {
    let text: String = tokens(page)
        .map(|token| match token {
            Token::Text(text) => decode(text),
            Token::Close("p" | "div" | "li") | Token::Open { name: "br", .. } => "\n".into(),
            _ => String::new(),
        })
        .collect();
    text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

fn chapters(page: &Value) -> Vec<Chapter> {
    let list = page["chapters"].as_array().into_iter().flatten();
    list.filter_map(|c| Some(Chapter { title: c["title"].as_str()?.into(), start: c["startOffsetMs"].as_f64()? / 1000.0 })).collect()
}

fn fields(d: &Details) -> [(&'static str, &String); 10] {
    [
        ("Title", &d.title), ("Subtitle", &d.subtitle), ("Author", &d.author), ("Read by", &d.narrator), ("Series", &d.series),
        ("Number", &d.number), ("Year", &d.year), ("Genre", &d.genre), ("Publisher", &d.publisher), ("Description", &d.description),
    ]
}

/// Adds only what is missing.
pub fn fill(mine: &mut Details, found: Details) {
    // A number means nothing in a different series.
    if mine.number.is_empty() && (mine.series.is_empty() || plain(&mine.series) == plain(&found.series)) {
        mine.number = found.number;
    }
    for (old, new) in [
        (&mut mine.title, found.title), (&mut mine.subtitle, found.subtitle), (&mut mine.author, found.author),
        (&mut mine.narrator, found.narrator), (&mut mine.series, found.series), (&mut mine.year, found.year),
        (&mut mine.genre, found.genre), (&mut mine.publisher, found.publisher), (&mut mine.description, found.description),
    ] {
        if old.trim().is_empty() {
            *old = new;
        }
    }
    if mine.lacks_chapters() && !found.chapters.is_empty() {
        mine.chapters = found.chapters;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_asin() {
        assert_eq!(asin_in(" b08v87f4gs ").as_deref(), Some("B08V87F4GS"));
        let link = "https://www.audible.co.uk/pd/Dungeon-Crawler-Carl-Audiobook/B08V87F4GS?ref=a_library";
        assert_eq!((asin_in(link).as_deref(), region_of(link)), (Some("B08V87F4GS"), Some("uk")));
        assert_eq!(asin_in("Audiobooks"), None);
        assert_eq!(asin_in("héllo wörld../B0"), None);
        assert!(!is_picture("https://example.com/m.media-amazon.com/images/a.jpg"));
    }

    #[test]
    fn only_fills_blanks() {
        let answer = json!({
            "title": "Other", "authors": [{ "name": "A. Writer" }, { "name": "B. Helper - translator" }], "narrators": [{ "name": "C. Voice" }],
            "seriesPrimary": { "name": "Saga", "position": "2" }, "releaseDate": "2021-01-28T00:00:00.000Z",
            "genres": [{ "name": "Fantasy", "type": "genre" }, { "name": "Epic", "type": "tag" }], "summary": "<p><b>One</b> &amp; two.</p> <p>Three.</p>",
        });
        let mut mine = Details { title: "Mine".into(), series: "Different".into(), ..Default::default() };
        fill(&mut mine, read(&answer));
        assert_eq!([&mine.title, &mine.author, &mine.narrator], ["Mine", "A. Writer", "C. Voice"]);
        assert_eq!([&mine.series, &mine.number], ["Different", ""]);
        assert_eq!([&mine.year, &mine.genre, &mine.description], ["2021", "Fantasy", "One & two.\nThree."]);
    }

    #[test]
    fn reads_open_library() {
        let work = json!({ "title": "T", "author_name": ["A"], "first_publish_year": 1813, "series_name": ["S"], "series_position": ["4"],
            "subject": ["series:S", "genre:LitRPG", "nyt:x=1"] });
        let details = read_work(&work);
        assert_eq!([&details.series, &details.number, &details.year, &details.genre], ["S", "4", "1813", "LitRPG"]);
        assert_eq!(description_of("**One**\r\n\r\nTwo\r\n([source][1])\r\n----------\r\n[1]: https://a"), "One\nTwo");
    }
}
