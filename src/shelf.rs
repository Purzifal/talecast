//! Finds the books in the Books folder: recordings, texts, or both together.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};

use crate::{Error, books};

const SOUND: [&str; 8] = ["m4b", "m4a", "mp3", "mp4", "flac", "ogg", "opus", "wav"];

/// A book: either a folder, or a single file. It has a recording, a text, or both.
#[derive(Clone)]
pub struct Found {
    pub name: String,
    pub sound: Vec<PathBuf>,
    pub text: Option<PathBuf>,
    /// A picture in the same folder, to use as the cover.
    pub picture: Option<PathBuf>,
    pub added: u64,
}

/// What the recording and its text say about themselves.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Details {
    pub title: String,
    pub subtitle: String,
    pub author: String,
    pub narrator: String,
    pub series: String,
    pub number: String,
    pub year: String,
    pub genre: String,
    pub publisher: String,
    pub description: String,
    /// The number Audible gives a recording, if it has one.
    pub asin: String,
    /// The name of the picture in Cache/covers.
    pub cover: String,
    /// The length of each file, in seconds.
    pub files: Vec<f64>,
    pub chapters: Vec<Chapter>,
    /// How long the text is, if there is no recording. It is 0 until that is known.
    pub letters: usize,
    pub problem: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub start: f64,
}

impl Details {
    /// Whether something worth looking up is missing. Many books are not in a series.
    pub fn is_incomplete(&self) -> bool {
        let wanted = [&self.title, &self.author, &self.year, &self.description, &self.cover];
        let spoken = [&self.narrator, &self.genre, &self.publisher];
        wanted.iter().any(|w| w.is_empty())
            || !self.files.is_empty() && (spoken.iter().any(|w| w.is_empty()) || self.lacks_chapters())
    }

    /// A single file that does not say where its chapters are is given one chapter.
    pub fn lacks_chapters(&self) -> bool {
        self.files.len() == 1 && self.chapters.len() < 2
    }
}

impl Found {
    /// What to call a book that does not state its title.
    pub fn plain_name(&self) -> String {
        let file = Path::new(self.name.rsplit('/').next().unwrap_or(&self.name));
        let known = SOUND.contains(&extension(file).as_str()) || is_text(file);
        if known { stem(file) } else { name(file) }
    }

    /// Changes whenever the files do, so that old results are not used.
    pub fn mark(&self) -> String {
        format!("{}:{}", self.name, sizes(&self.sound))
    }

    /// Also changes with the text and picture, which add to the details.
    pub fn details_mark(&self) -> String {
        format!("{}:{}:{}", self.mark(), sizes(&self.text), sizes(&self.picture))
    }
}

fn sizes<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> String {
    let sizes = files.into_iter().map(|p| p.metadata().map_or(0, |m| m.len()).to_string());
    sizes.collect::<Vec<_>>().join(",")
}

/// Every book in the folder, and in the folders inside it.
pub fn find(root: &Path, known: &HashMap<String, Details>) -> Result<Vec<Found>, Error> {
    let (mut found, mut loose, mut texts) = (Vec::new(), Vec::new(), Vec::new());
    let mut titles = HashMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let mut inside = contents(&folder)?;
        folders.append(&mut inside.folders);
        if folder != root && inside.is_one_book() {
            inside.text.sort_by_key(|p| extension(p) != "epub"); // an EPUB is better than plain text
            let mut one = book(root, &folder, inside.sound, inside.text.into_iter().next())?;
            one.picture = inside.pictures.into_iter().next();
            found.push(one);
            continue;
        }
        if !inside.sound.is_empty() {
            titles.extend(inside.text.iter().map(|t| (t.clone(), books::title(t))));
        }
        loose.append(&mut inside.sound);
        texts.append(&mut inside.text);
    }
    // Separate files go together when their names or their titles are the same.
    for path in loose {
        let mut one = book(root, &path, vec![path.clone()], None)?;
        let title = known.get(&one.details_mark()).map(|d| d.title.clone()).unwrap_or_default();
        let beside: Vec<_> = texts.iter().filter(|t| t.parent() == path.parent()).collect();
        let same_name = beside.iter().find(|t| t.file_stem() == path.file_stem());
        let same_title =
            || beside.iter().find(|t| titles.get(**t).is_some_and(|other| same_title(&title, other)));
        one.text = same_name.or_else(same_title).map(|t| t.to_path_buf());
        texts.retain(|t| Some(t) != one.text.as_ref());
        found.push(one);
    }
    for path in texts {
        found.push(book(root, &path, Vec::new(), Some(path.clone()))?);
    }
    Ok(found)
}

fn book(root: &Path, path: &Path, sound: Vec<PathBuf>, text: Option<PathBuf>) -> Result<Found, Error> {
    let details = path.metadata()?;
    let added = details.created().or_else(|_| details.modified())?;
    let added = added.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let name = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
    Ok(Found { name, sound, text, picture: None, added })
}

/// What is in one folder.
#[derive(Default)]
struct Contents {
    sound: Vec<PathBuf>,
    text: Vec<PathBuf>,
    pictures: Vec<PathBuf>,
    folders: Vec<PathBuf>,
}

impl Contents {
    /// Whether everything here belongs to a single book, rather than being a series.
    fn is_one_book(&self) -> bool {
        // Parts of one book usually have the same name apart from the number.
        let letters = |p: &PathBuf| name(p).chars().filter(|c| c.is_alphabetic()).collect::<String>();
        let names: HashSet<_> = self.sound.iter().map(letters).collect();
        let whole_books = names.len() > 1 && self.sound.iter().all(|p| extension(p) == "m4b");
        let epubs = self.text.iter().filter(|p| extension(p) == "epub").count();
        let some = !self.sound.is_empty() || !self.text.is_empty();
        some && !whole_books && epubs < 2 && (!self.sound.is_empty() || self.text.len() == 1)
    }
}

fn contents(folder: &Path) -> Result<Contents, Error> {
    let mut found = Contents::default();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let kind = extension(&path);
        if entry.file_type()?.is_dir() {
            found.folders.push(path);
        } else if SOUND.contains(&kind.as_str()) {
            found.sound.push(path);
        } else if is_text(&path) {
            found.text.push(path);
        } else if ["jpg", "jpeg", "png", "webp"].contains(&kind.as_str()) {
            found.pictures.push(path);
        }
    }
    found.pictures.sort_by_key(|p| !name(p).to_lowercase().starts_with("cover"));
    found.sound.sort_by_key(|p| in_order(&name(p)));
    found.text.sort();
    Ok(found)
}

/// Whether this is a recording or a text.
pub fn is_book(path: &Path) -> bool {
    is_text(path) || SOUND.contains(&extension(path).as_str())
}

fn is_text(path: &Path) -> bool {
    ["epub", "txt"].contains(&extension(path).as_str())
}

pub fn extension(path: &Path) -> String {
    path.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// The name of a file without its ending.
pub fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Puts "Part 2" before "Part 10".
pub fn in_order(name: &str) -> String {
    let mut result = String::new();
    let mut digits = String::new();
    for c in name.to_lowercase().chars().chain(['\0']) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if !digits.is_empty() {
            result += &format!("{digits:0>12}");
            digits.clear();
        }
        result.push(c);
    }
    result
}

/// The title without its subtitle or notes, in plain letters.
pub fn main_title(title: &str) -> String {
    let end = title.find([':', '(', '[']).filter(|&i| i > 0).unwrap_or(title.len());
    plain(&title[..end])
}

/// Only the letters and numbers, in lower case. "&" is the same as "and".
pub fn plain(text: &str) -> String {
    text.replace('&', "and").chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether two titles go together. "Saga: Book 1" and "Saga: Book 2" do not.
fn same_title(a: &str, b: &str) -> bool {
    let digits = |t: &str| t.chars().filter(char::is_ascii_digit).collect::<String>();
    let (x, y) = (digits(a), digits(b));
    let main = main_title(a);
    !main.is_empty() && main == main_title(b) && (x.is_empty() || y.is_empty() || x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_numbered_files_in_order() {
        let mut names = ["Part 10.mp3", "part 2.mp3", "Part 1.mp3"];
        names.sort_by_key(|n| in_order(n));
        assert_eq!(names, ["Part 1.mp3", "part 2.mp3", "Part 10.mp3"]);
    }

    #[test]
    fn ignores_subtitles() {
        assert_eq!(main_title("Carl’s Story: Book 2 (Unabridged)"), main_title("Carl's Story"));
        assert_ne!(main_title("Carl's Story: Series"), main_title("Series"));
        assert!(same_title("Saga: Book 1", "Saga") && !same_title("Saga: Book 1", "Saga: Book 2"));
        assert!(!same_title("", ""));
    }

    #[test]
    fn finds_folders_and_loose_files() {
        let root = std::env::temp_dir().join(format!("shelf-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("One")).unwrap();
        for file in ["One/2.mp3", "One/10.mp3", "One/b.txt", "Two.m4b", "Two.txt", "Three.mp3", "Other.txt"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let mut found = find(&root, &HashMap::new()).unwrap();
        found.sort_by_key(|f| f.name.clone());
        let summary: Vec<_> = found
            .iter()
            .map(|f| (f.name.as_str(), f.sound.len(), f.text.as_ref().map(|t| name(t))))
            .collect();
        assert_eq!(
            summary,
            [
                ("One", 2, Some("b.txt".into())),
                ("Other.txt", 0, Some("Other.txt".into())),
                ("Three.mp3", 1, None),
                ("Two.m4b", 1, Some("Two.txt".into())),
            ]
        );
        assert!(found[0].sound[0].ends_with("2.mp3"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn separates_a_series_in_one_folder() {
        let root = std::env::temp_dir().join(format!("shelf-series-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Series")).unwrap();
        std::fs::create_dir_all(root.join("Parts")).unwrap();
        for file in ["Alpha.m4b", "Beta.m4b", "Alpha.epub", "Beta.epub", "Gamma.epub"] {
            std::fs::write(root.join("Series").join(file), "x").unwrap();
        }
        for file in ["Whole 1.m4b", "Whole 2.m4b", "Whole.epub"] {
            std::fs::write(root.join("Parts").join(file), "x").unwrap();
        }
        let mut found = find(&root, &HashMap::new()).unwrap();
        found.sort_by_key(|f| f.name.clone());
        let summary: Vec<_> =
            found.iter().map(|f| (f.name.as_str(), f.sound.len(), f.text.is_some())).collect();
        assert_eq!(
            summary,
            [
                ("Parts", 2, true),
                ("Series/Alpha.m4b", 1, true),
                ("Series/Beta.m4b", 1, true),
                ("Series/Gamma.epub", 0, true),
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
