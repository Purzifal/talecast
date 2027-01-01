//! Runs the voice worker (worker/speak.py) as a private helper program.
//! It only runs while a voice is being used. The page says when it has finished, and the worker
//! closes a moment later. It also closes after a while by itself, in case the page has gone.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};

use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout},
    sync::{
        Mutex,
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    },
};

use crate::{Error, worker::Helper};

/// Speech as it is made, in pieces: one byte for the kind, four for the length,
/// then the data. Kind 0 is sound and kind 1 is a JSON note about word timing.
type Piece = Result<Vec<u8>, Error>;

/// How long to wait after the page has finished, in case it carries straight on.
const MOMENT: Duration = Duration::from_secs(3);

pub struct Speaker {
    root: PathBuf,
    speaker: Mutex<Option<Process>>,
    last_used: SyncMutex<Instant>,
    /// When the page said it had finished, if it has not asked for more since.
    finished: SyncMutex<Option<Instant>>,
}

impl Speaker {
    pub fn new(root: PathBuf, idle_limit: Duration) -> Arc<Self> {
        let worker = Arc::new(Self {
            root,
            speaker: Mutex::new(None),
            last_used: SyncMutex::new(Instant::now()),
            finished: SyncMutex::new(None),
        });
        tokio::spawn(worker.clone().close_when_idle(idle_limit));
        worker
    }

    /// Closes the worker in a moment, which gives back all its memory, unless it is needed again.
    pub fn rest(&self) {
        *self.finished.lock().unwrap() = Some(Instant::now());
    }

    /// Speaks one passage. If the listener goes away, it stops.
    pub fn speak(self: &Arc<Self>, voice: PathBuf, text: String) -> UnboundedReceiver<Piece> {
        *self.finished.lock().unwrap() = None;
        let (sender, pieces) = unbounded_channel();
        let worker = self.clone();
        tokio::spawn(async move {
            let mut speaker = worker.speaker.lock().await;
            if sender.is_closed() {
                return; // no longer wanted, such as after changing the voice
            }
            let request = json!({ "voice": voice, "text": text });
            if let Err(error) = worker.ask(&mut speaker, request, &sender).await {
                let _ = sender.send(Err(error));
            }
        });
        pieces
    }

    /// Sends one request to the worker, starting it if needed, and passes on the sound.
    async fn ask(
        &self,
        speaker: &mut Option<Process>,
        request: Value,
        listener: &UnboundedSender<Piece>,
    ) -> Result<(), Error> {
        let mut process = match speaker.take() {
            Some(process) => process,
            None => Process::start(&self.root)?,
        };
        let result = self.follow(&mut process, request, listener).await;
        if matches!(process.helper.child.try_wait(), Ok(None)) {
            *speaker = Some(process);
        }
        *self.last_used.lock().unwrap() = Instant::now();
        result
    }

    async fn follow(
        &self,
        process: &mut Process,
        request: Value,
        listener: &UnboundedSender<Piece>,
    ) -> Result<(), Error> {
        // The worker stops speaking when it sees this file.
        let stop_file = self.root.join("Cache/stop");
        let _ = std::fs::remove_file(&stop_file);
        process.input.write_all(format!("{request}\n").as_bytes()).await?;
        process.input.flush().await?;
        let mut stopping = false;
        loop {
            let line = tokio::select! {
                line = process.output.next_line() => line?,
                _ = listener.closed(), if !stopping => {
                    stopping = true;
                    std::fs::write(&stop_file, "")?;
                    continue;
                }
            };
            let line =
                line.ok_or("The voice engine stopped unexpectedly. Details are in Cache/voice.log.")?;
            let event: Value = serde_json::from_str(&line)?;
            let piece = match event["event"].as_str() {
                Some("done") => return Ok(()),
                Some("error") => {
                    return Err(event["message"].as_str().unwrap_or("Something went wrong.").into());
                }
                Some("sound") => pack(0, &BASE64.decode(event["data"].as_str().unwrap_or_default())?),
                _ => pack(1, line.as_bytes()),
            };
            let _ = listener.send(Ok(piece));
        }
    }

    async fn close_when_idle(self: Arc<Self>, limit: Duration) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Ok(mut speaker) = self.speaker.try_lock() {
                let finished = self.finished.lock().unwrap().is_some_and(|when| when.elapsed() >= MOMENT);
                if speaker.is_some() && (finished || self.last_used.lock().unwrap().elapsed() >= limit) {
                    *speaker = None;
                }
            }
        }
    }
}

fn pack(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut piece = vec![kind];
    piece.extend((data.len() as u32).to_le_bytes());
    piece.extend(data);
    piece
}

/// The voice worker, and the two ways of talking to it.
struct Process {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    helper: Helper,
}

impl Process {
    fn start(root: &Path) -> Result<Self, Error> {
        if !root.join("models/VoxCPM2/model.safetensors").is_file() {
            return Err("The voice model has not been downloaded yet. Choose Downloads in Settings.".into());
        }
        let mut helper = Helper::start(root, "speak.py", &[], "voice.log")?;
        Ok(Self {
            input: helper.child.stdin.take().ok_or("no input")?,
            output: BufReader::new(helper.child.stdout.take().ok_or("no output")?).lines(),
            helper,
        })
    }
}
