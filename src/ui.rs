use crate::{
    config::{
        self, MAX_POLL_INTERVAL_SECONDS, MIN_POLL_INTERVAL_SECONDS, NAME, Settings, VERSION, wide,
    },
    emulator,
    update::{self, Check, Release, Staged, Startup},
    worker::{Status, Worker},
};
use std::{
    cell::RefCell,
    fs, io,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::mpsc::{self, Receiver, Sender},
    thread,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
        RECT, WPARAM,
    },
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{
        Controls::{DRAWITEMSTRUCT, ODS_FOCUS},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

const CLASS: &str = "RetroPresence.Native.Dashboard";
const MUTEX: &str = "Local\\RetroPresence.Native.Singleton";
const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW: u32 = WM_APP + 2;
const WM_QUIT_APP: u32 = WM_APP + 3;
const WM_UPDATE_RESULT: u32 = WM_APP + 4;
const TIMER: usize = 1;
const STATUS: usize = 100;
const BEHAVIOR: usize = 101;
const LOGS: usize = 102;
const ABOUT: usize = 103;
const EMULATORS: usize = 104;
const CONNECT: usize = 110;
const EXIT: usize = 111;
const GAME_LINK: usize = 112;
const SAVE: usize = 113;
const KEY_LINK: usize = 114;
const REPO_LINK: usize = 115;
const OPEN_LOGS: usize = 116;
const LOCAL_TOGGLE: usize = 117;
const LOCAL_SAVE: usize = 118;
const CHECK_UPDATES: usize = 119;
const USERNAME: usize = 200;
const KEY: usize = 201;
const INTERVAL: usize = 202;
const TIMEOUT: usize = 203;
const LOG_TEXT: usize = 204;
const DUCK_LOG: usize = 205;
const PCSX2_LOG: usize = 206;
const FIRST_CHECK: usize = 300;
const TRAY_OPEN: u32 = 2010;
const TRAY_EXIT: u32 = 2011;
const TRAY_TOGGLE: u32 = 2012;

const BG: u32 = rgb(16, 21, 30);
const NAV: u32 = rgb(21, 28, 40);
const PANEL: u32 = rgb(25, 34, 49);
const LINE: u32 = rgb(43, 53, 70);
const TEXT: u32 = rgb(241, 245, 251);
const MUTED: u32 = rgb(180, 193, 210);
const AMBER: u32 = rgb(239, 183, 91);
const GREEN: u32 = rgb(117, 214, 160);

const CHECK_LABELS: [&str; 8] = [
    "Achievement counter",
    "Total playtime timer",
    "Console in activity title",
    "Hide game type prefix",
    "RetroAchievements profile link",
    "RetroAchievements game link",
    "Use RA developer titles",
    "Link to created sets during development",
];

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | g << 8 | b << 16
}

thread_local! {
    static APP: RefCell<Option<Dashboard>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Status,
    Behavior,
    Logs,
    About,
    Emulators,
}

struct Control {
    id: usize,
    hwnd: HWND,
    page: Option<Page>,
}

enum UpdateResult {
    Checked(io::Result<Check>),
    Prepared(io::Result<Staged>),
}

enum UpdateNotice {
    Offer(Release),
    Failed(String),
}

struct Dashboard {
    hwnd: HWND,
    icon: HICON,
    instance: HINSTANCE,
    body: HFONT,
    title: HFONT,
    section: HFONT,
    mono: HFONT,
    background: HBRUSH,
    controls: Vec<Control>,
    settings: Settings,
    worker: Worker,
    config_path: PathBuf,
    log_path: PathBuf,
    current_page: Page,
    running: bool,
    snapshot: Status,
    message: String,
    tray_registered: bool,
    taskbar_created: u32,
    update_sender: Sender<UpdateResult>,
    update_receiver: Receiver<UpdateResult>,
    update_busy: bool,
    manual_check: bool,
    update_text: String,
}

impl Dashboard {
    fn new(instance: HINSTANCE) -> Self {
        let directory = config::data_dir();
        let config_path = directory.join("config.json");
        let log_path = directory.join("logs").join("retropresence.log");
        let (settings, message) = match Settings::load(&config_path) {
            Ok(settings) => (settings, String::new()),
            Err(_) => (
                Settings::default(),
                "Saved settings could not be read. Check the config before replacing it.".into(),
            ),
        };
        let worker = Worker::new(log_path.clone());
        let (update_sender, update_receiver) = mpsc::channel();
        let running = settings.configured() && settings.auto_connect;
        if running {
            worker.connect(settings.clone());
        }
        unsafe {
            let app_icon = LoadIconW(instance, 1usize as *const u16);
            Self {
                hwnd: null_mut(),
                icon: if app_icon.is_null() {
                    LoadIconW(null_mut(), IDI_APPLICATION)
                } else {
                    app_icon
                },
                instance,
                body: make_font(16, FW_NORMAL, "Segoe UI"),
                title: make_font(32, FW_BOLD, "Segoe UI"),
                section: make_font(21, FW_SEMIBOLD, "Segoe UI"),
                mono: make_font(15, FW_NORMAL, "Consolas"),
                background: CreateSolidBrush(BG),
                controls: Vec::new(),
                settings,
                worker,
                config_path,
                log_path,
                current_page: Page::Status,
                running,
                snapshot: Status::default(),
                message,
                tray_registered: false,
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                update_sender,
                update_receiver,
                update_busy: false,
                manual_check: false,
                update_text: String::new(),
            }
        }
    }

    unsafe fn add(&mut self, id: usize, class: &str, title: &str, style: u32, page: Option<Page>) {
        unsafe {
            let window = CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(title).as_ptr(),
                WS_CHILD | WS_TABSTOP | style,
                0,
                0,
                5,
                5,
                self.hwnd,
                id as HMENU,
                self.instance,
                null(),
            );
            SendMessageW(window, WM_SETFONT, self.body as WPARAM, 0);
            self.controls.push(Control {
                id,
                hwnd: window,
                page,
            });
        }
    }

    unsafe fn create_children(&mut self) {
        unsafe {
            for (id, label) in [
                (STATUS, "Status"),
                (BEHAVIOR, "Behavior"),
                (LOGS, "Logs"),
                (ABOUT, "About"),
                (EMULATORS, "Emulators"),
                (EXIT, "Exit App"),
            ] {
                self.add(id, "BUTTON", label, BS_OWNERDRAW as u32, None);
            }
            self.add(
                CONNECT,
                "BUTTON",
                "Connect",
                BS_OWNERDRAW as u32,
                Some(Page::Status),
            );
            self.add(
                GAME_LINK,
                "BUTTON",
                "View game on RA",
                BS_OWNERDRAW as u32,
                Some(Page::Status),
            );
            self.add(
                USERNAME,
                "EDIT",
                &self.settings.username.clone(),
                WS_BORDER | ES_AUTOHSCROLL as u32,
                Some(Page::Status),
            );
            self.add(
                KEY,
                "EDIT",
                "",
                WS_BORDER | ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32,
                Some(Page::Status),
            );
            self.add(
                INTERVAL,
                "EDIT",
                &self.settings.interval.to_string(),
                WS_BORDER | ES_NUMBER as u32,
                Some(Page::Behavior),
            );
            self.add(
                TIMEOUT,
                "EDIT",
                &self.settings.timeout.to_string(),
                WS_BORDER | ES_NUMBER as u32,
                Some(Page::Behavior),
            );
            self.add(
                SAVE,
                "BUTTON",
                "Save settings",
                BS_OWNERDRAW as u32,
                Some(Page::Behavior),
            );
            for (index, text) in CHECK_LABELS.iter().enumerate() {
                self.add(
                    FIRST_CHECK + index,
                    "BUTTON",
                    text,
                    BS_OWNERDRAW as u32,
                    Some(Page::Behavior),
                );
            }
            self.add(
                LOG_TEXT,
                "EDIT",
                "",
                WS_BORDER
                    | WS_VSCROLL
                    | ES_MULTILINE as u32
                    | ES_READONLY as u32
                    | ES_AUTOVSCROLL as u32,
                Some(Page::Logs),
            );
            SendMessageW(self.control(LOG_TEXT), WM_SETFONT, self.mono as WPARAM, 0);
            self.add(
                OPEN_LOGS,
                "BUTTON",
                "Open log folder",
                BS_OWNERDRAW as u32,
                Some(Page::Logs),
            );
            self.add(
                LOCAL_TOGGLE,
                "BUTTON",
                "Use local emulator activity",
                BS_OWNERDRAW as u32,
                Some(Page::Emulators),
            );
            for (id, path) in [
                (DUCK_LOG, self.settings.duckstation_log.clone()),
                (PCSX2_LOG, self.settings.pcsx2_log.clone()),
            ] {
                self.add(
                    id,
                    "EDIT",
                    &path.to_string_lossy(),
                    WS_BORDER | ES_AUTOHSCROLL as u32,
                    Some(Page::Emulators),
                );
            }
            self.add(
                LOCAL_SAVE,
                "BUTTON",
                "Save settings",
                BS_OWNERDRAW as u32,
                Some(Page::Emulators),
            );
            self.add(
                KEY_LINK,
                "BUTTON",
                "Get a RetroAchievements key",
                BS_OWNERDRAW as u32,
                Some(Page::About),
            );
            self.add(
                REPO_LINK,
                "BUTTON",
                "RetroPresence on GitHub",
                BS_OWNERDRAW as u32,
                Some(Page::About),
            );
            self.add(
                CHECK_UPDATES,
                "BUTTON",
                "Check for Updates",
                BS_OWNERDRAW as u32,
                Some(Page::About),
            );
            self.refresh_button();
            self.layout();
        }
    }

    fn control(&self, id: usize) -> HWND {
        self.controls
            .iter()
            .find(|child| child.id == id)
            .map_or(null_mut(), |child| child.hwnd)
    }

    fn rect(&self) -> RECT {
        let mut bounds = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut bounds);
        }
        bounds
    }

    fn layout(&self) {
        let size = self.rect();
        let w = size.right;
        let h = size.bottom;
        for child in &self.controls {
            let id = child.id;
            let visible = child.page.is_none_or(|page| page == self.current_page)
                && (id != GAME_LINK || self.snapshot.game_id.is_some());
            let left = 207;
            let inner = w - left - 28;
            let columns = (inner - 58) / 2;
            let (x, y, cx, cy) = match id {
                STATUS..=EMULATORS => {
                    let row = match id {
                        EMULATORS => 2,
                        LOGS => 3,
                        ABOUT => 4,
                        _ => (id - STATUS) as i32,
                    };
                    (14, 88 + row * 47, 155, 39)
                }
                EXIT => (w - 139, h - 58, 111, 36),
                CONNECT => (left, h - 58, 126, 36),
                GAME_LINK => (left + 144, h - 58, 155, 36),
                USERNAME => (left + 17, 418, columns, 32),
                KEY => (left + 29 + columns, 418, columns, 32),
                INTERVAL => (left + 17, 150, 110, 32),
                TIMEOUT => (left + inner / 2 + 4, 150, 110, 32),
                SAVE | LOCAL_SAVE => (left, h - 58, 125, 36),
                LOCAL_TOGGLE => (left + 16, 121, inner - 32, 38),
                DUCK_LOG => (left + 16, 243, inner - 32, 32),
                PCSX2_LOG => (left + 16, 311, inner - 32, 32),
                LOG_TEXT => (left, 99, inner, h - 186),
                OPEN_LOGS => (left, h - 71, 132, 34),
                KEY_LINK => (left + 18, 212, 247, 36),
                REPO_LINK => (left + 18, 258, 247, 36),
                CHECK_UPDATES => (left + 18, 304, 247, 36),
                FIRST_CHECK..=307 => {
                    let pos = (id - FIRST_CHECK) as i32;
                    let col = pos % 2;
                    (
                        left + 16 + col * (inner / 2 - 4),
                        225 + 46 * (pos / 2),
                        inner / 2 - 19,
                        36,
                    )
                }
                _ => (0, 0, 0, 0),
            };
            unsafe {
                SetWindowPos(
                    child.hwnd,
                    null_mut(),
                    x,
                    y,
                    cx.max(10),
                    cy.max(10),
                    SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | if visible {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        },
                );
            }
        }
        self.repaint();
    }

    fn repaint(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    fn run_update_task(&self, task: impl FnOnce() -> UpdateResult + Send + 'static) {
        let sender = self.update_sender.clone();
        let window = self.hwnd as usize;
        thread::spawn(move || {
            if sender.send(task()).is_ok() {
                unsafe {
                    PostMessageW(window as HWND, WM_UPDATE_RESULT, 0, 0);
                }
            }
        });
    }

    fn check_updates(&mut self, manual: bool) {
        self.manual_check |= manual;
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        if manual {
            self.update_text = "Checking GitHub for updates…".into();
            self.repaint();
        }
        self.run_update_task(|| UpdateResult::Checked(update::check()));
    }

    fn prepare_update(&mut self, release: Release) {
        self.update_text = format!("Downloading RetroPresence {}…", release.tag);
        self.repaint();
        self.run_update_task(move || UpdateResult::Prepared(update::prepare(&release)));
    }

    fn apply_update_result(&mut self) -> Option<UpdateNotice> {
        let result = self.update_receiver.try_recv().ok()?;
        self.update_busy = false;
        match result {
            UpdateResult::Checked(Ok(Check::Available(release))) => {
                self.update_busy = true;
                self.manual_check = false;
                self.update_text = format!("RetroPresence {} is available.", release.tag);
                self.repaint();
                return Some(UpdateNotice::Offer(release));
            }
            UpdateResult::Checked(result) => {
                if std::mem::take(&mut self.manual_check) {
                    self.update_text = match result {
                        Ok(Check::Current) => format!("RetroPresence v{VERSION} is up to date."),
                        Ok(Check::Unpublished) => {
                            "There is no stable release on GitHub yet.".into()
                        }
                        Err(err) => format!("Could not check for updates. {err}"),
                        Ok(Check::Available(_)) => unreachable!(),
                    };
                }
            }
            UpdateResult::Prepared(result) => {
                let tray = unsafe { IsWindowVisible(self.hwnd) == 0 };
                match result.and_then(|staged| staged.launch(tray)) {
                    Ok(()) => unsafe {
                        PostMessageW(self.hwnd, WM_QUIT_APP, 0, 0);
                    },
                    Err(err) => {
                        self.update_text = format!("Could not install the update. {err}");
                        self.repaint();
                        return Some(UpdateNotice::Failed(self.update_text.clone()));
                    }
                }
            }
        }
        self.repaint();
        None
    }

    fn update(&mut self) {
        let status = self.worker.status();
        if status != self.snapshot {
            self.snapshot = status;
            self.layout();
        }
        if self.current_page == Page::Logs {
            let logs = fs::read_to_string(&self.log_path).unwrap_or_default();
            let mut start = logs.len().saturating_sub(18000);
            while !logs.is_char_boundary(start) {
                start += 1;
            }
            let display = logs[start..].replace("\n", "\r\n");
            if read_text(self.control(LOG_TEXT)) != display {
                set_text(self.control(LOG_TEXT), &display);
            }
        }
    }

    fn check(&mut self, id: usize, toggle: bool) -> bool {
        let option = match id - FIRST_CHECK {
            0 => &mut self.settings.show_achievement_progress,
            1 => &mut self.settings.show_total_playtime,
            2 => &mut self.settings.show_console_name_in_title,
            3 => &mut self.settings.strip_game_type_from_title,
            4 => &mut self.settings.show_profile_button,
            5 => &mut self.settings.show_gamepage_button,
            6 => &mut self.settings.use_retroachievements_developer_titles,
            _ => &mut self.settings.show_developer_sets_button,
        };
        if toggle {
            *option = !*option;
        }
        *option
    }

    fn refresh_button(&self) {
        set_text(
            self.control(CONNECT),
            if self.running {
                "Disconnect"
            } else {
                "Connect"
            },
        );
    }

    fn save(&mut self) -> bool {
        let mut settings = self.settings.clone();
        if self.current_page == Page::Behavior {
            let interval = read_text(self.control(INTERVAL)).parse::<u64>();
            let timeout = read_text(self.control(TIMEOUT)).parse::<u64>();
            match (interval, timeout) {
                (
                    Ok(interval @ MIN_POLL_INTERVAL_SECONDS..=MAX_POLL_INTERVAL_SECONDS),
                    Ok(timeout @ 0..=3600),
                ) if timeout == 0 || timeout >= 130 => {
                    settings.interval = interval;
                    settings.timeout = timeout;
                }
                _ => {
                    self.message = format!(
                        "Use {MIN_POLL_INTERVAL_SECONDS}–{MAX_POLL_INTERVAL_SECONDS} s for polling and 0 or 130–3600 s for inactivity."
                    );
                    self.repaint();
                    return false;
                }
            }
        } else if self.current_page == Page::Emulators {
            settings.duckstation_log = PathBuf::from(read_text(self.control(DUCK_LOG)).trim());
            settings.pcsx2_log = PathBuf::from(read_text(self.control(PCSX2_LOG)).trim());
            if [&settings.duckstation_log, &settings.pcsx2_log]
                .into_iter()
                .any(|path| !path.as_os_str().is_empty() && !emulator::is_local_path(path))
            {
                self.message =
                    "Enter a full local path to a log file or folder, or leave it blank.".into();
                self.repaint();
                return false;
            }
        } else {
            settings.username = read_text(self.control(USERNAME));
            let new_key = read_text(self.control(KEY));
            if !new_key.trim().is_empty() {
                settings.apikey = new_key;
            }
        }
        settings.normalize();
        if self.current_page == Page::Status && !settings.configured() {
            self.message = "Enter your RetroAchievements username and Web API key.".into();
            self.repaint();
            return false;
        }
        match settings.save(&self.config_path) {
            Ok(()) => {
                self.settings = settings;
                if self.current_page == Page::Status {
                    set_text(self.control(KEY), "");
                }
                self.message = "Settings saved.".into();
                self.repaint();
                true
            }
            Err(_) => {
                self.message = "Unable to save settings next to the executable.".into();
                self.repaint();
                false
            }
        }
    }

    fn toggle_connection(&mut self) {
        if self.running {
            self.worker.disconnect();
            self.running = false;
            self.message.clear();
        } else if self.save() {
            self.worker.connect(self.settings.clone());
            self.running = true;
            self.message.clear();
        }
        self.refresh_button();
    }

    fn select_page(&mut self, page: Page) {
        self.current_page = page;
        self.message.clear();
        self.layout();
        self.update();
    }

    unsafe fn show(&mut self) {
        unsafe {
            ShowWindow(self.hwnd, SW_RESTORE);
            SetForegroundWindow(self.hwnd);
            SetTimer(self.hwnd, TIMER, 500, None);
        }
        self.update();
    }

    unsafe fn tray(&mut self, op: u32) {
        unsafe {
            let mut icon = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: WM_TRAY,
                hIcon: self.icon,
                ..Default::default()
            };
            icon.szTip[..NAME.len()].copy_from_slice(&wide(NAME)[..NAME.len()]);
            let ok = Shell_NotifyIconW(op, &icon);
            self.tray_registered = op != NIM_DELETE && ok != 0;
        }
    }

    unsafe fn tray_menu(&mut self) {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            AppendMenuW(
                menu,
                MF_STRING,
                TRAY_OPEN as usize,
                wide("Open Settings").as_ptr(),
            );
            AppendMenuW(
                menu,
                MF_STRING,
                TRAY_TOGGLE as usize,
                wide(if self.running {
                    "Disconnect"
                } else {
                    "Connect"
                })
                .as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(
                menu,
                MF_STRING,
                TRAY_EXIT as usize,
                wide("Exit RetroPresence").as_ptr(),
            );
            let mut mouse = POINT::default();
            GetCursorPos(&mut mouse);
            SetForegroundWindow(self.hwnd);
            let action = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                mouse.x,
                mouse.y,
                0,
                self.hwnd,
                null(),
            ) as u32;
            DestroyMenu(menu);
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            match action {
                TRAY_OPEN => self.show(),
                TRAY_TOGGLE if self.running => self.toggle_connection(),
                TRAY_TOGGLE if self.settings.configured() => {
                    self.worker.connect(self.settings.clone());
                    self.running = true;
                    self.refresh_button();
                }
                TRAY_TOGGLE => self.show(),
                TRAY_EXIT => {
                    PostMessageW(self.hwnd, WM_QUIT_APP, 0, 0);
                }
                _ => {}
            }
        }
    }

    fn draw(&self, dc: HDC) {
        let rect = self.rect();
        let w = rect.right;
        let h = rect.bottom;
        let left = 207;
        let inner = w - left - 28;
        fill(dc, rect, BG);
        fill(dc, area(0, 0, 183, h), NAV);
        fill(dc, area(182, 0, 1, h), LINE);
        text(
            dc,
            "RetroPresence",
            area(19, 21, 153, 28),
            self.section,
            TEXT,
            DT_SINGLELINE,
        );
        fill(dc, area(19, 56, 25, 3), AMBER);
        text(
            dc,
            &format!("v{VERSION}"),
            area(20, h - 40, 142, 22),
            self.body,
            MUTED,
            DT_SINGLELINE,
        );

        let (title, tagline) = match self.current_page {
            Page::Status => (
                "Status",
                "RetroAchievements activity in Discord and Yapfast",
            ),
            Page::Behavior => (
                "Behavior",
                "Choose when activity updates and what it shows.",
            ),
            Page::Logs => ("Logs", "Connection changes and recent game IDs"),
            Page::About => ("About", "RetroPresence for Windows"),
            Page::Emulators => ("Emulators", "Faster activity from DuckStation and PCSX2"),
        };
        text(
            dc,
            title,
            area(left, 23, inner, 41),
            self.title,
            TEXT,
            DT_SINGLELINE,
        );
        text(
            dc,
            tagline,
            area(left + 1, 66, inner, 24),
            self.body,
            MUTED,
            DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        match self.current_page {
            Page::Status => {
                let half = (inner - 10) / 2;
                for (x, label, value, colour) in [
                    (
                        left,
                        "Discord / Yapfast",
                        self.snapshot.discord.as_str(),
                        if self.snapshot.discord == "Activity published" {
                            GREEN
                        } else {
                            MUTED
                        },
                    ),
                    (
                        left + half + 10,
                        "RetroAchievements",
                        self.snapshot.ra.as_str(),
                        if self.snapshot.ra == "Connected" {
                            GREEN
                        } else {
                            MUTED
                        },
                    ),
                ] {
                    card(dc, x, 104, half, 77);
                    text(
                        dc,
                        label,
                        area(x + 16, 116, half - 30, 21),
                        self.body,
                        MUTED,
                        DT_SINGLELINE,
                    );
                    text(
                        dc,
                        value,
                        area(x + 16, 146, half - 30, 22),
                        self.body,
                        colour,
                        DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                }
                card(dc, left, 196, inner, 143);
                let activity_heading = self.snapshot.source.map_or_else(
                    || "CURRENT ACTIVITY".to_string(),
                    |source| format!("CURRENT ACTIVITY  ·  {source}"),
                );
                text(
                    dc,
                    &activity_heading,
                    area(left + 16, 210, inner - 30, 20),
                    self.body,
                    AMBER,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    &self.snapshot.title,
                    area(left + 16, 242, inner - 30, 31),
                    self.section,
                    TEXT,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                text(
                    dc,
                    &self.snapshot.detail,
                    area(left + 16, 280, inner - 30, 22),
                    self.body,
                    MUTED,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                text(
                    dc,
                    &self.snapshot.subdetail,
                    area(left + 16, 306, inner - 30, 20),
                    self.body,
                    MUTED,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                card(dc, left, 354, inner, 124);
                text(
                    dc,
                    "RetroAchievements account",
                    area(left + 16, 365, inner - 32, 27),
                    self.section,
                    TEXT,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    "Username",
                    area(left + 17, 397, inner / 2 - 20, 20),
                    self.body,
                    MUTED,
                    DT_SINGLELINE,
                );
                let label = if self.settings.apikey.is_empty() {
                    "Web API key"
                } else {
                    "Web API key (saved · enter to replace)"
                };
                text(
                    dc,
                    label,
                    area(left + 29 + (inner - 58) / 2, 397, inner / 2 - 20, 20),
                    self.body,
                    MUTED,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
            Page::Behavior => {
                card(dc, left, 103, inner, 100);
                text(
                    dc,
                    "Poll every (seconds)",
                    area(left + 17, 119, inner / 2 - 20, 23),
                    self.body,
                    MUTED,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    "Inactive after (0 = disabled)",
                    area(left + inner / 2 + 4, 119, inner / 2 - 16, 23),
                    self.body,
                    MUTED,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                card(dc, left, 213, inner, 199);
            }
            Page::Logs => {}
            Page::Emulators => {
                card(dc, left, 103, inner, 273);
                text(
                    dc,
                    "Enable file logging in the emulator. RetroAchievements supplies progress.",
                    area(left + 16, 176, inner - 32, 45),
                    self.body,
                    MUTED,
                    DT_WORDBREAK,
                );
                text(
                    dc,
                    "DuckStation log file or folder (optional)",
                    area(left + 16, 221, inner - 32, 22),
                    self.body,
                    TEXT,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    "PCSX2 log file or folder (optional)",
                    area(left + 16, 289, inner - 32, 22),
                    self.body,
                    TEXT,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    "Leave paths blank to look in the usual folders.",
                    area(left + 16, 351, inner - 32, 22),
                    self.body,
                    MUTED,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                if self.settings.local_emulator_activity {
                    let status =
                        self.snapshot
                            .local_log_status
                            .as_deref()
                            .unwrap_or(if self.running {
                                "Save settings to start checking the emulator log."
                            } else {
                                "Save settings and connect from Status to check the emulator log."
                            });
                    text(
                        dc,
                        status,
                        area(left + 16, 391, inner - 32, 52),
                        self.body,
                        MUTED,
                        DT_WORDBREAK,
                    );
                }
            }
            Page::About => {
                card(dc, left, 103, inner, 305);
                text(
                    dc,
                    "RetroPresence",
                    area(left + 18, 120, inner - 36, 30),
                    self.section,
                    TEXT,
                    DT_SINGLELINE,
                );
                text(
                    dc,
                    "A GPL-3.0 fork of CheevoPresence by Denzi.\nRust port maintained by MercyByDegrees.",
                    area(left + 18, 158, inner - 36, 48),
                    self.body,
                    MUTED,
                    DT_WORDBREAK,
                );
                text(
                    dc,
                    &self.update_text,
                    area(left + 18, 351, inner - 36, 50),
                    self.body,
                    MUTED,
                    DT_WORDBREAK,
                );
            }
        }
        text(
            dc,
            &self.message,
            area(left, h - 85, inner, 22),
            self.body,
            AMBER,
            DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }

    fn draw_button(&mut self, item: &DRAWITEMSTRUCT) {
        let id = item.CtlID as usize;
        let page = match self.current_page {
            Page::Status => STATUS,
            Page::Behavior => BEHAVIOR,
            Page::Logs => LOGS,
            Page::About => ABOUT,
            Page::Emulators => EMULATORS,
        };
        let selected = id == page;
        let primary = (id == CONNECT && !self.running) || matches!(id, SAVE | LOCAL_SAVE);
        let behavior_check = (FIRST_CHECK..FIRST_CHECK + CHECK_LABELS.len()).contains(&id);
        let selected_check = if id == LOCAL_TOGGLE {
            self.settings.local_emulator_activity
        } else {
            behavior_check && self.check(id, false)
        };
        let mut label = read_text(item.hwndItem);
        if id == LOCAL_TOGGLE || behavior_check {
            label = format!("{}  {label}", if selected_check { "☑" } else { "☐" });
        }
        let accent = primary || selected;
        let pressed = item.itemState & 1 != 0;
        let focused = item.itemState & ODS_FOCUS != 0;
        let colour = if primary {
            if pressed { rgb(215, 154, 67) } else { AMBER }
        } else if selected || pressed {
            rgb(47, 63, 87)
        } else {
            PANEL
        };
        fill(
            item.hDC,
            item.rcItem,
            if focused || accent { AMBER } else { LINE },
        );
        let rect = RECT {
            left: item.rcItem.left + 1,
            right: item.rcItem.right - 1,
            top: item.rcItem.top + 1,
            bottom: item.rcItem.bottom - 1,
        };
        fill(item.hDC, rect, colour);
        text(
            item.hDC,
            &label,
            area(
                rect.left + 10,
                rect.top,
                rect.right - rect.left - 19,
                rect.bottom - rect.top,
            ),
            self.body,
            if primary { BG } else { TEXT },
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        for handle in [
            self.body,
            self.title,
            self.section,
            self.mono,
            self.background,
        ] {
            unsafe {
                DeleteObject(handle);
            }
        }
    }
}

fn area(left: i32, top: i32, width: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}
fn fill(dc: HDC, bounds: RECT, colour: u32) {
    unsafe {
        let brush = CreateSolidBrush(colour);
        FillRect(dc, &bounds, brush);
        DeleteObject(brush);
    }
}
fn card(dc: HDC, x: i32, y: i32, w: i32, h: i32) {
    fill(dc, area(x, y, w, h), LINE);
    fill(dc, area(x + 1, y + 1, w - 2, h - 2), PANEL);
}
unsafe fn make_font(size: i32, weight: FONT_WEIGHT, family: &str) -> HFONT {
    unsafe {
        CreateFontW(
            -size,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            wide(family).as_ptr(),
        )
    }
}
fn text(dc: HDC, label: &str, mut area: RECT, font: HFONT, colour: u32, format: u32) {
    if label.is_empty() {
        return;
    }
    let mut content = wide(label);
    unsafe {
        let former = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, colour);
        DrawTextW(
            dc,
            content.as_mut_ptr(),
            -1,
            &mut area,
            format | DT_NOPREFIX,
        );
        SelectObject(dc, former);
    }
}
fn set_text(hwnd: HWND, label: &str) {
    unsafe {
        SetWindowTextW(hwnd, wide(label).as_ptr());
    }
}
fn read_text(hwnd: HWND) -> String {
    unsafe {
        let mut buffer = vec![0u16; GetWindowTextLengthW(hwnd) as usize + 1];
        let read = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) as usize;
        String::from_utf16_lossy(&buffer[..read])
    }
}

fn open(target: &str) {
    unsafe {
        ShellExecuteW(
            null_mut(),
            wide("open").as_ptr(),
            wide(target).as_ptr(),
            null(),
            null(),
            SW_SHOW,
        );
    }
}

fn present_update_result(hwnd: HWND) {
    let notice = APP.with(|app| app.try_borrow_mut().ok()?.as_mut()?.apply_update_result());
    match notice {
        Some(UpdateNotice::Offer(release)) => {
            let question = wide(&format!(
                "RetroPresence {} is available. Install it and restart RetroPresence?",
                release.tag
            ));
            let answer = unsafe {
                MessageBoxW(
                    hwnd,
                    question.as_ptr(),
                    wide("RetroPresence update").as_ptr(),
                    MB_YESNO | MB_ICONINFORMATION | MB_DEFBUTTON2,
                )
            };
            APP.with(|app| {
                if let Some(ui) = app.borrow_mut().as_mut() {
                    if answer == IDYES {
                        ui.prepare_update(release);
                    } else {
                        ui.update_busy = false;
                    }
                }
            });
        }
        Some(UpdateNotice::Failed(message)) => unsafe {
            MessageBoxW(
                hwnd,
                wide(&message).as_ptr(),
                wide("RetroPresence update").as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        },
        None => {}
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_UPDATE_RESULT {
            present_update_result(hwnd);
            return 0;
        }
        if message == WM_QUIT_APP {
            DestroyWindow(hwnd);
            return 0;
        }
        if message == WM_DESTROY {
            APP.with(|app| {
                if let Ok(mut app) = app.try_borrow_mut() {
                    if let Some(ui) = app.as_mut() {
                        ui.tray(NIM_DELETE);
                    }
                }
            });
            PostQuitMessage(0);
            return 0;
        }
        let handled = APP.with(|app| {
            let mut app = app.try_borrow_mut().ok()?;
            let ui = app.as_mut()?;
            let result = match message {
                WM_CREATE => {
                    ui.hwnd = hwnd;
                    ui.create_children();
                    ui.tray(NIM_ADD);
                    0
                }
                WM_SIZE => {
                    ui.layout();
                    0
                }
                WM_GETMINMAXINFO => {
                    let bounds = &mut *(l as *mut MINMAXINFO);
                    bounds.ptMinTrackSize.x = 670;
                    bounds.ptMinTrackSize.y = 575;
                    0
                }
                WM_ERASEBKGND => 1,
                WM_PAINT => {
                    let mut painting = PAINTSTRUCT::default();
                    let dc = BeginPaint(hwnd, &mut painting);
                    ui.draw(dc);
                    EndPaint(hwnd, &painting);
                    0
                }
                WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
                    SetBkColor(w as HDC, BG);
                    SetTextColor(w as HDC, TEXT);
                    ui.background as LRESULT
                }
                WM_DRAWITEM => {
                    ui.draw_button(&*(l as *const DRAWITEMSTRUCT));
                    1
                }
                WM_TIMER if w == TIMER => {
                    ui.update();
                    0
                }
                WM_SHOW => {
                    ui.show();
                    0
                }
                WM_CLOSE => {
                    if ui.tray_registered {
                        KillTimer(hwnd, TIMER);
                        ShowWindow(hwnd, SW_HIDE);
                    } else {
                        PostMessageW(hwnd, WM_QUIT_APP, 0, 0);
                    }
                    0
                }
                WM_TRAY => {
                    match l as u32 {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK => ui.show(),
                        WM_RBUTTONUP => ui.tray_menu(),
                        _ => {}
                    }
                    0
                }
                WM_COMMAND => {
                    // BN_CLICKED is zero. Edit notifications are handled by the edit itself.
                    if (w >> 16) & 0xffff != 0 {
                        return None;
                    }
                    match w & 0xffff {
                        STATUS => ui.select_page(Page::Status),
                        BEHAVIOR => ui.select_page(Page::Behavior),
                        LOGS => ui.select_page(Page::Logs),
                        ABOUT => ui.select_page(Page::About),
                        CHECK_UPDATES => ui.check_updates(true),
                        EMULATORS => ui.select_page(Page::Emulators),
                        LOCAL_TOGGLE => {
                            ui.settings.local_emulator_activity =
                                !ui.settings.local_emulator_activity;
                            InvalidateRect(ui.control(LOCAL_TOGGLE), null(), 1);
                        }
                        CONNECT => ui.toggle_connection(),
                        EXIT => {
                            PostMessageW(hwnd, WM_QUIT_APP, 0, 0);
                        }
                        SAVE | LOCAL_SAVE => {
                            if ui.save() && ui.running {
                                ui.worker.connect(ui.settings.clone());
                            }
                        }
                        GAME_LINK => {
                            if let Some(id) = ui.snapshot.game_id {
                                open(&format!("https://retroachievements.org/game/{id}"));
                            }
                        }
                        KEY_LINK => open("https://retroachievements.org/settings"),
                        REPO_LINK => open("https://github.com/MercyByDegrees/RetroPresence"),
                        OPEN_LOGS => {
                            if let Some(dir) = ui.log_path.parent() {
                                if fs::create_dir_all(dir).is_ok() {
                                    open(&dir.to_string_lossy());
                                }
                            }
                        }
                        id if (FIRST_CHECK..FIRST_CHECK + CHECK_LABELS.len()).contains(&id) => {
                            ui.check(id, true);
                            InvalidateRect(ui.control(id), null(), 1);
                        }
                        _ => {}
                    }
                    0
                }
                id if id == ui.taskbar_created && id != 0 => {
                    ui.tray(NIM_ADD);
                    0
                }
                _ => return None,
            };
            Some(result)
        });
        handled.unwrap_or_else(|| DefWindowProcW(hwnd, message, w, l))
    }
}

pub fn run() -> io::Result<()> {
    unsafe {
        let class = wide(CLASS);
        let existing = || FindWindowW(class.as_ptr(), null());
        if std::env::args().any(|arg| arg == "--exit") {
            let hwnd = existing();
            if !hwnd.is_null() {
                PostMessageW(hwnd, WM_QUIT_APP, 0, 0);
            }
            return Ok(());
        }
        let mutex = CreateMutexW(null(), 0, wide(MUTEX).as_ptr());
        if mutex.is_null() {
            return Err(io::Error::last_os_error());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let hwnd = existing();
            if !hwnd.is_null() && !std::env::args().any(|arg| arg == "--tray") {
                PostMessageW(hwnd, WM_SHOW, 0, 0);
            }
            CloseHandle(mutex);
            return Ok(());
        }
        let instance = GetModuleHandleW(null());
        APP.with(|app| *app.borrow_mut() = Some(Dashboard::new(instance)));
        let icon = APP.with(|app| app.borrow().as_ref().unwrap().icon);
        let window_class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(procedure),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hIcon: icon,
            ..Default::default()
        };
        if RegisterClassW(&window_class) == 0 {
            return Err(io::Error::last_os_error());
        }
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(NAME).as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            880,
            645,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let dark = 1i32;
        DwmSetWindowAttribute(hwnd, 20, (&dark as *const i32).cast(), 4);
        let visible = !std::env::args().any(|arg| arg == "--tray")
            || APP.with(|app| !app.borrow().as_ref().unwrap().tray_registered);
        if visible {
            PostMessageW(hwnd, WM_SHOW, 0, 0);
        }
        let startup = update::after_window_started();
        APP.with(|app| {
            let mut app = app.borrow_mut();
            let ui = app.as_mut().unwrap();
            match startup {
                Startup::Normal => ui.check_updates(false),
                Startup::Updated => {
                    ui.update_text = format!("RetroPresence was updated to v{VERSION}.")
                }
                Startup::Recovered => {
                    ui.update_text =
                        "The update could not start. The previous version was restored.".into()
                }
            }
        });
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        APP.with(|app| {
            app.take();
        });
        CloseHandle(mutex);
        Ok(())
    }
}
