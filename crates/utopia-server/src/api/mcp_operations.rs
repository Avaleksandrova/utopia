//! Operations on a single KB. A proposal and its exact impact are re-read before execution.
use super::{
    admin::{invalid, Plan},
    forms::Actor,
    ApiResult, AppState,
};
use crate::{
    api::{documents_routes, ontology_routes as ontology, question_routes, review_routes},
    auth::AuthUser,
};
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use utopia_core::AppError;
use uuid::Uuid;

pub(super) async fn proposals(state: &AppState, a: Actor) -> ApiResult<Value> {
    let rows = utopia_store::ontology::open_proposals(&state.pool, a.kb).await?;
    let items:Vec<_>=rows.into_iter().filter(|p|p.proposed_by=="agent").map(|p|json!({
        "section":p.section,"key":p.key,"proposal":p.payload,"serves":p.serves,"signatures":p.signatures
    })).collect();
    Ok(json!({"items":items}))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Target {
    Proposal {
        section: String,
        key: String,
    },
    Refinement {
        from_type_id: Uuid,
        to_type_id: Uuid,
        #[serde(default)]
        entity_ids: Vec<Uuid>,
    },
    UndoBatch {
        batch_id: Uuid,
    },
}

pub(super) fn schema() -> Value {
    let id = json!({"type":"string","format":"uuid"});
    json!({"type":"object","properties":{
        "kind":{"type":"string","enum":["proposal","refinement","undo_batch"]},
        "section":{"type":"string"},"key":{"type":"string"},"from_type_id":id,"to_type_id":id,
        "entity_ids":{"type":"array","items":id,"maxItems":100,"uniqueItems":true},"batch_id":id
    },"additionalProperties":false,"required":["kind"]})
}

impl Target {
    pub async fn prepare(&self, state: &AppState, a: Actor) -> ApiResult<Plan> {
        let pool = &state.pool;
        Ok(match self {
            Self::Proposal { section, key } => {
                let rows = proposals(state, a).await?;
                let row = rows["items"]
                    .as_array()
                    .and_then(|v| {
                        v.iter()
                            .find(|r| r["section"] == *section && r["key"] == *key)
                    })
                    .ok_or(AppError::NotFound)?;
                Plan {
                    batch: None,
                    data: row.clone(),
                    choices: &["Отложить", "Принять предложение", "Отклонить предложение"],
                    extra: json!({"comment":{"type":"string","title":"Причина отклонения, если есть"}}),
                }
            }
            _ => self.describe_types(&mut *pool.acquire().await?, a).await?,
        })
    }

    async fn describe_types(&self, conn: &mut sqlx::PgConnection, a: Actor) -> ApiResult<Plan> {
        Ok(match self {
            Self::Proposal { .. } => return Err(AppError::Forbidden.into()),
            Self::Refinement {
                from_type_id,
                to_type_id,
                entity_ids,
            } => {
                if entity_ids.len() > 100 || from_type_id == to_type_id {
                    return Err(invalid("Проверьте типы и список сущностей.").into());
                }
                let pair:Value=sqlx::query_scalar("SELECT jsonb_build_object('from',f.key,'to',t.key,'from_label',f.label,'to_label',t.label)
                    FROM entity_types f JOIN entity_types t ON t.kb_id=f.kb_id WHERE f.kb_id=$1 AND f.id=$2 AND t.id=$3 FOR SHARE OF f,t")
                    .bind(a.kb).bind(from_type_id).bind(to_type_id).fetch_optional(&mut *conn).await?.ok_or(AppError::NotFound)?;
                let entities:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',id,'name',canonical_name)
                    FROM entities WHERE kb_id=$1 AND type_id=$2 AND id=ANY($3) AND merged_into IS NULL ORDER BY id FOR UPDATE")
                    .bind(a.kb).bind(from_type_id).bind(entity_ids).fetch_all(&mut *conn).await?;
                if entities.len() != entity_ids.len() {
                    return Err(
                        invalid("Указанные сущности не соответствуют исходному типу.").into(),
                    );
                }
                Plan::simple(
                    json!({"Правило уточнения типа":pair,"Изменить сейчас":entities}),
                    &[
                        "Отложить",
                        "Разрешить правило на будущее и применить к указанным сущностям",
                    ],
                )
            }
            Self::UndoBatch { batch_id } => {
                let changes:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('entity_id',r.entity_id,'name',e.canonical_name,
                    'current',r.to_type_id,'restore',r.from_type_id,'valid',e.type_id IS NOT DISTINCT FROM r.to_type_id AND e.merged_into IS NULL)
                    FROM entity_retypes r LEFT JOIN entities e ON e.id=r.entity_id AND e.kb_id=r.kb_id
                    WHERE r.kb_id=$1 AND r.batch_id=$2 AND r.reverted_at IS NULL ORDER BY r.entity_id FOR UPDATE OF r")
                    .bind(a.kb).bind(batch_id).fetch_all(&mut *conn).await?;
                if changes.is_empty() || changes.iter().any(|c| c["valid"] != true) {
                    return Err(invalid("Пакет недоступен или типы уже изменились.").into());
                }
                Plan::simple(
                    json!({"batch_id":batch_id,"Изменения":changes}),
                    &["Отложить", "Отменить изменения типов в пакете"],
                )
            }
        })
    }

    pub async fn execute(
        &self,
        state: &AppState,
        a: Actor,
        user: AuthUser,
        c: usize,
        fields: &Value,
        approved: &Value,
    ) -> ApiResult<Value> {
        let s = State(state.clone());
        let kb = Path(a.kb);
        let out = match self {
            Self::Proposal { section, key } if c == 1 => {
                question_routes::adopt(
                    s,
                    user,
                    kb,
                    Json(question_routes::AdoptReq {
                        section: section.clone(),
                        key: key.clone(),
                        edits: Default::default(),
                    }),
                )
                .await?
            }
            Self::Proposal { section, key } => {
                ontology::decide_proposal(
                    s,
                    user,
                    kb,
                    Json(ontology::DecideProposalReq {
                        section: section.clone(),
                        key: key.clone(),
                        status: "rejected".into(),
                        reason: fields["comment"].as_str().map(String::from),
                    }),
                )
                .await?
            }
            _ => return self.apply_types(state, a, approved).await,
        };
        Ok(out.0)
    }

    // The UI can apply independent edits. A single approved MCP batch must commit as a unit.
    async fn apply_types(&self, state: &AppState, a: Actor, approved: &Value) -> ApiResult<Value> {
        use utopia_store::{audit, resolution};
        let stale = || invalid("Изменения типов устарели. Запросите новое согласование.");
        let mut tx = state.pool.begin().await?;
        let current = self.describe_types(&mut tx, a).await?;
        if !current
            .data
            .as_object()
            .is_some_and(|obj| obj.iter().all(|(k, v)| approved.get(k) == Some(v)))
        {
            return Err(stale().into());
        }
        let (names, result) = match self {
            Self::Proposal { .. } => return Err(AppError::Forbidden.into()),
            Self::Refinement {
                from_type_id,
                to_type_id,
                entity_ids,
            } => {
                let batch = (!entity_ids.is_empty()).then(Uuid::now_v7);
                sqlx::query(
                    "INSERT INTO type_refinement_pairs(kb_id,from_type_id,to_type_id,approved_by)
                    VALUES ($1,$2,$3,$4) ON CONFLICT(kb_id,from_type_id,to_type_id) DO NOTHING",
                )
                .bind(a.kb)
                .bind(from_type_id)
                .bind(to_type_id)
                .bind(a.user)
                .execute(&mut *tx)
                .await?;
                let names:Vec<String>=sqlx::query_scalar("UPDATE entities SET type_id=$3,type_source='human',updated_at=now()
                    WHERE kb_id=$1 AND type_id=$2 AND merged_into IS NULL AND id=ANY($4) RETURNING canonical_name")
                    .bind(a.kb).bind(from_type_id).bind(to_type_id).bind(entity_ids).fetch_all(&mut *tx).await?;
                if names.len() != entity_ids.len() {
                    return Err(stale().into());
                }
                if let Some(id) = batch {
                    sqlx::query("INSERT INTO entity_retypes(batch_id,kb_id,from_type_id,to_type_id,actor_id,entity_id)
                        SELECT $1,$2,$3,$4,$5,unnest($6::uuid[])")
                        .bind(id).bind(a.kb).bind(from_type_id).bind(to_type_id).bind(a.user).bind(entity_ids).execute(&mut *tx).await?;
                }
                let detail =
                    json!({"from":from_type_id,"to":to_type_id,"moved":names.len(),"batch":batch});
                audit::record_on(
                    &mut tx,
                    Some(a.kb),
                    Some(a.user),
                    "ontology.refinement_approved",
                    "entity_type",
                    Some(*to_type_id),
                    audit::via_token(detail.clone(), Some(a.token)),
                )
                .await?;
                (names, detail)
            }
            Self::UndoBatch { batch_id } => {
                let names:Vec<String>=sqlx::query_scalar("UPDATE entities e SET type_id=r.from_type_id,proposed_type=t.key,updated_at=now()
                    FROM entity_retypes r JOIN entity_types t ON t.id=r.to_type_id AND t.kb_id=r.kb_id
                    WHERE r.batch_id=$1 AND r.kb_id=$2 AND r.reverted_at IS NULL AND e.id=r.entity_id
                    AND e.kb_id=r.kb_id AND e.type_id=r.to_type_id AND e.merged_into IS NULL RETURNING e.canonical_name")
                    .bind(batch_id).bind(a.kb).fetch_all(&mut *tx).await?;
                if Some(names.len()) != approved["Изменения"].as_array().map(Vec::len) {
                    return Err(stale().into());
                }
                let rows = sqlx::query(
                    "UPDATE entity_retypes SET reverted_at=now()
                    WHERE batch_id=$1 AND kb_id=$2 AND reverted_at IS NULL",
                )
                .bind(batch_id)
                .bind(a.kb)
                .execute(&mut *tx)
                .await?;
                if rows.rows_affected() != names.len() as u64 {
                    return Err(stale().into());
                }
                let detail = json!({"batch":batch_id,"reverted":names.len()});
                audit::record_on(
                    &mut tx,
                    Some(a.kb),
                    Some(a.user),
                    "ontology.types_resolution_reverted",
                    "knowledge_base",
                    Some(a.kb),
                    audit::via_token(detail.clone(), Some(a.token)),
                )
                .await?;
                (names, detail)
            }
        };
        tx.commit().await?;
        let mut result = result;
        for name in names {
            if resolution::refresh_disambiguators(&state.pool, a.kb, &name)
                .await
                .is_err()
            {
                result["warning"] =
                    json!("Типы сохранены, но подписи сущностей обновлены не полностью.");
            }
        }
        Ok(result)
    }
}

pub(super) async fn document(state: &AppState, a: Actor, id: Uuid) -> ApiResult<Plan> {
    let doc = utopia_store::documents::get(&state.pool, id).await?;
    if doc.kb_id != a.kb || doc.deleted_at.is_some() || doc.purged_at.is_some() {
        return Err(AppError::NotFound.into());
    }
    Ok(Plan::simple(
        json!({"Документ":doc.filename,"id":doc.id,"sha256":doc.sha256,"status":doc.status,"graph_status":doc.graph_status}),
        &["Отмена", "Запустить повторную обработку документа"],
    ))
}

pub(super) async fn reprocess(state: &AppState, user: AuthUser, id: Uuid) -> ApiResult<Value> {
    Ok(
        documents_routes::reprocess(State(state.clone()), user, Path(id))
            .await?
            .0,
    )
}

pub(super) async fn check(state: &AppState, a: Actor, user: AuthUser) -> ApiResult<Value> {
    Ok(
        review_routes::run_consistency_check(State(state.clone()), user, Path(a.kb))
            .await?
            .0,
    )
}
