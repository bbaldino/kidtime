//! An MCP server (stdio) that lets an agent read and change kidtime through the server's own API.
//!
//! The dashboard API sits behind the reverse proxy's login, so requests carry a Cloudflare Access
//! service token. Its id and secret are read from a file only its owner can read; they never
//! appear in the command line, the environment or this repository.
//!
//! Environment:
//! - `KIDTIME_URL`: the dashboard's address, e.g. `https://kidtime.example.com`.
//! - `KIDTIME_TOKEN_FILE`: a file (mode 600) with `client_id = "..."` and `client_secret = "..."`.

use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, bail};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServiceExt, schemars, tool, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};

const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

struct Kidtime {
    http: reqwest::Client,
    base: String,
    client_id: String,
    client_secret: String,
}

impl Kidtime {
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<String, String> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("CF-Access-Client-Id", &self.client_id)
            .header("CF-Access-Client-Secret", &self.client_secret);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req
            .send()
            .await
            .map_err(|e| format!("couldn't reach kidtime: {e}"))?;
        let status = res.status();
        // The login sends a redirect, not 401, when the token isn't accepted
        if status.is_redirection()
            || status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
        {
            return Err(format!("kidtime refused the service token ({status})"));
        }
        let text = res.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            let reason = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned))
                .unwrap_or(text);
            return Err(format!("{status}: {reason}"));
        }
        Ok(if text.is_empty() { "done".into() } else { text })
    }

    async fn get(&self, path: &str) -> Result<String, String> {
        self.call(reqwest::Method::GET, path, None).await
    }
}

fn weekday(name: &str) -> Result<usize, String> {
    DAYS.iter()
        .position(|d| d.starts_with(&name.to_lowercase()) && name.len() >= 2)
        .ok_or_else(|| format!("unknown weekday {name:?}; use monday to sunday"))
}

/// "07:30" → minutes after midnight; "24:00" is the end of the day.
fn minutes(text: &str) -> Result<u16, String> {
    let (h, m) = text
        .split_once(':')
        .ok_or_else(|| format!("times look like 07:30, not {text:?}"))?;
    let (h, m): (u16, u16) = (
        h.parse().map_err(|_| format!("bad hour in {text:?}"))?,
        m.parse().map_err(|_| format!("bad minute in {text:?}"))?,
    );
    if m > 59 || h > 24 || (h == 24 && m > 0) {
        return Err(format!("{text:?} isn't a time of day"));
    }
    Ok(h * 60 + m)
}

fn path_part(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DayArg {
    /// A past day as YYYY-MM-DD; leave out for today.
    day: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct UserArg {
    /// The kid's account name.
    user: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Hours {
    /// Start, 24-hour "HH:MM" local time.
    from: String,
    /// End, "HH:MM"; "24:00" means midnight at the end of the day.
    to: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SetDay {
    /// The kid's account name.
    user: String,
    /// monday … sunday.
    weekday: String,
    /// Allowed hours. Empty with `any_time` false means not allowed that day.
    #[serde(default)]
    hours: Vec<Hours>,
    /// True: no limit on hours that day (`hours` is ignored).
    #[serde(default)]
    any_time: bool,
    /// Minutes of games allowed that day; leave out for no games limit.
    games_minutes: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct NewBlackout {
    /// The kid's account name; leave out for all kids.
    user: Option<String>,
    /// Local time, "YYYY-MM-DDTHH:MM".
    start: String,
    /// Local time, "YYYY-MM-DDTHH:MM"; must be in the future.
    end: String,
    /// A short note shown with it.
    #[serde(default)]
    note: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct IdArg {
    /// The blackout's id, from list_blackouts.
    id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct NewTimer {
    /// The kid's account name.
    user: String,
    /// Minutes from now, 1 to 240.
    minutes: u32,
    /// "lock" locks the computer when it ends; "games" closes games.
    mode: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SetEnforce {
    /// The kid's account name.
    user: String,
    /// True: the PCs act on the rules. False: kidtime only logs what it would do.
    enforce: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct NewMessage {
    /// Account names to send to.
    users: Vec<String>,
    /// The message, up to 200 characters.
    text: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SetCategory {
    /// The app's id, from list_apps.
    app_id: String,
    /// A category id from list_categories, or leave out for uncategorised.
    category_id: Option<i64>,
}

#[tool_router(server_handler)]
impl Kidtime {
    #[tool(
        description = "Each kid's state, time used today and this week, apps and computers, and what the rules decide now. Pass `day` for a past day's usage."
    )]
    async fn get_status(
        &self,
        Parameters(DayArg { day }): Parameters<DayArg>,
    ) -> Result<String, String> {
        match day {
            Some(day) => {
                self.get(&format!("/api/status?day={}", path_part(&day)))
                    .await
            }
            None => self.get("/api/status").await,
        }
    }

    #[tool(
        description = "A kid's weekly rules (Monday first: allowed hours as minutes after midnight, games budget in minutes) and whether enforcement is on."
    )]
    async fn get_rules(
        &self,
        Parameters(UserArg { user }): Parameters<UserArg>,
    ) -> Result<String, String> {
        self.get(&format!("/api/rules/{}", path_part(&user))).await
    }

    #[tool(
        description = "Set one weekday's rule for a kid: allowed hours and games budget. This changes that weekday every week; for a one-off use add_blackout."
    )]
    async fn set_day_rule(&self, Parameters(set): Parameters<SetDay>) -> Result<String, String> {
        let weekday = weekday(&set.weekday)?;
        let stretches = if set.any_time {
            Vec::new()
        } else {
            set.hours
                .iter()
                .map(|h| Ok(json!({ "start_min": minutes(&h.from)?, "end_min": minutes(&h.to)? })))
                .collect::<Result<Vec<_>, String>>()?
        };
        let budgets = match set.games_minutes {
            Some(m) => json!({ "1": m }),
            None => json!({}),
        };
        let body =
            json!({ "restricted": !set.any_time, "stretches": stretches, "budgets": budgets });
        self.call(
            reqwest::Method::PUT,
            &format!("/api/rules/{}/{weekday}", path_part(&set.user)),
            Some(body),
        )
        .await
    }

    #[tool(
        description = "Blackouts that haven't ended: one-off spans when kids may not use the computer."
    )]
    async fn list_blackouts(&self) -> Result<String, String> {
        self.get("/api/blackouts").await
    }

    #[tool(
        description = "Add a one-off blackout (e.g. no computer before 7:30am tomorrow). Times are the household's local time."
    )]
    async fn add_blackout(&self, Parameters(b): Parameters<NewBlackout>) -> Result<String, String> {
        let body = json!({ "user": b.user, "start": b.start, "end": b.end, "note": b.note });
        self.call(reqwest::Method::POST, "/api/blackouts", Some(body))
            .await
    }

    #[tool(description = "Delete a blackout by id.")]
    async fn delete_blackout(
        &self,
        Parameters(IdArg { id }): Parameters<IdArg>,
    ) -> Result<String, String> {
        self.call(
            reqwest::Method::DELETE,
            &format!("/api/blackouts/{id}"),
            None,
        )
        .await
    }

    #[tool(
        description = "Start (or replace) a kid's timer: after `minutes`, lock the computer or close games. The kid gets warnings first."
    )]
    async fn start_timer(&self, Parameters(t): Parameters<NewTimer>) -> Result<String, String> {
        if t.mode != "lock" && t.mode != "games" {
            return Err("mode must be \"lock\" or \"games\"".into());
        }
        let body = json!({ "minutes": t.minutes, "mode": t.mode });
        self.call(
            reqwest::Method::POST,
            &format!("/api/timers/{}", path_part(&t.user)),
            Some(body),
        )
        .await
    }

    #[tool(description = "Cancel a kid's timer, or lift the stop of one that has ended.")]
    async fn cancel_timer(
        &self,
        Parameters(UserArg { user }): Parameters<UserArg>,
    ) -> Result<String, String> {
        self.call(
            reqwest::Method::DELETE,
            &format!("/api/timers/{}", path_part(&user)),
            None,
        )
        .await
    }

    #[tool(
        description = "Turn enforcement on or off for a kid. Off: kidtime only logs what it would do."
    )]
    async fn set_enforce(&self, Parameters(s): Parameters<SetEnforce>) -> Result<String, String> {
        self.call(
            reqwest::Method::PUT,
            &format!("/api/accounts/{}/enforce", path_part(&s.user)),
            Some(json!({ "enforce": s.enforce })),
        )
        .await
    }

    #[tool(
        description = "Send a short message, shown as a notification on the computer the kid is using."
    )]
    async fn send_message(&self, Parameters(m): Parameters<NewMessage>) -> Result<String, String> {
        self.call(
            reqwest::Method::POST,
            "/api/messages",
            Some(json!({ "users": m.users, "text": m.text })),
        )
        .await
    }

    #[tool(
        description = "Recent rule decisions: locks, warnings and what would have happened for kids without enforcement."
    )]
    async fn list_events(&self) -> Result<String, String> {
        self.get("/api/events").await
    }

    #[tool(description = "Every app seen, with its category.")]
    async fn list_apps(&self) -> Result<String, String> {
        self.get("/api/apps").await
    }

    #[tool(
        description = "App categories (Games counts toward the games budget; Ignored counts toward nothing)."
    )]
    async fn list_categories(&self) -> Result<String, String> {
        self.get("/api/categories").await
    }

    #[tool(description = "Put an app in a category.")]
    async fn set_app_category(
        &self,
        Parameters(s): Parameters<SetCategory>,
    ) -> Result<String, String> {
        self.call(
            reqwest::Method::PUT,
            &format!("/api/apps/{}", path_part(&s.app_id)),
            Some(json!({ "category_id": s.category_id })),
        )
        .await
    }
}

/// Reads `client_id` and `client_secret` from a file nobody else can read.
fn read_token(path: &str) -> anyhow::Result<(String, String)> {
    let mode = std::fs::metadata(path)
        .with_context(|| format!("can't read {path}"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!("{path} must be readable by its owner only (chmod 600)");
    }
    let text = std::fs::read_to_string(path)?;
    let value = |key: &str| {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
            .with_context(|| format!("{path} has no {key}"))
    };
    Ok((value("client_id")?, value("client_secret")?))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let base = std::env::var("KIDTIME_URL").context("set KIDTIME_URL")?;
    let token_file = std::env::var("KIDTIME_TOKEN_FILE").context("set KIDTIME_TOKEN_FILE")?;
    let (client_id, client_secret) = read_token(&token_file)?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let server = Kidtime {
        http,
        base: base.trim_end_matches('/').to_owned(),
        client_id,
        client_secret,
    };
    server
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_weekdays() {
        assert_eq!(minutes("07:30"), Ok(450));
        assert_eq!(minutes("24:00"), Ok(1440));
        assert!(minutes("24:30").is_err());
        assert!(minutes("7").is_err());
        assert_eq!(weekday("Saturday"), Ok(5));
        assert_eq!(weekday("sat"), Ok(5));
        assert!(weekday("s").is_err());
        assert!(weekday("funday").is_err());
    }

    #[test]
    fn names_are_escaped_in_paths() {
        assert_eq!(path_part("kid 1/x"), "kid%201%2Fx");
    }

    #[test]
    fn token_file_must_be_private() {
        let dir = std::env::temp_dir().join(format!("kidtime-mcp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(
            &path,
            "client_id = \"abc.access\"\nclient_secret = \"s3cret\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_token(path.to_str().unwrap()).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_token(path.to_str().unwrap()).unwrap(),
            ("abc.access".into(), "s3cret".into())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
