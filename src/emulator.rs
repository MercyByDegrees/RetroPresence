//! Read the local activity that the emulators already write to their logs.

use crate::config::Settings;
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf, Prefix},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    },
};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_LOG_TAIL: u64 = 2 * 1024 * 1024;
const MAX_LINE: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emulator {
    DuckStation,
    Pcsx2,
}

impl Emulator {
    pub fn name(self) -> &'static str {
        match self {
            Self::DuckStation => "DuckStation",
            Self::Pcsx2 => "PCSX2",
        }
    }

    pub fn console(self) -> (u64, &'static str) {
        match self {
            Self::DuckStation => (12, "PlayStation"),
            Self::Pcsx2 => (21, "PlayStation 2"),
        }
    }

    fn log_name(self) -> &'static str {
        match self {
            Self::DuckStation => "duckstation.log",
            Self::Pcsx2 => "emulog.txt",
        }
    }

    fn matches(self, filename: &str) -> bool {
        let stem = filename.strip_suffix(".exe").unwrap_or("");
        match self {
            Self::DuckStation => {
                matches!(
                    stem,
                    "duckstation" | "duckstation-qt" | "duckstation-nogui" | "duckstation-regtest"
                ) || stem.starts_with("duckstation-qt-")
                    || stem.starts_with("duckstation-nogui-")
            }
            Self::Pcsx2 => matches!(stem, "pcsx2" | "pcsx2-qt") || stem.starts_with("pcsx2-qt-"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalGame {
    pub emulator: Emulator,
    pub id: u64,
    pub title: String,
    pub scene: String,
    pub session: u64,
}

#[derive(Default)]
struct ActivityLog {
    id: Option<u64>,
    title: String,
    scene: String,
    disc_title: String,
    awaiting_disc_name: bool,
    scene_without_game: bool,
    session: u64,
}

impl ActivityLog {
    fn consume(&mut self, emulator: Emulator, line: &str) {
        let line = message(line);
        if emulator == Emulator::DuckStation
            && let Some((title, fields)) = line
                .strip_prefix("Game loaded: '")
                .and_then(|line| line.rsplit_once("' (ID: "))
            && let Some(id) = positive_id(fields.split(',').next().unwrap_or(""))
        {
            self.load(id, display_text(title));
            return;
        }
        if emulator == Emulator::Pcsx2 {
            if line.starts_with("Disc changed to ") {
                self.awaiting_disc_name = true;
                self.disc_title.clear();
                self.clear_game();
            } else if self.awaiting_disc_name
                && let Some(title) = line.strip_prefix("Name: ")
            {
                self.disc_title = display_text(title);
                self.awaiting_disc_name = false;
            } else if let Some((id, _)) = line
                .strip_prefix("Game ")
                .and_then(|line| line.split_once(" loaded, hardcore "))
                && let Some(id) = positive_id(id)
            {
                self.load(id, self.disc_title.clone());
                return;
            }
        }
        if let Some(id) = line.strip_prefix("Unloading game ").and_then(positive_id) {
            if self.id.is_none_or(|active| active == id) {
                self.clear_game();
            }
        } else if matches!(
            line,
            "System shutdown." | "System shut down." | "VM shutdown."
        ) || line.starts_with("Loading game failed:")
            || line.starts_with("Unknown game '")
        {
            self.clear_game();
        } else if let Some(scene) = line.strip_prefix("Rich presence updated:") {
            if self.id.is_some() {
                self.scene = display_text(scene);
            } else {
                self.scene_without_game = !scene.trim().is_empty();
            }
        }
    }

    fn load(&mut self, id: u64, title: String) {
        self.clear_game();
        self.id = Some(id);
        self.title = title;
        self.session += 1;
    }

    fn clear_game(&mut self) {
        self.id = None;
        self.title.clear();
        self.scene.clear();
        self.scene_without_game = false;
    }

    fn snapshot(&self, emulator: Emulator, started: u64) -> Option<LocalGame> {
        Some(LocalGame {
            emulator,
            id: self.id?,
            title: self.title.clone(),
            scene: self.scene.clone(),
            session: started.wrapping_add(self.session),
        })
    }
}

fn message(line: &str) -> &str {
    let line = line.trim_start_matches('\u{feff}').trim();
    let line = if line.starts_with('[') {
        line.split_once(']')
            .map_or(line, |(_, tail)| tail.trim_start())
    } else {
        line
    };
    if let Some(tail) = line.strip_prefix("Achievements: ") {
        return tail;
    }
    if let Some((channel, tail)) = line.split_once(": ")
        && [
            "/Achievements",
            "/System",
            "(Achievements)",
            "(System)",
            "(ClientMessageCallback)",
            "(ClientLoadGameCallback)",
            "(UpdateRichPresence)",
        ]
        .iter()
        .any(|suffix| channel.ends_with(suffix))
    {
        return tail;
    }
    line
}

fn positive_id(value: &str) -> Option<u64> {
    value
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|id| *id != 0)
        .map(u64::from)
}

fn display_text(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(256)
        .collect()
}

#[derive(Default)]
struct Tail {
    offset: u64,
    creation: Option<u64>,
    partial: Vec<u8>,
    activity: ActivityLog,
}

impl Tail {
    fn read(&mut self, emulator: Emulator, path: &Path) -> io::Result<()> {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let end = metadata.len();
        let creation = metadata.creation_time();
        let mut skip_first = false;
        if self.creation != Some(creation) || end < self.offset || end - self.offset > MAX_LOG_TAIL
        {
            *self = Self {
                creation: Some(creation),
                offset: end.saturating_sub(MAX_LOG_TAIL),
                ..Self::default()
            };
            skip_first = self.offset != 0;
        }
        if end == self.offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = std::mem::take(&mut self.partial);
        let read = file.take(end - self.offset).read_to_end(&mut bytes)?;
        self.offset += read as u64;
        for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
            if line.len() > MAX_LINE || (index == 0 && skip_first) {
                continue;
            }
            if line.ends_with(b"\n") {
                if let Ok(text) = std::str::from_utf8(line) {
                    self.activity.consume(emulator, text);
                }
            } else {
                self.partial.extend_from_slice(line);
            }
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct Process {
    started: u64,
    executable: PathBuf,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn running_emulators() -> [Option<Process>; 2] {
    let mut found: [Option<Process>; 2] = [None, None];
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 {
            return found;
        }
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if raw == INVALID_HANDLE_VALUE {
            return found;
        }
        let snapshot = Handle(raw);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..std::mem::zeroed()
        };
        let mut more = Process32FirstW(snapshot.0, &mut entry);
        while more != 0 {
            let name = String::from_utf16_lossy(&entry.szExeFile)
                .trim_end_matches('\0')
                .to_ascii_lowercase();
            let slot = [Emulator::DuckStation, Emulator::Pcsx2]
                .iter()
                .position(|emulator| emulator.matches(&name));
            if let Some(slot) = slot {
                let mut owner_session = 0;
                if ProcessIdToSessionId(entry.th32ProcessID, &mut owner_session) != 0
                    && owner_session == session
                    && let Some(process) = process_details(entry.th32ProcessID)
                    && found[slot]
                        .as_ref()
                        .is_none_or(|prior| prior.started < process.started)
                {
                    found[slot] = Some(process);
                }
            }
            more = Process32NextW(snapshot.0, &mut entry);
        }
    }
    found
}

fn process_details(pid: u32) -> Option<Process> {
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return None;
        }
        let handle = Handle(raw);
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            return None;
        }
        let mut path = [0u16; 32768];
        let mut length = path.len() as u32;
        if QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut length) == 0 {
            return None;
        }
        let started =
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        Some(Process {
            started,
            executable: PathBuf::from(String::from_utf16_lossy(&path[..length as usize])),
        })
    }
}

pub fn is_local_path(path: &Path) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

struct Source {
    emulator: Emulator,
    override_path: PathBuf,
    process: Option<Process>,
    path: Option<PathBuf>,
    log_readable: bool,
    tail: Tail,
}

impl Source {
    fn new(emulator: Emulator, override_path: PathBuf) -> Self {
        Self {
            emulator,
            override_path,
            process: None,
            path: None,
            log_readable: false,
            tail: Tail::default(),
        }
    }

    fn update(&mut self, process: Option<Process>) -> Option<LocalGame> {
        self.log_readable = false;
        if self.process != process {
            self.process = process;
            self.path = None;
            self.tail = Tail::default();
        }
        let process = self.process.as_ref()?;
        let path = match self.path.as_ref() {
            Some(path) if path.is_file() => path.clone(),
            _ => self.find_log(process)?,
        };
        if self.path.as_ref() != Some(&path) {
            self.path = Some(path.clone());
            self.tail = Tail::default();
        }
        self.log_readable = self.tail.read(self.emulator, &path).is_ok();
        if !self.log_readable {
            return None;
        }
        self.tail.activity.snapshot(self.emulator, process.started)
    }

    fn find_log(&self, process: &Process) -> Option<PathBuf> {
        let mut candidates = Vec::new();
        let log = self.emulator.log_name();
        let mut folders = Vec::new();
        if !self.override_path.as_os_str().is_empty() {
            if !is_local_path(&self.override_path) {
                return None;
            }
            if self.override_path.is_dir() {
                folders.push(self.override_path.clone());
            } else {
                candidates.push(self.override_path.clone());
            }
        } else {
            if let Some(folder) = process.executable.parent() {
                folders.push(folder.to_path_buf());
            }
            for key in ["LOCALAPPDATA", "APPDATA"] {
                if let Some(folder) = env::var_os(key) {
                    folders.push(PathBuf::from(folder).join(self.emulator.name()));
                }
            }
            for key in ["USERPROFILE", "OneDrive"] {
                if let Some(folder) = env::var_os(key) {
                    folders.push(
                        PathBuf::from(folder)
                            .join("Documents")
                            .join(self.emulator.name()),
                    );
                }
            }
        }
        for folder in folders {
            candidates.push(folder.join("logs").join(log));
            candidates.push(folder.join(log));
        }
        candidates
            .into_iter()
            .filter(|path| is_local_path(path))
            .filter_map(|path| {
                let metadata = fs::metadata(&path).ok()?;
                (metadata.is_file() && metadata.last_write_time() >= process.started)
                    .then_some((metadata.last_write_time(), path))
            })
            .max_by_key(|(updated, _)| *updated)
            .map(|(_, path)| path)
    }

    fn log_status(&self) -> String {
        let emulator = self.emulator.name();
        if !self.log_readable {
            format!("Waiting for a readable {emulator} log. Check the log path and file logging.")
        } else if self.tail.activity.scene_without_game {
            format!(
                "{emulator} is logging scenes. Stop and boot the game again so the log includes its title."
            )
        } else {
            format!("Reading the {emulator} log. Waiting for a game to start.")
        }
    }
}

pub struct Watch {
    sources: [Source; 2],
}

impl Watch {
    pub fn new(settings: &Settings) -> Self {
        Self {
            sources: [
                Source::new(Emulator::DuckStation, settings.duckstation_log.clone()),
                Source::new(Emulator::Pcsx2, settings.pcsx2_log.clone()),
            ],
        }
    }

    pub fn poll(&mut self) -> (Option<LocalGame>, String) {
        let game = self
            .sources
            .iter_mut()
            .zip(running_emulators())
            .filter_map(|(source, process)| source.update(process))
            .max_by_key(|game| game.session);
        let status = match &game {
            Some(game) => format!("Using local activity from {}.", game.emulator.name()),
            None => self
                .sources
                .iter()
                .filter_map(|source| Some((source.process.as_ref()?.started, source)))
                .max_by_key(|(started, _)| *started)
                .map_or_else(
                    || "Waiting for DuckStation or PCSX2 to run.".into(),
                    |(_, source)| source.log_status(),
                ),
        };
        (game, status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_scene_only_log_until_the_game_is_loaded() {
        let duck = Emulator::DuckStation;
        let mut source = Source::new(duck, PathBuf::new());
        source.log_readable = true;
        source
            .tail
            .activity
            .consume(duck, "I/Achievements: Rich presence updated: Title Screen");
        assert!(source.tail.activity.snapshot(duck, 1).is_none());
        assert!(source.log_status().contains("Stop and boot the game again"));

        source.tail.activity.consume(
            duck,
            "I/Achievements: Game loaded: 'Fixture Game' (ID: 42, Achievements: Yes, Leaderboards: No)",
        );
        assert_eq!(source.tail.activity.snapshot(duck, 1).unwrap().id, 42);
        assert!(!source.tail.activity.scene_without_game);
    }

    #[test]
    fn reads_duckstation_loaded_game_and_replaces_scene_on_switch() {
        let mut log = ActivityLog::default();
        let duck = Emulator::DuckStation;
        log.consume(duck, "[    1.123] I(Achievements): Game loaded: 'Gex: Enter the Gecko' (ID: 812, Achievements: Yes, Leaderboards: No)");
        log.consume(
            duck,
            "I/Achievements: Rich presence updated: Finding the remote 📺",
        );
        let active = log.snapshot(duck, 8).unwrap();
        assert_eq!(
            (active.id, active.title.as_str()),
            (812, "Gex: Enter the Gecko")
        );
        assert_eq!(active.scene, "Finding the remote 📺");
        log.consume(duck, "[    3.000] I(Achievements): Game loaded: 'Ape Escape' (ID: 75, Achievements: Yes, Leaderboards: No)");
        assert_eq!(log.snapshot(duck, 8).unwrap().scene, "");
        log.consume(duck, "[    4.000] D(Achievements): Unloading game 75");
        assert!(log.snapshot(duck, 8).is_none());
    }

    #[test]
    fn requires_pcsx2_game_id_and_does_not_carry_text_across_games() {
        let mut log = ActivityLog::default();
        let pcsx2 = Emulator::Pcsx2;
        log.consume(pcsx2, "Name: This is not a game marker");
        log.consume(pcsx2, "Rich presence updated: Old scene");
        assert!(log.snapshot(pcsx2, 12).is_none());
        log.consume(pcsx2, "Disc changed to Game.iso.");
        log.consume(pcsx2, "  Name: Ratchet & Clank");
        log.consume(pcsx2, "Achievements: Game 812 loaded, hardcore enabled");
        log.consume(pcsx2, "Rich presence updated: Exploring");
        let active = log.snapshot(pcsx2, 12).unwrap();
        assert_eq!(
            (active.id, active.title.as_str(), active.scene.as_str()),
            (812, "Ratchet & Clank", "Exploring")
        );
        log.consume(pcsx2, "Achievements: Unloading game 812");
        assert!(log.snapshot(pcsx2, 12).is_none());
    }
}
