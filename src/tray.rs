//! The icon next to the clock, which shows whether the NAS has everything. A click opens a small
//! panel with the details.
//!
//! Another program can share the icon, so that there don't have to be two. SteadySync, a backup
//! program, does that: it sends its status as a card for the panel, and hides its own icon for as
//! long as the answer is that the card is shown.

use crate::{
    status::{State, Status, grouped, size},
    win::{self, wide},
};
use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{
        DataExchange::COPYDATASTRUCT,
        LibraryLoader::GetModuleHandleW,
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    },
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::*,
        Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

/// Messages of its own: something happened to the icon, there is something new to show, and stop.
const ICON: u32 = WM_APP + 1;
const UPDATE: u32 = WM_APP + 2;
const STOP: u32 = WM_APP + 3;
/// Timers: one to keep up with Windows, one for the moving icon.
const REFRESH: usize = 1;
const MOVE: usize = 2;
/// The icon was chosen with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// While "do not disturb" is on, Windows drops a notification at once and doesn't keep it. Then
/// it is given again, until it was really shown.
const DROPPED: Duration = Duration::from_secs(1);
const TELL_AGAIN: Duration = Duration::from_secs(60);

/// What marks a message with a card, and how long it can be.
const SENT_CARD: usize = 0x4e44_0001;
const LONGEST_CARD: u32 = 16 * 1024;
/// A new card comes every two seconds. After this long without one, the program is gone.
const SILENT: Duration = Duration::from_secs(10);

/// Colors as Windows wants them: blue, green, red.
const BACKGROUND: u32 = 0x202020;
const TITLE: u32 = 0x2b2b2b;
const ACCENT: u32 = 0xff9b2e;
const CARD: u32 = 0x282828;
const BORDER: u32 = 0x393939;
const HOVER: u32 = 0x404040;
const BRIGHT: u32 = 0xf3f3f3;
const NORMAL: u32 = 0xcecece;
const SOFT: u32 = 0x9c9c9c;
const WARNING: u32 = 0x4ab9ff;
/// Behind the white text of a state: everything is fine, it is busy, or something is wrong.
const DONE: u32 = 0x457f1b;
const BUSY: u32 = 0xdb6a1a;
const PROBLEM: u32 = 0x0a55c0;

/// Sizes at 100%.
const WIDTH: i32 = 440;
const BAR: i32 = 44;
const CARD_TOP: i32 = 56;
const CARD_HEIGHT: i32 = 112;
const LINE: i32 = 22;
/// How many files of a kind to name.
const NAMES: usize = 4;
/// How many rows of another program's card to show.
const ROWS: usize = 6;

/// What another program wants to show here.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Card {
    title: String,
    state: String,
    /// There is nothing left to do.
    done: bool,
    tip: String,
    rows: Vec<Row>,
    /// Nothing was heard of it for a while.
    #[serde(skip)]
    gone: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct Row {
    left: String,
    right: String,
    warning: bool,
}

impl Card {
    fn read(text: &[u8]) -> Option<Self> {
        let mut card: Self = serde_json::from_slice(text).ok()?;
        card.rows.truncate(ROWS);
        (!card.title.is_empty()).then_some(card)
    }

    fn gone(self) -> Self {
        let row = Row {
            left: format!("{} has stopped or doesn't respond", self.title),
            warning: true,
            ..Row::default()
        };
        Self {
            state: "Not running".into(),
            tip: format!("{} is not running", self.title),
            rows: vec![row],
            gone: true,
            ..self
        }
    }

    fn color(&self) -> u32 {
        match (self.gone, self.done) {
            (true, _) => PROBLEM,
            (_, true) => DONE,
            _ => BUSY,
        }
    }

    fn height(&self) -> i32 {
        34 + self.rows.len() as i32 * LINE + 8
    }
}

/// Everything there is to show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub status: Status,
    pub label: String,
    pub share: String,
    /// Files that are on their way to the NAS, and how much of them is left.
    pub saving: Vec<String>,
    pub left: u64,
    /// Of the program that shares the icon.
    pub card: Option<Card>,
}

impl View {
    /// Without a drive, there is nothing to show.
    fn visible(&self) -> bool {
        !matches!(self.status.state, State::Setup | State::Off)
    }

    fn name(&self) -> String {
        match self.status.letter {
            Some(letter) => format!("{} ({letter}:)", self.label),
            None => "NearDisk".into(),
        }
    }

    fn path(&self, file: &str) -> String {
        format!("{}:\\{file}", self.status.letter.unwrap_or('?'))
    }

    fn glyph(&self) -> Glyph {
        match self.status.state {
            State::Error => Glyph::Problem,
            _ if !self.status.incomplete.is_empty() => Glyph::Problem,
            State::Offline => Glyph::Unreachable,
            State::Connecting => Glyph::Moving(0),
            _ if !self.saving.is_empty() => Glyph::Moving(0),
            _ => Glyph::Fine,
        }
    }

    /// In a few words, and in a sentence.
    fn state(&self) -> (&'static str, String) {
        let incomplete = self.status.incomplete.len();
        match self.status.state {
            State::Error => ("Problem", self.status.message.clone()),
            State::Offline => (
                "Unreachable",
                "The NAS can't be reached. Files open again once it's back.".into(),
            ),
            State::Connecting => ("Connecting", "This takes a few seconds.".into()),
            _ if !self.saving.is_empty() => {
                let left = match self.left {
                    0 => String::new(),
                    left => format!(", {} to go", size(left)),
                };
                let files = files(self.saving.len());
                ("Saving", format!("Saving {files}{left}"))
            }
            _ if incomplete > 0 => {
                let them = if incomplete == 1 { "it" } else { "them" };
                let text = format!(
                    "{} not saved completely. Save {them} again.",
                    files(incomplete)
                );
                ("Not saved", text)
            }
            _ => ("Up to date", "Everything you saved is on the NAS".into()),
        }
    }

    /// The color of the state.
    fn color(&self) -> u32 {
        match self.state().0 {
            "Up to date" => DONE,
            "Problem" | "Unreachable" | "Not saved" => PROBLEM,
            _ => BUSY,
        }
    }

    fn tip(&self) -> String {
        let mut tip = format!("{} · {}", self.name(), self.state().1);
        if !self.status.incomplete.is_empty() && self.state().0 != "Not saved" {
            let count = files(self.status.incomplete.len());
            tip += &format!(" · {count} not saved completely");
        }
        if let Some(card) = &self.card {
            tip = format!("{tip}\n{}", card.tip);
        }
        tip
    }

    /// The lines below the card, and whether they are warnings.
    fn lines(&self) -> Vec<(String, bool)> {
        let mut lines = Vec::new();
        for (paths, warning) in [(&self.status.incomplete, true), (&self.saving, false)] {
            let what = if warning { "Not saved" } else { "Saving" };
            for path in paths.iter().take(NAMES) {
                lines.push((format!("{what}: {}", self.path(path)), warning));
            }
            if paths.len() > NAMES {
                lines.push((format!("and {} more", paths.len() - NAMES), warning));
            }
        }
        lines
    }

    /// Where the other program's card starts.
    fn below(&self) -> i32 {
        let lines = self.lines().len() as i32;
        let below = if lines > 0 { lines * LINE + 8 } else { 0 };
        CARD_TOP + CARD_HEIGHT + 12 + below
    }

    fn height(&self) -> i32 {
        let card = self.card.as_ref().map_or(0, |card| card.height() + 12);
        self.below() + card
    }
}

fn files(count: usize) -> String {
    match count {
        1 => "1 file".into(),
        _ => format!("{} files", grouped(count as u64)),
    }
}

#[derive(Default)]
struct Shared {
    view: View,
    /// Files to warn about.
    lost: Vec<String>,
}

pub struct Tray {
    window: usize,
    shared: Arc<Mutex<Shared>>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    pub fn start() -> Result<Self> {
        let shared = Arc::<Mutex<Shared>>::default();
        let (sender, receiver) = mpsc::sync_channel(1);
        let its_shared = shared.clone();
        let thread = thread::spawn(move || {
            let panel = match Panel::new(its_shared) {
                Ok(panel) => panel,
                Err(error) => return drop(sender.send(Err(error))),
            };
            let _ = sender.send(Ok(panel.window as usize));
            let mut message = MSG::default();
            // SAFETY: the window belongs to this thread, and `panel` lives until it is gone.
            while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        });
        let window = receiver
            .recv()
            .map_err(|_| anyhow!("the icon stopped right away"))??;
        Ok(Self {
            window,
            shared,
            thread: Some(thread),
        })
    }

    pub fn show(&self, view: View) {
        let mut shared = self.shared.lock().unwrap();
        if shared.view != view {
            shared.view = view;
            drop(shared);
            self.post(UPDATE);
        }
    }

    /// Tells the user that the NAS didn't get all of these.
    pub fn warn(&self, files: Vec<String>) {
        self.shared.lock().unwrap().lost.extend(files);
        self.post(UPDATE);
    }

    fn post(&self, message: u32) {
        unsafe { PostMessageW(self.window as HWND, message, 0, 0) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(STOP);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the mouse is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spot {
    Settings,
    Drive,
    Card,
}

/// The icon and its panel. Windows can call back into this while it is busy, so nothing in here
/// stays borrowed during a call to Windows.
struct Panel {
    window: HWND,
    shared: Arc<Mutex<Shared>>,
    view: RefCell<View>,
    icon: Cell<HICON>,
    /// What `icon` looks like, and whether that is for a light taskbar.
    drawn: Cell<(Glyph, bool)>,
    /// Whether Windows has the icon.
    added: Cell<bool>,
    /// The number of the message that says that there is a new taskbar.
    taskbar: u32,
    /// The number of the message that asks the other program to open its own panel.
    open_card: u32,
    /// The window of the other program, and when it last sent a card.
    sender: Cell<Option<(HWND, Instant)>>,
    card: RefCell<Option<Card>>,
    /// The files that were not saved completely and that the user may not know about yet.
    untold: RefCell<Vec<String>>,
    /// When Windows last got a notification about them.
    told: Cell<Option<Instant>>,
    fonts: RefCell<Option<Fonts>>,
    over: Cell<Option<Spot>>,
    hidden: Cell<Option<Instant>>,
}

impl Panel {
    fn new(shared: Arc<Mutex<Shared>>) -> Result<Box<Self>> {
        let mut panel = Box::new(Self {
            window: null_mut(),
            shared,
            view: RefCell::default(),
            icon: Cell::new(null_mut()),
            drawn: Cell::new((Glyph::Fine, false)),
            added: Cell::new(false),
            taskbar: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
            open_card: unsafe { RegisterWindowMessageW(wide("NearDisk.OpenCard").as_ptr()) },
            sender: Cell::new(None),
            card: RefCell::default(),
            untold: RefCell::default(),
            told: Cell::new(None),
            fonts: RefCell::default(),
            over: Cell::new(None),
            hidden: Cell::new(None),
        });
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(null());
            let class = wide("NearDiskTray");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..Default::default()
            });
            // Its name is not "NearDisk", because the settings window looks for that.
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class.as_ptr(),
                wide("NearDisk status").as_ptr(),
                WS_POPUP,
                0,
                0,
                WIDTH,
                CARD_TOP + CARD_HEIGHT,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if window.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            panel.window = window;
            // This program can have more rights than the taskbar, which may then not send these.
            for message in [ICON, panel.taskbar] {
                ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, null_mut());
            }
            SetWindowLongPtrW(window, GWLP_USERDATA, (&raw const *panel) as isize);
            SetTimer(window, REFRESH, 2000, None);
        }
        Ok(panel)
    }

    fn is_open(&self) -> bool {
        unsafe { IsWindowVisible(self.window) != 0 }
    }

    fn hide(&self) {
        if self.is_open() {
            self.hidden.set(Some(Instant::now()));
            self.over.set(None);
            unsafe { ShowWindow(self.window, SW_HIDE) };
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            uCallbackMessage: ICON,
            hIcon: self.icon.get(),
            ..Default::default()
        }
    }

    /// Shows what is new.
    fn update(&self) {
        let (mut view, lost) = {
            let mut shared = self.shared.lock().unwrap();
            (shared.view.clone(), std::mem::take(&mut shared.lost))
        };
        view.card = self.card.borrow().clone();
        let changed = *self.view.borrow() != view;
        let taller = self.view.borrow().height() != view.height();
        self.view.replace(view);
        self.update_icon();
        if self.is_open() && changed {
            if !self.view.borrow().visible() {
                self.hide();
            } else if taller {
                self.place();
            }
            unsafe { InvalidateRect(self.window, null(), 0) };
        }
        if !lost.is_empty() {
            self.untold.borrow_mut().extend(lost);
            self.notify();
        }
    }

    /// Another program sent something. Returns whether it is shown now.
    fn receive(&self, sender: HWND, data: &COPYDATASTRUCT) -> bool {
        if data.dwData != SENT_CARD || data.lpData.is_null() || data.cbData > LONGEST_CARD {
            return false;
        }
        // SAFETY: Windows copied this many bytes to here, for as long as the message takes.
        let text = unsafe { std::slice::from_raw_parts(data.lpData.cast(), data.cbData as usize) };
        let card = Card::read(text).filter(|_| self.added.get());
        let shown = card.is_some();
        self.sender
            .set(card.as_ref().map(|_| (sender, Instant::now())));
        self.card.replace(card);
        self.update();
        shown
    }

    /// Says so when the other program is gone.
    fn check_sender(&self) {
        if self
            .sender
            .get()
            .is_some_and(|(_, at)| at.elapsed() > SILENT)
        {
            self.sender.set(None);
            let gone = self.card.take().map(Card::gone);
            self.card.replace(gone);
            self.update();
        }
    }

    /// Has the other program open its own panel, in the place of this one.
    fn open_card(&self) {
        let Some((window, _)) = self.sender.get() else {
            return;
        };
        let mut area = RECT::default();
        let mut process = 0;
        unsafe {
            GetWindowRect(self.window, &mut area);
            GetWindowThreadProcessId(window, &mut process);
            AllowSetForegroundWindow(process);
            let corner = (area.bottom as u32) << 16 | area.right as u32 & 0xffff;
            PostMessageW(window, self.open_card, 0, corner as i32 as LPARAM);
        }
    }

    /// Gives a notification again that Windows dropped, unless the files are fine by now.
    fn notify_again(&self) {
        if self.told.get().is_some_and(|at| at.elapsed() > TELL_AGAIN) {
            let incomplete = self.view.borrow().status.incomplete.clone();
            self.untold
                .borrow_mut()
                .retain(|file| incomplete.contains(file));
            self.notify();
        }
    }

    fn update_icon(&self) {
        let view = self.view.borrow().clone();
        if !view.visible() {
            if self.added.replace(false) {
                unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data()) };
            }
            return;
        }
        let light = light_taskbar();
        let glyph = match (view.glyph(), self.drawn.get().0) {
            // Go on where it is.
            (Glyph::Moving(_), Glyph::Moving(step)) => Glyph::Moving(step),
            (glyph, _) => glyph,
        };
        match glyph {
            Glyph::Moving(_) => unsafe { SetTimer(self.window, MOVE, 350, None) },
            _ => unsafe { KillTimer(self.window, MOVE) as usize },
        };
        self.draw_icon(glyph, light);
        let mut data = self.data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        copy(&mut data.szTip, &view.tip());
        unsafe {
            if self.added.get() && Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                return;
            }
            // Right after signing in, there can be no taskbar yet. Then this is tried again.
            self.added.set(Shell_NotifyIconW(NIM_ADD, &data) != 0);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }

    fn draw_icon(&self, glyph: Glyph, light: bool) {
        if self.drawn.get() == (glyph, light) && !self.icon.get().is_null() {
            return;
        }
        if let Ok(icon) = make_icon(glyph, light) {
            let old = self.icon.replace(icon);
            self.drawn.set((glyph, light));
            if self.added.get() {
                let mut data = self.data();
                data.uFlags = NIF_ICON;
                unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
            }
            unsafe { DestroyIcon(old) };
        }
    }

    fn notify(&self) {
        let untold = self.untold.borrow().clone();
        let Some(file) = untold.first() else {
            self.told.set(None);
            return;
        };
        self.told.set(Some(Instant::now()));
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_WARNING;
        let more = match untold.len() - 1 {
            0 => String::new(),
            more => format!(" and {}", files(more).replace("file", "other file")),
        };
        let path = shorten(&self.view.borrow().path(file), 150);
        copy(&mut data.szInfoTitle, "Not saved completely");
        copy(
            &mut data.szInfo,
            &format!("{path}{more}\nThe NAS didn't get all of it. Save it again."),
        );
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Something happened to the icon.
    fn icon_event(&self, event: u32) {
        match event {
            NIN_SELECT | NIN_KEYSELECT | WM_CONTEXTMENU => {
                // A click on the icon first takes the focus away, which already closes the panel.
                let closed = self.hidden.get();
                let just_now = closed.is_some_and(|at| at.elapsed() < Duration::from_millis(300));
                if self.is_open() {
                    self.hide();
                } else if !just_now {
                    self.open();
                }
            }
            NIN_BALLOONUSERCLICK => {
                self.forget_told();
                self.open();
            }
            NIN_BALLOONTIMEOUT if self.told.get().is_some_and(|at| at.elapsed() > DROPPED) => {
                self.forget_told();
            }
            _ => {}
        }
    }

    fn forget_told(&self) {
        self.untold.borrow_mut().clear();
        self.told.set(None);
    }

    fn open(&self) {
        // It names the files as well.
        self.forget_told();
        self.place();
        let set = |attribute, value: u32| unsafe {
            let value = &raw const value;
            DwmSetWindowAttribute(self.window, attribute, value.cast(), 4);
        };
        set(20, 1); // dark
        set(33, 2); // rounded
        set(34, 0xffff_fffe); // no border
        unsafe {
            ShowWindow(self.window, SW_SHOW);
            SetForegroundWindow(self.window);
            InvalidateRect(self.window, null(), 0);
        }
    }

    /// Puts the panel next to the icon.
    fn place(&self) {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.window,
            uID: 1,
            ..Default::default()
        };
        let mut icon = RECT::default();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            if Shell_NotifyIconGetRect(&id, &mut icon) < 0 {
                let mut mouse = POINT::default();
                GetCursorPos(&mut mouse);
                icon = RECT {
                    left: mouse.x,
                    top: mouse.y,
                    right: mouse.x,
                    bottom: mouse.y,
                };
            }
            let corner = POINT {
                x: icon.right,
                y: icon.bottom,
            };
            let monitor = MonitorFromPoint(corner, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &mut info);
            // First to the right screen, because that decides how large everything is.
            let work = info.rcWork;
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            if !self.is_open() {
                SetWindowPos(self.window, null_mut(), work.left, work.top, 0, 0, flags);
            }
            let scale = self.scale();
            let (width, height) = (scale.of(WIDTH), scale.of(self.view.borrow().height()));
            let x = (icon.right - width).min(work.right - width).max(work.left);
            let above = icon.top.min(work.bottom) - height - scale.of(8);
            let y = above.min(work.bottom - height).max(work.top);
            let flags = SWP_NOACTIVATE;
            SetWindowPos(self.window, HWND_TOPMOST, x, y, width, height, flags);
        }
    }

    fn scale(&self) -> Scale {
        Scale(unsafe { GetDpiForWindow(self.window) }.max(96) as i32)
    }

    /// What is at this place in the window.
    fn spot(&self, position: LPARAM) -> Option<Spot> {
        let scale = self.scale();
        let point = POINT {
            x: i32::from(position as i16),
            y: i32::from((position >> 16) as i16),
        };
        let inside = |rect: &RECT| unsafe { PtInRect(rect, point) != 0 };
        if inside(&scale.gear()) {
            return Some(Spot::Settings);
        }
        let view = self.view.borrow();
        if scale.other_card(&view).is_some_and(|card| inside(&card)) {
            let gone = view.card.as_ref().is_none_or(|card| card.gone);
            return (!gone).then_some(Spot::Card);
        }
        let drive = view.status.state != State::Error;
        (drive && inside(&scale.card())).then_some(Spot::Drive)
    }

    fn mouse(&self, over: Option<Spot>) {
        if self.over.replace(over) == over {
            return;
        }
        let cursor = if over.is_some() { IDC_HAND } else { IDC_ARROW };
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.window,
            dwHoverTime: 0,
        };
        unsafe {
            SetCursor(LoadCursorW(null_mut(), cursor));
            TrackMouseEvent(&mut track);
            InvalidateRect(self.window, null(), 0);
        }
    }

    fn click(&self, spot: Spot) {
        if spot == Spot::Card {
            // Only the program in front can give that away, so before this one is hidden.
            self.open_card();
        }
        self.hide();
        let (program, argument) = match spot {
            Spot::Settings => {
                let folder = std::env::current_exe().unwrap_or_default();
                (
                    folder.with_file_name("neardisk-settings.exe"),
                    String::new(),
                )
            }
            Spot::Drive => {
                let windows = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
                let explorer = std::path::Path::new(&windows).join("explorer.exe");
                (explorer, self.view.borrow().path(""))
            }
            Spot::Card => return,
        };
        // That can take a moment.
        thread::spawn(move || win::open_limited(&program, &argument));
    }

    fn paint(&self) {
        let mut paint = PAINTSTRUCT::default();
        let mut area = RECT::default();
        let scale = self.scale();
        unsafe {
            let window = BeginPaint(self.window, &mut paint);
            GetClientRect(self.window, &mut area);
            // Everything appears at once, so that nothing flickers.
            let dc = CreateCompatibleDC(window);
            let bitmap = CreateCompatibleBitmap(window, area.right, area.bottom);
            let old = SelectObject(dc, bitmap);
            self.draw(dc, area, scale);
            BitBlt(window, 0, 0, area.right, area.bottom, dc, 0, 0, SRCCOPY);
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            EndPaint(self.window, &paint);
        }
    }

    fn draw(&self, dc: HDC, area: RECT, scale: Scale) {
        let mut fonts = self.fonts.borrow_mut();
        if fonts.as_ref().is_none_or(|fonts| fonts.scale != scale) {
            *fonts = Some(Fonts::new(scale));
        }
        let fonts = fonts.as_ref().unwrap();
        let canvas = Canvas { dc, scale };
        canvas.draw(&self.view.borrow(), area, fonts, self.over.get());
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe { DestroyIcon(self.icon.get()) };
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let other = || unsafe { DefWindowProcW(window, message, wparam, lparam) };
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const Panel;
    // SAFETY: the panel outlives the window, and is only ever borrowed like this.
    let Some(panel) = (unsafe { panel.as_ref() }) else {
        return other();
    };
    match message {
        ICON => panel.icon_event(lparam as u32 & 0xffff),
        UPDATE => panel.update(),
        WM_TIMER if wparam == REFRESH => {
            panel.notify_again();
            panel.check_sender();
            // Only needed for a new taskbar, or one with another color.
            if !panel.added.get() || panel.drawn.get().1 != light_taskbar() {
                panel.update_icon();
            }
        }
        WM_TIMER => {
            if let (Glyph::Moving(step), light) = panel.drawn.get() {
                panel.draw_icon(Glyph::Moving((step + 1) % STEPS), light);
            }
        }
        // SAFETY: Windows made this for the message.
        WM_COPYDATA => match unsafe { (lparam as *const COPYDATASTRUCT).as_ref() } {
            Some(data) => return panel.receive(wparam as HWND, data).into(),
            None => return 0,
        },
        WM_ACTIVATE if wparam & 0xffff == WA_INACTIVE as usize => panel.hide(),
        WM_KEYDOWN if wparam == usize::from(VK_ESCAPE) => panel.hide(),
        WM_CLOSE => panel.hide(),
        WM_MOUSEMOVE => panel.mouse(panel.spot(lparam)),
        WM_MOUSELEAVE => panel.mouse(None),
        // The cursor is set when the mouse moves.
        WM_SETCURSOR => return 1,
        WM_LBUTTONUP => {
            if let Some(spot) = panel.spot(lparam) {
                panel.click(spot);
            }
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => panel.paint(),
        STOP => unsafe {
            if panel.added.replace(false) {
                Shell_NotifyIconW(NIM_DELETE, &panel.data());
            }
            DestroyWindow(window);
        },
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ if message == panel.taskbar => {
            panel.added.set(false);
            panel.update_icon();
        }
        _ => return other(),
    }
    0
}

/// Copies text into a field of a fixed size, which keeps a zero at its end.
fn copy(to: &mut [u16], text: &str) {
    to.fill(0);
    let room = to.len() - 1;
    for (to, from) in to[..room].iter_mut().zip(text.encode_utf16()) {
        *to = from;
    }
}

/// Leaves out the middle of a long path.
fn shorten(path: &str, length: usize) -> String {
    let letters: Vec<char> = path.chars().collect();
    if letters.len() <= length {
        return path.into();
    }
    let part = |letters: &[char]| letters.iter().collect::<String>();
    let end = letters.len() - (length - 11);
    format!("{}…{}", part(&letters[..10]), part(&letters[end..]))
}

fn light_taskbar() -> bool {
    let mut light = 0u32;
    let mut length = 4;
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut light).cast(),
            &mut length,
        )
    };
    found == 0 && light != 0
}

/// Sizes on a screen with this many dots per inch.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Scale(i32);

impl Scale {
    fn of(self, size: i32) -> i32 {
        size * self.0 / 96
    }

    fn rect(self, left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left: self.of(left),
            top: self.of(top),
            right: self.of(right),
            bottom: self.of(bottom),
        }
    }

    fn gear(self) -> RECT {
        self.rect(WIDTH - 42, 6, WIDTH - 10, 38)
    }

    fn card(self) -> RECT {
        self.rect(14, CARD_TOP, WIDTH - 14, CARD_TOP + CARD_HEIGHT)
    }

    /// Of the program that shares the icon.
    fn other_card(self, view: &View) -> Option<RECT> {
        let (top, height) = (view.below(), view.card.as_ref()?.height());
        Some(self.rect(14, top, WIDTH - 14, top + height))
    }
}

struct Fonts {
    scale: Scale,
    body: HFONT,
    strong: HFONT,
    symbols: HFONT,
}

impl Fonts {
    fn new(scale: Scale) -> Self {
        let font = |name: &str, size, weight| unsafe {
            CreateFontW(
                -scale.of(size),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                CLEARTYPE_QUALITY as u32,
                0,
                wide(name).as_ptr(),
            )
        };
        Self {
            scale,
            body: font("Segoe UI", 14, 400),
            strong: font("Segoe UI", 14, 600),
            symbols: font("Segoe MDL2 Assets", 16, 400),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.body, self.strong, self.symbols] {
            unsafe { DeleteObject(font) };
        }
    }
}

struct Canvas {
    dc: HDC,
    scale: Scale,
}

impl Canvas {
    fn fill(&self, rect: RECT, color: u32) {
        unsafe {
            let brush = CreateSolidBrush(color);
            FillRect(self.dc, &rect, brush);
            DeleteObject(brush);
        }
    }

    fn round(&self, rect: RECT, radius: i32, color: u32) {
        let radius = self.scale.of(radius);
        unsafe {
            let region = CreateRoundRectRgn(
                rect.left,
                rect.top,
                rect.right + 1,
                rect.bottom + 1,
                radius,
                radius,
            );
            let brush = CreateSolidBrush(color);
            FillRgn(self.dc, region, brush);
            DeleteObject(brush);
            DeleteObject(region);
        }
    }

    fn text(&self, text: &str, mut rect: RECT, font: HFONT, color: u32, how: u32) {
        let how = how | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
        unsafe {
            let old = SelectObject(self.dc, font);
            SetTextColor(self.dc, color);
            SetBkMode(self.dc, TRANSPARENT as i32);
            DrawTextW(self.dc, wide(text).as_ptr(), -1, &mut rect, how);
            SelectObject(self.dc, old);
        }
    }

    fn width(&self, text: &str, font: HFONT) -> i32 {
        let text = wide(text);
        let mut size = SIZE::default();
        unsafe {
            let old = SelectObject(self.dc, font);
            GetTextExtentPoint32W(self.dc, text.as_ptr(), text.len() as i32 - 1, &mut size);
            SelectObject(self.dc, old);
        }
        size.cx
    }

    fn draw(&self, view: &View, area: RECT, fonts: &Fonts, over: Option<Spot>) {
        let scale = self.scale;
        let status = &view.status;
        self.fill(area, BACKGROUND);
        self.fill(scale.rect(0, 0, WIDTH, BAR), TITLE);
        self.fill(scale.rect(0, 0, 4, BAR), ACCENT);
        let title = scale.rect(18, 0, WIDTH - 48, BAR);
        self.text("NearDisk", title, fonts.strong, BRIGHT, DT_LEFT);
        let gear = if over == Some(Spot::Settings) {
            self.round(scale.gear(), 8, HOVER);
            0xffffff
        } else {
            NORMAL
        };
        self.text("\u{E713}", scale.gear(), fonts.symbols, gear, DT_CENTER);

        let (short, sentence) = view.state();
        self.frame(scale.card(), over == Some(Spot::Drive));
        self.heading(CARD_TOP, &view.name(), short, view.color(), fonts);
        let row =
            |top: i32, bottom: i32| scale.rect(26, CARD_TOP + top, WIDTH - 26, CARD_TOP + bottom);
        let how = DT_LEFT | DT_PATH_ELLIPSIS;
        self.text(&view.share, row(34, 54), fonts.body, SOFT, how);
        if status.total_space > 0 {
            let free = format!("{} free", size(status.free_space));
            let mut found = format!("{} files · {}", grouped(status.files), size(status.bytes));
            if status.remaining > 0 {
                found += " so far";
            }
            self.text(&found, row(58, 80), fonts.body, NORMAL, DT_LEFT);
            self.text(&free, row(58, 80), fonts.body, NORMAL, DT_RIGHT);
        }
        let color = if view.color() == PROBLEM {
            WARNING
        } else {
            NORMAL
        };
        let how = DT_LEFT | DT_END_ELLIPSIS;
        self.text(&sentence, row(82, 104), fonts.body, color, how);

        for (i, (text, warning)) in view.lines().iter().enumerate() {
            let top = CARD_TOP + CARD_HEIGHT + 8 + i as i32 * LINE;
            let rect = scale.rect(26, top, WIDTH - 26, top + LINE);
            let color = if *warning { WARNING } else { SOFT };
            self.text(text, rect, fonts.body, color, DT_LEFT | DT_PATH_ELLIPSIS);
        }
        if let (Some(card), Some(area)) = (&view.card, scale.other_card(view)) {
            self.frame(area, over == Some(Spot::Card));
            self.heading(view.below(), &card.title, &card.state, card.color(), fonts);
            for (i, row) in card.rows.iter().enumerate() {
                let top = view.below() + 34 + i as i32 * LINE;
                let mut rect = scale.rect(26, top, WIDTH - 26, top + LINE);
                let color = if row.warning { WARNING } else { NORMAL };
                let how = DT_RIGHT | DT_END_ELLIPSIS;
                self.text(&row.right, rect, fonts.body, color, how);
                if !row.right.is_empty() {
                    rect.right -= self.width(&row.right, fonts.body) + scale.of(8);
                }
                let how = DT_LEFT | DT_END_ELLIPSIS;
                self.text(&row.left, rect, fonts.body, color, how);
            }
        }
    }

    /// The outline of a card, brighter while the mouse is on it.
    fn frame(&self, card: RECT, over: bool) {
        self.round(card, 12, if over { 0x5c5c5c } else { BORDER });
        let line = self.scale.of(1);
        let inside = RECT {
            left: card.left + line,
            top: card.top + line,
            right: card.right - line,
            bottom: card.bottom - line,
        };
        self.round(inside, 11, CARD);
    }

    /// The first row of a card: a name, and its state on the right.
    fn heading(&self, top: i32, name: &str, state: &str, color: u32, fonts: &Fonts) {
        let row = self.scale.rect(26, top + 8, WIDTH - 26, top + 31);
        let left = row.right - self.width(state, fonts.strong) - self.scale.of(20);
        let pill = RECT { left, ..row };
        self.round(pill, 10, color);
        self.text(state, pill, fonts.strong, 0xffffff, DT_CENTER);
        let right = left - self.scale.of(8);
        let how = DT_LEFT | DT_END_ELLIPSIS;
        self.text(name, RECT { right, ..row }, fonts.strong, BRIGHT, how);
    }
}

const STEPS: u8 = 3;

/// A drive with something above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    /// Waves: it is connected, and the NAS has everything.
    Fine,
    /// Waves that light up one after the other.
    Moving(u8),
    /// A cross.
    Unreachable,
    /// An exclamation mark.
    Problem,
}

impl Glyph {
    /// How bright the icon is here (0 to 1), and whether in the color of a warning.
    fn at(self, x: f64, y: f64) -> (f64, bool) {
        let line = |from, to, width| distance(x, y, from, to) <= width / 2.0;
        let dot = |center: (f64, f64), radius: f64| (x - center.0).hypot(y - center.1) <= radius;
        let drive = inside(x, y, [2.5, 17.0, 29.5, 29.0], 3.2)
            && !inside(x, y, [4.8, 19.3, 27.2, 26.7], 1.2);
        if drive || dot((24.0, 23.0), 1.55) {
            return (1.0, false);
        }
        match self {
            Self::Unreachable => {
                let cross =
                    line((11.5, 3.6), (20.5, 12.6), 2.4) || line((20.5, 3.6), (11.5, 12.6), 2.4);
                (f64::from(cross), false)
            }
            Self::Problem => {
                let mark = line((16.0, 3.0), (16.0, 8.8), 2.8) || dot((16.0, 13.0), 1.7);
                (f64::from(mark), true)
            }
            Self::Fine | Self::Moving(_) => {
                let (right, up) = (x - 16.0, 13.4 - y);
                let radius = right.hypot(up);
                // Three waves, the first of which is just a dot.
                let wave = match radius {
                    r if r <= 1.8 => 0,
                    r if up >= right.abs() * 0.85 && (r - 5.6).abs() <= 1.2 => 1,
                    r if up >= right.abs() * 0.85 && (r - 10.0).abs() <= 1.2 => 2,
                    _ => return (0.0, false),
                };
                match self {
                    Self::Moving(step) if wave > step => (0.35, false),
                    _ => (1.0, false),
                }
            }
        }
    }
}

fn inside(x: f64, y: f64, [left, top, right, bottom]: [f64; 4], radius: f64) -> bool {
    if x < left || x > right || y < top || y > bottom {
        return false;
    }
    let nearest_x = x.clamp(left + radius, right - radius);
    let nearest_y = y.clamp(top + radius, bottom - radius);
    (x - nearest_x).hypot(y - nearest_y) <= radius
}

fn distance(x: f64, y: f64, from: (f64, f64), to: (f64, f64)) -> f64 {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let along = ((x - from.0) * dx + (y - from.1) * dy) / (dx * dx + dy * dy);
    let along = along.clamp(0.0, 1.0);
    (x - from.0 - along * dx).hypot(y - from.1 - along * dy)
}

const ICON_SIZE: usize = 32;

/// Pixels with soft edges: alpha, red, green and blue, already multiplied by alpha.
fn draw_glyph(glyph: Glyph, light: bool) -> Vec<u32> {
    const SAMPLES: usize = 4;
    let normal = if light { [0x1f; 3] } else { [0xff; 3] };
    let warning = if light {
        [0xb3, 0x5a, 0x00]
    } else {
        [0xff, 0xb9, 0x4a]
    };
    let mut pixels = Vec::with_capacity(ICON_SIZE * ICON_SIZE);
    for i in 0..ICON_SIZE * ICON_SIZE {
        let (mut alpha, mut colors) = (0.0, [0.0; 3]);
        for sample in 0..SAMPLES * SAMPLES {
            let part =
                |pixel: usize, sample: usize| pixel as f64 + (sample as f64 + 0.5) / SAMPLES as f64;
            let x = part(i % ICON_SIZE, sample % SAMPLES);
            let y = part(i / ICON_SIZE, sample / SAMPLES);
            let (bright, warns) = glyph.at(x, y);
            alpha += bright * 255.0;
            for (sum, color) in colors.iter_mut().zip(if warns { warning } else { normal }) {
                *sum += bright * f64::from(color);
            }
        }
        let average = |sum: f64| (sum / (SAMPLES * SAMPLES) as f64).round() as u32;
        let [red, green, blue] = colors.map(average);
        pixels.push(average(alpha) << 24 | red << 16 | green << 8 | blue);
    }
    pixels
}

/// A picture in memory, and where its pixels are.
fn bitmap(width: i32, height: i32) -> Result<(HBITMAP, *mut u32)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = null_mut();
    let bitmap = unsafe {
        CreateDIBSection(
            null_mut(),
            &info,
            DIB_RGB_COLORS,
            &mut pixels,
            null_mut(),
            0,
        )
    };
    ensure!(
        !bitmap.is_null() && !pixels.is_null(),
        "no memory for a picture"
    );
    Ok((bitmap, pixels.cast()))
}

fn make_icon(glyph: Glyph, light: bool) -> Result<HICON> {
    let size = ICON_SIZE as i32;
    let (color, pixels) = bitmap(size, size)?;
    let drawn = draw_glyph(glyph, light);
    // SAFETY: the bitmap has exactly this many pixels.
    unsafe { std::ptr::copy_nonoverlapping(drawn.as_ptr(), pixels, drawn.len()) };
    unsafe {
        let mask = CreateBitmap(size, size, 1, 1, null());
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        DeleteObject(mask);
        DeleteObject(color);
        ensure!(!icon.is_null(), "Windows can't make the icon");
        Ok(icon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    const CARD_TEXT: &str = r#"{"title":"SteadySync","state":"Syncing",
        "tip":"SteadySync · 1,234 queued","rows":[
        {"left":"C: 1,234 queued","right":"Syncing · 3 failed","warning":true},
        {"left":"D: 0 queued","right":"Up to date","warning":false},
        {"left":"2.40 MiB/s","right":"","warning":false}]}"#;

    fn view(state: State) -> View {
        View {
            status: Status {
                state,
                letter: Some('E'),
                files: 142_310,
                bytes: 1_320_000_000_000,
                total_space: 4_000_000_000_000,
                free_space: 1_200_000_000_000,
                ..Status::default()
            },
            label: "Cloud".into(),
            share: r"\\nas\share".into(),
            ..View::default()
        }
    }

    fn views() -> Vec<(&'static str, View)> {
        let mut saving = view(State::Ready);
        saving.saving = vec![r"Video\holiday.mp4".into(), r"Documents\letter.docx".into()];
        saving.left = 13_000_000;
        let mut lost = view(State::Ready);
        lost.status.incomplete = (0..6).map(|i| format!(r"Photos\img{i}.jpg")).collect();
        let mut both = saving.clone();
        both.status.incomplete = vec![format!(r"Photos\{}\one.jpg", "long name ".repeat(12))];
        let mut backup = saving.clone();
        backup.card = Card::read(CARD_TEXT.as_bytes());
        let mut stopped = view(State::Ready);
        stopped.card = backup.card.clone().map(Card::gone);
        vec![
            ("fine", view(State::Ready)),
            ("connecting", view(State::Connecting)),
            ("saving", saving),
            ("unreachable", view(State::Offline)),
            ("lost", lost),
            ("both", both),
            ("backup", backup),
            ("stopped", stopped),
        ]
    }

    /// Writes a picture that every program can open.
    fn save(path: &Path, pixels: &[u32], width: usize) {
        let mut file = b"BM".to_vec();
        let number = |file: &mut Vec<u8>, n: u32| file.extend(n.to_le_bytes());
        for n in [54 + pixels.len() as u32 * 4, 0, 54, 40, width as u32] {
            number(&mut file, n);
        }
        let height = -((pixels.len() / width) as i32);
        for n in [height as u32, 32 << 16 | 1, 0, 0, 0, 0, 0, 0] {
            number(&mut file, n);
        }
        pixels.iter().for_each(|pixel| number(&mut file, *pixel));
        fs::write(path, file).unwrap();
    }

    #[test]
    fn says_what_is_going_on() {
        let expected = [
            ("Up to date", DONE, Glyph::Fine),
            ("Connecting", BUSY, Glyph::Moving(0)),
            ("Saving", BUSY, Glyph::Moving(0)),
            ("Unreachable", PROBLEM, Glyph::Unreachable),
            ("Not saved", PROBLEM, Glyph::Problem),
            ("Saving", BUSY, Glyph::Problem),
            // The other program's state is not that of the drive.
            ("Saving", BUSY, Glyph::Moving(0)),
            ("Up to date", DONE, Glyph::Fine),
        ];
        let views = views();
        for ((_, view), (short, color, glyph)) in views.iter().zip(expected) {
            assert_eq!((view.state().0, view.glyph()), (short, glyph));
            assert_eq!(view.color(), color, "{short}");
            assert!(view.visible() && view.tip().starts_with("Cloud (E:) · "));
        }
        assert_eq!(views[2].1.state().1, "Saving 2 files, 12 MB to go");
        // Four names, and how many more there are.
        assert_eq!(views[4].1.lines().len(), 5);
        assert!(views[5].1.tip().contains("1 file not saved completely"));
        assert!(!view(State::Off).visible());
    }

    #[test]
    fn takes_the_card_of_another_program() {
        let card = Card::read(CARD_TEXT.as_bytes()).unwrap();
        assert_eq!((&*card.title, &*card.state), ("SteadySync", "Syncing"));
        assert_eq!((card.rows.len(), card.gone), (3, false));
        assert_eq!(card.color(), BUSY);
        let done = Card::read(br#"{"title":"x","done":true}"#).unwrap();
        assert_eq!((done.color(), done.gone().color()), (DONE, PROBLEM));
        // Fields that are missing or unknown don't matter, but it needs a name.
        assert!(Card::read(br#"{"title":"x","new":1}"#).is_some());
        for wrong in [&b""[..], b"{}", b"[1]", b"\xff\xfe", br#"{"title":5}"#] {
            assert_eq!(Card::read(wrong), None);
        }
        let row = r#"{"left":"x"},"#.repeat(50);
        let long = format!(r#"{{"title":"x","rows":[{}]}}"#, row.trim_end_matches(','));
        assert_eq!(Card::read(long.as_bytes()).unwrap().rows.len(), ROWS);

        let with = |card| View {
            card: Some(card),
            ..view(State::Ready)
        };
        let shown = with(card.clone());
        assert!(
            shown
                .tip()
                .ends_with("on the NAS\nSteadySync · 1,234 queued")
        );
        assert_eq!(shown.height(), view(State::Ready).height() + 108 + 12);
        let gone = with(card.gone());
        assert_eq!(gone.card.as_ref().unwrap().state, "Not running");
        assert!(gone.tip().ends_with("SteadySync is not running"));
    }

    #[test]
    fn long_texts_fit() {
        let mut field = [7u16; 8];
        copy(&mut field, "1234567890");
        assert_eq!(field, [49, 50, 51, 52, 53, 54, 55, 0]);
        let path = format!(r"E:\{}\ünd.txt", "x".repeat(300));
        let short = shorten(&path, 50);
        assert_eq!(short.chars().count(), 50);
        assert!(short.starts_with(r"E:\xxx") && short.ends_with(r"\ünd.txt"));
        assert_eq!(shorten(r"E:\a", 50), r"E:\a");
    }

    /// With a folder in NEARDISK_PICTURES, this also saves them to look at.
    #[test]
    fn draws_every_state() {
        let folder = std::env::var_os("NEARDISK_PICTURES");
        for (name, view) in views() {
            for (dpi, over) in [
                (96, None),
                (144, Some(Spot::Settings)),
                (192, Some(Spot::Drive)),
            ] {
                let scale = Scale(dpi);
                let area = scale.rect(0, 0, WIDTH, view.height());
                let (bitmap, pixels) = bitmap(area.right, area.bottom).unwrap();
                let count = (area.right * area.bottom) as usize;
                let drawn = unsafe {
                    let dc = CreateCompatibleDC(null_mut());
                    let old = SelectObject(dc, bitmap);
                    Canvas { dc, scale }.draw(&view, area, &Fonts::new(scale), over);
                    GdiFlush();
                    let drawn = std::slice::from_raw_parts(pixels, count).to_vec();
                    SelectObject(dc, old);
                    DeleteDC(dc);
                    DeleteObject(bitmap);
                    drawn
                };
                let bright = drawn.iter().filter(|&&p| p & 0xff > 0xb0).count();
                assert!(bright > 200, "{name}: {bright}");
                if let Some(folder) = &folder {
                    let file = Path::new(folder).join(format!("{name}-{dpi}.bmp"));
                    save(&file, &drawn, area.right as usize);
                }
            }
        }
        for light in [false, true] {
            let steps = (0..STEPS).map(Glyph::Moving);
            let all = [Glyph::Fine, Glyph::Unreachable, Glyph::Problem];
            for (i, glyph) in all.into_iter().chain(steps).enumerate() {
                let pixels = draw_glyph(glyph, light);
                let (seen, clear) = (
                    pixels.iter().filter(|&&p| p >> 24 == 255).count(),
                    pixels.iter().filter(|&&p| p == 0).count(),
                );
                assert!(seen > 80 && clear > 500, "{glyph:?}: {seen} {clear}");
                unsafe { DestroyIcon(make_icon(glyph, light).unwrap()) };
                if let Some(folder) = &folder {
                    let file = Path::new(folder).join(format!("icon-{light}-{i}.bmp"));
                    save(&file, &pixels, ICON_SIZE);
                }
            }
        }
    }
}
