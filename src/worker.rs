//! Runs the helper programs in the worker folder. Each is private to this app.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

use crate::Error;

/// A running helper. It is stopped when this is dropped, or if the app closes.
pub struct Helper {
    pub child: Child,
    #[cfg(windows)]
    _job: win32job::Job,
}

impl Helper {
    pub fn start(root: &Path, script: &str, arguments: &[PathBuf], log: &str) -> Result<Self, Error> {
        let python = if cfg!(windows) { "engine/python/python.exe" } else { "engine/python/bin/python3" };
        let python = root.join(python);
        if !python.is_file() {
            return Err("The engine has not been downloaded yet. Choose Downloads in Settings.".into());
        }
        let mut command = Command::new(python);
        command
            .args(["-E", "-s", "-u", "-X", "utf8"])
            .arg(root.join("worker").join(script))
            .args(arguments)
            .current_dir(root)
            // Never contact the internet, and keep progress bars out of the log.
            .envs([("HF_HUB_OFFLINE", "1"), ("TRANSFORMERS_OFFLINE", "1"), ("TQDM_DISABLE", "1")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(root.join("Cache").join(log))?);
        Self::launch(command)
    }

    /// Starts any program so that it can never be left running without the app.
    pub fn launch(mut command: Command) -> Result<Self, Error> {
        command.kill_on_drop(true);
        quiet(command.as_std_mut());
        #[cfg(windows)]
        let job = {
            let mut limits = win32job::ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            win32job::Job::create_with_limit_info(&limits)?
        };
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = command.spawn()?;
        #[cfg(windows)]
        if let Some(handle) = child.raw_handle() {
            job.assign_process(handle as isize)?;
        }
        Ok(Self {
            child,
            #[cfg(windows)]
            _job: job,
        })
    }
}

/// Stops a helper from opening a black text window.
pub fn quiet(command: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000); // CREATE_NO_WINDOW
    command
}

/// Does one job with worker/sync.py, and passes on each reply as it arrives.
pub async fn run(root: &Path, job: &str, request: &Value, mut reply: impl FnMut(Value)) -> Result<(), Error> {
    let request_file = root.join(format!("Cache/{job}.json"));
    std::fs::write(&request_file, request.to_string())?;
    let mut helper = Helper::start(root, "sync.py", &[job.into(), request_file], &format!("{job}.log"))?;
    let mut lines = BufReader::new(helper.child.stdout.take().ok_or("no output")?).lines();
    while let Some(line) = lines.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        if event["event"] == "error" {
            return Err(event["message"].as_str().unwrap_or("Something went wrong.").into());
        }
        reply(event);
    }
    if !helper.child.wait().await?.success() {
        return Err(format!("The helper stopped unexpectedly. Details are in Cache/{job}.log.").into());
    }
    Ok(())
}
