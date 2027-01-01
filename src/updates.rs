//! Tells the user when there is a new version of Talecast, and installs it if they choose to.
//! It asks GitHub only if the user turned that on or pressed the button, and at most once a day by itself.
//! Nothing is downloaded until they press Update, and nothing is installed unless the developer signed it.

use std::{
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{Json, extract::State};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::{App, Call, Error, Reply, load, save, worker::Helper};

const API: &str = "https://api.github.com/repos/Purzifal/talecast/releases/latest";
const SITE: &str = "https://github.com/Purzifal/talecast/releases";
/// The public half of the release key. It can check signatures, but not make them.
const KEY: &str = include_str!("update-key.txt");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const SUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";
const DAY: u64 = 24 * 60 * 60;
/// A release is about 2 MB.
const LARGEST: u64 = 100_000_000;

#[derive(Default)]
pub struct Updates {
    state: Mutex<Now>,
    busy: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Now {
    newer: Option<Release>,
    /// The user chose Not now, which lasts until the next check.
    later: bool,
    /// It has been downloaded, and is installed when Talecast closes.
    ready: bool,
    reopen: bool,
    /// Why the last automatic check failed.
    failed: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Release {
    version: String,
    /// What the release is called on GitHub: the version, with or without a "v" before it.
    tag: String,
    notes: String,
    page: String,
}

/// Remembered in Cache/updates.json.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    skipped: String,
    /// When GitHub last answered an automatic check, in seconds.
    asked: u64,
    /// The new version that was found, so that the user is still told if they close Talecast first.
    newer: Option<Release>,
    later: bool,
    /// Why the last update could not be installed.
    problem: String,
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Wish {
    Automatic { on: bool },
    Check,
    Later,
    Skip,
    Download,
    Restart,
}

pub async fn state(State(app): State<Arc<App>>) -> Json<Value> {
    Json(app.update_state())
}

pub async fn change(State(app): State<Arc<App>>, Json(wish): Json<Wish>) -> Reply {
    match wish {
        Wish::Automatic { on } => app.change_setting("check_for_updates", on)?,
        Wish::Check => app.look_for_update().await?,
        Wish::Later => {
            app.updates.state.lock().unwrap().later = true;
            app.keep_about_updates(|kept| kept.later = true)?;
        }
        Wish::Skip => {
            let newer = app.updates.state.lock().unwrap().newer.clone();
            app.keep_about_updates(|kept| kept.skipped = newer.map(|n| n.version).unwrap_or_default())?;
        }
        Wish::Download => app.download_update().await?,
        Wish::Restart => {
            let tell = app.window.get().ok_or("Close Talecast and open it again to finish.")?;
            let mut state = app.updates.state.lock().unwrap();
            if !state.ready {
                return Err(Error::from("The update has not been downloaded yet.").into());
            }
            state.reopen = true;
            tell(Call::Quit);
        }
    }
    Ok(Json(app.update_state()))
}

/// Looks once a day, for as long as Talecast is open and the user wants it.
pub async fn watch(app: Arc<App>) {
    app.clear_old_update();
    app.recall_update();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        // A clock that was set back does not stop it for ever.
        if app.checks_for_updates() && now.abs_diff(app.kept_about_updates().asked) >= DAY {
            // Only an answer counts. After a failure it tries again in ten minutes, or when Talecast is next opened.
            match app.look_for_update().await {
                Ok(()) => drop(app.keep_about_updates(|kept| kept.asked = now)),
                Err(error) => {
                    let _ = app.note(&format!("  the check failed: {error}"));
                    app.updates.state.lock().unwrap().failed = format!("The last automatic check failed, and is tried again soon. {error}");
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    }
}

impl App {
    fn checks_for_updates(&self) -> bool {
        load::<Value>(&self.root.join("settings.json"))["check_for_updates"] == true
    }

    fn kept_about_updates(&self) -> Kept {
        load(&self.root.join("Cache/updates.json"))
    }

    fn keep_about_updates(&self, change: impl FnOnce(&mut Kept)) -> Result<(), Error> {
        let mut kept = self.kept_about_updates();
        change(&mut kept);
        save(&self.root.join("Cache/updates.json"), &kept)
    }

    /// Brings back what the last check found, unless it has been installed since.
    fn recall_update(&self) {
        let kept = self.kept_about_updates();
        let newer = kept.newer.filter(|n| numbers(&n.version) > numbers(VERSION));
        let mut state = self.updates.state.lock().unwrap();
        (state.newer, state.later) = (newer, kept.later);
    }

    fn update_folder(&self) -> PathBuf {
        self.root.join("Cache/update")
    }

    pub fn update_state(&self) -> Value {
        let state = self.updates.state.lock().unwrap();
        let kept = self.kept_about_updates();
        json!({
            "version": VERSION,
            "automatic": self.checks_for_updates(),
            "newer": state.newer,
            "skipped": state.newer.as_ref().is_some_and(|n| n.version == kept.skipped),
            "ready": state.ready,
            "folder": self.root,
            "blocked": self.cannot_update(),
            "problem": if kept.problem.is_empty() { &state.failed } else { &kept.problem },
        })
    }

    /// The new version to mention in the library, if there is one.
    pub fn update_to_show(&self) -> Option<String> {
        let state = self.updates.state.lock().unwrap();
        let newer = state.newer.as_ref().filter(|_| !state.later)?;
        (newer.version != self.kept_about_updates().skipped).then(|| newer.version.clone())
    }

    /// Why this copy cannot replace itself, or nothing if it can.
    fn cannot_update(&self) -> Option<&'static str> {
        let beside = std::env::current_exe().is_ok_and(|exe| exe == self.root.join("Talecast.exe"));
        if !cfg!(windows) {
            Some("Updating only works on Windows so far.")
        } else if self.root.join(".git").exists() || !beside {
            Some("This is a copy that holds the source code, so it is updated with Git.")
        } else {
            None
        }
    }

    async fn look_for_update(&self) -> Result<(), Error> {
        let _busy = self.updates.busy.lock().await;
        self.note(&format!("Asked for the latest version of Talecast\n  from {API}"))?;
        let newer = match fetch(API, 25, 1_000_000).await? {
            (200, answer) => newer_release(&serde_json::from_slice(&answer)?, VERSION),
            (code, _) => return Err(format!("GitHub could not answer ({code}). Try again later.").into()),
        };
        self.keep_about_updates(|kept| (kept.newer, kept.later) = (newer.clone(), false))?;
        let mut state = self.updates.state.lock().unwrap();
        if state.newer != newer {
            state.ready = false;
        }
        (state.newer, state.later) = (newer, false);
        state.failed.clear();
        Ok(())
    }

    async fn download_update(&self) -> Result<(), Error> {
        let _busy = self.updates.busy.lock().await;
        if let Some(why) = self.cannot_update() {
            return Err(why.into());
        }
        let newer = self.updates.state.lock().unwrap().newer.clone();
        let Release { version, tag, .. } = newer.ok_or("There is no new version.")?;
        let folder = self.update_folder();
        std::fs::create_dir_all(&folder)?;
        for name in [SUMS.into(), SIGNATURE.into(), zip_name(&version)] {
            let address = format!("{SITE}/download/{tag}/{name}");
            self.note(&format!("Downloading {name}\n  from {address}"))?;
            match fetch(&address, 600, LARGEST).await? {
                (200, data) => std::fs::write(folder.join(&name), data)?,
                (code, _) => return Err(format!("{name} could not be downloaded ({code}). Try again later.").into()),
            }
        }
        let checked = open_checked(&folder, &version, KEY).and_then(|zip| program_files(&zip));
        self.note(if checked.is_ok() { "  signature and checksum correct" } else { "  it was not right, so it was deleted" })?;
        if let Err(error) = checked {
            std::fs::remove_dir_all(folder)?;
            return Err(error);
        }
        self.keep_about_updates(|kept| kept.problem.clear())?;
        self.updates.state.lock().unwrap().ready = true;
        Ok(())
    }

    /// Installs what was downloaded, just before Talecast closes. If that fails, the old files are put back.
    pub fn finish_update(&self) {
        let (version, reopen) = {
            let mut state = self.updates.state.lock().unwrap();
            let Some(newer) = state.newer.clone().filter(|_| std::mem::take(&mut state.ready)) else { return };
            (newer.version, state.reopen)
        };
        // It is checked again here, and used from memory, so that nothing can change it in between.
        let result = open_checked(&self.update_folder(), &version, KEY)
            .and_then(|zip| program_files(&zip))
            .and_then(|files| replace(&self.root, &files));
        let note = match &result {
            Ok(()) => format!("Installed Talecast {version}"),
            Err(error) => format!("Talecast {version} could not be installed: {error}"),
        };
        let _ = self.note(&note);
        let _ = self.keep_about_updates(|kept| kept.problem = result.err().map(|_| note + " Nothing was changed.").unwrap_or_default());
        if reopen {
            let _ = std::process::Command::new(self.root.join("Talecast.exe")).arg("--updated").current_dir(&self.root).spawn();
        }
    }

    /// A program cannot delete itself while it is open, so the old one goes the next time.
    fn clear_old_update(&self) {
        let _ = std::fs::remove_file(self.root.join("Talecast.exe.old"));
        let _ = std::fs::remove_dir_all(self.update_folder());
    }
}

/// Gets a page, with the number that says how it went.
async fn fetch(address: &str, seconds: u32, largest: u64) -> Result<(u16, Vec<u8>), Error> {
    // curl is part of Windows. It is told to use secure connections only.
    let mut command = Command::new("curl");
    command
        .args(["--silent", "--location", "--proto", "=https", "--proto-redir", "=https", "--user-agent", "Talecast"])
        .args(["--connect-timeout", "20", "--max-time", &seconds.to_string(), "--max-filesize", &largest.to_string()])
        .args(["--write-out", "%{http_code}", address])
        .stdout(Stdio::piped());
    let result = Helper::launch(command)?.child.wait_with_output().await?;
    let mut data = result.stdout;
    if !result.status.success() || data.len() < 3 {
        return Err("GitHub could not be reached. Is this PC connected to the internet?".into());
    }
    let code = data.split_off(data.len() - 3);
    Ok((String::from_utf8(code)?.parse()?, data))
}

fn zip_name(version: &str) -> String {
    format!("Talecast-{version}.zip")
}

/// The three numbers of a version such as "0.2.0".
fn numbers(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// The release that GitHub describes, if it is newer than this one.
fn newer_release(answer: &Value, mine: &str) -> Option<Release> {
    let tag = answer["tag_name"].as_str()?;
    let version = numbers(tag.strip_prefix('v').unwrap_or(tag))?;
    let notes = answer["body"].as_str().unwrap_or_default().replace(['*', '`', '\r'], "");
    let notes: Vec<_> = notes.lines().map(|line| line.trim_start_matches('#').trim()).collect();
    let version = (version > numbers(mine)?).then(|| version.map(|n| n.to_string()).join("."))?;
    // The address is made here, so that it always leads to this project.
    Some(Release { page: format!("{SITE}/tag/{tag}"), notes: notes.join("\n").trim().into(), tag: tag.into(), version })
}

/// Reads the zip, if it is whole and the developer signed it. The signature covers the list of checksums, which
/// names the zip with its version, so an old version cannot be passed off as a new one.
fn open_checked(folder: &Path, version: &str, key: &str) -> Result<Vec<u8>, Error> {
    let sums = std::fs::read(folder.join(SUMS))?;
    let signature = BASE64_STANDARD.decode(std::fs::read_to_string(folder.join(SIGNATURE))?.trim());
    let key = BASE64_STANDARD.decode(key.trim())?;
    if !signature.is_ok_and(|signature| is_signed(&sums, &signature, &key)) {
        return Err("The download is not signed by Talecast's developer, so it was not used.".into());
    }
    let mut data = Vec::new();
    File::open(folder.join(zip_name(version)))?.take(LARGEST).read_to_end(&mut data)?;
    let sum: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    let sums = String::from_utf8(sums)?;
    let right = sums.lines().any(|line| line.split_whitespace().eq([sum.as_str(), &zip_name(version)]));
    if right { Ok(data) } else { Err("The download did not arrive intact.".into()) }
}

/// Checks an RSA signature with the part of Windows that is made for it.
#[cfg(windows)]
fn is_signed(data: &[u8], signature: &[u8], key: &[u8]) -> bool {
    use windows::Win32::Security::Cryptography::*;
    let hash = Sha256::digest(data);
    let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
    let mut handle = BCRYPT_KEY_HANDLE::default();
    unsafe {
        if BCryptImportKeyPair(BCRYPT_RSA_ALG_HANDLE, None, BCRYPT_RSAPUBLIC_BLOB, &mut handle, key, 0).is_err() {
            return false;
        }
        let padding = Some(&raw const padding as *const _);
        let result = BCryptVerifySignature(handle, padding, &hash, signature, BCRYPT_PAD_PKCS1);
        let _ = BCryptDestroyKey(handle);
        result.is_ok()
    }
}

#[cfg(not(windows))]
fn is_signed(_: &[u8], _: &[u8], _: &[u8]) -> bool {
    false
}

/// The files in a release and where they go. The user's own files are never among them.
fn program_files(zip: &[u8]) -> Result<Vec<(PathBuf, Vec<u8>)>, Error> {
    const YOURS: [&str; 10] = [
        "books", "voices", "inbox", "synced", "cache", "models", "places.json", "devices.json", "inbox.json", "pronunciations.txt",
    ];
    let wrong = "The download does not look like Talecast.";
    let mut archive = zip::ZipArchive::new(Cursor::new(zip))?;
    let mut files = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.is_dir() || entry.name().ends_with('\\') {
            continue;
        }
        let path = entry.enclosed_name().ok_or(wrong)?;
        let path = path.strip_prefix("Talecast").map_err(|_| wrong)?.to_path_buf();
        let first = path.iter().next().ok_or(wrong)?.to_string_lossy().to_lowercase();
        if YOURS.contains(&first.as_str()) || path.starts_with("engine/python") {
            return Err(wrong.into());
        }
        if first != "settings.json" {
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            files.push((path, data));
        }
    }
    let complete = files.iter().any(|(path, data)| path == Path::new("Talecast.exe") && data.starts_with(b"MZ"));
    if complete { Ok(files) } else { Err(wrong.into()) }
}

/// Puts the new files in place of the old ones, or leaves everything as it was. They are first written beside
/// the old ones, so that a full drive is noticed before anything is touched. Windows lets an open program be renamed.
fn replace(root: &Path, files: &[(PathBuf, Vec<u8>)]) -> Result<(), Error> {
    let with = |path: &Path, end: &str| PathBuf::from(format!("{}.{end}", root.join(path).display()));
    let mut moved = Vec::new();
    let mut work = || -> std::io::Result<()> {
        for (path, data) in files {
            std::fs::create_dir_all(root.join(path).parent().unwrap_or(root))?;
            std::fs::write(with(path, "new"), data)?;
        }
        for (path, _) in files {
            let _ = std::fs::remove_file(with(path, "old"));
            let had = root.join(path).exists();
            if had {
                std::fs::rename(root.join(path), with(path, "old"))?;
            }
            moved.push((path, had));
            std::fs::rename(with(path, "new"), root.join(path))?;
        }
        Ok(())
    };
    let result = work();
    if result.is_err() {
        for (path, had) in moved.iter().rev() {
            let _ = std::fs::remove_file(root.join(path));
            if *had {
                std::fs::rename(with(path, "old"), root.join(path))?;
            }
        }
    }
    for (path, _) in files {
        let _ = std::fs::remove_file(with(path, "new"));
        let _ = std::fs::remove_file(with(path, "old"));
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_a_newer_version() {
        let find = |tag: &str| newer_release(&json!({ "tag_name": tag, "body": "## New\r\n**Good** `thing`" }), "0.9.0");
        let found = find("v0.10.0").unwrap();
        assert_eq!((found.version.as_str(), found.notes.as_str()), ("0.10.0", "New\nGood thing"));
        assert!(found.page.ends_with("/talecast/releases/tag/v0.10.0"));
        let found = find("0.10.0").unwrap();
        assert_eq!((found.version.as_str(), found.tag.as_str()), ("0.10.0", "0.10.0"));
        assert!(found.page.ends_with("/talecast/releases/tag/0.10.0"));
        for tag in ["v0.9.0", "v0.8.9", "0.9.0", "vv1.0.0", "v1.0", "v1.0.0-beta", "v1.0.0/../x", ""] {
            assert!(find(tag).is_none(), "{tag}");
        }
        assert!(numbers(VERSION).is_some());
    }

    fn zip_of(names: &[&str]) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in names {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"MZ new").unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn never_touches_the_users_files() {
        let files = program_files(&zip_of(&["Talecast/Talecast.exe", "Talecast/settings.json", "Talecast/worker/a.py"])).unwrap();
        let names: Vec<_> = files.iter().map(|f| f.0.to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(names, ["Talecast.exe", "worker/a.py"]);
        for bad in ["Talecast/Books/a.txt", "Talecast/places.json", "Other/a.txt", "Talecast/../../a.txt", "Talecast/engine/python/a.py"] {
            assert!(program_files(&zip_of(&["Talecast/Talecast.exe", bad])).is_err(), "{bad}");
        }
        assert!(program_files(&zip_of(&["Talecast/README.md"])).is_err());
    }

    #[test]
    fn replaces_all_or_nothing() {
        let root = std::env::temp_dir().join(format!("talecast-update-{}", std::process::id()));
        std::fs::create_dir_all(root.join("blocked/full")).unwrap();
        std::fs::write(root.join("a"), "old").unwrap();
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
        let file = |name: &str| (PathBuf::from(name), b"new".to_vec());
        // A file cannot take the place of the folder that is kept open here.
        let open = std::fs::File::create(root.join("blocked/full/open")).unwrap();
        #[cfg(windows)]
        assert!(replace(&root, &[file("a"), file("worker/b"), file("blocked")]).is_err());
        drop(open);
        assert_eq!((read("a").as_str(), read("worker/b").as_str(), root.join("a.new").exists()), ("old", "", false));
        replace(&root, &[file("a"), file("worker/b")]).unwrap();
        assert_eq!((read("a").as_str(), read("worker/b").as_str(), root.join("a.old").exists()), ("new", "new", false));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn refuses_what_is_not_signed() {
        // Made once with a key that was then thrown away.
        const TEST: &str = include_str!("update-test.txt");
        let mut lines = TEST.lines();
        let (key, signature) = (lines.next().unwrap(), lines.next().unwrap());
        let decode = |text| BASE64_STANDARD.decode(text).unwrap();
        assert!(is_signed(b"Talecast", &decode(signature), &decode(key)));
        assert!(!is_signed(b"Talecasts", &decode(signature), &decode(key)));
        assert!(!is_signed(b"Talecast", &decode(signature), &decode(KEY.trim())));
        assert!(!is_signed(b"Talecast", b"", &decode(key)) && !is_signed(b"Talecast", &decode(signature), b"key"));
    }
}
