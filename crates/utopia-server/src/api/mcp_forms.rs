//! Shared form transport. The conflict rehearsal never changes the graph.
use super::{
    ok, rpc_err, ApiResult, AppState, HeaderMap, IntoResponse, Response, Role, StatusCode,
};
use axum::response::{
    sse::{Event, KeepAlive},
    Sse,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use uuid::Uuid;

pub(super) const TOOL: &str = "preview_conflict_review";
const SESSION: &str = "mcp-session-id";
const TTL: Duration = Duration::from_secs(3600);
const CHOICES: [&str; 3] = ["Первый факт", "Второй факт", "Отложить"];

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Actor {
    pub(super) kb: Uuid,
    pub(super) user: Uuid,
    pub(super) token: Uuid,
}

impl Actor {
    pub(super) fn new(
        auth: &utopia_store::tokens::Authenticated,
        kb: Uuid,
        write_role: Option<Role>,
    ) -> Option<Self> {
        (write_role >= Some(Role::Admin) && auth.kb_ids.as_deref() == Some(&[kb][..])).then_some(
            Self {
                kb,
                user: auth.user_id,
                token: auth.token_id,
            },
        )
    }
}

#[derive(Default)]
pub(crate) struct FormSessions {
    sessions: Mutex<HashMap<Uuid, Arc<Session>>>,
    decisions: Mutex<HashMap<String, Decision>>,
}

// The interactive client resumes a cancelled call in a new transport session.
// Keep only an opaque snapshot digest and a one-use field ID, never the payload.
const RESUME_WINDOW: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_DECISIONS: usize = 4096;

enum Decision {
    Waiting { id: Uuid, deadline: Instant },
    Running,
}

pub(super) struct Ticket {
    fingerprint: String,
    pub id: Uuid,
}

pub(super) struct Claim<'a> {
    registry: &'a FormSessions,
    fingerprint: &'a str,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.registry
            .decisions
            .lock()
            .unwrap()
            .remove(self.fingerprint);
    }
}

pub(super) struct Session {
    actor: Actor,
    started: Instant,
    pending: Mutex<HashMap<Uuid, oneshot::Sender<Value>>>,
}

impl FormSessions {
    pub(super) fn ticket(
        &self,
        fingerprint: String,
        preview_deadline: Option<Instant>,
    ) -> ApiResult<Ticket> {
        let mut decisions = self.decisions.lock().unwrap();
        let now = Instant::now();
        decisions
            .retain(|_, entry| !matches!(entry, Decision::Waiting{deadline,..} if *deadline<=now));
        let id = match decisions.get(&fingerprint) {
            Some(Decision::Waiting { id, .. }) => *id,
            Some(Decision::Running) => {
                return Err(super::admin::invalid("Операция уже выполняется.").into())
            }
            None => {
                if decisions.len() >= MAX_DECISIONS {
                    return Err(
                        super::admin::invalid("Слишком много незавершённых запросов.").into(),
                    );
                }
                let deadline = preview_deadline.unwrap_or(now + RESUME_WINDOW);
                if deadline <= now {
                    return Err(super::admin::invalid("Срок предпросмотра истёк.").into());
                }
                let id = Uuid::new_v4();
                decisions.insert(fingerprint.clone(), Decision::Waiting { id, deadline });
                id
            }
        };
        Ok(Ticket { fingerprint, id })
    }

    pub(super) fn claim<'a>(&'a self, ticket: &'a Ticket) -> ApiResult<Claim<'a>> {
        let mut decisions = self.decisions.lock().unwrap();
        match decisions.get_mut(&ticket.fingerprint) {
            Some(entry) if matches!(&*entry,Decision::Waiting{id,deadline} if *id==ticket.id && *deadline>Instant::now()) =>
            {
                *entry = Decision::Running;
                Ok(Claim {
                    registry: self,
                    fingerprint: &ticket.fingerprint,
                })
            }
            _ => Err(super::admin::invalid("Согласование уже использовано или истекло.").into()),
        }
    }

    pub(super) fn negotiate(&self, actor: Option<Actor>, params: &Value, headers: &mut HeaderMap) {
        let Some(actor) = actor else { return };
        let Some(cap) = params
            .pointer("/capabilities/elicitation")
            .and_then(Value::as_object)
        else {
            return;
        };
        if !cap.is_empty() && !cap.get("form").is_some_and(Value::is_object) {
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| s.started.elapsed() < TTL);
        if sessions.len() >= 1024 {
            return;
        }
        let id = Uuid::new_v4();
        sessions.insert(
            id,
            Arc::new(Session {
                actor,
                started: Instant::now(),
                pending: Mutex::default(),
            }),
        );
        headers.insert(SESSION, id.to_string().parse().unwrap());
    }

    pub(super) fn close(&self, headers: &HeaderMap, actor: Option<Actor>) -> StatusCode {
        let Some(id) = headers
            .get(SESSION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            return StatusCode::BAD_REQUEST;
        };
        let mut sessions = self.sessions.lock().unwrap();
        if !sessions.get(&id).is_some_and(|s| Some(s.actor) == actor) {
            return StatusCode::NOT_FOUND;
        }
        if let Some(session) = sessions.remove(&id) {
            session.pending.lock().unwrap().clear();
        }
        StatusCode::NO_CONTENT
    }

    pub(super) fn lookup(&self, headers: &HeaderMap, actor: Option<Actor>) -> Option<Arc<Session>> {
        let id = Uuid::parse_str(headers.get(SESSION)?.to_str().ok()?).ok()?;
        let session = self.sessions.lock().unwrap().get(&id)?.clone();
        (session.actor == actor? && session.started.elapsed() < TTL).then_some(session)
    }
}

pub(super) fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Показать администратору пробную форму выбора по открытому временному конфликту. Без conflict_id используется учебный пример. Решение не применяется.",
        "inputSchema": {
            "type": "object",
            "properties": {"conflict_id": {"type": "string", "format": "uuid"}},
            "additionalProperties": false
        }
    })
}

// Drop pending requests on reply, timeout or disconnect.
struct Pending {
    id: Uuid,
    session: Arc<Session>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.session.pending.lock().unwrap().remove(&self.id);
    }
}

pub(super) fn receive(session: Option<Arc<Session>>, req: &Value) -> Response {
    let Some(session) = session else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(id) = req["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if req["jsonrpc"] != "2.0" || req.get("result").is_some() == req.get("error").is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(sender) = session.pending.lock().unwrap().remove(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if sender.send(req["result"].clone()).is_err() {
        return StatusCode::GONE.into_response();
    }
    StatusCode::ACCEPTED.into_response()
}

fn outcome(result: &Value, key: &str, choices: &[&str], extra: &Value) -> Value {
    match result["action"].as_str() {
        Some(action @ ("decline" | "cancel")) => json!({"action":action}),
        Some("accept") => {
            if let Some(fields) = result["content"].as_object() {
                if let Some(choice) = fields.get(key).and_then(Value::as_str) {
                    if choices.contains(&choice)
                        && fields.iter().all(|(k, v)| {
                            k == key
                                || (extra.get(k).is_some()
                                    && (v.is_null() || v.as_str().is_some_and(|s| s.len() <= 2048)))
                        })
                    {
                        if extra.is_object() {
                            return json!({"action":"accept","choice":choice,"fields":fields});
                        }
                        return json!({"action":"accept", "choice":choice});
                    }
                }
            }
            json!({"action":"invalid"})
        }
        _ => json!({"action":"invalid"}),
    }
}

fn sse(data: Value) -> Result<Event, std::convert::Infallible> {
    Ok(Event::default().event("message").data(data.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    conflict_id: Option<Uuid>,
}

pub(super) async fn preview(
    state: &AppState,
    session: Arc<Session>,
    headers: &HeaderMap,
    id: Option<Value>,
    args: Value,
) -> ApiResult<Response> {
    let Ok(args) = serde_json::from_value::<Arguments>(args) else {
        return Ok(rpc_err(id, -32602, "Expected optional conflict_id only").into_response());
    };
    let actor = session.actor;
    let (label, facts, snapshot) = if let Some(conflict) = args.conflict_id {
        let Some(row) =
            utopia_store::temporal::open_conflict(&state.pool, actor.kb, conflict).await?
        else {
            return Ok(
                rpc_err(id, -32602, "Open conflict not found in this knowledge base")
                    .into_response(),
            );
        };
        let fact = |subject: &str,
                    object: Option<&str>,
                    date: Option<chrono::DateTime<chrono::Utc>>,
                    precision: Option<&str>| {
            let since = date
                .map(|d| d.to_rfc3339())
                .unwrap_or_else(|| "не указана".into());
            format!(
                "{subject} — {} — {}. Дата начала: {since} ({})",
                row.predicate_label,
                object.unwrap_or("∅"),
                precision.unwrap_or("без точности")
            )
        };
        (
            format!("Конфликт {conflict}"),
            [
                fact(
                    &row.old_subject,
                    row.old_object.as_deref(),
                    row.old_valid_from,
                    row.old_valid_from_precision.as_deref(),
                ),
                fact(
                    &row.new_subject,
                    row.new_object.as_deref(),
                    row.new_valid_from,
                    row.new_valid_from_precision.as_deref(),
                ),
            ],
            json!(row),
        )
    } else {
        (
            "Учебный пример".into(),
            [
                "Компания А — директор — Иванов".into(),
                "Компания А — директор — Петров".into(),
            ],
            Value::Null,
        )
    };

    let message = format!("{label}. Какой факт вы бы выбрали? Это проверка формы. Граф и очередь не изменятся.\n1. {}\n2. {}", facts[0], facts[1]);
    // Keep the field key across retries but issue a fresh JSON-RPC ID.
    let digest = Sha256::digest(
        json!([
            actor.kb,
            actor.user,
            actor.token,
            snapshot,
            message,
            CHOICES
        ])
        .to_string(),
    );
    let key = format!("choice_{}", URL_SAFE_NO_PAD.encode(digest));
    let _ = utopia_store::audit::record(
        &state.pool,
        Some(actor.kb),
        actor.user,
        "mcp.tool_called",
        "personal_token",
        Some(actor.token),
        json!({"tool":TOOL, "preview":true}),
    )
    .await;
    let channel = match reserve(session, headers, id) {
        Ok(ch) => ch,
        Err(response) => return Ok(response),
    };
    ask(
        channel,
        Form {
            message,
            key,
            extra: Value::Null,
            choices: &CHOICES,
        },
        move |mut result| async move {
            result["conflict_id"] = json!(args.conflict_id);
            result
        },
    )
}

pub(super) struct Form {
    pub message: String,
    pub extra: Value,
    pub key: String,
    pub choices: &'static [&'static str],
}

pub(super) struct Channel {
    id: Option<Value>,
    pending: Pending,
    receiver: oneshot::Receiver<Value>,
}

pub(super) fn reserve(
    session: Arc<Session>,
    headers: &HeaderMap,
    id: Option<Value>,
) -> Result<Channel, Response> {
    let accepts_sse = headers
        .get_all("accept")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        });
    if !accepts_sse {
        return Err(rpc_err(id, -32600, "Accept: text/event-stream required").into_response());
    }
    let request_id = Uuid::new_v4();
    let (sender, receiver) = oneshot::channel();
    {
        let mut requests = session.pending.lock().unwrap();
        if requests.len() >= 8 {
            return Err(StatusCode::TOO_MANY_REQUESTS.into_response());
        }
        requests.insert(request_id, sender);
    }
    let pending = Pending {
        id: request_id,
        session,
    };

    Ok(Channel {
        id,
        pending,
        receiver,
    })
}

pub(super) fn ask<F, Fut>(channel: Channel, form: Form, finish: F) -> ApiResult<Response>
where
    F: FnOnce(Value) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Value> + Send + 'static,
{
    let Channel {
        id,
        pending,
        receiver,
    } = channel;
    let request_id = pending.id;
    let Form {
        message,
        key,
        choices,
        extra,
    } = form;
    let mut properties = extra.clone().as_object().cloned().unwrap_or_default();
    properties.insert(
        key.clone(),
        json!({"title":"Ваш выбор","type":"string","enum":choices}),
    );
    let request = json!({
        "jsonrpc": "2.0", "id": request_id, "method": "elicitation/create",
        "params": {
            "mode":"form", "message":message,
            "requestedSchema":{
                "type":"object", "required":[key],
                "properties":properties
            }
        }
    });
    let stream = async_stream::stream! {
        yield sse(request);
        let mut result = match tokio::time::timeout(Duration::from_secs(90), receiver).await {
            Ok(Ok(reply)) => outcome(&reply, &key, choices, &extra),
            _ => json!({"action":"timeout"})
        };
        drop(pending);
        result["applied"] = json!(false);
        let result = finish(result).await;
        let failed = result.get("error").is_some() || matches!(result["action"].as_str(), Some("timeout" | "invalid"));
        yield sse(ok(id, json!({
            "content":[{"type":"text", "text":result.to_string()}],
            "structuredContent":result, "isError":failed
        })).0);
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}
