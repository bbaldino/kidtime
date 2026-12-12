//! JSON handlers for rules, blackouts, the app catalogue and the would-have log.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Local, NaiveDateTime};
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use protocol::rules::{self, CategoryId, DayRule, Invalid};

pub enum ApiError {
    NotFound,
    Invalid(Invalid),
    Internal,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::NotFound => StatusCode::NOT_FOUND.into_response(),
            ApiError::Invalid(i) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": i.message, "field": i.field })),
            )
                .into_response(),
            ApiError::Internal => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("api: {e:#}");
        ApiError::Internal
    }
}

impl From<Invalid> for ApiError {
    fn from(i: Invalid) -> Self {
        ApiError::Invalid(i)
    }
}

pub(crate) fn invalid(field: &'static str, message: &str) -> ApiError {
    ApiError::Invalid(Invalid {
        field,
        message: message.into(),
    })
}

type Api<T> = Result<T, ApiError>;

/// The day a `?day=YYYY-MM-DD` asks for, or today without one. A day that hasn't happened is refused.
pub(crate) fn parse_day(text: Option<&str>) -> Api<chrono::NaiveDate> {
    let today = Local::now().date_naive();
    let Some(text) = text else { return Ok(today) };
    let day = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .map_err(|_| invalid("day", "The day must look like 2026-10-05."))?;
    if day > today {
        return Err(invalid("day", "That day hasn't happened yet."));
    }
    Ok(day)
}

fn check_weekday(weekday: u8) -> Api<()> {
    if weekday > 6 {
        Err(invalid(
            "weekday",
            "weekday must be 0 (Monday) to 6 (Sunday)",
        ))
    } else {
        Ok(())
    }
}

pub async fn get_rules(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
) -> Api<Json<serde_json::Value>> {
    let db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({
        "user": user,
        "enforce": db.enforce(&user)?,
        "days": db.week_rules(&user)?,
    })))
}

pub async fn put_rule(
    State(state): State<Arc<AppState>>,
    Path((user, weekday)): Path<(String, u8)>,
    Json(rule): Json<DayRule>,
) -> Api<StatusCode> {
    check_weekday(weekday)?;
    rules::validate_day(&rule)?;
    let mut db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    let known: Vec<CategoryId> = db.categories()?.into_iter().map(|(id, _)| id).collect();
    if rule.budgets.keys().any(|id| !known.contains(id)) {
        return Err(invalid("budgets", "unknown category"));
    }
    if rule.budgets.contains_key(&crate::db::IGNORED) {
        return Err(invalid("budgets", "ignored apps can't have a budget"));
    }
    db.set_day_rule(&user, weekday, &rule)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct SetEnforce {
    enforce: bool,
}

pub async fn put_enforce(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    Json(set): Json<SetEnforce>,
) -> Api<StatusCode> {
    let mut db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    db.set_enforce(&user, set.enforce)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct CopyRule {
    from: u8,
    to: Vec<u8>,
}

pub async fn copy_rule(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    Json(copy): Json<CopyRule>,
) -> Api<StatusCode> {
    if copy.from > 6 {
        return Err(invalid("from", "weekday must be 0 (Monday) to 6 (Sunday)"));
    }
    if copy.to.iter().any(|&d| d > 6) {
        return Err(invalid("to", "weekday must be 0 (Monday) to 6 (Sunday)"));
    }
    let mut db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    let rule = db.day_rule(&user, copy.from)?;
    for weekday in copy.to {
        db.set_day_rule(&user, weekday, &rule)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct CopyWeek {
    to: Vec<String>,
}

/// Replaces other accounts' whole weeks with this account's. Blackouts are not copied.
pub async fn copy_week(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    Json(copy): Json<CopyWeek>,
) -> Api<StatusCode> {
    let mut db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    if copy.to.is_empty() {
        return Err(invalid("to", "choose at least one account to copy to"));
    }
    if copy.to.contains(&user) {
        return Err(invalid("to", "an account can't be copied to itself"));
    }
    for target in &copy.to {
        if !db.is_account(target)? {
            return Err(invalid("to", "unknown account"));
        }
    }
    db.copy_week(&user, &copy.to)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_blackouts(
    State(state): State<Arc<AppState>>,
) -> Api<Json<Vec<crate::db::Blackout>>> {
    Ok(Json(
        state
            .db
            .lock()
            .unwrap()
            .blackouts(Local::now().naive_local())?,
    ))
}

#[derive(Deserialize)]
pub struct NewBlackout {
    user: Option<String>,
    start: String,
    end: String,
    #[serde(default)]
    note: String,
}

/// What `<input type="datetime-local">` sends, with or without seconds.
fn parse_local(field: &'static str, text: &str) -> Api<NaiveDateTime> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S"))
        .map_err(|_| invalid(field, "not a date and time"))
}

pub async fn post_blackout(
    State(state): State<Arc<AppState>>,
    Json(new): Json<NewBlackout>,
) -> Api<Response> {
    let start = parse_local("start", &new.start)?;
    let end = parse_local("end", &new.end)?;
    rules::validate_blackout(start, end)?;
    // One that has already ended would never be listed, so it could never be deleted either
    if end <= Local::now().naive_local() {
        return Err(invalid("end", "a blackout must end in the future"));
    }
    let mut db = state.db.lock().unwrap();
    if let Some(user) = &new.user
        && !db.is_account(user)?
    {
        return Err(invalid("user", "unknown account"));
    }
    let id = db.add_blackout(new.user.as_deref(), start, end, new.note.trim())?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))).into_response())
}

pub async fn delete_blackout(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Api<StatusCode> {
    if state.db.lock().unwrap().delete_blackout(id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

pub async fn get_apps(State(state): State<Arc<AppState>>) -> Api<Json<Vec<crate::db::AppEntry>>> {
    Ok(Json(state.db.lock().unwrap().apps()?))
}

#[derive(Deserialize)]
pub struct SetCategory {
    category_id: Option<CategoryId>,
}

pub async fn put_app(
    State(state): State<Arc<AppState>>,
    Path(app_id): Path<String>,
    Json(set): Json<SetCategory>,
) -> Api<StatusCode> {
    let mut db = state.db.lock().unwrap();
    if let Some(id) = set.category_id
        && !db.categories()?.iter().any(|(known, _)| *known == id)
    {
        return Err(invalid("category_id", "unknown category"));
    }
    if db.set_app_category(&app_id, set.category_id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

pub async fn get_categories(State(state): State<Arc<AppState>>) -> Api<Json<serde_json::Value>> {
    let categories = state.db.lock().unwrap().categories()?;
    Ok(Json(
        categories
            .into_iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect(),
    ))
}

#[derive(Deserialize)]
pub struct EventQuery {
    user: Option<String>,
}

#[derive(Deserialize)]
pub struct NewTimer {
    minutes: u32,
    mode: protocol::rules::TimerMode,
}

/// Starts (or replaces) a kid's timer.
pub async fn post_timer(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    Json(new): Json<NewTimer>,
) -> Api<Response> {
    if !(1..=240).contains(&new.minutes) {
        return Err(invalid("minutes", "a timer can be 1 to 240 minutes"));
    }
    let mut db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    let timer = db.start_timer(&user, new.minutes, new.mode, Local::now().naive_local())?;
    Ok((StatusCode::CREATED, Json(json!({ "ends": timer.ends }))).into_response())
}

/// Cancels a running timer, or lifts the stop after it ended.
pub async fn delete_timer(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
) -> Api<StatusCode> {
    if state.db.lock().unwrap().cancel_timer(&user)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Deserialize)]
pub struct NewMessage {
    users: Vec<String>,
    text: String,
}

/// Queues a message for each account; agents show it where the kid is at the computer.
pub async fn post_message(
    State(state): State<Arc<AppState>>,
    Json(new): Json<NewMessage>,
) -> Api<Response> {
    let text = new.text.trim();
    if text.is_empty() {
        return Err(invalid("text", "write a message"));
    }
    if text.chars().count() > crate::db::MAX_MESSAGE_CHARS {
        return Err(invalid("text", "a message can be at most 200 characters"));
    }
    let mut users = new.users;
    users.sort();
    users.dedup();
    if users.is_empty() {
        return Err(invalid("users", "choose who to send it to"));
    }
    let mut db = state.db.lock().unwrap();
    for user in &users {
        if !db.is_account(user)? {
            return Err(invalid("users", "unknown account"));
        }
    }
    let now = Local::now().timestamp();
    let ids = users
        .iter()
        .map(|user| db.add_message(user, text, now))
        .collect::<anyhow::Result<Vec<i64>>>()?;
    Ok((StatusCode::CREATED, Json(json!({ "ids": ids }))).into_response())
}

pub async fn get_messages(
    State(state): State<Arc<AppState>>,
) -> Api<Json<Vec<crate::db::MessageRow>>> {
    Ok(Json(state.db.lock().unwrap().recent_messages(20)?))
}

#[derive(Deserialize)]
pub struct DayQuery {
    /// `YYYY-MM-DD`; today when left out.
    pub(crate) day: Option<String>,
}

/// One account's timeline for a day: which app was in use when.
pub async fn get_timeline(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    Query(query): Query<DayQuery>,
) -> Api<Json<serde_json::Value>> {
    let day = parse_day(query.day.as_deref())?;
    let db = state.db.lock().unwrap();
    if !db.is_account(&user)? {
        return Err(ApiError::NotFound);
    }
    let (start, end) = crate::db::Db::day_bounds(day);
    Ok(Json(json!({
        "day": day,
        "start": start,
        "end": end,
        "blocks": db.timeline(&user, day)?,
    })))
}

pub async fn get_events(
    State(state): State<Arc<AppState>>,
    Query(query): Query<EventQuery>,
) -> Api<Json<Vec<crate::db::Event>>> {
    Ok(Json(
        state.db.lock().unwrap().events(query.user.as_deref(), 50)?,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{AppState, db, router};

    struct TestApp {
        state: Arc<AppState>,
        path: std::path::PathBuf,
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn app(name: &str) -> TestApp {
        let path =
            std::env::temp_dir().join(format!("kidtime-api-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let state = Arc::new(AppState {
            db: Mutex::new(db::Db::open(&path).unwrap()),
            agent_token: "token".into(),
            live: Mutex::new(HashMap::new()),
            auth: None,
        });
        TestApp { state, path }
    }

    async fn call(
        app: &TestApp,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(json) => {
                request = request.header("content-type", "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = router(app.state.clone())
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Makes `kid1` a known account with one app in the catalogue.
    async fn report(app: &TestApp, app_id: &str) {
        report_as(app, app_id, "active").await;
    }

    async fn report_as(app: &TestApp, app_id: &str, state: &str) {
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": "host-a", "agent_id": "a", "interval_secs": 15, "samples": [{
            "seq": 1, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": state, "apps": [{ "id": app_id, "name": "Some App" }] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rules_round_trip_and_copy() {
        let app = app("rules");
        report(&app, "steam:1").await;
        let rule = json!({ "restricted": true, "stretches": [{ "start_min": 375, "end_min": 1200 }], "budgets": { "1": 60 } });
        assert_eq!(
            call(&app, "PUT", "/api/rules/kid1/0", Some(rule.clone()))
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let copy = json!({ "from": 0, "to": [1, 4] });
        assert_eq!(
            call(&app, "POST", "/api/rules/kid1/copy", Some(copy))
                .await
                .0,
            StatusCode::NO_CONTENT
        );

        let (status, body) = call(&app, "GET", "/api/rules/kid1", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["days"].as_array().unwrap().len(), 7);
        assert_eq!(body["days"][0], rule);
        assert_eq!(body["days"][4], rule);
        assert_eq!(body["days"][2]["restricted"], false);
    }

    /// Makes `name` a known account.
    async fn report_for(app: &TestApp, name: &str) {
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": format!("host-{name}"), "agent_id": name, "interval_secs": 15, "samples": [{
            "seq": 1, "at": at, "elapsed_secs": 15,
            "users": [{ "user": name, "state": "active", "apps": [] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_week_can_be_copied_to_other_accounts() {
        let app = app("copy-to");
        for name in ["kid1", "kid2", "kid3"] {
            report_for(&app, name).await;
        }
        let rule = json!({ "restricted": true, "stretches": [{ "start_min": 375, "end_min": 1260 }], "budgets": { "1": 60 } });
        call(&app, "PUT", "/api/rules/kid1/0", Some(rule.clone())).await;
        call(&app, "PUT", "/api/rules/kid2/3", Some(rule.clone())).await;

        let copy = json!({ "to": ["kid2", "kid3"] });
        assert_eq!(
            call(&app, "POST", "/api/rules/kid1/copy-to", Some(copy))
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let kid1 = call(&app, "GET", "/api/rules/kid1", None).await.1["days"].clone();
        for name in ["kid2", "kid3"] {
            assert_eq!(
                call(&app, "GET", &format!("/api/rules/{name}"), None)
                    .await
                    .1["days"],
                kid1,
                "{name}"
            );
        }

        // Nothing is written when any target is wrong
        call(&app, "PUT", "/api/rules/kid3/6", Some(rule.clone())).await;
        let bad = json!({ "to": ["kid2", "nobody"] });
        let (status, body) = call(&app, "POST", "/api/rules/kid3/copy-to", Some(bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["field"], "to");
        assert_eq!(
            call(&app, "GET", "/api/rules/kid2", None).await.1["days"],
            kid1
        );

        let to_self = json!({ "to": ["kid1"] });
        assert_eq!(
            call(&app, "POST", "/api/rules/kid1/copy-to", Some(to_self))
                .await
                .1["field"],
            "to"
        );
        let empty = json!({ "to": [] });
        assert_eq!(
            call(&app, "POST", "/api/rules/kid1/copy-to", Some(empty))
                .await
                .1["field"],
            "to"
        );
        let unknown_source = json!({ "to": ["kid2"] });
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/rules/nobody/copy-to",
                Some(unknown_source)
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn rules_reject_bad_input() {
        let app = app("rules-bad");
        report(&app, "steam:1").await;
        let backwards =
            json!({ "restricted": true, "stretches": [{ "start_min": 700, "end_min": 600 }] });
        let (status, body) = call(&app, "PUT", "/api/rules/kid1/0", Some(backwards)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["field"], "stretches");
        assert!(body["error"].as_str().unwrap().contains("end after"));

        let ok = json!({ "restricted": false });
        assert_eq!(
            call(&app, "PUT", "/api/rules/kid1/7", Some(ok.clone()))
                .await
                .1["field"],
            "weekday"
        );
        assert_eq!(
            call(&app, "PUT", "/api/rules/nobody/0", Some(ok.clone()))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let unknown_category = json!({ "restricted": false, "budgets": { "99": 10 } });
        assert_eq!(
            call(&app, "PUT", "/api/rules/kid1/0", Some(unknown_category))
                .await
                .1["field"],
            "budgets"
        );
        let bad_copy = json!({ "from": 0, "to": [9] });
        assert_eq!(
            call(&app, "POST", "/api/rules/kid1/copy", Some(bad_copy))
                .await
                .1["field"],
            "to"
        );
    }

    #[tokio::test]
    async fn blackouts_add_list_delete() {
        let app = app("blackouts");
        report(&app, "steam:1").await;
        let body = json!({ "user": "kid1", "start": "2099-01-01T17:00", "end": "2099-01-01T19:00", "note": "dinner" });
        let (status, created) = call(&app, "POST", "/api/blackouts", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["id"].as_i64().unwrap();

        let (_, list) = call(&app, "GET", "/api/blackouts", None).await;
        assert_eq!(list[0]["note"], "dinner");
        assert_eq!(list[0]["start"], "2099-01-01T17:00:00");

        let backwards = json!({ "user": null, "start": "2099-01-01T19:00", "end": "2099-01-01T17:00", "note": "" });
        assert_eq!(
            call(&app, "POST", "/api/blackouts", Some(backwards))
                .await
                .1["field"],
            "end"
        );
        let unknown = json!({ "user": "nobody", "start": "2099-01-01T17:00", "end": "2099-01-01T19:00", "note": "" });
        assert_eq!(
            call(&app, "POST", "/api/blackouts", Some(unknown)).await.1["field"],
            "user"
        );
        let garbled =
            json!({ "user": null, "start": "tomorrow", "end": "2099-01-01T19:00", "note": "" });
        assert_eq!(
            call(&app, "POST", "/api/blackouts", Some(garbled)).await.1["field"],
            "start"
        );

        assert_eq!(
            call(&app, "DELETE", &format!("/api/blackouts/{id}"), None)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, "DELETE", &format!("/api/blackouts/{id}"), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn apps_can_be_categorised_whatever_their_id() {
        let app = app("apps");
        let id = "window:A/B: Game? 100%";
        report(&app, id).await;
        let (_, list) = call(&app, "GET", "/api/apps", None).await;
        assert_eq!(list[0]["app_id"], id);
        assert_eq!(list[0]["reviewed"], false);

        // Percent-encoded the way encodeURIComponent does it
        let uri = "/api/apps/window%3AA%2FB%3A%20Game%3F%20100%25";
        assert_eq!(
            call(&app, "PUT", uri, Some(json!({ "category_id": 1 })))
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, list) = call(&app, "GET", "/api/apps", None).await;
        assert_eq!(list[0]["category_id"], 1);
        assert_eq!(list[0]["reviewed"], true);

        assert_eq!(
            call(
                &app,
                "PUT",
                "/api/apps/nope",
                Some(json!({ "category_id": null }))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "PUT", uri, Some(json!({ "category_id": 99 })))
                .await
                .1["field"],
            "category_id"
        );
        let (_, categories) = call(&app, "GET", "/api/categories", None).await;
        assert_eq!(
            categories,
            json!([{ "id": 1, "name": "Games" }, { "id": 2, "name": "Ignored" }])
        );
    }

    #[tokio::test]
    async fn ignored_cannot_have_a_budget() {
        let app = app("ignored-budget");
        report(&app, "steam:1").await;
        let rule = json!({ "restricted": false, "budgets": { "2": 30 } });
        let (status, body) = call(&app, "PUT", "/api/rules/kid1/0", Some(rule)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["field"], "budgets");
    }

    #[tokio::test]
    async fn status_leaves_ignored_apps_out() {
        let app = app("status-ignored");
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": "host-a", "agent_id": "a", "interval_secs": 15, "samples": [{
            "seq": 1, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": "active", "apps": [
                { "id": "steam:1", "name": "Minecraft" },
                { "id": "org.example.Terminal", "name": "Terminal" },
            ] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(app.state.clone()).oneshot(request).await.unwrap();
        let uri = "/api/apps/org.example.Terminal";
        assert_eq!(
            call(&app, "PUT", uri, Some(json!({ "category_id": 2 })))
                .await
                .0,
            StatusCode::NO_CONTENT
        );

        let (_, status) = call(&app, "GET", "/api/status", None).await;
        let user = &status["users"][0];
        assert_eq!(user["apps_today"].as_array().unwrap().len(), 1);
        assert_eq!(user["apps_today"][0]["name"], "Minecraft");
        assert_eq!(user["sessions"][0]["apps"], json!(["Minecraft"]));
        // The day's total is time at the computer, whatever was running
        assert_eq!(user["today_secs"], 15);
    }

    /// Reports 15 counted seconds for `kid1` on `host-a`, `days_ago` days back.
    async fn report_days_ago(app: &TestApp, days_ago: i64, seq: u64) {
        let at = chrono::Local::now().timestamp() - days_ago * 86_400;
        let body = json!({ "host": "host-a", "agent_id": "past", "interval_secs": 15, "samples": [{
            "seq": seq, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": "active", "apps": [{ "id": "steam:1", "name": "Some Game" }] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(app.state.clone()).oneshot(request).await.unwrap();
    }

    #[tokio::test]
    async fn status_for_a_past_day_shows_that_days_usage() {
        let app = app("status-past-day");
        // Noon two days ago can't be told apart from "today" near midnight, so go by the server's own days
        report_days_ago(&app, 2, 1).await;
        let today = chrono::Local::now().date_naive();
        let past = (chrono::Local::now() - chrono::Duration::days(2)).date_naive();

        let (code, status) = call(&app, "GET", &format!("/api/status?day={past}"), None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(status["day"], past.to_string());
        assert_eq!(status["today"], today.to_string());
        let user = &status["users"][0];
        assert_eq!(user["user"], "kid1");
        assert_eq!(user["today_secs"], 15);
        assert_eq!(user["apps_today"][0]["name"], "Some Game");
        assert_eq!(user["hosts_today"][0]["name"], "host-a");
        // The chart's seven days end on the day asked for
        let days = user["days"].as_array().unwrap();
        assert_eq!(days.len(), 7);
        assert_eq!(days[6]["name"], past.to_string());
        assert_eq!(days[6]["secs"], 15);
        assert_eq!(user["week_secs"], 15);

        // Without a day it is today, where nothing was used
        let (_, status) = call(&app, "GET", "/api/status", None).await;
        assert_eq!(status["day"], today.to_string());
        let user = &status["users"][0];
        assert_eq!(user["today_secs"], 0);
        assert!(user["apps_today"].as_array().unwrap().is_empty());
        assert_eq!(user["days"][6]["name"], today.to_string());

        // A day with nothing recorded, long before the account existed, is an empty list
        let (code, status) = call(&app, "GET", "/api/status?day=2020-01-01", None).await;
        assert_eq!(code, StatusCode::OK);
        assert!(status["users"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn timeline_gives_a_days_blocks_and_leaves_out_ignored_apps() {
        let app = app("timeline");
        // Two minutes of a game and a terminal, two days ago
        let at = chrono::Local::now().timestamp() - 2 * 86_400;
        let samples: Vec<Value> = (0..8)
            .map(|i| {
                json!({ "seq": i + 1, "at": at + i * 15, "elapsed_secs": 15, "users": [{
                    "user": "kid1", "state": "active",
                    "apps": [{ "id": "steam:1", "name": "Some Game" }, { "id": "term", "name": "Terminal" }],
                }]})
            })
            .collect();
        let body =
            json!({ "host": "host-a", "agent_id": "t", "interval_secs": 15, "samples": samples });
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(app.state.clone()).oneshot(request).await.unwrap();
        let ignore = json!({ "category_id": 2 });
        call(&app, "PUT", "/api/apps/term", Some(ignore)).await;

        let day = chrono::DateTime::from_timestamp(at, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let (code, timeline) =
            call(&app, "GET", &format!("/api/timeline/kid1?day={day}"), None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(timeline["day"], day.to_string());
        assert!(timeline["start"].as_i64().unwrap() <= at);
        assert!(timeline["end"].as_i64().unwrap() > at);
        let blocks = timeline["blocks"].as_array().unwrap();
        // A sample covers the 15 seconds up to its time; near midnight part of it may fall on another day
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert_eq!(blocks[0]["name"], "Some Game");
        assert_eq!(blocks[0]["hosts"], json!(["host-a"]));
        let (start, end) = (
            blocks[0]["start"].as_i64().unwrap(),
            blocks[0]["end"].as_i64().unwrap(),
        );
        assert!((60..=120).contains(&(end - start)), "{start}..{end}");

        // Today has nothing; an unknown account and a bad day are refused
        let (code, today) = call(&app, "GET", "/api/timeline/kid1", None).await;
        assert_eq!(code, StatusCode::OK);
        assert!(today["blocks"].as_array().unwrap().is_empty());
        let (code, _) = call(&app, "GET", "/api/timeline/nobody", None).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, body) = call(&app, "GET", "/api/timeline/kid1?day=soon", None).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["field"], "day");
    }

    #[tokio::test]
    async fn status_refuses_a_day_that_is_malformed_or_in_the_future() {
        let app = app("status-bad-day");
        let tomorrow = (chrono::Local::now() + chrono::Duration::days(1)).date_naive();
        for day in ["yesterday", "2026-13-01", "", &tomorrow.to_string()] {
            let (code, body) = call(&app, "GET", &format!("/api/status?day={day}"), None).await;
            assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "day={day}");
            assert_eq!(body["field"], "day", "day={day}");
        }
    }

    #[tokio::test]
    async fn status_carries_the_decision_and_reports_log_events() {
        let app = app("status");
        report(&app, "steam:1").await;
        let (_, status) = call(&app, "GET", "/api/status", None).await;
        assert_eq!(status["users"][0]["restricted"], false);
        assert_eq!(
            status["users"][0]["decision"]["computer"]["state"],
            "allowed"
        );

        // No stretches on any day: never allowed
        for weekday in 0..7 {
            let rule = json!({ "restricted": true, "stretches": [] });
            call(
                &app,
                "PUT",
                &format!("/api/rules/kid1/{weekday}"),
                Some(rule),
            )
            .await;
        }
        let (_, status) = call(&app, "GET", "/api/status", None).await;
        assert_eq!(status["users"][0]["restricted"], true);
        assert_eq!(
            status["users"][0]["decision"]["computer"]["state"],
            "outside_schedule"
        );

        // The next report notices the change
        report(&app, "steam:1").await;
        let (_, events) = call(&app, "GET", "/api/events?user=kid1", None).await;
        assert_eq!(events[0]["kind"], "locked");
        assert_eq!(events[0]["detail"], "outside schedule");
        assert_eq!(
            call(&app, "GET", "/api/events", None)
                .await
                .1
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn events_are_logged_only_for_accounts_in_use() {
        let app = app("in-use");
        // The first report makes the account known, so rules can be set for it
        report_as(&app, "steam:1", "offline").await;
        for weekday in 0..7 {
            let rule = json!({ "restricted": true, "stretches": [] });
            let uri = format!("/api/rules/kid1/{weekday}");
            assert_eq!(
                call(&app, "PUT", &uri, Some(rule)).await.0,
                StatusCode::NO_CONTENT
            );
        }

        // Nobody is at the computer: there is nothing to lock
        report_as(&app, "steam:1", "offline").await;
        report_as(&app, "steam:1", "background").await;
        let (_, events) = call(&app, "GET", "/api/events", None).await;
        assert_eq!(events, json!([]));

        report_as(&app, "steam:1", "active").await;
        let (_, events) = call(&app, "GET", "/api/events", None).await;
        assert_eq!(events.as_array().unwrap().len(), 1);
        assert_eq!(events[0]["kind"], "locked");
        assert_eq!(events[0]["user"], "kid1");
    }

    #[tokio::test]
    async fn report_answers_with_a_snapshot_per_account() {
        let app = app("snapshot-response");
        report_for(&app, "kid1").await;
        call(
            &app,
            "PUT",
            "/api/accounts/kid1/enforce",
            Some(json!({ "enforce": true })),
        )
        .await;
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": "host-a", "agent_id": "kid1", "interval_secs": 15, "samples": [{
            "seq": 2, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": "active", "apps": [] }, { "user": "kid2", "state": "offline", "apps": [] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let parsed: protocol::ReportResponse = serde_json::from_slice(&bytes).unwrap();
        let users: Vec<&str> = parsed.accounts.iter().map(|a| a.user.as_str()).collect();
        assert_eq!(users, ["kid1", "kid2"]);
        assert!(parsed.accounts[0].enforce);
        assert!(!parsed.accounts[1].enforce);
    }

    #[tokio::test]
    async fn enforce_switch_round_trips_through_rules() {
        let app = app("enforce-api");
        report_for(&app, "kid1").await;
        assert_eq!(
            call(&app, "GET", "/api/rules/kid1", None).await.1["enforce"],
            false
        );
        let (status, _) = call(
            &app,
            "PUT",
            "/api/accounts/kid1/enforce",
            Some(json!({ "enforce": true })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            call(&app, "GET", "/api/rules/kid1", None).await.1["enforce"],
            true
        );
        assert_eq!(
            call(
                &app,
                "PUT",
                "/api/accounts/nobody/enforce",
                Some(json!({ "enforce": true }))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    async fn report_state(
        app: &TestApp,
        host: &str,
        seq: u64,
        user: &str,
        state: &str,
    ) -> serde_json::Value {
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": host, "agent_id": host, "interval_secs": 15, "samples": [{
            "seq": seq, "at": at, "elapsed_secs": 15,
            "users": [{ "user": user, "state": state, "apps": [] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn messages_go_to_the_first_pc_where_the_kid_is_present() {
        let app = app("messages");
        report_for(&app, "kid1").await;
        report_for(&app, "kid2").await;
        let (status, body) = call(
            &app,
            "POST",
            "/api/messages",
            Some(json!({ "users": ["kid1"], "text": "  dinner in 5 minutes  " })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["ids"].as_array().unwrap().len(), 1);

        // Not handed to a PC where kid1 is locked or offline
        let reply = report_state(&app, "host-a", 10, "kid1", "locked").await;
        assert!(reply.get("messages").is_none());
        // Handed to the PC where kid1 is at the computer, text trimmed
        let reply = report_state(&app, "host-b", 10, "kid1", "active").await;
        assert_eq!(
            reply["messages"],
            json!([{ "id": body["ids"][0], "user": "kid1", "text": "dinner in 5 minutes" }])
        );
        // Only once
        let reply = report_state(&app, "host-a", 11, "kid1", "active").await;
        assert!(reply.get("messages").is_none());

        let (_, recent) = call(&app, "GET", "/api/messages", None).await;
        assert_eq!(recent[0]["shown_host"], "host-b");
        assert_eq!(recent[0]["user"], "kid1");
    }

    #[tokio::test]
    async fn timers_are_started_shown_and_cancelled() {
        let app = app("timers-api");
        report_for(&app, "kid1").await;
        let (status, body) = call(
            &app,
            "POST",
            "/api/timers/kid1",
            Some(json!({ "minutes": 30, "mode": "lock" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(body["ends"].is_string());
        let (_, s) = call(&app, "GET", "/api/status", None).await;
        let user = s["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["user"] == "kid1")
            .unwrap()
            .clone();
        assert_eq!(user["timer"]["mode"], "lock");
        assert_eq!(user["timer"]["ended"], false);
        assert_eq!(user["timer"]["ends"], body["ends"]);
        // Replace with a games timer, then cancel
        call(
            &app,
            "POST",
            "/api/timers/kid1",
            Some(json!({ "minutes": 5, "mode": "games" })),
        )
        .await;
        let (_, s) = call(&app, "GET", "/api/status", None).await;
        assert_eq!(s["users"][0]["timer"]["mode"], "games");
        assert_eq!(
            call(&app, "DELETE", "/api/timers/kid1", None).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, "DELETE", "/api/timers/kid1", None).await.0,
            StatusCode::NOT_FOUND
        );
        let (_, s) = call(&app, "GET", "/api/status", None).await;
        assert!(s["users"][0]["timer"].is_null());
    }

    #[tokio::test]
    async fn starting_a_timer_validates_its_input() {
        let app = app("timers-bad");
        report_for(&app, "kid1").await;
        for minutes in [0, 241] {
            let (status, body) = call(
                &app,
                "POST",
                "/api/timers/kid1",
                Some(json!({ "minutes": minutes, "mode": "lock" })),
            )
            .await;
            assert_eq!(
                (status, body["field"].as_str()),
                (StatusCode::UNPROCESSABLE_ENTITY, Some("minutes")),
                "{minutes}"
            );
        }
        let (status, _) = call(
            &app,
            "POST",
            "/api/timers/kid1",
            Some(json!({ "minutes": 10, "mode": "nap" })),
        )
        .await;
        assert!(status.is_client_error());
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/timers/nobody",
                Some(json!({ "minutes": 10, "mode": "lock" }))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn sending_a_message_validates_its_input() {
        let app = app("messages-bad");
        report_for(&app, "kid1").await;
        let empty = json!({ "users": ["kid1"], "text": "   " });
        assert_eq!(
            call(&app, "POST", "/api/messages", Some(empty)).await.1["field"],
            "text"
        );
        let long = json!({ "users": ["kid1"], "text": "x".repeat(201) });
        assert_eq!(
            call(&app, "POST", "/api/messages", Some(long)).await.1["field"],
            "text"
        );
        let nobody = json!({ "users": [], "text": "hi" });
        assert_eq!(
            call(&app, "POST", "/api/messages", Some(nobody)).await.1["field"],
            "users"
        );
        let unknown = json!({ "users": ["kid1", "nobody"], "text": "hi" });
        assert_eq!(
            call(&app, "POST", "/api/messages", Some(unknown)).await.1["field"],
            "users"
        );
        // Nothing was stored by the rejected requests
        assert_eq!(call(&app, "GET", "/api/messages", None).await.1, json!([]));
        // Two kids at once
        let both = call(
            &app,
            "POST",
            "/api/messages",
            Some(json!({ "users": ["kid1", "kid1"], "text": "hi" })),
        )
        .await;
        assert_eq!(
            both.1["ids"].as_array().unwrap().len(),
            1,
            "duplicates collapse"
        );
    }

    #[tokio::test]
    async fn status_carries_enforce_overrun_and_errors() {
        let app = app("status-extras");
        let at = chrono::Local::now().timestamp();
        let body = json!({ "host": "host-a", "agent_id": "a", "interval_secs": 15, "samples": [{
            "seq": 1, "at": at, "elapsed_secs": 15,
            "users": [{ "user": "kid1", "state": "active", "apps": [], "overrun": ["Terminal"], "errors": ["lock failed: x"] }],
        }]});
        let request = Request::builder()
            .method("POST")
            .uri("/api/report")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(app.state.clone()).oneshot(request).await.unwrap();
        let user = &call(&app, "GET", "/api/status", None).await.1["users"][0];
        assert_eq!(user["enforce"], false);
        assert_eq!(user["overrun"], json!(["Terminal"]));
        assert_eq!(user["errors"], json!(["lock failed: x"]));
    }

    #[tokio::test]
    async fn a_blackout_that_has_already_ended_is_rejected() {
        let app = app("blackout-past");
        report(&app, "steam:1").await;
        let past = json!({ "user": "kid1", "start": "2001-01-01T17:00", "end": "2001-01-01T19:00", "note": "" });
        let (status, body) = call(&app, "POST", "/api/blackouts", Some(past)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["field"], "end");
        assert_eq!(body["error"], "a blackout must end in the future");
    }

    async fn text(app: &TestApp, uri: &str) -> String {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = router(app.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap()
    }

    /// A browser or proxy may keep `/app.js` longer than the server asks. The page therefore names
    /// its scripts and stylesheet with a stamp that changes whenever their content does, so a new
    /// page can never run an old script.
    #[tokio::test]
    async fn the_page_and_service_worker_name_assets_with_a_content_stamp() {
        let app = app("stamp");
        let page = text(&app, "/").await;
        let stamp = page
            .split("/app.js?v=")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the page loads app.js with a stamp");
        assert!(
            stamp.len() >= 8 && stamp.chars().all(|c| c.is_ascii_hexdigit()),
            "{stamp}"
        );
        for asset in ["/manage.js", "/style.css"] {
            assert!(page.contains(&format!("{asset}?v={stamp}\"")), "{asset}");
        }
        assert!(!page.contains("__ASSETS__"));

        let worker = text(&app, "/sw.js").await;
        assert!(!worker.contains("__ASSETS__"));
        assert!(worker.contains(&format!("kidtime-{stamp}")));
        assert!(worker.contains(&format!("/app.js?v={stamp}")));

        // The stamped address serves the same file
        assert_eq!(
            text(&app, &format!("/app.js?v={stamp}")).await,
            text(&app, "/app.js").await
        );
    }

    #[tokio::test]
    async fn with_the_login_check_on_only_report_and_health_are_open() {
        use crate::auth::{AccessConfig, Auth};
        let mut app = app("login");
        let keys = serde_json::from_value(json!({ "keys": [] })).unwrap();
        let auth = Auth::with_keys(
            AccessConfig {
                team: "https://team.example.com".into(),
                aud: "test-aud".into(),
            },
            keys,
        );
        Arc::get_mut(&mut app.state).unwrap().auth = Some(Arc::new(auth));

        for (method, uri) in [
            ("GET", "/"),
            ("GET", "/app.js"),
            ("GET", "/manage.js"),
            ("GET", "/manifest.webmanifest"),
            ("GET", "/api/status"),
            ("GET", "/api/timeline/kid1"),
            ("GET", "/api/rules/kid1"),
            ("PUT", "/api/rules/kid1/0"),
            ("PUT", "/api/accounts/kid1/enforce"),
            ("GET", "/api/messages"),
            ("POST", "/api/timers/kid1"),
            ("DELETE", "/api/timers/kid1"),
            ("POST", "/api/messages"),
            ("POST", "/api/rules/kid1/copy"),
            ("POST", "/api/rules/kid1/copy-to"),
            ("GET", "/api/blackouts"),
            ("POST", "/api/blackouts"),
            ("DELETE", "/api/blackouts/1"),
            ("GET", "/api/apps"),
            ("PUT", "/api/apps/x"),
            ("GET", "/api/categories"),
            ("GET", "/api/events"),
            // The MCP endpoint is only on its own listener, never this one
            ("POST", "/mcp"),
            ("GET", "/mcp"),
            // Unmatched paths and wrong methods must not reveal anything either
            ("GET", "/api/nope"),
            ("GET", "/a/b/c"),
            ("POST", "/api/status"),
            ("DELETE", "/"),
            ("HEAD", "/api/status"),
            ("OPTIONS", "/api/status"),
        ] {
            let (status, body) = call(&app, method, uri, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
            assert_eq!(body, Value::Null, "{method} {uri} must have an empty body");
        }
        assert_eq!(call(&app, "GET", "/healthz", None).await.0, StatusCode::OK);
        // The open paths answer other methods with 405 and an empty body
        for (method, uri) in [("GET", "/api/report"), ("POST", "/healthz")] {
            let (status, body) = call(&app, method, uri, None).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
            assert_eq!(body, Value::Null, "{method} {uri} must have an empty body");
        }
        report(&app, "steam:1").await;
    }
}
