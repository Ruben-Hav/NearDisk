//! The settings window: connect a NAS folder, and see how the drive is doing.
#![windows_subsystem = "windows"]

use eframe::egui::{
    self, Align, Button, Color32, ComboBox, CornerRadius, FontData, FontDefinitions, FontFamily,
    Label, Layout, Margin, ProgressBar, RichText, TextEdit, Theme, Ui, Vec2,
};
use neardisk::{
    VERSION,
    config::Config,
    instance_name,
    nas::{Nas, explain},
    signin::{saved_user, server, sign_in},
    status::{State, Status, grouped, size},
    win,
};
use std::{
    os::windows::process::CommandExt,
    process::Command,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::ERROR_LOGON_FAILURE,
    Storage::FileSystem::GetLogicalDrives,
    System::Threading::CREATE_NO_WINDOW,
    UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow},
};

const TITLE: &str = "NearDisk";
const ACCENT: Color32 = Color32::from_rgb(20, 104, 222);
const GOOD: Color32 = Color32::from_rgb(34, 160, 92);
const WARN: Color32 = Color32::from_rgb(214, 138, 20);
const BAD: Color32 = Color32::from_rgb(208, 62, 56);

fn main() -> eframe::Result {
    // Show the window that is already open instead of a second one.
    let instance = win::single_instance(&(instance_name() + "-Settings"));
    if matches!(instance, Ok(None)) {
        unsafe {
            let window = FindWindowW(std::ptr::null(), win::wide(TITLE).as_ptr());
            SetForegroundWindow(window);
        }
        return Ok(());
    }
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/neardisk.png"))
        .expect("the built-in icon is valid");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_icon(icon)
            .with_inner_size([440.0, 656.0])
            .with_resizable(false)
            .with_maximize_button(false),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(TITLE, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// The outcome of trying to connect: the settings that worked, or what went wrong.
type Outcome = Result<Config, Problem>;

struct Problem {
    text: String,
    sign_in: bool,
}

struct App {
    form: Config,
    saved: Option<Config>,
    /// Whether the fields for signing in are open.
    sign_in: bool,
    user: String,
    password: String,
    /// The user name that Windows remembers for this NAS.
    signed_in: Option<String>,
    status: Status,
    running: bool,
    problem: Option<String>,
    connecting: Option<mpsc::Receiver<Outcome>>,
    next_poll: Instant,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        style(&cc.egui_ctx);
        let saved = Config::load().ok();
        let mut form = saved.clone().unwrap_or_default();
        if saved.is_none() {
            let free = free_letters();
            if !free.contains(&form.letter) {
                form.letter = free.last().copied().unwrap_or(form.letter);
            }
        }
        Self {
            form,
            saved,
            sign_in: false,
            user: String::new(),
            password: String::new(),
            signed_in: None,
            status: Status::default(),
            running: false,
            problem: None,
            connecting: None,
            next_poll: Instant::now(),
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if Instant::now() >= self.next_poll {
            self.next_poll = Instant::now() + Duration::from_millis(500);
            self.running = win::is_running(&instance_name());
            if let Some(status) = Status::load() {
                self.status = status;
            }
            let own_name = self.status.own_name.iter().map(String::as_str);
            let is_saved = self.saved.as_ref().map(|c| &c.share) == Some(&self.form.share);
            self.signed_in = own_name
                .filter(|_| is_saved)
                .chain([server(&self.form.share)])
                .filter_map(saved_user)
                .find(|user| !user.is_empty());
        }
        if let Some(outcome) = self.connecting.as_ref().and_then(|c| c.try_recv().ok()) {
            self.connecting = None;
            match outcome {
                Ok(config) => {
                    self.close_sign_in();
                    self.apply(config);
                }
                Err(problem) => {
                    if problem.sign_in && !self.sign_in {
                        self.open_sign_in();
                    }
                    self.problem = Some(problem.text);
                }
            }
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.problem = None;
        let config = match self.form.clone().checked() {
            Ok(config) => config,
            Err(error) => return self.problem = Some(error.to_string()),
        };
        self.form = config.clone();
        let (user, password) = if self.sign_in {
            (self.user.trim().to_string(), self.password.clone())
        } else {
            Default::default()
        };
        let (send, receive) = mpsc::channel();
        self.connecting = Some(receive);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = send.send(try_connect(config, &user, &password));
            ctx.request_repaint();
        });
    }

    fn open_sign_in(&mut self) {
        self.sign_in = true;
        self.user = self.signed_in.clone().unwrap_or_default();
    }

    fn close_sign_in(&mut self) {
        self.sign_in = false;
        self.password.clear();
        // Show right away who is signed in now.
        self.next_poll = Instant::now();
    }

    /// Saves the settings and makes sure the background app picks them up.
    fn apply(&mut self, mut config: Config) {
        config.enabled = true;
        self.save(config);
        if !win::is_running(&instance_name()) {
            self.start();
        }
    }

    fn save(&mut self, config: Config) {
        match config.save() {
            Ok(()) => {
                self.form = config.clone();
                self.saved = Some(config);
                self.status = Status::default();
            }
            Err(error) => self.problem = Some(format!("{error:#}")),
        }
    }

    fn start(&mut self) {
        // The installer's task has the rights to make the drive visible to every program.
        let task = Command::new("schtasks")
            .args(["/run", "/tn", "NearDisk"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if task.is_ok_and(|output| output.status.success()) {
            return;
        }
        let direct = std::env::current_exe()
            .map(|path| path.with_file_name("neardisk.exe"))
            .and_then(|path| Command::new(path).spawn());
        if direct.is_err() {
            self.problem = Some("NearDisk couldn't start. Install it again.".into());
        }
    }

    fn header(&self, ui: &mut Ui) {
        let drive = self.saved.as_ref();
        let name = drive.map_or(TITLE.into(), |d| format!("{} ({}:)", d.label, d.letter));
        let state = if self.saved.is_none() {
            State::Setup
        } else if !self.running {
            State::Off
        } else if self.status.state == State::Setup {
            // The background app hasn't reported on the new settings yet.
            State::Connecting
        } else {
            self.status.state
        };
        let (color, title) = match state {
            State::Setup => (ACCENT, "Connect your NAS to get started".to_string()),
            State::Off => (Color32::GRAY, format!("{name} is off")),
            State::Connecting => (WARN, "Connecting…".into()),
            State::Ready => (GOOD, format!("{name} is ready")),
            State::Offline => (WARN, "Your NAS can't be reached".into()),
            State::Error => (BAD, "The drive couldn't start".into()),
        };
        ui.horizontal(|ui| {
            ui.set_min_height(28.0);
            let (dot, _) = ui.allocate_exact_size(Vec2::new(14.0, 28.0), egui::Sense::hover());
            ui.painter().circle_filled(dot.center(), 5.0, color);
            ui.label(RichText::new(title).size(19.0).strong());
        });
        ui.add_space(2.0);
        let status = &self.status;
        let found = format!("{} files, {}", grouped(status.files), size(status.bytes));
        match state {
            State::Ready if status.remaining > 0 => {
                let folders = status.folders.max(1) as f32;
                let done = 1.0 - status.remaining as f32 / folders;
                ui.label(format!(
                    "You can use it now. Indexing the rest: {found} so far."
                ));
                ui.add_space(6.0);
                ui.add(ProgressBar::new(done).desired_height(6.0).fill(ACCENT));
            }
            State::Ready => {
                let free = size(status.free_space);
                ui.label(format!("{found}. {free} free."));
            }
            State::Offline => {
                ui.label("You can still see your folders. Files open again once it's back.");
            }
            State::Error => {
                ui.label(&status.message);
            }
            State::Setup => {
                ui.label("It gets its own drive letter and works like a local drive.");
            }
            State::Off => {
                ui.label("Your files on the NAS are not affected.");
            }
            State::Connecting => {
                ui.label("This takes a few seconds.");
            }
        }
        if let Some(file) = status.incomplete.first() {
            let letter = status.letter.unwrap_or('?');
            let more = match status.incomplete.len() - 1 {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            let text = format!("Not saved completely: {letter}:\\{file}{more}. Save it again.");
            ui.label(RichText::new(text).color(BAD));
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        field(ui, "Network folder", |ui| {
            text(ui, &mut self.form.share, r"\\nas\share", false)
        });
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(110.0);
                let mut letters = free_letters();
                letters.extend(self.saved.as_ref().map(|c| c.letter));
                letters.push(self.form.letter);
                letters.sort_unstable();
                letters.dedup();
                field(ui, "Drive letter", |ui| {
                    ui.spacing_mut().interact_size.y = 32.0;
                    ComboBox::from_id_salt("letter")
                        .width(110.0)
                        .selected_text(format!("{}:", self.form.letter))
                        .show_ui(ui, |ui| {
                            for letter in letters {
                                let name = format!("{letter}:");
                                ui.selectable_value(&mut self.form.letter, letter, name);
                            }
                        })
                        .response
                });
            });
            ui.add_space(6.0);
            ui.vertical(|ui| {
                field(ui, "Drive name", |ui| {
                    text(ui, &mut self.form.label, "NAS", false)
                });
            });
        });
        field(ui, "Keep recently used files on this PC", |ui| {
            let limit = |gb: u32| match gb {
                0 => "Off".to_string(),
                gb => format!("Up to {gb} GB"),
            };
            let mut sizes = vec![0, 5, 10, 20, 50, 100, 200, self.form.cache];
            sizes.sort_unstable();
            sizes.dedup();
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 32.0;
                let response = ComboBox::from_id_salt("cache")
                    .width(140.0)
                    .selected_text(limit(self.form.cache))
                    .show_ui(ui, |ui| {
                        for gb in sizes {
                            ui.selectable_value(&mut self.form.cache, gb, limit(gb));
                        }
                    })
                    .response;
                if self.status.cached > 0 {
                    ui.weak(format!("{} in use", size(self.status.cached)));
                }
                response
            })
            .inner
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.form.thumbnails, "Keep all thumbnails on this PC");
            if self.form.thumbnails && self.status.kept > 0 {
                let mut state = size(self.status.kept);
                if self.status.thumbnails > 0 {
                    state += &format!(", {} left", grouped(self.status.thumbnails));
                }
                ui.weak(state);
            }
        });
        ui.label(
            RichText::new("Reads every photo and video once, while you don't use the drive.")
                .small()
                .weak(),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.form.direct, "Rename and delete files faster");
            let saved = self.saved.as_ref().is_some_and(|saved| saved.direct);
            let ready = self.running && self.status.state == State::Ready;
            if self.form.direct && saved && ready && !self.status.direct {
                ui.weak("not connected");
            }
        });
        ui.label(
            RichText::new("Does that over its own connection instead of through Windows.")
                .small()
                .weak(),
        );
        ui.add_space(8.0);
        self.account(ui);
    }

    /// Who is signed in, or the fields for it.
    fn account(&mut self, ui: &mut Ui) {
        if self.sign_in {
            ui.columns(2, |columns| {
                text(&mut columns[0], &mut self.user, "User name", false);
                text(&mut columns[1], &mut self.password, "Password", true);
            });
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Windows keeps the password in Credential Manager.")
                        .small()
                        .weak(),
                );
                let cancel = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled(self.connecting.is_none(), Button::new("Cancel").small())
                });
                if cancel.inner.clicked() {
                    self.problem = None;
                    self.close_sign_in();
                }
            });
            return;
        }
        let needs_sign_in = self.running && self.status.needs_sign_in;
        if needs_sign_in {
            ui.label(
                "The drive can be slow while other programs copy to your NAS. \
                 Sign in once to give it its own connection.",
            );
            ui.add_space(2.0);
        }
        let user = self.signed_in.as_ref().filter(|_| !needs_sign_in);
        let clicked = ui.horizontal(|ui| match user {
            Some(user) => {
                let change = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let change = ui.add(Button::new("Change")).clicked();
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(Label::new(format!("Signed in as {user}")).truncate());
                    });
                    change
                });
                change.inner
            }
            None => ui.add(Button::new("Sign in")).clicked(),
        });
        if clicked.inner {
            self.open_sign_in();
        }
    }

    fn actions(&mut self, ui: &mut Ui) {
        let on = self.saved.as_ref().is_some_and(|c| c.enabled) && self.running;
        let same = self.saved.as_ref() == Some(&self.form);
        let unchanged = same && !self.sign_in;
        ui.horizontal(|ui| {
            if self.connecting.is_some() {
                ui.add_enabled(false, primary("Connecting…"));
                ui.spinner();
                return;
            }
            if on && unchanged {
                if ui.add(primary("Open drive")).clicked() {
                    let _ = Command::new("explorer")
                        .arg(format!("{}:\\", self.form.letter))
                        .spawn();
                }
            } else {
                let name = match &self.saved {
                    Some(_) if unchanged => "Turn on",
                    Some(_) if same => "Sign in",
                    Some(_) => "Save",
                    None => "Connect",
                };
                let complete = !self.sign_in || !self.user.trim().is_empty();
                if ui.add_enabled(complete, primary(name)).clicked() {
                    self.connect(&ui.ctx().clone());
                }
            }
            if on
                && ui
                    .add(Button::new("Turn off").min_size(Vec2::new(90.0, 34.0)))
                    .clicked()
                && let Some(mut config) = self.saved.clone()
            {
                config.enabled = false;
                self.save(config);
            }
        });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let frame = egui::Frame::central_panel(ui.style()).inner_margin(Margin::same(24));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            self.header(ui);
            ui.add_space(14.0);
            ui.separator();
            ui.add_space(12.0);
            self.settings(ui);
            ui.add_space(16.0);
            self.actions(ui);
            if let Some(problem) = &self.problem {
                ui.add_space(10.0);
                ui.colored_label(BAD, problem);
            }
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.style_mut().override_text_style = Some(egui::TextStyle::Small);
                    ui.weak(format!("NearDisk {VERSION}. Uses "));
                    ui.hyperlink_to(
                        "WinFsp - Windows File System Proxy",
                        "https://github.com/winfsp/winfsp",
                    );
                    ui.weak(", Copyright (C) Bill Zissimopoulos.");
                });
            });
        });
    }
}

fn try_connect(config: Config, user: &str, password: &str) -> Outcome {
    let nas = Nas::new(&config.share);
    if !nas.reachable(Duration::from_secs(5)) {
        return Err(Problem {
            text: "The NAS can't be reached. Check that it's on and the name is right.".into(),
            sign_in: false,
        });
    }
    let signed_in = if user.is_empty() {
        Ok(())
    } else {
        sign_in(&config.share, user, password)
    };
    signed_in
        .and_then(|()| nas.list("").map(|_| ()))
        .map_err(|error| Problem {
            text: explain(&error),
            sign_in: error.raw_os_error() == Some(ERROR_LOGON_FAILURE as i32),
        })?;
    Ok(config)
}

fn free_letters() -> Vec<char> {
    let used = unsafe { GetLogicalDrives() };
    ('D'..='Z')
        .filter(|&letter| used & (1 << (letter as u32 - 'A' as u32)) == 0)
        .collect()
}

fn field(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui) -> egui::Response) {
    let label = ui.label(RichText::new(name).strong());
    ui.add_space(-2.0);
    add(ui).labelled_by(label.id);
    ui.add_space(8.0);
}

fn text(ui: &mut Ui, value: &mut String, hint: &'static str, password: bool) -> egui::Response {
    ui.add(
        TextEdit::singleline(value)
            .hint_text(hint)
            .password(password)
            .margin(Margin::symmetric(10, 7))
            .desired_width(f32::INFINITY),
    )
}

fn primary(name: &str) -> Button<'_> {
    Button::new(RichText::new(name).color(Color32::WHITE).strong())
        .fill(ACCENT)
        .min_size(Vec2::new(120.0, 34.0))
}

/// Windows' own font, and colors that follow its light or dark mode.
fn style(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let windows = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    if let Ok(data) = std::fs::read(format!(r"{windows}\Fonts\segoeui.ttf")) {
        let data = Arc::new(FontData::from_owned(data));
        fonts.font_data.insert("segoe".into(), data);
        let family = fonts.families.entry(FontFamily::Proportional).or_default();
        family.insert(0, "segoe".into());
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::ThemePreference::System);
    for theme in [Theme::Light, Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            for (text, font) in &mut style.text_styles {
                font.size = if *text == egui::TextStyle::Small {
                    12.0
                } else {
                    14.5
                };
            }
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
            style.spacing.button_padding = Vec2::new(12.0, 6.0);
            let visuals = &mut style.visuals;
            visuals.hyperlink_color = ACCENT;
            visuals.selection.bg_fill = ACCENT.gamma_multiply(0.4);
            let widgets = &mut visuals.widgets;
            for look in [
                &mut widgets.inactive,
                &mut widgets.hovered,
                &mut widgets.active,
                &mut widgets.open,
            ] {
                look.corner_radius = CornerRadius::same(6);
                look.expansion = 0.0;
            }
            let (panel, border) = if theme == Theme::Light {
                (Color32::from_gray(250), Color32::from_gray(205))
            } else {
                (Color32::from_gray(32), Color32::from_gray(72))
            };
            visuals.panel_fill = panel;
            widgets.inactive.bg_stroke = egui::Stroke::new(1.0, border);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_easy_to_read() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(123456), "123,456");
        assert_eq!(size(12), "12 bytes");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(1000 * 1024 * 1024), "1.0 GB");
        assert_eq!(size(396_150_240_526), "369 GB");
    }
}
