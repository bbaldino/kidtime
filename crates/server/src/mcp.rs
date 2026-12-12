//! The MCP server: an agent reads and changes kidtime over streamable HTTP, on a listener of its own.
//!
//! It has no login of its own (the agent host can't send one), so its listener must only be
//! reachable from the agent host, e.g. over a private Docker network and never a published port.
//! It is off unless `mcp_listen` (or `KIDTIME_MCP_LISTEN`) is set.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, header};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{schemars, tool, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::AppState;

const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

/// The MCP tools. Each one calls the dashboard API in-process, so it gets the same validation.
#[derive(Clone)]
pub(crate) struct Kidtime {
    /// The API routes without the login check. Never served on a listener of its own.
    api: Router,
}

impl Kidtime {
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<String, String> {
        let mut req = Request::builder().method(method).uri(path);
        let body = match body {
            Some(body) => {
                req = req.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let req = req.body(body).map_err(|e| e.to_string())?;
        let res = match self.api.clone().oneshot(req).await {
            Ok(res) => res,
            Err(never) => match never {},
        };
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 4 << 20)
            .await
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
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
        self.call(Method::GET, path, None).await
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
            Method::PUT,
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
        self.call(Method::POST, "/api/blackouts", Some(body)).await
    }

    #[tool(description = "Delete a blackout by id.")]
    async fn delete_blackout(
        &self,
        Parameters(IdArg { id }): Parameters<IdArg>,
    ) -> Result<String, String> {
        self.call(Method::DELETE, &format!("/api/blackouts/{id}"), None)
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
            Method::POST,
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
            Method::DELETE,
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
            Method::PUT,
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
            Method::POST,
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
            Method::PUT,
            &format!("/api/apps/{}", path_part(&s.app_id)),
            Some(json!({ "category_id": s.category_id })),
        )
        .await
    }
}

/// The router for the MCP listener: `/mcp` only. `hosts` are the names the agent host uses to reach
/// it; requests naming any other host are refused (DNS rebinding).
pub(crate) fn router(state: Arc<AppState>, hosts: &[String]) -> Router {
    let tools = Kidtime {
        api: crate::api_routes().with_state(state),
    };
    let config = StreamableHttpServerConfig::default().with_allowed_hosts(
        ["localhost", "127.0.0.1", "::1"]
            .into_iter()
            .map(String::from)
            .chain(hosts.iter().cloned()),
    );
    let service = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    Router::new().nest_service("/mcp", service)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use axum::http::StatusCode;

    use super::*;
    use crate::db;

    struct TestState {
        state: Arc<AppState>,
        path: std::path::PathBuf,
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn state(name: &str) -> TestState {
        let path =
            std::env::temp_dir().join(format!("kidtime-mcp-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let state = Arc::new(AppState {
            db: Mutex::new(db::Db::open(&path).unwrap()),
            agent_token: "token".into(),
            live: Mutex::new(HashMap::new()),
            auth: None,
        });
        TestState { state, path }
    }

    async fn initialize(app: Router, host: &str) -> StatusCode {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" } } });
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(Body::from(body.to_string()))
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn only_the_configured_hosts_are_served() {
        let test = state("hosts");
        let app = router(test.state.clone(), &["kidtime".into()]);
        assert_eq!(
            initialize(app.clone(), "kidtime:8471").await,
            StatusCode::OK
        );
        assert_eq!(
            initialize(app.clone(), "localhost:8471").await,
            StatusCode::OK
        );
        assert_ne!(
            initialize(app.clone(), "evil.example").await,
            StatusCode::OK
        );
        assert_ne!(initialize(app, "192.168.1.2:8471").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn tools_change_and_read_the_rules() {
        let test = state("tools");
        let tools = Kidtime {
            api: crate::api_routes().with_state(test.state.clone()),
        };
        // An agent's report makes kid1 a known account
        let at = chrono::Local::now().timestamp();
        let report = json!({ "host": "host-a", "agent_id": "a", "interval_secs": 15, "samples": [{
            "seq": 1, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": "active", "apps": [] }] }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, "Bearer token")
            .body(Body::from(report.to_string()))
            .unwrap();
        let response = crate::router(test.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let set = SetDay {
            user: "kid1".into(),
            weekday: "sat".into(),
            hours: vec![Hours {
                from: "07:30".into(),
                to: "21:00".into(),
            }],
            any_time: false,
            games_minutes: Some(90),
        };
        assert_eq!(tools.set_day_rule(Parameters(set)).await, Ok("done".into()));
        let rules: Value = serde_json::from_str(
            &tools
                .get_rules(Parameters(UserArg {
                    user: "kid1".into(),
                }))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            rules["days"][5],
            json!({ "restricted": true, "stretches": [{ "start_min": 450, "end_min": 1260 }],
                "budgets": { "1": 90 } })
        );
        // The API's validation answers through the tool
        let bad = NewTimer {
            user: "kid1".into(),
            minutes: 0,
            mode: "lock".into(),
        };
        assert!(
            tools
                .start_timer(Parameters(bad))
                .await
                .unwrap_err()
                .starts_with("422")
        );
    }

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
}
