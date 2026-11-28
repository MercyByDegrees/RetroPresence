use crate::{config::Settings, http::Session};
use chrono::DateTime;
use serde_json::Value;
use std::io;

const API: &str = "api.retroachievements.org";
const LEGACY: &str = "retroachievements.org";
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub game_id: Option<u64>,
    pub title: Option<String>,
    pub scene: String,
    pub updated: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub id: u64,
    pub title: String,
    pub console: String,
    pub console_id: u64,
    pub image: Option<String>,
    pub total: u64,
    pub achieved: u64,
    pub hardcore: u64,
    pub playtime: u64,
    pub mode: Option<PlayMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayMode {
    Softcore,
    Hardcore,
}

pub struct Client {
    session: Session,
}

impl Client {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            session: Session::new()?,
        })
    }

    pub fn profile(&self, settings: &Settings) -> io::Result<Profile> {
        if settings.apikey.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The RA key contains invalid characters",
            ));
        }
        let username = encode_component(&settings.username);
        let path = format!(
            "/v2/users/{username}?fields%5Busers%5D=richPresence%2CrichPresenceUpdatedAt%2ClastGame&include=lastGame&fields%5Bgames%5D=title"
        );
        let headers = format!(
            "Accept: application/vnd.api+json\r\nX-API-Key: {}\r\n",
            settings.apikey
        );
        parse_profile(&self.get_json(API, &path, &headers)?)
    }

    pub fn game(&self, settings: &Settings, profile: &Profile, id: u64) -> io::Result<Game> {
        let user = encode_component(&settings.username);
        let key = encode_component(&settings.apikey);
        let query = format!("/API/API_GetGameInfoAndUserProgress.php?u={user}&y={key}&g={id}");
        let mut metadata = self.get_json(LEGACY, &query, "Accept: application/json\r\n")?;
        if !metadata.is_object() {
            metadata = Value::Null;
        }
        let alternate;
        let game_info = if number(&metadata["ConsoleID"]).is_none() {
            let query = format!("/API/API_GetGame.php?z={user}&y={key}&i={id}");
            alternate = self.get_json(LEGACY, &query, "Accept: application/json\r\n")?;
            &alternate
        } else {
            &metadata
        };
        let total = number(&metadata["NumAchievements"]);
        let earned = number(&metadata["NumAwardedToUser"]);
        let hardcore = number(&metadata["NumAwardedToUserHardcore"]);
        let (total, earned, hardcore) = match (total, earned, hardcore) {
            (Some(total), Some(earned), Some(hardcore)) => (total, earned, hardcore),
            _ if settings.show_achievement_progress => {
                let query = format!("/API/API_GetUserProgress.php?u={user}&y={key}&i={id}");
                let out = self.get_json(LEGACY, &query, "Accept: application/json\r\n")?;
                let row = &out[id.to_string()];
                (
                    number(&row["NumPossibleAchievements"]).unwrap_or(0),
                    number(&row["NumAchieved"]).unwrap_or(0),
                    number(&row["NumAchievedHardcore"]).unwrap_or(0),
                )
            }
            _ => (0, 0, 0),
        };
        let title = profile
            .title
            .as_deref()
            .or_else(|| text(&game_info["Title"]))
            .or_else(|| text(&game_info["GameTitle"]))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RetroAchievements returned no game title",
                )
            })?;
        let console = text(&game_info["ConsoleName"]).unwrap_or("");
        let image = text(&game_info["ImageIcon"])
            .filter(|path| path.starts_with("/Images/") && !path.starts_with("//"))
            .map(|path| format!("https://media.retroachievements.org{path}"));
        Ok(Game {
            id,
            title: title.into(),
            console: console.into(),
            console_id: number(&game_info["ConsoleID"]).unwrap_or(0),
            image,
            total,
            achieved: earned,
            hardcore,
            playtime: number(&metadata["UserTotalPlaytime"]).unwrap_or(0),
            mode: if settings.show_achievement_progress {
                self.play_mode(settings, &user, id).unwrap_or(None)
            } else {
                None
            },
        })
    }

    pub fn refresh_progress(&self, settings: &Settings, game: &mut Game) -> io::Result<()> {
        if !settings.show_achievement_progress {
            return Ok(());
        }
        let username = encode_component(&settings.username);
        let key = encode_component(&settings.apikey);
        let id = game.id;
        let query = format!("/API/API_GetUserProgress.php?u={username}&y={key}&i={id}");
        let payload = self.get_json(LEGACY, &query, "Accept: application/json\r\n")?;
        let row = &payload[id.to_string()];
        let (Some(total), Some(achieved), Some(hardcore)) = (
            number(&row["NumPossibleAchievements"]),
            number(&row["NumAchieved"]),
            number(&row["NumAchievedHardcore"]),
        ) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RetroAchievements did not return game progress",
            ));
        };
        if game.achieved != achieved || game.hardcore != hardcore {
            game.mode = self
                .play_mode(settings, &username, id)
                .ok()
                .flatten()
                .or(game.mode);
        }
        game.total = total;
        game.achieved = achieved;
        game.hardcore = hardcore;
        Ok(())
    }

    fn play_mode(
        &self,
        settings: &Settings,
        username: &str,
        id: u64,
    ) -> io::Result<Option<PlayMode>> {
        let base = format!(
            "/v2/users/{username}/player-games?fields%5Bplayer-games%5D=lastUnlockAt%2ClastUnlockHardcoreAt%2Cgame&include=game&fields%5Bgames%5D=&sort=-lastPlayedAt&page%5Bnumber%5D=1"
        );
        let headers = format!(
            "Accept: application/vnd.api+json\r\nX-API-Key: {}\r\n",
            settings.apikey
        );
        let recent = self.get_json(API, &format!("{base}&page%5Bsize%5D=10"), &headers)?;
        let empty = Vec::new();
        let rows = recent["data"].as_array().unwrap_or(&empty);
        let game = if rows
            .iter()
            .any(|row| number(&row["relationships"]["game"]["data"]["id"]) == Some(id))
        {
            Value::Null
        } else {
            self.get_json(
                API,
                &format!("{base}&page%5Bsize%5D=1&filter%5BgameId%5D={id}"),
                &headers,
            )
            .unwrap_or(Value::Null)
        };
        Ok(latest_mode(
            rows.iter().chain(game["data"].as_array().unwrap_or(&empty)),
        ))
    }

    fn get_json(&self, host: &str, path: &str, headers: &str) -> io::Result<Value> {
        let response = self.session.get(host, path, headers)?;
        if response.status != 200 {
            return Err(io::Error::other(match response.status {
                401 | 403 => "RetroAchievements rejected the account or API key".to_string(),
                429 => "RetroAchievements asked the app to slow down".to_string(),
                status => format!("RetroAchievements returned HTTP {status}"),
            }));
        }
        // Do not propagate a response body or a credential-bearing URL to logs.
        serde_json::from_slice(&response.body(MAX_RESPONSE)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "RetroAchievements returned invalid JSON",
            )
        })
    }
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn timestamp(value: &Value) -> Option<i64> {
    text(value)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|date| date.timestamp())
}

fn latest_mode<'a>(rows: impl Iterator<Item = &'a Value>) -> Option<PlayMode> {
    rows.flat_map(|row| {
        let attributes = &row["attributes"];
        [
            timestamp(&attributes["lastUnlockAt"]).map(|time| (time, false)),
            timestamp(&attributes["lastUnlockHardcoreAt"]).map(|time| (time, true)),
        ]
        .into_iter()
        .flatten()
    })
    .max()
    .map(|(_, hardcore)| {
        if hardcore {
            PlayMode::Hardcore
        } else {
            PlayMode::Softcore
        }
    })
}

fn parse_profile(body: &Value) -> io::Result<Profile> {
    let user = &body["data"];
    let fields = &user["attributes"];
    if !fields.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RetroAchievements returned no account data",
        ));
    }
    let id = number(&user["relationships"]["lastGame"]["data"]["id"]).filter(|id| *id > 0);
    let title = body["included"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "games" && number(&item["id"]) == id)
        })
        .and_then(|item| text(&item["attributes"]["title"]))
        .map(str::to_owned);
    Ok(Profile {
        game_id: id,
        title,
        scene: text(&fields["richPresence"]).unwrap_or_default().into(),
        updated: timestamp(&fields["richPresenceUpdatedAt"]),
    })
}

pub fn encode_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            output.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(output, "%{byte:02X}");
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_linkage_title_scene_and_timestamp() {
        let result = parse_profile(&json!({
            "data": {"attributes":{"richPresence":"Title Screen","richPresenceUpdatedAt":"2026-11-28T10:00:00Z"},
                     "relationships":{"lastGame":{"data":{"type":"games","id":"42"}}}},
            "included":[{"type":"games","id":"42","attributes":{"title":"Game Title"}}]
        })).unwrap();
        assert_eq!(result.game_id, Some(42));
        assert_eq!(result.title.as_deref(), Some("Game Title"));
        assert_eq!(result.scene, "Title Screen");
        assert!(result.updated.is_some());
        assert_eq!(encode_component("Test & 🏆"), "Test%20%26%20%F0%9F%8F%86");
    }
}
