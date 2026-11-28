use crate::{
    config::Settings,
    emulator::{self, LocalGame, Watch},
    ra::{self, Client, Game, PlayMode, Profile},
    rpc::Rpc,
};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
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
    pub source: Option<&'static str>,
    pub local_log_status: Option<String>,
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
            source: None,
            local_log_status: None,
        }
    }
}

enum Command {
    Connect(Settings),
    Disconnect,
    LookedUp(LookupResult),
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
        let replies = input.clone();
        let join = thread::spawn(move || run(jobs, replies, shared, log));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LookupSource {
    Profile,
    Emulator { id: u64, session: u64 },
}

struct LookupRequest {
    generation: u64,
    source: LookupSource,
    settings: Settings,
    local: Option<LocalGame>,
    local_game: Option<Game>,
    cached_profile: Option<(Profile, Game)>,
    ended_local: Option<(u64, i64)>,
}

enum LookupData {
    Remote(Option<(Profile, Game)>),
    Local(Game),
}

struct LookupResult {
    generation: u64,
    source: LookupSource,
    result: io::Result<LookupData>,
}

fn lookup_loop(requests: Receiver<LookupRequest>, replies: Sender<Command>) {
    let mut client = None;
    while let Ok(request) = requests.recv() {
        let result = (|| {
            if client.is_none() {
                client = Some(Client::new()?);
            }
            lookup(client.as_ref().unwrap(), &request)
        })();
        if replies
            .send(Command::LookedUp(LookupResult {
                generation: request.generation,
                source: request.source,
                result,
            }))
            .is_err()
        {
            return;
        }
    }
}

fn lookup(client: &Client, request: &LookupRequest) -> io::Result<LookupData> {
    let settings = &request.settings;
    if let Some(local) = &request.local {
        let game = if let Some(mut game) = request.local_game.clone() {
            client.refresh_progress(settings, &mut game)?;
            game
        } else {
            client.game(settings, &local_profile(local), local.id)?
        };
        return Ok(LookupData::Local(game));
    }

    let profile = client.profile(settings)?;
    let Some(id) = profile.game_id.filter(|id| {
        let still_active = settings.timeout == 0
            || profile
                .updated
                .is_some_and(|time| now_epoch().saturating_sub(time) <= settings.timeout as i64);
        let ended = request.ended_local.is_some_and(|(ended_id, ended_at)| {
            *id == ended_id && profile.updated.is_none_or(|time| time <= ended_at)
        });
        still_active && !ended
    }) else {
        return Ok(LookupData::Remote(None));
    };
    let game = match &request.cached_profile {
        Some((previous, game)) if previous == &profile => game.clone(),
        _ => client.game(settings, &profile, id)?,
    };
    Ok(LookupData::Remote(Some((profile, game))))
}

fn local_profile(game: &LocalGame) -> Profile {
    Profile {
        game_id: Some(game.id),
        title: (!game.title.is_empty()).then(|| game.title.clone()),
        scene: game.scene.clone(),
        updated: None,
    }
}

struct Session {
    settings: Settings,
    generation: u64,
    watch: Option<Watch>,
    local: Option<LocalGame>,
    local_game: Option<Game>,
    ended_local: Option<(u64, i64)>,
    waiting_for_lookup: bool,
    cached: Option<(Profile, Game)>,
    rpc: Option<Rpc>,
    presence: Option<Value>,
    sent_clear: bool,
    started: i64,
    next_ra: Instant,
    next_rpc: Instant,
    last_publish: Option<Instant>,
    next_local: Option<Instant>,
    status: Status,
}

impl Session {
    fn new(settings: Settings, generation: u64) -> Self {
        let now = Instant::now();
        let watch = settings
            .local_emulator_activity
            .then(|| Watch::new(&settings));
        Self {
            next_local: watch.as_ref().map(|_| now),
            watch,
            settings,
            generation,
            local: None,
            local_game: None,
            ended_local: None,
            waiting_for_lookup: false,
            cached: None,
            rpc: None,
            presence: None,
            sent_clear: true,
            started: now_epoch(),
            next_ra: now,
            next_rpc: now,
            last_publish: None,
            status: Status {
                running: true,
                ra: "Checking account…".into(),
                discord: "Waiting for activity".into(),
                ..Status::default()
            },
        }
    }

    fn wake_at(&self) -> Instant {
        let cloud = self.next_ra.min(self.next_rpc);
        self.next_local.map_or(cloud, |local| local.min(cloud))
    }

    fn source(&self) -> LookupSource {
        self.local
            .as_ref()
            .map_or(LookupSource::Profile, |local| LookupSource::Emulator {
                id: local.id,
                session: local.session,
            })
    }

    fn tick(&mut self, lookups: &SyncSender<LookupRequest>) {
        if self.next_local.is_some_and(|time| Instant::now() >= time)
            && let Some(watch) = &mut self.watch
        {
            self.next_local = Some(Instant::now() + emulator::CHECK_INTERVAL);
            let (snapshot, message) = watch.poll();
            self.status.local_log_status = Some(message);
            self.update_local(snapshot);
        }
        if Instant::now() >= self.next_ra {
            self.request_lookup(lookups);
        }
        if Instant::now() >= self.next_rpc {
            self.mirror();
        }
    }

    fn update_local(&mut self, snapshot: Option<LocalGame>) {
        if self.local == snapshot {
            return;
        }
        let previous_source = self.source();
        let previous = std::mem::replace(&mut self.local, snapshot);
        if self.source() != previous_source {
            let previous_game = self.local_game.take();
            let previous_cloud = self.cached.take();
            if let Some(local) = &self.local {
                self.local_game = previous_game
                    .or_else(|| previous_cloud.map(|(_, game)| game))
                    .filter(|game| game.id == local.id);
                let history = self.local_game.as_ref().map_or(0, |game| game.playtime);
                self.start_timer(history);
            } else if let Some(ended) = previous {
                self.ended_local = Some((ended.id, now_epoch()));
            }
            self.next_ra = Instant::now();
        }
        self.render();
    }

    fn request_lookup(&mut self, lookups: &SyncSender<LookupRequest>) {
        let now = Instant::now();
        if !self.waiting_for_lookup
            && lookups
                .try_send(LookupRequest {
                    generation: self.generation,
                    source: self.source(),
                    settings: self.settings.clone(),
                    local: self.local.clone(),
                    local_game: self.local_game.clone(),
                    cached_profile: self.cached.clone(),
                    ended_local: self.ended_local,
                })
                .is_ok()
        {
            self.waiting_for_lookup = true;
            self.next_ra = now + Duration::from_secs(self.settings.interval);
        } else {
            self.next_ra = now + Duration::from_secs(1);
        }
    }

    fn apply_lookup(&mut self, response: LookupResult) {
        if self.generation != response.generation {
            return;
        }
        self.waiting_for_lookup = false;
        if self.source() != response.source {
            self.next_ra = Instant::now();
            return;
        }
        match response.result {
            Ok(LookupData::Remote(value)) => {
                self.status.ra = "Connected".into();
                if let Some((_, game)) = &value
                    && self.status.game_id != Some(game.id)
                {
                    let playtime = game.playtime;
                    self.start_timer(playtime);
                }
                self.cached = value;
            }
            Ok(LookupData::Local(game)) => {
                self.status.ra = "Connected".into();
                if self.local_game.is_none() && self.settings.show_total_playtime {
                    self.start_timer(game.playtime);
                }
                self.local_game = Some(game);
            }
            Err(err) => {
                self.status.ra = err.to_string();
                self.cached = None;
            }
        }
        self.render();
    }

    fn start_timer(&mut self, history: u64) {
        let history = if self.settings.show_total_playtime {
            i64::try_from(history).unwrap_or(i64::MAX)
        } else {
            0
        };
        self.started = now_epoch().saturating_sub(history);
    }

    fn render(&mut self) {
        if let Some(local) = &self.local {
            let (console_id, console) = local.emulator.console();
            let mut game = self.local_game.clone().unwrap_or_else(|| Game {
                id: local.id,
                title: String::new(),
                console: console.into(),
                console_id,
                image: None,
                total: 0,
                achieved: 0,
                hardcore: 0,
                playtime: 0,
                mode: None,
            });
            if !local.title.is_empty() {
                game.title.clone_from(&local.title);
            }
            if game.title.is_empty() {
                self.show_idle("Getting game details from RetroAchievements…");
                return;
            }
            let profile = local_profile(local);
            let source = local.emulator.name();
            self.show_game(&profile, &game, source);
        } else if let Some((profile, game)) = self.cached.clone() {
            self.show_game(&profile, &game, "RetroAchievements");
        } else {
            self.show_idle("Start a RetroAchievements game to publish activity.");
        }
    }

    fn show_idle(&mut self, detail: &str) {
        self.status.title = "No active game".into();
        self.status.detail = detail.into();
        self.status.subdetail.clear();
        self.status.game_id = None;
        self.status.source = None;
        self.status.discord = "Waiting for activity".into();
        self.set_presence(None);
    }

    fn show_game(&mut self, profile: &Profile, game: &Game, source: &'static str) {
        let built = activity(&self.settings, profile, game, self.started);
        self.status.title = built["name"].as_str().unwrap_or("").to_owned();
        self.status.detail = profile.scene.clone();
        self.status.subdetail = if self.settings.show_achievement_progress && game.total > 0 {
            format!("{}  ·  {}", progress(game), game.console)
        } else {
            game.console.clone()
        };
        self.status.game_id = Some(game.id);
        self.status.source = Some(source);
        self.set_presence(Some(built));
    }

    fn set_presence(&mut self, value: Option<Value>) {
        if self.presence != value {
            let now = Instant::now();
            self.next_rpc = match (self.last_publish, &value, &self.local) {
                (Some(last), Some(_), Some(_)) => now.max(last + Duration::from_secs(5)),
                _ => now,
            };
            self.presence = value;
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
            let now = Instant::now();
            self.last_publish = Some(now);
            self.next_rpc = now + Duration::from_secs(30);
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

fn run(
    jobs: Receiver<Command>,
    replies: Sender<Command>,
    output: Arc<Mutex<Status>>,
    log_path: PathBuf,
) {
    let (lookups, requests) = mpsc::sync_channel(1);
    thread::spawn(move || lookup_loop(requests, replies));
    let mut generation = 0;
    let mut active: Option<Session> = None;
    let mut last = Status::default();
    log(&log_path, "RetroPresence started");
    loop {
        let job = if let Some(session) = &active {
            jobs.recv_timeout(session.wake_at().saturating_duration_since(Instant::now()))
        } else {
            jobs.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match job {
            Ok(Command::Connect(settings)) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                generation += 1;
                active = Some(Session::new(settings, generation));
            }
            Ok(Command::Disconnect) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                active = None;
            }
            Ok(Command::LookedUp(response)) => {
                if let Some(session) = &mut active {
                    session.apply_lookup(response);
                }
            }
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(session) = &mut active {
                    session.clear();
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(session) = &mut active {
                    session.tick(&lookups);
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
            if last.source != update.source {
                log(
                    &log_path,
                    &format!("Activity source {}", update.source.unwrap_or("None")),
                );
            }
            if last.local_log_status != update.local_log_status
                && let Some(message) = &update.local_log_status
            {
                log(&log_path, &format!("Emulator log: {message}"));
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
    use crate::emulator::Emulator;

    #[test]
    fn local_scene_uses_only_progress_from_the_current_game() {
        let mut settings = Settings::default();
        settings.local_emulator_activity = true;
        let mut session = Session::new(settings, 1);
        let mut duck = LocalGame {
            emulator: Emulator::DuckStation,
            id: 1,
            title: "Resident Evil".into(),
            scene: "Title Screen".into(),
            session: 101,
        };
        session.update_local(Some(duck.clone()));
        assert_eq!(session.status.title, "Resident Evil");
        assert_eq!(session.status.detail, "Title Screen");

        duck.scene = "Entering the mansion".into();
        session.update_local(Some(duck));
        let progress = Game {
            id: 1,
            title: "Old service title".into(),
            console: "PlayStation".into(),
            console_id: 12,
            image: None,
            total: 10,
            achieved: 4,
            hardcore: 2,
            playtime: 300,
            mode: Some(PlayMode::Softcore),
        };
        let source = session.source();
        session.apply_lookup(LookupResult {
            generation: 1,
            source,
            result: Ok(LookupData::Local(progress.clone())),
        });
        assert_eq!(session.status.detail, "Entering the mansion");
        assert_eq!(session.status.title, "Resident Evil");
        assert!(session.status.subdetail.contains("Softcore (4 of 10)"));
        assert_eq!(session.status.source, Some("DuckStation"));

        session.update_local(Some(LocalGame {
            emulator: Emulator::Pcsx2,
            id: 2,
            title: "Gran Turismo".into(),
            scene: "On the track".into(),
            session: 102,
        }));
        session.apply_lookup(LookupResult {
            generation: 1,
            source,
            result: Ok(LookupData::Local(progress)),
        });
        assert_eq!(session.status.title, "Gran Turismo");
        assert_eq!(session.status.subdetail, "PlayStation 2");
        session.update_local(None);
        assert_eq!(session.ended_local.map(|(id, _)| id), Some(2));
        assert!(session.presence.is_none());
    }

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
