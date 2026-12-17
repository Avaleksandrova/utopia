//! Expose the same queues and decision handlers as the web application.
use super::{
    admin::{invalid, Plan},
    forms::Actor,
    ApiResult, AppState,
};
use crate::{api::review_routes as routes, auth::AuthUser};
use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde_json::{json, Value};
use utopia_core::AppError;
use uuid::Uuid;

pub(super) const QUEUES: &[&str] = &[
    "pending",
    "duplicates",
    "conflicts",
    "unconfirmed",
    "lowconf",
    "mappings",
    "alignment",
    "errata",
    "violations",
    "defects",
    "merges",
    "agent",
];

pub(super) async fn summary(state: &AppState, a: Actor, user: AuthUser) -> ApiResult<Value> {
    let mut result = json!(
        routes::summary(State(state.clone()), user, Path(a.kb))
            .await?
            .0
    );
    let mut counts = json!(utopia_store::review::counts(&state.pool, a.kb).await?);
    let oldest = complete_alignment(state, a, &mut counts).await?;
    result["waiting"]["alignment"]["count"] = counts["alignment"].clone();
    if let Some(time) = oldest {
        let old = &result["waiting"]["alignment"]["oldest_at"];
        if old.is_null()
            || serde_json::from_value::<chrono::DateTime<chrono::Utc>>(old.clone())
                .is_ok_and(|v| v > time)
        {
            result["waiting"]["alignment"]["oldest_at"] = json!(time);
        }
    }
    result["waiting"]["mappings"] = json!({"count":counts["mappings"]});
    result["counts"] = counts;
    Ok(result)
}

// The standard counters omit proposed implication rules from alignment.
async fn complete_alignment(
    state: &AppState,
    a: Actor,
    counts: &mut Value,
) -> ApiResult<Option<chrono::DateTime<chrono::Utc>>> {
    let (n,oldest):(i64,Option<chrono::DateTime<chrono::Utc>>)=sqlx::query_as(
        "SELECT count(*),min(decided_at) FROM implication_rules WHERE kb_id=$1 AND status='proposed'")
        .bind(a.kb).fetch_one(&state.pool).await?;
    counts["alignment"] = json!(counts["alignment"].as_i64().unwrap_or_default() + n);
    Ok(oldest)
}

pub(super) async fn history(
    state: &AppState,
    a: Actor,
    user: AuthUser,
    page: i64,
    per: i64,
) -> ApiResult<Value> {
    if !(1..=100).contains(&per) || page < 1 {
        return Err(invalid("Некорректная страница.").into());
    }
    let offset = (page - 1).checked_mul(per).ok_or(AppError::NotFound)?;
    let mut result = routes::history(
        State(state.clone()),
        user,
        Path(a.kb),
        Query(routes::HistoryQuery {
            page: page - 1,
            per,
        }),
    )
    .await?
    .0;
    let approvals: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'tool',tool,'user_id',user_id,'created_at',created_at,
        'expires_at',expires_at,'decided_at',decided_at,'decision',decision,'status',
        CASE WHEN status='pending' AND expires_at<=now() THEN 'expired'
        WHEN status='running' AND expires_at<=now() THEN 'unknown'
        WHEN status='expired' AND decided_at IS NOT NULL THEN 'unknown' ELSE status END)
        FROM mcp_approvals WHERE kb_id=$1 ORDER BY created_at DESC,id DESC LIMIT $2 OFFSET $3",
    )
    .bind(a.kb)
    .bind(per)
    .bind(offset)
    .fetch_all(&state.pool)
    .await?;
    result["approvals"] = json!(approvals);
    Ok(result)
}

fn key(row: &Value) -> &Value {
    row.get("id").unwrap_or(&row["kind_word"])
}

pub(super) async fn list(
    state: &AppState,
    a: Actor,
    user: AuthUser,
    queue: &str,
    limit: i64,
    offset: i64,
) -> ApiResult<Value> {
    if !QUEUES.contains(&queue) || !(1..=200).contains(&limit) || offset < 0 {
        return Err(invalid("Проверьте очередь и границы страницы.").into());
    }
    let mut result = routes::list(
        State(state.clone()),
        user,
        Path(a.kb),
        Query(routes::ReviewQuery {
            queue: Some(queue.into()),
            types: None,
            limit: Some(limit),
            offset: Some(offset),
        }),
    )
    .await?
    .0;
    complete_alignment(state, a, &mut result["counts"]).await?;
    if let Some(rows) = result["items"].as_array_mut() {
        for row in rows {
            row["item_id"] = key(row).clone()
        }
    }
    Ok(result)
}

async fn find(
    state: &AppState,
    a: Actor,
    user: AuthUser,
    queue: &str,
    id: &str,
) -> ApiResult<Value> {
    if queue == "conflicts" {
        let row = utopia_store::temporal::open_conflict(
            &state.pool,
            a.kb,
            id.parse().map_err(|_| AppError::NotFound)?,
        )
        .await?
        .ok_or(AppError::NotFound)?;
        return Ok(json!(row));
    }
    let mut offset = 0;
    loop {
        let page = list(state, a, AuthUser(user.0.clone()), queue, 200, offset).await?;
        let rows = page["items"].as_array().ok_or(AppError::NotFound)?;
        if let Some(row) = rows.iter().find(|row| row["item_id"] == id) {
            return Ok(row.clone());
        }
        if rows.len() < 200 {
            return Err(AppError::NotFound.into());
        }
        offset += 200;
    }
}

fn date_field() -> Value {
    json!({"date":{"type":"string","title":"Дата (ГГГГ, ГГГГ-ММ, ГГГГ-ММ-ДД или RFC3339). Для закрытия старого факта по умолчанию берётся начало нового."}})
}

pub(super) async fn item(
    state: &AppState,
    a: Actor,
    user: AuthUser,
    queue: &str,
    id: &str,
) -> ApiResult<Plan> {
    let row = find(state, a, user, queue, id).await?;
    let mut extra = json!({});
    let choices: &'static [&'static str] = match queue {
        "conflicts" => {
            extra = date_field();
            &[
                "Отложить",
                "Закрыть старый факт",
                "Перенести начало нового факта на указанную дату",
                "Оставить оба",
                "Отклонить новый факт",
            ]
        }
        "duplicates" => &["Отложить", "Объединить", "Оставить раздельно"],
        "pending" | "lowconf" => &["Отложить", "Подтвердить", "Отклонить"],
        "unconfirmed" => {
            extra = date_field();
            &[
                "Отложить",
                "Подтвердить",
                "Отклонить",
                "Завершить действие факта в указанную дату",
            ]
        }
        "mappings" | "errata" => &["Отложить", "Подтвердить", "Отклонить"],
        "alignment" => match row["kind"].as_str() {
            Some("rule") => &["Отложить", "Принять правило", "Отклонить правило"],
            Some("kind_word") => {
                extra = json!({"class":{"type":"string","title":"Ключ типа из онтологии"}});
                &["Отложить", "Назначить указанный тип", "Оставить без типа"]
            }
            Some("phrase") => {
                extra = json!({"property":{"type":"string","title":"Ключ свойства из онтологии"},
                "direction":{"type":"string","title":"Направление","enum":["forward","reverse"]},
                "marks":{"type":"string","title":"Только для состояния, какую границу обозначает момент","enum":["start","end","none"]}});
                &["Отложить", "Привязать к свойству", "Оставить без привязки"]
            }
            _ => &[],
        },
        "defects" => &[
            "Отложить",
            "Отметить как исправленное",
            "Принять исключение",
        ],
        "violations" => {
            extra = json!({"fact_id":{"type":"string","title":"ID отзываемого факта из карточки"}});
            if row["kind"] == "derived_contradiction" {
                extra["date"] = json!({"type":"string","title":"Дата завершения левого факта"});
                &[
                    "Отложить",
                    "Принять исключение",
                    "Отметить аксиому как ослабленную",
                    "Отозвать указанный факт",
                    "Завершить левый факт в указанную дату",
                ]
            } else {
                &[
                    "Отложить",
                    "Принять исключение",
                    "Отметить аксиому как ослабленную",
                    "Отозвать указанный факт",
                ]
            }
        }
        "merges" if row["reverted_at"].is_null() => &["Отложить", "Отменить объединение"],
        "agent" => match (row["status"].as_str(), row["action"].as_str()) {
            (Some("proposed"), _) => &["Отложить", "Объединить", "Оставить раздельно"],
            (Some("applied"), Some("merge")) => &["Отложить", "Отменить объединение"],
            (Some("applied"), Some("keep")) => &["Отложить", "Объединить"],
            _ => &[],
        },
        _ => &[],
    };
    let ids: Vec<Uuid> = match queue {
        "conflicts" => vec![&row["old_fact_id"], &row["new_fact_id"]],
        "unconfirmed" | "lowconf" => vec![&row["id"]],
        "violations" => vec![&row["left_fact"], &row["right_fact"]],
        _ => vec![],
    }
    .into_iter()
    .filter_map(|v| serde_json::from_value(v.clone()).ok())
    .collect();
    let mut evidence = vec![];
    for fact in ids {
        let quotes: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('fact_id',e.fact_id,'chunk_id',e.chunk_id,
            'document_id',d.id,'version',e.doc_version,'quote',left(e.quote,800))
            FROM fact_evidence e JOIN documents d ON d.id=e.document_id
            WHERE e.fact_id=$1 AND d.kb_id=$2 AND d.deleted_at IS NULL AND d.purged_at IS NULL
            ORDER BY e.chunk_id,e.quote LIMIT 3",
        )
        .bind(fact)
        .bind(a.kb)
        .fetch_all(&state.pool)
        .await?;
        evidence.extend(quotes);
    }
    Ok(Plan {
        data: json!({"queue":queue,"item":row,"evidence":evidence}),
        choices,
        extra,
        batch: None,
    })
}

fn text<'a>(fields: &'a Value, k: &str) -> Option<&'a str> {
    fields[k].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn date(fields: &Value) -> ApiResult<(chrono::DateTime<chrono::Utc>, String)> {
    let raw = text(fields, "date").ok_or_else(|| invalid("Укажите дату."))?;
    if raw.contains(['T', ' ']) && chrono::DateTime::parse_from_rfc3339(raw).is_err() {
        return Err(invalid("Ожидается дата и время с часовым поясом.").into());
    }
    let (d, p) = utopia_extract::parse_time(raw).ok_or_else(|| invalid("Некорректная дата."))?;
    Ok((d, p.into()))
}

pub(super) async fn decide(
    state: &AppState,
    a: Actor,
    caller: crate::auth::SessionOrToken,
    row: &Value,
    c: usize,
    fields: &Value,
) -> ApiResult<Value> {
    let queue = row["queue"].as_str().ok_or(AppError::NotFound)?;
    let row = &row["item"];
    let id = key(row).as_str().ok_or(AppError::NotFound)?;
    let required = |name: &str| {
        text(fields, name)
            .map(String::from)
            .ok_or_else(|| invalid("Заполните необходимые поля для выбранного действия."))
    };
    let state = State(state.clone());
    if queue == "alignment" && row["kind"] == "kind_word" {
        let class = if c == 1 {
            Some(required("class")?)
        } else {
            None
        };
        return Ok(routes::decide_alignment_kind_word(
            state,
            caller,
            Path((a.kb, id.to_string())),
            Json(routes::DecideAlignmentKindWordReq { class }),
        )
        .await?
        .0);
    }
    let user = AuthUser(caller.user);
    let path = Path((a.kb, id.parse::<Uuid>().map_err(|_| AppError::NotFound)?));
    let out = match queue {
        "conflicts" => {
            let action = ["", "close", "retime_new", "keep", "reject_new"][c].to_owned();
            let (close_at, close_at_precision) = if c == 1 && text(fields, "date").is_some() {
                Some(date(fields)?).unzip()
            } else {
                (None, None)
            };
            let (new_from, new_from_precision) = if c == 2 {
                Some(date(fields)?).unzip()
            } else {
                (None, None)
            };
            routes::resolve_conflict(
                state,
                user,
                path,
                Json(routes::ConflictBody {
                    action,
                    close_at,
                    close_at_precision,
                    new_from,
                    new_from_precision,
                }),
            )
            .await?
        }
        "duplicates" => {
            routes::decide(
                state,
                user,
                path,
                Json(routes::DecideBody {
                    action: if c == 1 { "merge" } else { "keep" }.into(),
                    rationale: None,
                }),
            )
            .await?
        }
        "pending" => {
            routes::decide_pending(
                state,
                user,
                path,
                Json(routes::DecidePendingBody {
                    action: if c == 1 { "confirm" } else { "reject" }.into(),
                }),
            )
            .await?
        }
        "unconfirmed" | "lowconf" => match c {
            1 => routes::confirm_fact(state, user, path).await?,
            2 => routes::reject_fact(state, user, path).await?,
            3 => {
                let (valid_to, p) = date(fields)?;
                routes::close_fact(
                    state,
                    user,
                    path,
                    Json(routes::CloseFactBody {
                        valid_to,
                        valid_to_precision: Some(p),
                    }),
                )
                .await?
            }
            _ => return Err(AppError::Forbidden.into()),
        },
        "mappings" => {
            routes::decide_mapping(
                state,
                user,
                path,
                Json(routes::DecideMappingReq {
                    status: if c == 1 { "confirmed" } else { "rejected" }.into(),
                }),
            )
            .await?
        }
        "errata" => {
            routes::decide_errata(
                state,
                user,
                path,
                Json(routes::DecideErrataReq { approve: c == 1 }),
            )
            .await?
        }
        "alignment" if row["kind"] == "rule" => {
            routes::decide_alignment_rule(
                state,
                user,
                path,
                Json(routes::DecideAlignmentRuleReq { approve: c == 1 }),
            )
            .await?
            .1
        }
        "alignment" if row["kind"] == "phrase" => {
            let (property, direction, marks) = if c == 1 {
                (
                    Some(required("property")?),
                    Some(required("direction")?),
                    text(fields, "marks").map(String::from),
                )
            } else {
                (None, None, None)
            };
            routes::decide_alignment_phrase(
                state,
                user,
                path,
                Json(routes::DecideAlignmentPhraseReq {
                    property,
                    direction,
                    marks,
                }),
            )
            .await?
            .1
        }
        "violations" => {
            let fact_id = if c == 3 {
                Some(
                    required("fact_id")?
                        .parse()
                        .map_err(|_| invalid("Некорректный ID факта."))?,
                )
            } else {
                None
            };
            let (close_at, close_at_precision) = if c == 4 {
                Some(date(fields)?).unzip()
            } else {
                (None, None)
            };
            let resolution = [
                "",
                "accepted",
                "axiom_relaxed",
                "fact_retracted",
                "fact_closed",
            ][c]
                .into();
            routes::decide_violation(
                state,
                user,
                path,
                Json(routes::DecideViolationReq {
                    resolution,
                    fact_id,
                    close_at,
                    close_at_precision,
                }),
            )
            .await?
        }
        "defects" => {
            routes::decide_defect(
                state,
                user,
                path,
                Json(routes::DecideDefectReq {
                    resolution: if c == 1 { "fixed" } else { "accepted" }.into(),
                }),
            )
            .await?
        }
        "merges" => routes::revert_merge(state, user, path).await?,
        "agent" => {
            let action = if row["status"] == "applied" && row["action"] == "merge" {
                "revert"
            } else if c == 1 {
                "merge"
            } else {
                "keep"
            }
            .into();
            routes::agent_answer(
                state,
                user,
                path,
                Json(routes::AgentAnswerBody {
                    action,
                    rationale: None,
                }),
            )
            .await?
        }
        _ => return Err(AppError::Forbidden.into()),
    };
    Ok(out.0)
}
