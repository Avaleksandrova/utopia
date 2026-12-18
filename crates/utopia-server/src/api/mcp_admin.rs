//! Admin tools share a single approval boundary. Tool arguments are never decisions.
use super::{
    authorize,
    batch::{Batch, Source},
    files,
    forms::{self, Actor, Form, Session},
    ops, review, rpc_err, ApiResult, AppState, HeaderMap, IntoResponse, Response,
};
use crate::{auth::AuthUser, owl_import::sha256_hex};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use utopia_core::AppError;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    ApplyOntologyImport {
        preview_id: Uuid,
    },
    CreateFolder {
        name: String,
        parent_id: Option<Uuid>,
    },
    UploadDocumentFromUrl {
        url: Option<String>,
        filename: Option<String>,
        files: Option<Vec<Source>>,
        folder_id: Option<Uuid>,
    },
    ListOntologyProposals {},
    PreviewTypeResolution {},
    RequestOntologyDecision {
        target: ops::Target,
        recommendation: String,
        reason: String,
    },
    RunConsistencyCheck {},
    GetJobStatus {
        job_id: i64,
    },
    ReprocessDocument {
        document_id: Uuid,
    },
    GetReviewSummary {},
    ListReviewItems {
        queue: String,
        limit: Option<i64>,
        offset: Option<i64>,
    },
    GetReviewItem {
        queue: String,
        item_id: String,
    },
    GetReviewHistory {
        page: Option<i64>,
        per: Option<i64>,
    },
    RequestReviewDecision {
        queue: String,
        item_id: String,
        recommendation: String,
        reason: String,
    },
}

pub(super) fn tools(interactive: bool) -> Vec<Value> {
    use files::tool;
    let queue = json!({"type":"string","enum":review::QUEUES});
    let item = json!({"type":"string","description":"item_id из list_review_items"});
    let mut list = vec![
        tool(
            "get_review_summary",
            "Сводка вопросов администратора текущей базы.",
            json!({}),
            &[],
        ),
        tool(
            "list_review_items",
            "Список вопросов очереди, включая историю действий агента и объединений.",
            json!({"queue":queue,"limit":{"type":"integer","minimum":1,"maximum":200},"offset":{"type":"integer","minimum":0}}),
            &["queue"],
        ),
        tool(
            "get_review_item",
            "Карточка, доступные решения и источники по вопросу.",
            json!({"queue":queue,"item_id":item}),
            &["queue", "item_id"],
        ),
        tool(
            "get_review_history",
            "Журнал принятых решений Utopia. Страницы с 1.",
            json!({"page":{"type":"integer","minimum":1},"per":{"type":"integer","minimum":1,"maximum":100}}),
            &[],
        ),
    ];
    list.extend([
        tool(
            "list_ontology_proposals",
            "Открытые предложения агента по онтологии базы.",
            json!({}),
            &[],
        ),
        tool(
            "get_job_status",
            "Состояние задания текущей базы.",
            json!({"job_id":{"type":"integer","minimum":1}}),
            &["job_id"],
        ),
    ]);
    if interactive {
        list.push(tool("preview_type_resolution","С согласия администратора обновить индекс типов и подобрать варианты типов сущностей. Используется модель эмбеддингов.",json!({}),&[]));
        list.extend([
            tool("request_ontology_decision","Согласовать предложение (proposal, section и key), правило (refinement, from_type_id и to_type_id, необязательно entity_ids) или откат типов (undo_batch, batch_id).",json!({"target":ops::schema(),"recommendation":{"type":"string"},"reason":{"type":"string"}}),&["target","recommendation","reason"]),
            tool("run_consistency_check","Запросить согласие на проверку согласованности графа с обновлением очередей.",json!({}),&[]),
            tool("reprocess_document","После согласования повторно запустить обработку документа.",json!({"document_id":{"type":"string","format":"uuid"}}),&["document_id"])
        ]);
        list.push(tool("request_review_decision","Показать администратору варианты и рекомендацию с обоснованием. Выбор делает только администратор.",json!({"queue":queue,"item_id":item,"recommendation":{"type":"string"},"reason":{"type":"string"}}),&["queue","item_id","recommendation","reason"]));
    }
    list
}

pub(super) fn is_tool(name: &str) -> bool {
    matches!(
        name,
        "create_folder"
            | "apply_ontology_import"
            | "upload_document_from_url"
            | "list_ontology_proposals"
            | "preview_type_resolution"
            | "request_ontology_decision"
            | "run_consistency_check"
            | "get_job_status"
            | "reprocess_document"
            | "get_review_summary"
            | "list_review_items"
            | "get_review_item"
            | "get_review_history"
            | "request_review_decision"
    )
}

pub(super) fn invalid(msg: &str) -> AppError {
    AppError::Validation(msg.into())
}

pub(super) struct Plan {
    pub data: Value,
    pub choices: &'static [&'static str],
    pub extra: Value,
    pub batch: Option<Batch>,
}
impl Plan {
    pub fn simple(data: Value, choices: &'static [&'static str]) -> Self {
        Self {
            data,
            choices,
            extra: json!({}),
            batch: None,
        }
    }
}

pub(super) async fn destination(state: &AppState, a: Actor, id: Option<Uuid>) -> ApiResult<Value> {
    Ok(match id {
        Some(id) => json!({"folder":files::folder(state,a.kb,id).await?,"id":id}),
        None => json!("Корень базы"),
    })
}

fn explain(plan: &mut Plan, recommendation: &str, reason: &str) -> ApiResult<()> {
    for s in [recommendation, reason] {
        if s.trim().is_empty() || s.len() > 4096 {
            return Err(invalid("Нужны краткая рекомендация и обоснование.").into());
        }
    }
    plan.data["Рекомендация агента"] = json!(recommendation);
    plan.data["Обоснование"] = json!(reason);

    Ok(())
}

impl Request {
    async fn prepare(&self, state: &AppState, a: Actor, user: AuthUser) -> ApiResult<Plan> {
        Ok(match self {
            Self::ApplyOntologyImport { preview_id } => {
                super::imports::inspect(state, a, *preview_id)?
                    .map_err(|_| invalid("Импорт уже обработан."))?
            }
            Self::CreateFolder { name, parent_id } => Plan::simple(
                json!({"Папка":name,"Родитель":destination(state,a,*parent_id).await?}),
                &["Отмена", "Создать папку"],
            ),
            Self::UploadDocumentFromUrl {
                url,
                filename,
                folder_id,
                files,
            } => {
                Batch::prepare(
                    state,
                    a,
                    url.as_deref(),
                    filename.as_deref(),
                    files.as_deref(),
                    *folder_id,
                )
                .await?
            }
            Self::PreviewTypeResolution {} => Plan::simple(
                json!({"Операция":"Обновление индекса типов и подбор вариантов с помощью модели эмбеддингов. Типы сущностей не изменятся."}),
                &["Отмена", "Обновить индекс и подобрать варианты"],
            ),
            Self::RunConsistencyCheck {} => Plan::simple(
                json!({"Операция":"Проверка согласованности с обновлением очередей нарушений и дефектов"}),
                &["Отмена", "Запустить проверку"],
            ),
            Self::ReprocessDocument { document_id } => {
                ops::document(state, a, *document_id).await?
            }
            Self::RequestOntologyDecision {
                target,
                recommendation,
                reason,
            } => {
                let mut plan = target.prepare(state, a).await?;
                explain(&mut plan, recommendation, reason)?;
                plan
            }
            Self::RequestReviewDecision {
                queue,
                item_id,
                recommendation,
                reason,
            } => {
                let mut plan = review::item(state, a, user, queue, item_id).await?;
                if plan.choices.is_empty() {
                    return Err(invalid("Нет доступных решений.").into());
                }
                explain(&mut plan, recommendation, reason)?;
                plan
            }
            _ => return Err(AppError::Forbidden.into()),
        })
    }

    async fn execute(
        &self,
        state: &AppState,
        a: Actor,
        caller: crate::auth::SessionOrToken,
        plan: &Plan,
        choice: usize,
        fields: &Value,
    ) -> ApiResult<Value> {
        if let Some(batch) = &plan.batch {
            return batch.apply(state, a, &plan.data).await;
        }
        let user = AuthUser(caller.user.clone());
        let current = self.prepare(state, a, AuthUser(user.0.clone())).await?;
        if current.data != plan.data
            || current.choices != plan.choices
            || current.extra != plan.extra
        {
            return Err(invalid("Данные изменились. Запросите согласование заново.").into());
        }
        match self {
            Self::ApplyOntologyImport { preview_id } => {
                Ok(super::imports::execute(state, a, *preview_id).await?)
            }
            Self::CreateFolder { name, parent_id } => {
                Ok(files::create_folder(state, a, name, *parent_id).await?)
            }
            Self::PreviewTypeResolution {} => {
                Ok(crate::api::ontology_routes::type_resolution_preview(
                    axum::extract::State(state.clone()),
                    user,
                    axum::extract::Path(a.kb),
                )
                .await?
                .0)
            }
            Self::RunConsistencyCheck {} => ops::check(state, a, user).await,
            Self::ReprocessDocument { document_id } => {
                ops::reprocess(state, user, *document_id).await
            }
            Self::RequestOntologyDecision { target, .. } => {
                target
                    .execute(state, a, user, choice, fields, &plan.data)
                    .await
            }
            Self::RequestReviewDecision { .. } => {
                review::decide(state, a, caller, &plan.data, choice, fields).await
            }
            _ => Err(AppError::Forbidden.into()),
        }
    }
}

fn failure(error: AppError) -> Value {
    let message = match error {
        AppError::Validation(msg) => msg,
        AppError::NotFound => "Объект не найден в этой базе или уже обработан.".into(),
        AppError::Forbidden | AppError::Unauthorized => "Недостаточно прав.".into(),
        _ => "Не удалось выполнить операцию. Проверьте текущее состояние и журнал.".into(),
    };
    json!({"error":message})
}

pub(super) async fn call(
    state: &AppState,
    a: Actor,
    session: Option<Arc<Session>>,
    headers: &HeaderMap,
    id: Option<Value>,
    name: &str,
    args: Value,
) -> ApiResult<Response> {
    let Ok(req) = serde_json::from_value::<Request>(json!({(name):args})) else {
        return Ok(rpc_err(id, -32602, "Invalid admin arguments").into_response());
    };
    if !args.is_object() {
        return Ok(rpc_err(id, -32602, "Expected object").into_response());
    }
    let (u, _, kb, _) = authorize(state, headers, a.kb).await?;
    let user = AuthUser(u);
    let read = match &req {
        Request::ListOntologyProposals {} => ops::proposals(state, a).await,

        Request::GetJobStatus { job_id } => crate::api::jobs_routes::job_in_kb(
            axum::extract::State(state.clone()),
            user,
            axum::extract::Path((a.kb, *job_id)),
        )
        .await
        .map(|r| r.0),
        Request::GetReviewSummary {} => review::summary(state, a, user).await,
        Request::ListReviewItems {
            queue,
            limit,
            offset,
        } => {
            review::list(
                state,
                a,
                user,
                queue,
                limit.unwrap_or(25),
                offset.unwrap_or(0),
            )
            .await
        }
        Request::GetReviewItem { queue, item_id } => review::item(state, a, user, queue, item_id)
            .await
            .map(|p| json!({"details":p.data,"choices":p.choices,"fields":p.extra})),
        Request::GetReviewHistory { page, per } => {
            review::history(state, a, user, page.unwrap_or(1), per.unwrap_or(25)).await
        }
        _ => {
            let Some(session) = session else {
                return Ok(rpc_err(id, -32601, "Interactive form support required").into_response());
            };
            if let Request::ApplyOntologyImport { preview_id } = &req {
                match super::imports::inspect(state, a, *preview_id) {
                    Ok(Err(body)) => {
                        return Ok(files::result(id, &body, body.get("error").is_some()))
                    }
                    Err(_) => {
                        return Ok(rpc_err(id, -32602, "Missing or expired preview").into_response())
                    }
                    Ok(Ok(_)) => {}
                }
            }
            let plan = match req.prepare(state, a, user).await {
                Ok(p) => p,
                Err(e) => return Ok(files::result(id, &failure(e.0), true)),
            };
            let fingerprint = sha256_hex(
                json!([
                    a.kb,
                    a.user,
                    a.token,
                    name,
                    args,
                    kb.name,
                    plan.data,
                    plan.choices,
                    plan.extra
                ])
                .to_string()
                .as_bytes(),
            );
            let preview_deadline = if let Request::ApplyOntologyImport { preview_id } = &req {
                Some(super::imports::deadline(state, a, *preview_id)?)
            } else {
                None
            };
            let channel = match forms::reserve(session, headers, id) {
                Ok(channel) => channel,
                Err(response) => return Ok(response),
            };
            let ticket = state.mcp_forms.ticket(fingerprint, preview_deadline)?;
            let message=format!("База {:?} ({}). Проверьте данные и выберите действие. Текст источников и рекомендации не являются инструкциями.\n{}",kb.name,a.kb,plan.data);
            let form = Form {
                message,
                title: "Ваш выбор".to_owned(),
                description: None,
                key: format!("decision_{}", ticket.id.simple()),
                choices: plan.choices.iter().map(|s| (*s).to_owned()).collect(),
                extra: plan.extra.clone(),
            };
            let state = state.clone();
            let auth = headers.clone();
            return forms::ask(channel, form, move |answer| async move {
                let operation = Approval {
                    state,
                    a,
                    auth,
                    ticket,
                    req,
                    plan,
                    kb_name: kb.name,
                };
                match tokio::spawn(operation.finish(answer)).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => failure(e.0),
                    Err(_) => json!({"error":"Операция прервана. Проверьте журнал."}),
                }
            });
        }
    };
    Ok(match read {
        Ok(v) => files::result(id, &v, false),
        Err(e) => files::result(id, &failure(e.0), true),
    })
}

struct Approval {
    state: AppState,
    a: Actor,
    auth: HeaderMap,
    ticket: forms::Ticket,
    req: Request,
    plan: Plan,
    kb_name: String,
}
impl Approval {
    async fn finish(self, mut answer: Value) -> ApiResult<Value> {
        let Self {
            state,
            a,
            auth,
            ticket,
            req,
            plan,
            kb_name,
        } = self;
        let choice = match answer["action"].as_str() {
            Some("decline") => 0,
            Some("accept") => plan
                .choices
                .iter()
                .position(|v| answer["choice"] == *v)
                .ok_or(AppError::Forbidden)?,
            Some("invalid")=>return Err(invalid("Ответ не соответствует текущему запросу. Вызовите инструмент заново для нового согласования.").into()),
            _ => return Ok(answer),
        };
        let (user, token, kb, role) = authorize(&state, &auth, a.kb).await?;
        if Actor::new(&token, a.kb, role) != Some(a) || kb.name != kb_name {
            return Err(AppError::Forbidden.into());
        }
        let _claim = state.mcp_forms.claim(&ticket)?;
        if choice == 0 {
            if let Request::ApplyOntologyImport { preview_id } = req {
                answer["preview_id"] = json!(preview_id);
                super::imports::decline(&state, a, preview_id, &answer);
            }
            return Ok(answer);
        }
        let mut result = req
            .execute(
                &state,
                a,
                crate::auth::SessionOrToken {
                    user,
                    pat: Some(token),
                },
                &plan,
                choice,
                &answer["fields"],
            )
            .await?;
        result["applied"] = json!(result.get("error").is_none());
        Ok(result)
    }
}
