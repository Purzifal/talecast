//! Downloads the engine and models. Besides lookup.rs and updates.rs, this is the only part of Talecast
//! that goes online, and only after the user has seen the list and chosen Download. Everything it can fetch is in
//! downloads.json, and everything it does fetch is written to downloads.log.

use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{process::Command, task::AbortHandle};

use crate::{App, Error, worker::{Helper, quiet}};

/// One file on the list.
#[derive(Clone, Serialize, Deserialize)]
struct Download {
    /// "audiobooks" or "voices"
    part: String,
    name: String,
    what: String,
    url: String,
    size: u64,
    sha256: String,
    licence: String,
    to: String,
    /// "python", "package" or "file"
    kind: String,
}

static LIST: LazyLock<Vec<Download>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../downloads.json")).expect("downloads.json has a mistake"));

#[derive(Default)]
pub struct Setup {
    progress: Mutex<Progress>,
    task: Mutex<Option<AbortHandle>>,
}

#[derive(Clone, Default, Serialize)]
struct Progress {
    running: bool,
    /// Whether it can be stopped at this moment.
    stoppable: bool,
    step: String,
    done: u64,
    total: u64,
    problem: String,
}

#[derive(Deserialize)]
pub struct Choice {
    voices: bool,
}

impl App {
    /// Whether everything a part needs is here.
    pub fn is_ready(&self, part: &str) -> bool {
        self.has_engine() && LIST.iter().all(|d| d.part != part || d.kind != "file" || self.root.join(&d.to).is_file())
    }

    fn has_engine(&self) -> bool {
        self.root.join("engine/python/python.exe").is_file() || self.root.join("engine/python/bin/python3").is_file()
    }

    pub fn setup_state(&self) -> Value {
        json!({
            "audiobooks": self.is_ready("audiobooks"),
            "voices": self.is_ready("voices"),
            "progress": *self.setup.progress.lock().unwrap(),
        })
    }

    /// The whole list, for the user to look through.
    pub fn setup_list(&self) -> Value {
        json!({
            "files": *LIST,
            "nvidia": !cfg!(windows) || Path::new("C:/Windows/System32/nvcuda.dll").is_file(),
            "folder": self.root,
        })
    }

    pub fn begin_setup(self: &Arc<Self>, choice: Choice) -> Result<(), Error> {
        if !cfg!(windows) {
            return Err("Downloading only works on Windows so far.".into());
        }
        let mut progress = self.setup.progress.lock().unwrap();
        if progress.running {
            return Ok(());
        }
        *progress = Progress { running: true, step: "Starting".into(), ..Default::default() };
        let app = self.clone();
        let task = tokio::spawn(async move {
            let problem = app.set_up(choice).await.err().map(|e| e.to_string()).unwrap_or_default();
            // Books that could not be read before now can be.
            app.details.lock().unwrap().retain(|_, d| d.problem.is_empty());
            *app.setup.progress.lock().unwrap() = Progress { problem, ..Default::default() };
        });
        *self.setup.task.lock().unwrap() = Some(task.abort_handle());
        Ok(())
    }

    /// Stops downloading. What has arrived is kept, so that it can carry on later.
    pub fn stop_setup(&self) {
        let mut progress = self.setup.progress.lock().unwrap();
        if progress.stoppable {
            if let Some(task) = self.setup.task.lock().unwrap().take() {
                task.abort();
            }
            *progress = Progress::default();
        }
    }

    async fn set_up(&self, choice: Choice) -> Result<(), Error> {
        let engine = self.has_engine();
        let wanted: Vec<_> = LIST
            .iter()
            .filter(|d| d.part != "voices" || choice.voices)
            .filter(|d| if d.kind == "file" { !self.root.join(&d.to).is_file() } else { !engine })
            .collect();
        let total = wanted.iter().map(|d| d.size).sum();
        self.setup.progress.lock().unwrap().total = total;
        let folder = self.root.join("Downloads");
        std::fs::create_dir_all(&folder)?;

        let (mut done, mut parts) = (0, Vec::new());
        for item in wanted {
            let file = folder.join(format!("{}-{}", &item.sha256[..8], item.name.replace(['/', ' '], "-")));
            self.fetch(item, &file, done).await?;
            done += item.size;
            if item.kind == "file" {
                let to = self.root.join(&item.to);
                std::fs::create_dir_all(to.parent().unwrap_or(&self.root))?;
                std::fs::rename(&file, &to)?;
            } else {
                parts.push((item.clone(), file));
            }
        }
        if !parts.is_empty() {
            self.show("Unpacking", done, false);
            let engine = self.root.join("engine");
            tokio::task::spawn_blocking(move || unpack(&engine, &parts)).await??;
        }
        std::fs::remove_dir_all(folder)?;
        self.note("Finished.")
    }

    fn show(&self, step: &str, done: u64, stoppable: bool) {
        let mut progress = self.setup.progress.lock().unwrap();
        (progress.step, progress.done, progress.stoppable) = (step.into(), done, stoppable);
    }

    pub fn note(&self, text: &str) -> Result<(), Error> {
        let log = self.root.join("downloads.log");
        let mut log = File::options().create(true).append(true).open(log)?;
        Ok(writeln!(log, "{text}")?)
    }

    /// Downloads one file, carrying on from any part already here, and checks it.
    async fn fetch(&self, item: &Download, file: &Path, before: u64) -> Result<(), Error> {
        let size = || file.metadata().map_or(0, |m| m.len());
        if size() > item.size {
            std::fs::remove_file(file)?;
        }
        let step = format!("Downloading {}", item.name);
        self.show(&step, before + size(), true);
        if size() < item.size {
            self.note(&format!("Downloading {}\n  from {}", item.name, item.url))?;
            let log = self.root.join("Cache/download.log");
            // curl is part of Windows. It is told to use secure connections only.
            let mut command = Command::new("curl");
            command
                .args(["--fail", "--location", "--silent", "--show-error", "--retry", "5", "--retry-connrefused"])
                .args(["--proto", "=https", "--proto-redir", "=https", "--continue-at", "-", "--output"])
                .arg(file)
                .arg(&item.url)
                .stderr(File::create(&log)?);
            let mut helper = Helper::launch(command)?;
            let result = loop {
                if let Some(result) = helper.child.try_wait()? {
                    break result;
                }
                self.show(&step, before + size(), true);
                tokio::time::sleep(Duration::from_millis(300)).await;
            };
            if !result.success() {
                let reason = std::fs::read_to_string(log).unwrap_or_default();
                let reason = reason.lines().last().unwrap_or("The connection was lost.").to_string();
                self.note(&format!("  failed: {reason}"))?;
                return Err(format!("{} could not be downloaded. {reason} Choose Download to carry on.", item.name).into());
            }
        }
        self.show(&format!("Checking {}", item.name), before + item.size, false);
        let path = file.to_path_buf();
        if tokio::task::spawn_blocking(move || checksum(&path)).await?? != item.sha256 {
            std::fs::remove_file(file)?;
            self.note("  the checksum was wrong, so it was deleted")?;
            return Err(format!("{} did not arrive intact, so it was deleted. Choose Download to try again.", item.name).into());
        }
        self.note(&format!("  {} bytes, checksum correct, for {}", item.size, item.to))
    }
}

fn checksum(file: &Path) -> Result<String, Error> {
    let (mut file, mut hash, mut data) = (File::open(file)?, Sha256::new(), vec![0; 1 << 20]);
    loop {
        match file.read(&mut data)? {
            0 => return Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect()),
            count => hash.update(&data[..count]),
        }
    }
}

/// Puts Python and its packages together, and only then moves them into place.
fn unpack(engine: &Path, parts: &[(Download, PathBuf)]) -> Result<(), Error> {
    let work = engine.join("unfinished");
    if work.exists() {
        std::fs::remove_dir_all(&work)?;
    }
    std::fs::create_dir_all(&work)?;
    let python = work.join("python");
    for (item, file) in parts {
        if item.kind == "python" {
            // tar is part of Windows too.
            let result = quiet(&mut std::process::Command::new("tar")).arg("-xzf").arg(file).arg("-C").arg(&work).status()?;
            if !result.success() {
                return Err("Python could not be unpacked. Is the drive full?".into());
            }
            for name in ["Scripts", "include", "libs", "share", "tcl", "Lib/ensurepip", "Lib/idlelib", "Lib/lib2to3"]
                .into_iter()
                .chain(["Lib/pydoc_data", "Lib/site-packages", "Lib/test", "Lib/tkinter", "Lib/turtledemo"])
            {
                let _ = std::fs::remove_dir_all(python.join(name));
            }
        }
    }
    for (item, file) in parts.iter().filter(|(item, _)| item.kind == "package") {
        unpack_package(&python, file).map_err(|e| format!("{} could not be unpacked. {e}", item.name))?;
    }
    // Make sure that it all works before calling it finished.
    let check = "import av, numpy, soundfile, torch, transformers.models.wav2vec2.modeling_wav2vec2";
    let result = quiet(&mut std::process::Command::new(python.join("python.exe"))).args(["-E", "-s", "-c", check]).output()?;
    if !result.status.success() {
        let reason = String::from_utf8_lossy(&result.stderr).lines().last().unwrap_or_default().to_string();
        return Err(format!("The engine was downloaded, but does not work on this computer. {reason}").into());
    }
    // A virus scanner may still be looking at the new files.
    let to = engine.join("python");
    for _ in 0..60 {
        if std::fs::rename(&python, &to).is_ok() {
            let _ = std::fs::remove_dir_all(work);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("The engine could not be moved into place, because another program is using it. Please try again.".into())
}

fn unpack_package(python: &Path, file: &Path) -> Result<(), Error> {
    let mut archive = zip::ZipArchive::new(File::open(file)?)?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(path) = entry.enclosed_name() else { continue };
        let name = path.to_string_lossy().replace('\\', "/");
        if entry.is_dir() || is_unused(&name) {
            continue;
        }
        // Some packages say where their files belong.
        let packages = python.join("Lib/site-packages");
        let to = match name.split_once(".data/").and_then(|(_, rest)| rest.split_once('/')) {
            Some(("purelib" | "platlib", rest)) => packages.join(rest),
            Some(("data", rest)) => python.join(rest),
            Some(_) => continue,
            None => packages.join(&name),
        };
        std::fs::create_dir_all(to.parent().unwrap_or(python))?;
        std::io::copy(&mut entry, &mut File::create(to)?)?;
    }
    Ok(())
}

/// Large parts of the packages that are for other models, or for building software.
fn is_unused(name: &str) -> bool {
    const FOLDERS: [&str; 9] = [
        "torch/include/",
        "torch/bin/",
        "torch/share/",
        "torch/csrc/",
        "torch/contrib/",
        "nvidia/cudnn/include/",
        "nvidia/cudnn/lib/",
        "nvidia/cu13/include/",
        "nvidia/cu13/lib/",
    ];
    const FILES: [&str; 8] = [
        "cusolverMg64_12.dll",
        "cufftw64_12.dll",
        "nvblas64_13.dll",
        "nvperf_host.dll",
        "nvperf_target.dll",
        "checkpoint.dll",
        "pcsamplingutil.dll",
        "cudnn_adv64_9.dll",
    ];
    const MODELS: [&str; 5] = ["__init__.py", "auto", "encoder_decoder", "llama", "wav2vec2"];
    let other_model = |rest: &str| !MODELS.contains(&rest.split('/').next().unwrap_or_default());
    FOLDERS.iter().any(|f| name.starts_with(f))
        || FILES.iter().any(|f| name.ends_with(f))
        || name.contains(".data/data/Scripts/")
        || name.ends_with(".lib")
        || name.ends_with(".pyi")
        || name.strip_prefix("transformers/models/").is_some_and(other_model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_complete_and_safe() {
        for item in LIST.iter() {
            assert!(item.url.starts_with("https://") && item.sha256.len() == 64 && item.size > 0, "{}", item.name);
            assert!(!item.what.is_empty() && !item.licence.is_empty(), "{}", item.name);
            assert!(item.to.starts_with("engine/python") || item.to.starts_with("models/"), "{}", item.name);
            assert!(["audiobooks", "voices"].contains(&item.part.as_str()));
        }
        let mut names: Vec<_> = LIST.iter().filter(|d| d.kind != "file").map(|d| d.url.rsplit('/').next()).collect();
        names.sort();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    #[test]
    fn leaves_out_only_what_is_unused() {
        assert!(is_unused("transformers/models/bert/modeling_bert.py") && is_unused("torch/lib/fbgemm.lib"));
        assert!(!is_unused("transformers/models/wav2vec2/x.py") && !is_unused("torch/lib/torch_cuda.dll"));
    }
}
