//! The background app: mounts the drive and keeps it up to date.
//!
//! `neardisk` runs it, `neardisk stop` stops a running copy. It starts `neardisk thumbnails`
//! itself, see `helper.rs`.
#![windows_subsystem = "windows"]

use anyhow::Result;
use neardisk::{
    cache::Cache,
    config::{self, Config},
    direct::Direct,
    drive::Mount,
    engine::{Engine, join},
    fetch::Fetcher,
    helper,
    index::Index,
    instance_name,
    kept::Kept,
    nas::{Connection, Nas},
    status::{State, Status},
    stop_name,
    thumbs::Thumbnails,
    tray::{Tray, View},
    win,
    write::Writer,
};
use std::{
    fs,
    io::Write,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("stop") => stop(),
        Some(helper::HELPER) => helper::help(),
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
    if win::signal_event(&stop_name()).is_err() {
        return;
    }
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end && win::is_running(&instance_name()) {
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
    fetcher: Arc<Fetcher>,
    writer: Arc<Writer>,
    thumbnails: Option<Arc<Thumbnails>>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    fn start(config: Config) -> Result<Self> {
        // Older versions kept these here.
        for old in ["index.db", "index.db-wal", "index.db-shm", "status.json"] {
            let _ = fs::remove_file(config::data_dir().join(old));
        }
        let folder = config::cache_dir();
        let index = Index::open(&folder.join("index.db"), &config.share)?;
        let limit = u64::from(config.cache) << 30;
        // Without the cache, the drive still works.
        let cache = Cache::open(folder.clone(), limit, &index)
            .inspect_err(|error| log(&format!("open the cache: {error:#}")))
            .ok()
            .filter(|_| limit > 0);
        let mut nas = Nas::new(&config.share);
        if !config.direct {
            nas.direct = None;
        }
        let engine = Engine::new(index, nas);
        let fetcher = Fetcher::new(engine.clone(), cache);
        let writer = Writer::new(engine.clone());
        let mount = Mount::new(&config, engine.clone(), fetcher.clone(), writer.clone())?;
        log(&format!(
            "drive {}: started{}",
            config.letter,
            if mount.everywhere {
                ""
            } else {
                " without administrator rights, so programs run as administrator can't see it"
            }
        ));
        let mut threads = engine.start();
        threads.extend(fetcher.start());
        threads.extend(writer.start());
        let mut thumbnails = None;
        if config.thumbnails {
            let (engine, fetcher) = (engine.clone(), fetcher.clone());
            match Thumbnails::start(engine, fetcher, &folder, config.letter) {
                Ok((running, more)) => {
                    thumbnails = Some(running);
                    threads.extend(more);
                }
                Err(error) => log(&format!("prepare thumbnails: {error:#}")),
            }
        } else {
            Kept::remove(&folder);
        }
        Ok(Self {
            config,
            mount: Some(mount),
            engine,
            fetcher,
            writer,
            thumbnails,
            threads,
        })
    }

    fn stop(mut self, tray: Option<&Tray>) {
        if let Some(thumbnails) = &self.thumbnails {
            thumbnails.stop();
        }
        self.mount = None;
        // What was still on its way first has to arrive.
        self.writer.stop();
        self.lost(tray);
        self.engine.stop();
        self.fetcher.stop();
        if let Err(error) = join(self.threads, Duration::from_secs(5)) {
            log(&format!("stopping: {error}"));
        }
        log(&format!("drive {}: stopped", self.config.letter));
    }

    /// Tells the user about files that the NAS didn't get all of. Returns whether there are any.
    fn lost(&self, tray: Option<&Tray>) -> bool {
        let lost = self.writer.lost();
        for path in &lost {
            log(&format!("the NAS didn't get everything of {path}"));
        }
        let any = !lost.is_empty();
        if let Some(tray) = tray.filter(|_| any) {
            tray.warn(lost);
        }
        any
    }

    fn log_messages(&self) {
        if let Some(direct) = &self.engine.nas.direct {
            for message in direct.take_messages() {
                log(&format!("direct connection: {message}"));
            }
        }
    }

    /// The last status, with what can change quickly as it is now.
    fn view(&self, status: &Status) -> View {
        let (saving, left) = self.writer.saving();
        let mut status = status.clone();
        if !self.engine.online() {
            status.state = State::Offline;
        }
        View {
            status,
            label: self.config.label.clone(),
            share: self.config.share.clone(),
            saving,
            left,
            card: None,
        }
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
            cached: self.fetcher.cached(),
            incomplete: self.writer.incomplete(),
            thumbnails: self.thumbnails.as_ref().map_or(0, |t| t.left()),
            kept: self.thumbnails.as_ref().map_or(0, |t| t.size()),
            total_space,
            free_space,
            needs_sign_in: matches!(
                self.engine.nas.connection(),
                Connection::Shared {
                    needs_sign_in: true
                }
            ),
            own_name: self.engine.nas.own_name(),
            direct: self
                .engine
                .nas
                .direct
                .as_ref()
                .is_some_and(Direct::is_connected),
            ..Status::default()
        }
    }
}

fn run() -> Result<()> {
    fs::create_dir_all(config::data_dir())?;
    let Some(_instance) = win::single_instance(&instance_name())? else {
        return Ok(());
    };
    let stop = win::create_event(Some(&stop_name()))?;
    // Without the icon, the drive still works.
    let tray = Tray::start()
        .inspect_err(|error| log(&format!("show the icon: {error:#}")))
        .ok();
    let tray = tray.as_ref();
    let mut status = Status::default();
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
            if same && let Some(running) = &running {
                // Someone can have signed in, which gives NearDisk a connection of its own.
                running.engine.nas.reconsider();
            } else {
                if let Some(old) = running.take() {
                    old.stop(tray);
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
        if let Some(running) = &running {
            running.log_messages();
        }
        let lost = running.as_ref().is_some_and(|running| running.lost(tray));
        if lost || Instant::now() >= next_status {
            let counting = Instant::now();
            status = running.as_ref().map(Running::status).unwrap_or_default();
            if running.is_none() {
                status.state = match (problem.is_empty(), loaded) {
                    (false, _) => State::Error,
                    (true, Some(_)) => State::Off,
                    (true, None) => State::Setup,
                };
            }
            status.message.clone_from(&problem);
            // Counting a large share takes some work, so do that less often.
            next_status = Instant::now() + (counting.elapsed() * 50).max(Duration::from_secs(2));
            let updated = seconds();
            let saved = Status {
                updated,
                ..status.clone()
            };
            if let Err(error) = saved.save() {
                log(&format!("save status: {error:#}"));
            }
        }
        if let Some(tray) = tray {
            tray.show(match &running {
                Some(running) => running.view(&status),
                None => View {
                    status: status.clone(),
                    ..View::default()
                },
            });
        }
        if win::wait(&stop, 500) {
            break;
        }
    }
    if let Some(running) = running {
        running.stop(tray);
    }
    // Without a fresh status, the settings window knows the app is not running.
    let _ = Status::default().save();
    Ok(())
}
