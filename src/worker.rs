use crate::{
    config::Settings,
    ra::{self, Client, Game, PlayMode, Profile},
    rpc::Rpc,
};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub running: bool,
    pub ra: String,
    pub discord: String,
    pub title: String,
    pub detail: String,
    pub subdetail: String,
    pub game_id: Option<u64>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            running: false,
            ra: "Not connected".into(),
            discord: "Idle".into(),
            title: "No active game".into(),
            detail: String::new(),
            subdetail: String::new(),
            game_id: None,
        }
    }
}

enum Command {
    Connect(Settings),
    Disconnect,
    Quit,
}

pub struct Worker {
    input: Sender<Command>,
    status: Arc<Mutex<Status>>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn new(log: PathBuf) -> Self {
        let (input, jobs) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let shared = Arc::clone(&status);
        let join = thread::spawn(move || run(jobs, shared, log));
        Self {
            input,
            status,
            join: Some(join),
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn connect(&self, settings: Settings) {
        let _ = self.input.send(Command::Connect(settings));
    }

    pub fn disconnect(&self) {
        let _ = self.input.send(Command::Disconnect);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.input.send(Command::Quit);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn log(path: &Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if fs::metadata(path).is_ok_and(|entry| entry.len() > 512 * 1024) {
        let _ = fs::rename(path, path.with_extension("old"));
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} {line}", now_epoch());
    }
}

struct Session {
    settings: Settings,
    http: Option<Client>,
    rpc: Option<Rpc>,
    cached: Option<(Profile, Game)>,
    presence: Option<Value>,
    sent_clear: bool,
    started: i64,
    next_ra: Instant,
    next_rpc: Instant,
    status: Status,
}

impl Session {
    fn new(settings: Settings) -> Self {
        Self {
            settings,
            http: None,
            rpc: None,
            cached: None,
            presence: None,
            sent_clear: true,
            started: now_epoch(),
            next_ra: Instant::now(),
            next_rpc: Instant::now(),
            status: Status {
                running: true,
                ra: "Checking account…".into(),
                discord: "Waiting for activity".into(),
                ..Status::default()
            },
        }
    }

    fn poll(&mut self) {
        self.next_ra = Instant::now() + Duration::from_secs(self.settings.interval);
        if self.http.is_none() {
            match Client::new() {
                Ok(client) => self.http = Some(client),
                Err(err) => {
                    self.failed_achievement_lookup(err.to_string());
                    return;
                }
            }
        }
        let client = self.http.as_ref().unwrap();
        let profile = match client.profile(&self.settings) {
            Ok(profile) => profile,
            Err(err) => {
                self.failed_achievement_lookup(err.to_string());
                return;
            }
        };
        self.status.ra = "Connected".into();
        let Some(id) = profile.game_id.filter(|_| {
            self.settings.timeout == 0
                || profile.updated.is_some_and(|time| {
                    now_epoch().saturating_sub(time) <= self.settings.timeout as i64
                })
        }) else {
            self.status.title = "No active game".into();
            self.status.detail = "Start a RetroAchievements game to publish activity.".into();
            self.status.subdetail.clear();
            self.status.game_id = None;
            self.status.discord = "Waiting for activity".into();
            self.set_presence(None);
            return;
        };
        if !self
            .cached
            .as_ref()
            .is_some_and(|(prior, _)| prior == &profile)
        {
            let game = match client.game(&self.settings, &profile, id) {
                Ok(game) => game,
                Err(err) => {
                    self.failed_achievement_lookup(err.to_string());
                    return;
                }
            };
            if self.status.game_id != Some(id) {
                let history = if self.settings.show_total_playtime {
                    game.playtime as i64
                } else {
                    0
                };
                self.started = now_epoch().saturating_sub(history);
            }
            self.cached = Some((profile, game));
        } else if self.status.game_id != Some(id) {
            self.started = now_epoch();
        }
        let (profile, game) = self.cached.as_ref().unwrap();
        let built = activity(&self.settings, profile, game, self.started);
        self.status.title = built["name"].as_str().unwrap_or("").to_owned();
        self.status.detail = profile.scene.clone();
        self.status.subdetail = if self.settings.show_achievement_progress && game.total > 0 {
            format!("{}  ·  {}", progress(game), game.console)
        } else {
            game.console.clone()
        };
        self.status.game_id = Some(id);
        self.set_presence(Some(built));
    }

    fn failed_achievement_lookup(&mut self, message: String) {
        self.status.ra = message;
        self.status.discord = "Waiting for activity".into();
        self.status.title = "No active game".into();
        self.status.detail.clear();
        self.status.subdetail.clear();
        self.status.game_id = None;
        self.set_presence(None);
    }

    fn set_presence(&mut self, value: Option<Value>) {
        if self.presence != value {
            self.presence = value;
            self.next_rpc = Instant::now();
        }
    }

    fn mirror(&mut self) {
        let Some(presence) = self.presence.as_ref() else {
            self.next_rpc = self.next_ra;
            if !self.sent_clear {
                self.clear();
            }
            return;
        };
        let updated = self
            .rpc
            .as_mut()
            .is_some_and(|rpc| rpc.set_activity(Some(presence)).is_ok());
        if !updated {
            self.rpc = None;
            self.rpc = Rpc::publish(&self.settings.discord_application_id, presence).ok();
        }
        if self.rpc.is_some() {
            self.status.discord = "Activity published".into();
            self.sent_clear = false;
            self.next_rpc = Instant::now() + Duration::from_secs(30);
        } else {
            self.status.discord = "Discord or Yapfast RPC unavailable".into();
            self.sent_clear = true;
            self.next_rpc = Instant::now() + Duration::from_secs(2);
        }
    }

    fn clear(&mut self) {
        if !self.sent_clear {
            if let Some(mut rpc) = self.rpc.take() {
                let _ = rpc.set_activity(None);
            }
        }
        self.sent_clear = true;
    }
}

fn run(jobs: Receiver<Command>, output: Arc<Mutex<Status>>, log_path: PathBuf) {
    let mut active: Option<Session> = None;
    let mut last = Status::default();
    log(&log_path, "RetroPresence started");
    loop {
        let job = if let Some(session) = &active {
            jobs.recv_timeout(
                session
                    .next_ra
                    .min(session.next_rpc)
                    .saturating_duration_since(Instant::now()),
            )
        } else {
            jobs.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match job {
            Ok(Command::Connect(settings)) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                active = Some(Session::new(settings));
            }
            Ok(Command::Disconnect) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                active = None;
            }
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(session) = &mut active {
                    if Instant::now() >= session.next_ra {
                        session.poll();
                    }
                    if Instant::now() >= session.next_rpc {
                        session.mirror();
                    }
                }
            }
        }
        let update = active
            .as_ref()
            .map(|session| session.status.clone())
            .unwrap_or_default();
        if update != last {
            if last.ra != update.ra || last.discord != update.discord {
                log(
                    &log_path,
                    &format!("RA {} / Discord {}", update.ra, update.discord),
                );
            }
            if last.game_id != update.game_id {
                log(&log_path, &format!("Game ID {:?}", update.game_id));
            }
            *output.lock().unwrap() = update.clone();
            last = update;
        }
    }
    log(&log_path, "RetroPresence exited");
}

fn limit(value: &str, bytes: usize) -> &str {
    let mut end = value.len().min(bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn console_image(id: u64) -> Option<&'static str> {
    static MAP: &str = include_str!("../console_icons.ini");
    let key = id.to_string();
    MAP.lines().find_map(|line| {
        let (left, right) = line.split_once('=')?;
        (left.trim() == key)
            .then(|| right.trim())
            .filter(|url| url.starts_with("https://static.retroachievements.org/"))
    })
}

fn progress(game: &Game) -> String {
    match game.mode {
        Some(PlayMode::Hardcore) => format!("Hardcore ({} of {})", game.hardcore, game.total),
        Some(PlayMode::Softcore) => format!("Softcore ({} of {})", game.achieved, game.total),
        None => format!("{}/{} achievements", game.achieved, game.total),
    }
}

fn activity(settings: &Settings, profile: &Profile, game: &Game, start: i64) -> Value {
    let mut title = game.title.as_str();
    if settings.strip_game_type_from_title {
        while let Some((prefix, rest)) = title
            .strip_prefix('~')
            .and_then(|part| part.split_once('~'))
        {
            if prefix.is_empty() || rest.trim().is_empty() {
                break;
            }
            title = rest.trim_start();
        }
    }
    let game_title = if settings.show_console_name_in_title && !game.console.is_empty() {
        format!("{title} ({})", game.console)
    } else {
        title.to_string()
    };
    let developer_title = match profile.scene.trim().to_lowercase().as_str() {
        "developing achievements" => Some("Developing RetroAchievements"),
        "fixing achievements" => Some("Fixing RetroAchievements"),
        "inspecting memory" => Some("Inspecting Memory for RetroAchievements"),
        _ => None,
    };
    let name = developer_title
        .filter(|_| settings.use_retroachievements_developer_titles)
        .map(str::to_owned)
        .unwrap_or_else(|| game_title.clone());
    let scene = if developer_title.is_some() && settings.use_retroachievements_developer_titles {
        game_title.as_str()
    } else {
        profile.scene.as_str()
    };
    let progress = if settings.show_achievement_progress && game.total > 0 {
        format!("🏆 {}", progress(game))
    } else {
        String::new()
    };
    let state = [scene, progress.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut output = json!({
        "type": 0,
        "name": limit(&name, 128),
        "details": limit(&name, 128),
        "status_display_type": 2,
        "timestamps": { "start": start.max(0) },
    });
    if !state.is_empty() {
        output["state"] = json!(limit(&state, 128));
    }
    let mut assets = json!({});
    if let Some(url) = &game.image {
        assets["large_image"] = json!(url);
        assets["large_text"] = json!(limit(title, 128));
    }
    if let Some(url) = console_image(game.console_id) {
        assets["small_image"] = json!(url);
        assets["small_text"] = json!(limit(&game.console, 128));
    }
    if assets.as_object().is_some_and(|v| !v.is_empty()) {
        output["assets"] = assets;
    }
    let mut buttons = Vec::new();
    if settings.show_gamepage_button {
        buttons.push(json!({"label":"View on RetroAchievements","url":format!("https://retroachievements.org/game/{}", game.id)}));
    }
    if settings.show_profile_button {
        let user = ra::encode_component(&settings.username);
        let (label, suffix) = if developer_title.is_some() && settings.show_developer_sets_button {
            ("View created sets", "/developer/sets")
        } else {
            ("RetroAchievements profile", "")
        };
        buttons.push(json!({"label":label,"url":format!("https://retroachievements.org/user/{user}{suffix}")}));
    }
    if !buttons.is_empty() {
        output["buttons"] = json!(buttons);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_name_and_display_type_match_yapfast_and_discord() {
        let mut settings = Settings::default();
        settings.username = "Test Account".into();
        let game = Game {
            id: 42,
            title: "~Hack~ Test 🏆".into(),
            console: "PS1".into(),
            console_id: 12,
            image: None,
            total: 10,
            achieved: 4,
            hardcore: 2,
            playtime: 0,
            mode: Some(PlayMode::Hardcore),
        };
        let profile = Profile {
            game_id: Some(42),
            title: None,
            scene: "Title Screen".into(),
            updated: None,
        };
        let output = activity(&settings, &profile, &game, 100);
        assert_eq!(output["name"], "Test 🏆");
        assert_eq!(output["details"], "Test 🏆");
        assert_eq!(output["status_display_type"], 2);
        assert!(output["state"].as_str().unwrap().contains("Title Screen"));
        assert!(
            output["state"]
                .as_str()
                .unwrap()
                .contains("Hardcore (2 of 10)")
        );
        assert_eq!(
            output["buttons"][1]["url"],
            "https://retroachievements.org/user/Test%20Account"
        );
        assert!(
            output["assets"]["small_image"]
                .as_str()
                .unwrap()
                .ends_with("ps1.png")
        );
        assert_eq!(limit("a🏆", 3), "a");
    }
}
