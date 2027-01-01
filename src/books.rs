//! Opens EPUB and text books, and divides them into chapters, paragraphs and
//! short passages that are spoken one at a time.

use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use serde::Serialize;
use zip::ZipArchive;

use crate::{
    Error,
    html::{Token, attribute, decode, tokens},
    shelf::{extension, stem},
};

#[derive(Serialize)]
pub struct Book {
    pub chapters: Vec<Chapter>,
}

#[derive(Default, Serialize)]
pub struct Chapter {
    pub title: String,
    pub blocks: Vec<Block>,
}

/// A paragraph or heading.
#[derive(Serialize)]
pub struct Block {
    pub heading: bool,
    pub passages: Vec<String>,
}

/// A piece of a book before it is divided into chapters. Level 0 is ordinary text.
struct Piece {
    level: u8,
    text: String,
}

/// The title an EPUB gives itself, or else its file name.
pub fn title(path: &Path) -> String {
    static KNOWN: LazyLock<Mutex<HashMap<(PathBuf, u64), String>>> = LazyLock::new(Default::default);
    let key = (path.to_path_buf(), path.metadata().map_or(0, |m| m.len()));
    if let Some(known) = KNOWN.lock().unwrap().get(&key) {
        return known.clone();
    }
    let stated = Epub::open(path).map(|b| b.title).unwrap_or_default();
    let title = if stated.is_empty() { stem(path) } else { stated };
    KNOWN.lock().unwrap().insert(key, title.clone());
    title
}

pub fn open(path: &Path) -> Result<Book, Error> {
    let pieces = if extension(path) == "epub" {
        Epub::open(path)?.pieces()?
    } else {
        plain_text(&std::fs::read(path)?)
    };
    let chapters = chapters(pieces);
    if chapters.is_empty() {
        return Err("No text was found in this book. It may be made of pictures.".into());
    }
    Ok(Book { chapters })
}

// ---------------------------------------------------------------------- EPUB

struct Epub {
    archive: ZipArchive<File>,
    title: String,
    /// The text files, in reading order.
    files: Vec<String>,
    /// Chapter names from the contents page, for files that have no heading.
    names: HashMap<String, String>,
}

impl Epub {
    fn open(path: &Path) -> Result<Self, Error> {
        let mut archive =
            ZipArchive::new(File::open(path)?).map_err(|_| "This is not a working EPUB file.")?;
        if is_protected(&mut archive) {
            return Err("This book is copy-protected, so only the shop's own app can open it.".into());
        }
        let container = read(&mut archive, "META-INF/container.xml")?;
        let package = tokens(&container)
            .find_map(|t| match t {
                Token::Open { name: "rootfile", attributes, .. } => attribute(attributes, "full-path"),
                _ => None,
            })
            .ok_or("This EPUB file is damaged.")?;
        let source = read(&mut archive, &package)?;

        let mut book = Self { archive, title: String::new(), files: Vec::new(), names: HashMap::new() };
        let mut items = HashMap::new();
        let mut contents = None;
        let mut inside = String::new();
        for token in tokens(&source) {
            match token {
                Token::Open { name: "item", attributes, .. } => {
                    let (Some(id), Some(link)) = (attribute(attributes, "id"), attribute(attributes, "href"))
                    else {
                        continue;
                    };
                    let file = resolve(&package, &link);
                    let kind = attribute(attributes, "media-type").unwrap_or_default();
                    if kind.contains("dtbncx")
                        || attribute(attributes, "properties")
                            .is_some_and(|p| p.split(' ').any(|p| p == "nav"))
                    {
                        contents = Some(file.clone());
                    }
                    items.insert(id, file);
                }
                Token::Open { name: "itemref", attributes, .. } => {
                    let file = attribute(attributes, "idref").and_then(|id| items.get(&id));
                    if attribute(attributes, "linear").as_deref() != Some("no") {
                        book.files.extend(file.cloned());
                    }
                }
                Token::Open { name, .. } => inside = name.to_string(),
                Token::Close(_) => inside.clear(),
                Token::Text(text) if inside == "title" && book.title.is_empty() => book.title = tidy(text),
                Token::Text(_) => {}
            }
        }
        if let Some(file) = contents {
            book.files.retain(|f| *f != file); // the contents page is not worth reading aloud
            if let Ok(source) = read(&mut book.archive, &file) {
                book.names = chapter_names(&file, &source);
            }
        }
        Ok(book)
    }

    fn pieces(&mut self) -> Result<Vec<Piece>, Error> {
        let mut pieces = Vec::new();
        for file in std::mem::take(&mut self.files) {
            let Ok(source) = read(&mut self.archive, &file) else { continue };
            let found = read_page(&source);
            // A file with no heading of its own takes its name from the contents page.
            if let Some(name) = self.names.get(&file)
                && !found.is_empty()
                && found.iter().take(4).all(|p| p.level == 0)
            {
                pieces.push(Piece { level: 1, text: name.clone() });
            }
            pieces.extend(found);
        }
        Ok(pieces)
    }
}

fn read(archive: &mut ZipArchive<File>, name: &str) -> Result<String, Error> {
    let mut data = Vec::new();
    // No sensible chapter is this large, so a bigger one is a broken file.
    archive.by_name(name)?.take(50_000_000).read_to_end(&mut data)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// Some unprotected books scramble only their fonts, which does not matter here.
fn is_protected(archive: &mut ZipArchive<File>) -> bool {
    if archive.by_name("META-INF/rights.xml").is_ok() || archive.by_name("META-INF/sinf.xml").is_ok() {
        return true;
    }
    let Ok(source) = read(archive, "META-INF/encryption.xml") else { return false };
    tokens(&source).any(|t| match t {
        Token::Open { name: "CipherReference", attributes, .. } => {
            let file = attribute(attributes, "URI").unwrap_or_default();
            !matches!(extension(Path::new(&file)).as_str(), "ttf" | "otf" | "woff" | "woff2")
        }
        _ => false,
    })
}

/// Follows a link from one file inside the book to another.
fn resolve(from: &str, link: &str) -> String {
    let link = link.split('#').next().unwrap_or_default();
    let mut path: Vec<&str> = from.split('/').collect();
    path.pop();
    for part in link.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(path.pop()),
            part => path.push(part),
        }
    }
    percent_decode(&path.join("/"))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%').then(|| text.get(at + 1..at + 3)).flatten();
        match code.and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(byte) => {
                result.push(byte);
                at += 3;
            }
            None => {
                result.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&result).into_owned()
}

fn chapter_names(file: &str, source: &str) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let (mut link, mut label) = (None, String::new());
    for token in tokens(source) {
        match token {
            Token::Open { name: "a", attributes, .. } => {
                link = attribute(attributes, "href");
                label.clear();
            }
            Token::Close("a") => {
                if let Some(link) = link.take() {
                    names.entry(resolve(file, &link)).or_insert_with(|| tidy(&label));
                }
            }
            // The older style gives the label first, then the link.
            Token::Open { name: "navLabel", .. } => label.clear(),
            Token::Open { name: "content", attributes, .. } => {
                if let Some(link) = attribute(attributes, "src") {
                    names.entry(resolve(file, &link)).or_insert_with(|| tidy(&label));
                }
            }
            Token::Text(text) => label.push_str(text),
            _ => {}
        }
    }
    names.retain(|_, name| !name.is_empty());
    names
}

fn read_page(source: &str) -> Vec<Piece> {
    const BLOCKS: &str = " p div h1 h2 h3 h4 h5 h6 li blockquote section article table tr td th hr dt dd figure \
                          figcaption pre body header footer ul ol aside ";
    const HIDDEN: &str = " head script style nav svg math ";
    const NEVER_CLOSED: &str = " br hr img meta link input col wbr ";
    let has = |list: &str, name: &str| list.contains(&format!(" {name} "));

    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut level = 0;
    let mut skipping: Option<(String, u32)> = None; // the tag being skipped, and how deep
    let mut finish = |text: &mut String, level: u8| {
        let tidied = tidy(text);
        if tidied.chars().any(char::is_alphanumeric) {
            pieces.push(Piece { level, text: tidied });
        }
        text.clear();
    };
    for token in tokens(source) {
        if let Some((tag, depth)) = &mut skipping {
            match token {
                Token::Open { name, closed: false, .. } if name == tag => *depth += 1,
                Token::Close(name) if name == tag => *depth -= 1,
                _ => {}
            }
            if *depth == 0 {
                skipping = None;
            }
            continue;
        }
        match token {
            Token::Open { name, attributes, closed } => {
                let name = name.to_ascii_lowercase();
                let mark = format!(
                    " {} {} {} ",
                    attribute(attributes, "class").unwrap_or_default(),
                    attribute(attributes, "id").unwrap_or_default(),
                    attribute(attributes, "epub:type").unwrap_or_default(),
                );
                let unwanted =
                    ["pagenum", "pageno", "pagebreak", "noteref", "pg-header", "pg-footer", "pg-boilerplate"]
                        .iter()
                        .any(|w| mark.contains(w));
                if has(BLOCKS, &name) {
                    finish(&mut text, level);
                }
                if name == "br" {
                    text.push(' ');
                }
                if (has(HIDDEN, &name) || unwanted) && !closed && !has(NEVER_CLOSED, &name) {
                    skipping = Some((name, 1));
                } else if let Some(number @ b'1'..=b'6') =
                    name.strip_prefix('h').and_then(|n| n.bytes().next())
                {
                    level = number - b'0';
                }
            }
            Token::Close(name) => {
                let name = name.to_ascii_lowercase();
                if has(BLOCKS, &name) {
                    finish(&mut text, level);
                    level = 0;
                }
            }
            Token::Text(more) => text.push_str(&decode(more)),
        }
    }
    finish(&mut text, level);
    pieces
}

// ---------------------------------------------------------------------- text

fn plain_text(data: &[u8]) -> Vec<Piece> {
    let text = match std::str::from_utf8(data) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_string(),
        Err(_) => data.iter().map(|b| *b as char).collect(), // an older Western file
    };
    let mut lines: Vec<&str> = text.lines().collect();
    // Free books from Project Gutenberg are wrapped in a long licence.
    if let Some(start) = lines.iter().position(|l| l.starts_with("*** START OF")) {
        lines.drain(..=start);
    }
    if let Some(end) = lines.iter().position(|l| l.starts_with("*** END OF")) {
        lines.truncate(end);
    }
    lines
        .split(|line| line.trim().is_empty())
        .filter(|paragraph| !paragraph.is_empty())
        .map(|paragraph| {
            let text = tidy(&paragraph.join(" "));
            let first = text.to_lowercase();
            let first = first.split([' ', '.', ':']).next().unwrap_or_default();
            let heading = text.len() < 80
                && matches!(
                    first,
                    "chapter" | "part" | "book" | "prologue" | "epilogue" | "introduction" | "preface"
                )
                && !text.ends_with([',', ';', '?', '!', '"', '”'])
                && (first.len() > 7 || text.split([' ', '.', ':']).nth(1).is_some_and(is_numeral));
            Piece { level: heading as u8, text }
        })
        .filter(|piece| piece.text.chars().any(char::is_alphanumeric))
        .collect()
}

fn is_numeral(word: &str) -> bool {
    const NUMBERS: &str = " one two three four five six seven eight nine ten eleven twelve ";
    !word.is_empty()
        && (word.chars().all(|c| c.is_ascii_digit())
            || word.chars().all(|c| "IVXLC".contains(c))
            || NUMBERS.contains(&format!(" {} ", word.to_lowercase())))
}

/// Single spaces only, and no invisible hyphens.
fn tidy(text: &str) -> String {
    decode(text)
        .replace(['\u{ad}', '\u{200b}', '\u{feff}'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------- chapters and passages

/// Starts a new chapter at each main heading.
fn chapters(pieces: Vec<Piece>) -> Vec<Chapter> {
    // Most books use the top one or two heading levels. Some start lower down.
    let top = pieces.iter().map(|p| p.level).filter(|l| *l > 0).min().unwrap_or(1);
    let main = top.max(2);
    let mut chapters: Vec<Chapter> = Vec::new();
    for Piece { level, text } in pieces {
        let heading = level > 0;
        if heading && level <= main {
            // Headings in a row, like "Chapter 1" then "The Storm", belong together.
            match chapters.last_mut() {
                Some(last) if last.blocks.iter().all(|b| b.heading) && last.blocks.len() < 3 => {
                    last.title = format!("{} {text}", last.title);
                }
                _ => chapters.push(Chapter { title: text.clone(), blocks: Vec::new() }),
            }
        } else if chapters.is_empty() {
            chapters.push(Chapter { title: "Beginning".into(), blocks: Vec::new() });
        }
        let passages = passages(&text);
        chapters.last_mut().unwrap().blocks.push(Block { heading, passages });
    }
    chapters
}

/// Divides a paragraph at sentence ends. Short sentences are kept together,
/// because they sound more natural, and very long ones are cut at commas.
fn passages(text: &str) -> Vec<String> {
    const SHORT: usize = 90;
    const LONG: usize = 280;
    let mut result: Vec<String> = Vec::new();
    let mut current = String::new();
    let words: Vec<&str> = text.split(' ').collect();
    for (index, word) in words.iter().enumerate() {
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
        let size = current.chars().count();
        let next = words.get(index + 1).copied().unwrap_or_default();
        let pause = word.trim_end_matches(['"', '\'', '”', '’', ')']).ends_with([',', ';', ':', '—', '–']);
        if (size >= SHORT && ends_sentence(word, next)) || (size >= LONG && pause) || size >= LONG + 120 {
            result.push(std::mem::take(&mut current));
        }
    }
    // Do not leave a few words on their own at the end.
    match result.last_mut() {
        Some(last) if current.chars().count() < 25 && !current.is_empty() => {
            last.push(' ');
            last.push_str(&current);
        }
        _ if !current.is_empty() => result.push(current),
        _ => {}
    }
    result
}

fn ends_sentence(word: &str, next: &str) -> bool {
    const TITLES: &str = " mr mrs ms dr prof st sr jr rev hon capt col gen lt sgt vs etc no vol fig ";
    let bare = word.trim_end_matches(['"', '\'', '”', '’', ')', ']']);
    if !bare.ends_with(['.', '!', '?', '…']) {
        return false;
    }
    let starts_new = next.trim_start_matches(['"', '\'', '“', '‘', '(', '[', '—']).chars().next();
    if starts_new.is_some_and(char::is_lowercase) {
        return false; // "Stop!" he said.
    }
    let name = bare.trim_end_matches('.').trim_start_matches(['"', '\'', '“', '‘', '(', '[']);
    let initial = name.chars().count() == 1 && name != "I" && name.chars().all(char::is_uppercase);
    !(bare.ends_with('.') && (initial || TITLES.contains(&format!(" {} ", name.to_lowercase()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn epub(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("reader-{}-{name}.epub", std::process::id()));
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for (file, text) in files {
            zip.start_file(*file, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }
    const CONTAINER: (&str, &str) =
        ("META-INF/container.xml", r#"<container><rootfile full-path="OPS/book.opf"/></container>"#);
    const PACKAGE: (&str, &str) = (
        "OPS/book.opf",
        r#"<package><metadata><dc:title>Tom &amp; Vicky</dc:title><dc:creator>A. Writer</dc:creator></metadata>
        <manifest><item id="n" href="nav.xhtml" properties="nav"/><item href="text/one%20a.xhtml" id="a"/>
        <item id="b" href="text/two.xhtml"/><item id="c" href="text/note.xhtml"/></manifest>
        <spine><itemref idref="n"/><itemref idref="a"/><itemref idref="b"/><itemref idref="c" linear="no"/></spine></package>"#,
    );

    #[test]
    fn opens_an_epub_in_reading_order() {
        let path = epub(
            "good",
            &[
                CONTAINER,
                PACKAGE,
                (
                    "OPS/nav.xhtml",
                    r#"<nav><a href="text/one%20a.xhtml">One</a><a href="text/two.xhtml#x">The Lake</a></nav>"#,
                ),
                (
                    "OPS/text/one a.xhtml",
                    r#"<head><title>No</title><style>p > a {}</style></head><body><h1>Chapter 1</h1><h2>The Storm</h2>
                <p>It&#8217;s <i>late</i>,<br/>she said.<span class="pagenum">[12]</span><a epub:type="noteref">3</a></p>
                <!-- <p>hidden</p> --><p>&nbsp;</p><div><p>A caf&eacute;.</p>Loose words</div></body>"#,
                ),
                ("OPS/text/two.xhtml", "<body><p>No heading here.</p></body>"),
                ("OPS/text/note.xhtml", "<p>skipped</p>"),
            ],
        );
        let book = open(&path).unwrap();
        assert_eq!(title(&path), "Tom & Vicky");
        std::fs::remove_file(path).unwrap();
        let titles: Vec<_> = book.chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Chapter 1 The Storm", "The Lake"]);
        let text: Vec<_> = book.chapters[0].blocks.iter().map(|b| b.passages.join("|")).collect();
        assert_eq!(text, ["Chapter 1", "The Storm", "It’s late, she said.", "A café.", "Loose words"]);
    }

    #[test]
    fn explains_protected_and_broken_books() {
        let locked = r#"<encryption><CipherReference URI="OPS/text/two.xhtml"/></encryption>"#;
        let path = epub("locked", &[CONTAINER, PACKAGE, ("META-INF/encryption.xml", locked)]);
        assert!(open(&path).err().unwrap().to_string().contains("copy-protected"));
        std::fs::write(&path, "not a zip").unwrap();
        assert!(open(&path).err().unwrap().to_string().contains("not a working EPUB"));
        std::fs::remove_file(path).unwrap();
        let fonts = r#"<encryption><CipherReference URI="OPS/a.otf"/></encryption>"#;
        let path = epub(
            "fonts",
            &[
                CONTAINER,
                PACKAGE,
                ("META-INF/encryption.xml", fonts),
                ("OPS/text/two.xhtml", "<p>Hi there</p>"),
            ],
        );
        assert!(open(&path).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_plain_text() {
        let text = "Licence\n*** START OF THIS ***\n\nChapter I\n\nOne line\nand another.\n\nPart of me knew.\n\nChapter Two: Home\n\nEnd.\n*** END OF THIS ***\nmore";
        let chapters = chapters(plain_text(text.as_bytes()));
        assert_eq!(
            chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            ["Chapter I", "Chapter Two: Home"]
        );
        assert_eq!(chapters[0].blocks[1].passages, ["One line and another."]);
        assert_eq!(chapters[0].blocks.len(), 3);
    }

    #[test]
    fn divides_paragraphs_sensibly() {
        assert!(
            !ends_sentence("Mr.", "Smith")
                && !ends_sentence("J.", "Smith")
                && !ends_sentence("“Stop!”", "he")
        );
        assert!(
            ends_sentence("end.”", "“Yes") && ends_sentence("am", "") == false && ends_sentence("I.", "Then")
        );
        let long = "word word word word, ".repeat(60);
        let parts = passages(long.trim());
        assert!(parts.len() > 2 && parts.iter().all(|p| p.chars().count() <= 400));
        assert_eq!(parts.join(" "), long.trim());
        assert_eq!(passages("Yes. No. Maybe."), ["Yes. No. Maybe."]);
    }
}
