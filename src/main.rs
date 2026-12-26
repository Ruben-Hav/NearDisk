//! The background app: mounts the drive and keeps it up to date.
//!
//! `neardisk` runs it, `neardisk stop` stops a running copy.
#![windows_subsystem = "windows"]

use anyhow::Result;
use neardisk::{
    config::{self, Config},
    drive::Mount,
    engine::{Engine, join},
    index::Index,
    nas::Nas,
    status::{State, Status},
    win,
};
use std::{
    fs,
    io::Write,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const INSTANCE: &str = r"Local\NearDisk";
const STOP: &str = r"Local\NearDisk-Stop";

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("stop") => stop(),
        _ => {
            if let Err(error) = run() {
                log(&format!("stopped: {error:#}"));
                std::process::exit(1);
            }
        }
    }
}

/// Asks a running copy to stop and waits until it has, for updates and uninstalling.
fn stop() {
    if win::signal_event(STOP).is_err() {
        return;
    }
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end && matches!(win::single_instance(INSTANCE), Ok(None)) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Appends to a small log file, starting over at 1 MB.
fn log(text: &str) {
    let path = config::data_dir().join("neardisk.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = fs::rename(&path, path.with_extension("old.log"));
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} {text}", seconds());
    }
}

struct Running {
    config: Config,
    mount: Option<Mount>,
    engine: Arc<Engine>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    fn start(config: Config) -> Result<Self> {
        let index = Index::open(&config::data_dir().join("index.db"), &config.share)?;
        let engine = Engine::new(index, Nas::new(&config.share));
        let mount = Mount::new(&config, engine.clone())?;
        log(&format!(
            "drive {}: started{}",
            config.letter,
            if mount.everywhere {
                ""
            } else {
                " without administrator rights, so programs run as administrator can't see it"
            }
        ));
        let threads = engine.start();
        Ok(Self {
            config,
            mount: Some(mount),
            engine,
            threads,
        })
    }

    fn stop(mut self) {
        self.mount = None;
        self.engine.stop();
        if let Err(error) = join(self.threads, Duration::from_secs(5)) {
            log(&format!("stopping: {error}"));
        }
        log(&format!("drive {}: stopped", self.config.letter));
    }

    fn status(&self) -> Status {
        let totals = self.engine.index.totals().unwrap_or_default();
        let (total_space, free_space) = self.engine.space();
        let state = if !self.engine.online() {
            State::Offline
        } else if total_space == 0 && totals.files + totals.folders == 0 {
            State::Connecting
        } else {
            State::Ready
        };
        Status {
            state,
            letter: Some(self.config.letter),
            files: totals.files,
            folders: totals.folders,
            remaining: totals.unlisted,
            bytes: totals.bytes,
            total_space,
            free_space,
            ..Status::default()
        }
    }
}

fn run() -> Result<()> {
    fs::create_dir_all(config::data_dir())?;
    let Some(_instance) = win::single_instance(INSTANCE)? else {
        return Ok(());
    };
    let stop = win::create_event(Some(STOP))?;
    let settings_time = || fs::metadata(config::path()).and_then(|m| m.modified()).ok();
    let mut running: Option<Running> = None;
    let mut problem = String::new();
    let mut loaded = None;
    let mut retry = Instant::now();
    let mut next_status = Instant::now();
    loop {
        let time = settings_time();
        let changed = time != loaded;
        if changed || (!problem.is_empty() && Instant::now() >= retry) {
            loaded = time;
            retry = Instant::now() + Duration::from_secs(15);
            let config = time.map(|_| Config::load());
            let same = matches!((&running, &config), (Some(r), Some(Ok(c))) if r.config == *c);
            if !same {
                if let Some(old) = running.take() {
                    old.stop();
                }
                let result = match config {
                    Some(Ok(config)) if config.enabled => Running::start(config).map(Some),
                    Some(Ok(_)) | None => Ok(None),
                    Some(Err(error)) => Err(error),
                };
                let message = match result {
                    Ok(new) => {
                        running = new;
                        String::new()
                    }
                    Err(error) => format!("{error:#}"),
                };
                if !message.is_empty() && message != problem {
                    log(&message);
                }
                problem = message;
            }
            next_status = Instant::now();
        }
        if Instant::now() >= next_status {
            let mut status = running.as_ref().map(Running::status).unwrap_or_default();
            if running.is_none() {
                status.state = match (problem.is_empty(), loaded) {
                    (false, _) => State::Error,
                    (true, Some(_)) => State::Off,
                    (true, None) => State::Setup,
                };
            }
            status.message.clone_from(&problem);
            status.updated = seconds();
            // Counting takes a little work, so slow down once everything is indexed.
            let busy = status.remaining > 0 || status.state == State::Connecting;
            next_status = Instant::now() + Duration::from_secs(if busy { 2 } else { 5 });
            if let Err(error) = status.save() {
                log(&format!("save status: {error:#}"));
            }
        }
        if win::wait(&stop, 500) {
            break;
        }
    }
    if let Some(running) = running {
        running.stop();
    }
    // Without a fresh status, the settings window knows the app is not running.
    let _ = Status::default().save();
    Ok(())
}
