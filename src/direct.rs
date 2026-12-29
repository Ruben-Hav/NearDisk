//! A connection to the NAS that NearDisk runs itself.
//!
//! Windows needs several trips to the NAS to rename or delete a file. The protocol allows sending
//! all the steps at once, but Windows has no way to ask for that.
//!
//! Everything here also works without it. If there is no connection or the NAS refuses something,
//! Windows is asked to do it, which also gives programs the errors they know. The difficult case is
//! a connection that breaks before the answer arrives, because the NAS may have done it or not.
//! Then this first makes a new connection, for which the NAS ends the old one, so that nothing can
//! still happen later. After that, it looks at what the NAS has.

use crate::{index::Item, signin::WindowsSignIn};
use smb2::{
    Error, Tree,
    client::{CompoundOp, Connection, Frame, Session},
    error::ErrorKind,
    msg::{
        close::CloseRequest,
        create::{
            CreateDisposition, CreateRequest, CreateResponse, ImpersonationLevel, ShareAccess,
        },
        echo::EchoRequest,
        query_info::InfoType,
        set_info::SetInfoRequest,
    },
    pack::{Pack, ReadCursor, Unpack},
    transport::ConnectOptions,
    types::{
        Command, CreditCharge, FileId, OplockLevel, SessionId, flags::FileAccessMask,
        status::NtStatus,
    },
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::runtime::{Handle, Runtime};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_UNEXP_NET_ERR};

/// How long to wait for the NAS, both for connecting and for an answer.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 4 });
/// The NAS first finishes what it was doing for the old connection. That can mean waiting for a
/// disk to spin up.
const LONG_PATIENCE: Duration = Duration::from_secs(30);
/// A NAS that takes longer is asked after this time if it is still there. If so, it gets more time.
const ASK_AFTER: Duration = Duration::from_millis(PATIENCE.as_millis() as u64 / 4);
/// How long to go on trying to find out what the NAS did, and how long to wait in between.
const KEEP_TRYING: Duration = PATIENCE.saturating_mul(2);
const PAUSE: Duration = Duration::from_millis(100);
/// How often to check a connection that nobody uses.
const CHECK_EVERY: Duration = Duration::from_secs(15);
/// How long to wait before connecting again, the first time and at most.
const RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// The same if the NAS refuses it. A NAS can lock out a PC that keeps trying.
const REFUSED_RETRY: Duration = Duration::from_secs(3600);

const FILE_RENAME_INFORMATION: u8 = 10;
const FILE_DISPOSITION_INFORMATION: u8 = 13;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_OPEN_REPARSE_POINT: u32 = 0x20_0000;

/// What came of a request.
#[derive(Debug)]
pub enum Answer<T> {
    Done(T),
    /// Nothing happened. Windows can be asked instead.
    Not,
    /// The connection broke and there is no way to find out what the NAS did.
    Unclear(io::Error),
}

/// A file on the NAS that disappears when this is closed.
#[derive(Debug)]
pub enum Marked {
    Open(OpenFile),
    /// It turned out to be gone already.
    Gone,
}

/// Closes itself on the NAS if nobody did.
#[derive(Debug)]
pub struct OpenFile {
    link: Arc<Link>,
    id: Option<FileId>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let link = self.link.clone();
            let runtime = link.runtime.clone();
            runtime.spawn(async move { link.close(id).await });
        }
    }
}

/// How a file on the NAS looks right now.
#[derive(Debug)]
struct Seen {
    size: u64,
    created: u64,
    written: u64,
}

impl Seen {
    fn is(&self, item: &Item) -> bool {
        self.size == item.size && (self.written == item.written || self.created == item.created)
    }
}

/// One connection. It is replaced by another one when it breaks.
struct Link {
    /// Which one this is, counted from 1.
    number: u64,
    connection: Connection,
    tree: Tree,
    session: SessionId,
    runtime: Handle,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "link {}", self.number)
    }
}

struct State {
    link: Option<Arc<Link>>,
    /// How many there have been.
    count: u64,
    /// The last one that broke. The NAS may not know that yet.
    broken: SessionId,
    retry_at: Instant,
    retry_after: Duration,
    checked: Instant,
}

pub struct Direct {
    /// Only gone while this is being dropped.
    runtime: Option<Runtime>,
    address: String,
    share: String,
    /// The folder on the share that everything is in. Empty, or ends with a backslash.
    folder: String,
    state: Mutex<State>,
    /// Only one at a time connects. The others wait for it.
    connecting: Mutex<()>,
    /// The name to sign in under. That can differ from the server's usual one.
    account: Mutex<String>,
    messages: Mutex<Messages>,
}

/// For the log.
#[derive(Default)]
struct Messages {
    new: Vec<String>,
    last: String,
}

/// Whether the NAS answered that it won't do it. With anything else, it may have done it.
fn is_refusal(error: &Error) -> bool {
    error.status().is_some()
        && !matches!(
            error.kind(),
            ErrorKind::ConnectionLost | ErrorKind::SessionExpired
        )
}

/// Whether trying again can help.
fn is_network(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionLost
            | ErrorKind::SessionExpired
            | ErrorKind::TimedOut
            | ErrorKind::HostLookupFailed
            | ErrorKind::Io
    )
}

/// The answer to one step.
fn checked(frame: Option<smb2::Result<Frame>>, command: Command) -> smb2::Result<Frame> {
    let frame = frame.unwrap_or(Err(Error::Disconnected))?;
    match frame.header.status {
        NtStatus::SUCCESS => Ok(frame),
        status => Err(Error::Protocol { status, command }),
    }
}

impl Link {
    /// Opens a file, does something with it, and closes it if asked to. In one trip.
    async fn at_once(
        &self,
        path: &str,
        rights: u32,
        change: Option<(u8, Vec<u8>)>,
        close: bool,
    ) -> smb2::Result<CreateResponse> {
        let open = CreateRequest {
            requested_oplock_level: OplockLevel::None,
            impersonation_level: ImpersonationLevel::Impersonation,
            desired_access: FileAccessMask::new(rights | FileAccessMask::FILE_READ_ATTRIBUTES),
            file_attributes: 0,
            share_access: ShareAccess(
                ShareAccess::FILE_SHARE_READ
                    | ShareAccess::FILE_SHARE_WRITE
                    | ShareAccess::FILE_SHARE_DELETE,
            ),
            create_disposition: CreateDisposition::FileOpen,
            create_options: FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
            name: path.into(),
            create_contexts: vec![],
        };
        // In the steps after the first one, this stands for the file that was just opened.
        let change = change.map(|(class, data)| set(FileId::SENTINEL, class, data));
        let closing = CloseRequest {
            flags: 0,
            file_id: FileId::SENTINEL,
        };
        let step = |command, body| CompoundOp {
            command,
            body,
            tree_id: Some(self.tree.tree_id),
            credit_charge: CreditCharge(1),
        };
        let mut steps = vec![step(Command::Create, &open as &dyn Pack)];
        steps.extend(
            change
                .iter()
                .map(|c| step(Command::SetInfo, c as &dyn Pack)),
        );
        steps.extend(close.then(|| step(Command::Close, &closing as &dyn Pack)));
        let mut answers = self.connection.execute_compound(&steps).await?.into_iter();
        let opened = checked(answers.next(), Command::Create)?;
        let opened = CreateResponse::unpack(&mut ReadCursor::new(&opened.body))?;
        if change.is_some()
            && let Err(error) = checked(answers.next(), Command::SetInfo)
        {
            // The steps after a failed one are skipped, and that includes closing it.
            if is_refusal(&error) {
                let closed = close
                    && matches!(answers.next(), Some(Ok(frame)) if frame.header.status == NtStatus::SUCCESS);
                if !closed {
                    let _ = self.close(opened.file_id).await;
                }
            }
            return Err(error);
        }
        Ok(opened)
    }

    async fn close(&self, id: FileId) -> smb2::Result<()> {
        let request = CloseRequest {
            flags: 0,
            file_id: id,
        };
        let tree = Some(self.tree.tree_id);
        let answer = self.connection.execute(Command::Close, &request, tree);
        checked(Some(answer.await), Command::Close).map(drop)
    }

    /// What is there now, if anything.
    async fn look(&self, path: &str) -> smb2::Result<Option<Seen>> {
        match self.at_once(path, 0, None, true).await {
            Ok(file) => Ok(Some(Seen {
                size: file.end_of_file,
                created: file.creation_time.0,
                written: file.last_write_time.0,
            })),
            Err(Error::Protocol {
                status:
                    NtStatus::OBJECT_NAME_NOT_FOUND
                    | NtStatus::OBJECT_PATH_NOT_FOUND
                    | NtStatus::NO_SUCH_FILE
                    | NtStatus::DELETE_PENDING,
                ..
            }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn look_at<const N: usize>(&self, paths: [&str; N]) -> smb2::Result<[Option<Seen>; N]> {
        let mut seen = [const { None }; N];
        for (seen, path) in seen.iter_mut().zip(paths) {
            *seen = self.look(path).await?;
        }
        Ok(seen)
    }

    async fn is_alive(&self) -> bool {
        let answer = self.connection.execute(Command::Echo, &EchoRequest, None);
        checked(Some(answer.await), Command::Echo).is_ok()
    }
}

fn set(file_id: FileId, class: u8, buffer: Vec<u8>) -> SetInfoRequest {
    SetInfoRequest {
        info_type: InfoType::File,
        file_info_class: class,
        additional_information: 0,
        file_id,
        buffer,
    }
}

/// A rename as the protocol wants it: whether to replace what is there, and the new path.
fn new_path(path: &str, replace: bool) -> Vec<u8> {
    let name: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut data = vec![0; 16];
    data[0] = replace.into();
    data.extend((name.len() as u32).to_le_bytes());
    data.extend(name);
    // Servers want room for the whole structure, even if the name is shorter.
    data.resize(data.len().max(24), 0);
    data
}

impl Direct {
    /// For a share such as `\\nas\share\folder`. Only connects once [`Self::tend`] is called.
    pub fn new(share: &str) -> Option<Self> {
        let mut parts = share.strip_prefix(r"\\")?.splitn(3, '\\');
        let (server, name) = (parts.next()?, parts.next()?);
        let folder = parts
            .next()
            .map_or(String::new(), |rest| format!("{rest}\\"));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .ok()?;
        Some(Self {
            runtime: Some(runtime),
            address: format!("{server}:445"),
            share: name.into(),
            folder,
            state: Mutex::new(State {
                link: None,
                count: 0,
                broken: SessionId(0),
                retry_at: Instant::now(),
                retry_after: RETRY,
                checked: Instant::now(),
            }),
            connecting: Mutex::default(),
            account: Mutex::new(server.into()),
            messages: Mutex::default(),
        })
    }

    /// Signs in with what Windows remembers for this name of the server from now on.
    pub fn sign_in_as(&self, name: &str) {
        let mut account = self.account.lock().unwrap();
        if *account != name {
            *account = name.into();
        }
    }

    /// What happened since the last call. The same problem isn't repeated.
    pub fn take_messages(&self) -> Vec<String> {
        std::mem::take(&mut self.messages.lock().unwrap().new)
    }

    fn note(&self, text: String) {
        let mut messages = self.messages.lock().unwrap();
        if messages.last != text {
            messages.last.clone_from(&text);
            messages.new.push(text);
        }
    }

    fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().expect("only gone while dropping")
    }

    fn link(&self) -> Option<Arc<Link>> {
        let link = self.state.lock().unwrap().link.clone()?;
        (!link.connection.is_disconnected()).then_some(link)
    }

    pub fn is_connected(&self) -> bool {
        self.link().is_some()
    }

    /// Has [`Self::tend`] try again right away, because the user may have signed in.
    pub fn reconsider(&self) {
        let mut state = self.state.lock().unwrap();
        state.retry_at = Instant::now();
        state.retry_after = RETRY;
    }

    /// Connects if that is needed, and notices when the connection is gone. Call this about every
    /// second.
    pub fn tend(&self) {
        let (link, since, due) = {
            let mut state = self.state.lock().unwrap();
            let since = state.checked.elapsed();
            if since >= CHECK_EVERY {
                state.checked = Instant::now();
            }
            (state.link.clone(), since, state.retry_at <= Instant::now())
        };
        if let Some(link) = link {
            let gone = link.connection.is_disconnected();
            if !gone && (since < CHECK_EVERY || self.runtime().block_on(link.is_alive())) {
                return;
            }
            self.give_up(&link);
        } else if !due {
            return;
        }
        let _only = self.connecting.lock().unwrap();
        if !self.is_connected() && self.connect().is_err() {
            let mut state = self.state.lock().unwrap();
            state.retry_after = (state.retry_after * 2).min(MAX_RETRY);
        }
    }

    fn give_up(&self, link: &Link) {
        link.connection.mark_dead();
        let mut state = self.state.lock().unwrap();
        if state.link.as_ref().is_some_and(|l| l.number == link.number) {
            state.link = None;
            state.broken = link.session;
            state.retry_at = Instant::now();
        }
    }

    /// Makes sure the NAS doesn't do anything anymore for a connection that broke, by making a new
    /// one that takes its place.
    fn replace(&self, broken: &Link) -> smb2::Result<Arc<Link>> {
        self.give_up(broken);
        let _only = self.connecting.lock().unwrap();
        // Someone else can have done this while this one waited.
        if let Some(link) = self.link() {
            return Ok(link);
        }
        self.connect()?;
        self.link().ok_or(Error::Disconnected)
    }

    /// Call this only while holding `connecting`.
    fn connect(&self) -> smb2::Result<()> {
        let (previous, number) = {
            let mut state = self.state.lock().unwrap();
            state.count += 1;
            // It broke, and nobody noticed yet.
            if let Some(link) = state.link.take() {
                state.broken = link.session;
            }
            (state.broken, state.count)
        };
        let result = self.runtime().block_on(self.open(previous, number));
        let mut state = self.state.lock().unwrap();
        state.checked = Instant::now();
        match result {
            Ok(link) => {
                state.link = Some(Arc::new(link));
                state.broken = SessionId(0);
                state.retry_after = RETRY;
                self.note("connected".into());
                Ok(())
            }
            Err(error) => {
                let wait = if is_network(&error) {
                    state.retry_after
                } else {
                    REFUSED_RETRY
                };
                state.retry_at = Instant::now() + wait;
                self.note(format!("not connected: {error}"));
                Err(error)
            }
        }
    }

    async fn open(&self, previous: SessionId, number: u64) -> smb2::Result<Link> {
        let options = ConnectOptions::with_timeout(PATIENCE);
        let mut connection = Connection::connect_with(&self.address, options).await?;
        connection.set_compression_requested(false);
        connection.set_response_timeout(Some(PATIENCE));
        connection.negotiate().await?;
        connection.set_response_timeout(Some(LONG_PATIENCE));
        connection.set_previous_session_id(previous);
        let account = self.account.lock().unwrap().clone();
        let mut sign_in = WindowsSignIn::new(&account)?;
        let session = Session::setup_with(&mut connection, &mut sign_in).await?;
        let tree = Tree::connect(&mut connection, &self.share).await?;
        connection.set_response_timeout(Some(PATIENCE));
        connection.set_keepalive(Some(ASK_AFTER));
        Ok(Link {
            number,
            tree,
            session: session.session_id,
            runtime: self.runtime().handle().clone(),
            connection,
        })
    }

    fn path(&self, relative: &str) -> String {
        format!("{}{relative}", self.folder)
    }

    /// Finds out what the NAS did after a connection broke. `None` if that isn't possible.
    fn after<const N: usize>(
        &self,
        broken: &Arc<Link>,
        paths: [&str; N],
    ) -> Option<[Option<Seen>; N]> {
        self.note(format!(
            "connection {} broke during a request",
            broken.number
        ));
        let start = Instant::now();
        let mut broken = broken.clone();
        loop {
            // The new connection can break just as well.
            let error = match self.replace(&broken) {
                Ok(link) => match self.runtime().block_on(link.look_at(paths)) {
                    Ok(seen) => return Some(seen),
                    Err(error) => {
                        broken = link;
                        error
                    }
                },
                Err(error) => error,
            };
            if !is_network(&error) || start.elapsed() > KEEP_TRYING {
                return None;
            }
            std::thread::sleep(PAUSE);
        }
    }

    /// Gives a file another name, folder or both. `item` is how it looks now.
    pub fn rename(&self, from: &str, to: &str, replace: bool, item: &Item) -> Answer<()> {
        let Some(link) = self.link() else {
            return Answer::Not;
        };
        let (from, to) = (self.path(from), self.path(to));
        let change = (FILE_RENAME_INFORMATION, new_path(&to, replace));
        let request = link.at_once(&from, FileAccessMask::DELETE, Some(change), true);
        match self.runtime().block_on(request) {
            Ok(_) => Answer::Done(()),
            Err(error) if is_refusal(&error) => Answer::Not,
            Err(_) => match self.after(&link, [&from, &to]) {
                // This comes first, because the other one can be an identical copy.
                Some([Some(old), _]) if old.is(item) => Answer::Not,
                Some([_, Some(new)]) if new.is(item) => Answer::Done(()),
                Some(_) => Answer::Unclear(error(ERROR_FILE_NOT_FOUND)),
                None => Answer::Unclear(error(ERROR_UNEXP_NET_ERR)),
            },
        }
    }

    /// Has the NAS delete a file as soon as the result is closed. It says right away if that isn't
    /// allowed.
    pub fn mark(&self, path: &str, item: &Item) -> Answer<Marked> {
        let Some(link) = self.link() else {
            return Answer::Not;
        };
        let path = self.path(path);
        let change = (FILE_DISPOSITION_INFORMATION, vec![1]);
        let request = link.at_once(&path, FileAccessMask::DELETE, Some(change), false);
        match self.runtime().block_on(request) {
            Ok(file) => Answer::Done(Marked::Open(OpenFile {
                link,
                id: Some(file.file_id),
            })),
            Err(error) if is_refusal(&error) => Answer::Not,
            Err(_) => match self.after(&link, [&path]) {
                Some([Some(file)]) if file.is(item) => Answer::Not,
                // The NAS closed it when it ended the old connection.
                Some(_) => Answer::Done(Marked::Gone),
                None => Answer::Unclear(error(ERROR_UNEXP_NET_ERR)),
            },
        }
    }

    /// Closes a marked file, and with that deletes it.
    pub fn delete(&self, marked: Marked, path: &str, item: &Item) -> Answer<()> {
        let Marked::Open(mut file) = marked else {
            return Answer::Done(());
        };
        let Some(id) = file.id.take() else {
            return Answer::Done(());
        };
        match self.runtime().block_on(file.link.close(id)) {
            Ok(()) => Answer::Done(()),
            // Whatever is there now can be another file with the same name.
            Err(_) => match self.after(&file.link, [&self.path(path)]) {
                Some([Some(file)]) if file.is(item) => Answer::Not,
                Some(_) => Answer::Done(()),
                None => Answer::Unclear(error(ERROR_UNEXP_NET_ERR)),
            },
        }
    }

    /// Keeps a marked file after all.
    pub fn keep(&self, marked: Marked, path: &str) -> io::Result<()> {
        let Marked::Open(file) = marked else {
            return Err(error(ERROR_FILE_NOT_FOUND));
        };
        let Some(id) = file.id else {
            return Err(error(ERROR_FILE_NOT_FOUND));
        };
        let link = &file.link;
        let request = set(id, FILE_DISPOSITION_INFORMATION, vec![0]);
        let answer = link
            .connection
            .execute(Command::SetInfo, &request, Some(link.tree.tree_id));
        let answer = checked(Some(self.runtime().block_on(answer)), Command::SetInfo);
        match answer {
            Ok(_) => Ok(()),
            Err(error) if is_refusal(&error) => Err(io::Error::other(error)),
            Err(_) => match self.after(link, [&self.path(path)]) {
                Some([Some(_)]) => Ok(()),
                Some(_) => Err(error(ERROR_FILE_NOT_FOUND)),
                None => Err(error(ERROR_UNEXP_NET_ERR)),
            },
        }
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // Files that are still being closed get a moment for that.
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

fn error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nas::Nas;
    use std::{
        fs,
        io::{Read, Write},
        net::{Shutdown, TcpListener, TcpStream},
        path::PathBuf,
        sync::atomic::{AtomicU8, Ordering::SeqCst},
        thread,
    };

    /// What goes wrong with the next message. After that, new connections are fine.
    const NOTHING: u8 = 0;
    const REQUEST_LOST: u8 = 1;
    const ANSWER_LOST: u8 = 2;
    const SILENCE: u8 = 3;
    /// New connections fail as well.
    const GONE: u8 = 4;
    /// The first new connection breaks too.
    const ANSWERS_LOST: u8 = 5;

    /// Passes everything on to this PC's own file sharing, until something has to go wrong.
    fn between(trouble: Arc<AtomicU8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                if trouble.load(SeqCst) == GONE {
                    continue;
                }
                let server = TcpStream::connect("127.0.0.1:445").unwrap();
                for up in [true, false] {
                    let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                    let (from, to) = if up { (from, to) } else { (to, from) };
                    let trouble = trouble.clone();
                    thread::spawn(move || pass_on(from, to, up, &trouble));
                }
            }
        });
        address
    }

    fn pass_on(mut from: TcpStream, mut to: TcpStream, up: bool, trouble: &AtomicU8) {
        let mut data = [0; 65536];
        let mut silent = false;
        while let Ok(length @ 1..) = from.read(&mut data) {
            let now = trouble.load(SeqCst);
            let breaks = if up {
                now == REQUEST_LOST
            } else {
                matches!(now, ANSWER_LOST | ANSWERS_LOST | GONE)
            };
            if breaks {
                match now {
                    GONE => {}
                    ANSWERS_LOST => trouble.store(ANSWER_LOST, SeqCst),
                    _ => trouble.store(NOTHING, SeqCst),
                }
                break;
            }
            if !up && now == SILENCE {
                trouble.store(NOTHING, SeqCst);
                silent = true;
            }
            if !silent && to.write_all(&data[..length]).is_err() {
                break;
            }
        }
        let _ = from.shutdown(Shutdown::Both);
        let _ = to.shutdown(Shutdown::Both);
    }

    struct Fixture {
        direct: Direct,
        nas: Nas,
        folder: PathBuf,
        trouble: Arc<AtomicU8>,
    }

    impl Fixture {
        /// `None` if this PC doesn't share anything that can be used for this.
        fn new(name: &str) -> Option<Self> {
            let folder =
                std::env::temp_dir().join(format!("neardisk-direct-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join("sub")).unwrap();
            let path = folder.to_str().unwrap();
            let shares = [
                (r"C:\", r"\\localhost\C$\"),
                (r"C:\Users\", r"\\localhost\Users\"),
            ];
            let trouble = Arc::<AtomicU8>::default();
            let address = between(trouble.clone());
            for (start, share) in shares {
                let share = format!("{share}{}", path.strip_prefix(start)?);
                let mut direct = Direct::new(&share).unwrap();
                direct.address.clone_from(&address);
                direct.tend();
                println!("{share}: {:?}", direct.take_messages());
                if direct.is_connected() {
                    return Some(Self {
                        direct,
                        nas: Nas::new(path),
                        folder,
                        trouble,
                    });
                }
            }
            let _ = fs::remove_dir_all(&folder);
            None
        }

        fn write(&self, name: &str, text: &str) -> Item {
            fs::write(self.folder.join(name), text).unwrap();
            self.nas.item(name, name).unwrap()
        }

        fn has(&self, name: &str) -> bool {
            self.folder.join(name).exists()
        }

        fn mark(&self, name: &str, item: &Item) -> Marked {
            match self.direct.mark(name, item) {
                Answer::Done(marked) => marked,
                other => panic!("{other:?}"),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // With this, names that end with a dot can be deleted too.
            let folder = self.folder.to_str().unwrap();
            let _ = fs::remove_dir_all(format!(r"\\?\{folder}"));
        }
    }

    #[test]
    fn renames_and_deletes() {
        let Some(f) = Fixture::new("plain") else {
            return;
        };
        let a = f.write("a", "one");
        let rename = |from, to, replace| f.direct.rename(from, to, replace, &a);
        assert!(matches!(rename("a", r"sub\é 1.", false), Answer::Done(())));
        assert!(!f.has("a"));
        // Most programs can't open a name that ends with a dot, but it has to stay as it is.
        let mut names = fs::read_dir(f.folder.join("sub")).unwrap();
        assert_eq!(names.next().unwrap().unwrap().file_name(), "é 1.");
        assert!(matches!(rename("a", "b", false), Answer::Not));
        let b = f.write("b", "two!");
        let c = f.write("c", "three");
        assert!(matches!(f.direct.rename("b", "c", false, &b), Answer::Not));
        assert!(matches!(
            f.direct.rename("b", "c", true, &b),
            Answer::Done(())
        ));
        assert_eq!(fs::read(f.folder.join("c")).unwrap(), b"two!");
        // Folders are left to Windows.
        assert!(matches!(
            f.direct.rename("sub", "d", false, &b),
            Answer::Not
        ));
        assert!(matches!(f.direct.mark("sub", &b), Answer::Not));
        assert!(matches!(f.direct.mark("missing", &c), Answer::Not));

        f.direct.keep(f.mark("c", &b), "c").unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(f.has("c"));
        let marked = f.mark("c", &b);
        assert!(matches!(f.direct.delete(marked, "c", &b), Answer::Done(())));
        assert!(!f.has("c"));
        // Nobody has to close it.
        let d = f.write("d", "x");
        drop(f.mark("d", &d));
        let start = Instant::now();
        while f.has("d") {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn finds_out_what_happened_after_a_lost_answer() {
        let Some(f) = Fixture::new("lost") else {
            return;
        };
        for trouble in [ANSWER_LOST, ANSWERS_LOST, SILENCE] {
            let a = f.write("a", "one");
            let old = f.write("b", "older");
            f.trouble.store(trouble, SeqCst);
            assert!(matches!(
                f.direct.rename("a", "b", true, &a),
                Answer::Done(())
            ));
            assert!(!f.has("a"));
            assert_eq!(fs::read(f.folder.join("b")).unwrap(), b"one");
            assert_ne!(old.size, a.size);

            f.trouble.store(trouble, SeqCst);
            assert!(matches!(f.mark("b", &a), Marked::Gone));
            assert!(!f.has("b"));

            let c = f.write("c", "three");
            let marked = f.mark("c", &c);
            f.trouble.store(trouble, SeqCst);
            assert!(matches!(f.direct.delete(marked, "c", &c), Answer::Done(())));
            assert!(!f.has("c"));
            assert!(f.direct.is_connected());
        }
    }

    #[test]
    fn notices_that_a_request_never_arrived() {
        let Some(f) = Fixture::new("request") else {
            return;
        };
        let a = f.write("a", "one");
        f.trouble.store(REQUEST_LOST, SeqCst);
        assert!(matches!(f.direct.rename("a", "b", false, &a), Answer::Not));
        assert!(f.has("a") && !f.has("b"));
        f.trouble.store(REQUEST_LOST, SeqCst);
        assert!(matches!(f.direct.mark("a", &a), Answer::Not));
        assert!(f.has("a"));

        // A marked file goes with its connection, and what comes in its place is left alone.
        let marked = f.mark("a", &a);
        f.trouble.store(REQUEST_LOST, SeqCst);
        let _ = f.direct.mark("a", &a);
        assert!(!f.has("a"));
        f.write("a", "another one");
        assert!(matches!(f.direct.delete(marked, "a", &a), Answer::Done(())));
        assert!(f.has("a"));
    }

    #[test]
    fn says_so_if_nobody_can_know() {
        let Some(f) = Fixture::new("gone") else {
            return;
        };
        let a = f.write("a", "one");
        f.trouble.store(GONE, SeqCst);
        let Answer::Unclear(error) = f.direct.rename("a", "b", false, &a) else {
            panic!("the NAS was gone");
        };
        assert!(crate::nas::is_offline(&error));
        assert!(!f.direct.is_connected());
        // Everything goes through Windows for now.
        assert!(matches!(f.direct.mark("b", &a), Answer::Not));
        f.trouble.store(NOTHING, SeqCst);
        let start = Instant::now();
        while !f.direct.is_connected() {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(100));
            f.direct.tend();
        }
        let messages = f.direct.take_messages();
        assert_eq!(messages.last().unwrap(), "connected", "{messages:?}");
    }
}
