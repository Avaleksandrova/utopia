//! Parse once and apply the exact preview through the shared approval boundary.
use super::{
    admin::{invalid, Plan},
    forms::Actor,
    AppState,
};
use crate::{api::ontology_routes, owl_import};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use utopia_core::{AppError, AppResult};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(900);
const CHOICES: [&str; 2] = ["Отменить", "Импортировать"];

struct File {
    filename: String,
    bytes: Vec<u8>,
    fingerprint: String,
}

enum Stage {
    Ready(File),
    Applying,
    Finished(Value),
}

struct Preview {
    actor: Actor,
    created: Instant,
    message: String,
    stage: Stage,
}

#[derive(Default)]
pub(crate) struct ImportCache {
    previews: Mutex<HashMap<Uuid, Preview>>,
    pub(super) folders: tokio::sync::Mutex<()>,
}

impl ImportCache {
    fn prune(entries: &mut HashMap<Uuid, Preview>) {
        entries.retain(|_, p| p.created.elapsed() < TTL || matches!(p.stage, Stage::Applying));
    }

    fn claim(&self, actor: Actor, id: Uuid) -> Option<File> {
        let mut entries = self.previews.lock().unwrap();
        Self::prune(&mut entries);
        if entries
            .values()
            .any(|p| p.actor.kb == actor.kb && matches!(p.stage, Stage::Applying))
        {
            return None;
        }
        let entry = entries.get_mut(&id)?;
        if entry.actor != actor || !matches!(entry.stage, Stage::Ready(_)) {
            return None;
        }
        match std::mem::replace(&mut entry.stage, Stage::Applying) {
            Stage::Ready(file) => Some(file),
            _ => None,
        }
    }
}

pub(super) async fn preview(
    state: &AppState,
    actor: Actor,
    filename: String,
    bytes: Vec<u8>,
) -> AppResult<Value> {
    use owl_import::Disposition;
    let _guard = state.lock_schema(actor.kb).await;
    let (plan, _, _) = owl_import::plan(state, actor.kb, &filename, &bytes)
        .await
        .map_err(|e| match e {
            AppError::Invalid { .. } => AppError::Validation(
                "Некорректная схема. Проверьте синтаксис Turtle или RDF/XML.".into(),
            ),
            e => e,
        })?;
    if plan.classes.is_empty() && plan.relations.is_empty() && plan.attributes.is_empty() {
        return Err(AppError::Validation(
            "Ожидается Turtle или RDF/XML с объявлениями классов или свойств OWL.".into(),
        ));
    }
    let fingerprint = owl_import::fingerprint(state, actor.kb, &plan).await?;
    let sha = owl_import::sha256_hex(&bytes);
    let mut created = 0;
    let mut updated = 0;
    let mut skipped = plan.attr_skips().values().sum::<usize>();
    for item in plan
        .classes
        .iter()
        .chain(&plan.relations)
        .chain(plan.attributes.iter().filter(|a| {
            !matches!(
                a.disposition,
                Disposition::KeyTaken | Disposition::Superseded
            ) && a
                .attr
                .as_ref()
                .and_then(owl_import::attr_datatype)
                .is_some()
        }))
    {
        match item.disposition {
            Disposition::Create => created += 1,
            Disposition::Update => updated += 1,
            _ => skipped += 1,
        }
    }
    let message = format!(
        "Импортировать схему «{filename}» в базу {}?\nКлассов {}, связей {}, атрибутов {}. План по IRI: новых {created}, обновлений {updated}, пропусков {skipped}. Неподдержанных видов аксиом {}. Функциональных связей {}. Проверьте подробный план и пропуски перед импортом.\nSHA-256 {sha}",
        actor.kb, plan.classes.len(), plan.relations.len(), plan.attributes.len(), plan.unprojected.len(), plan.functional_relations
    );
    let id = Uuid::new_v4();
    {
        let mut entries = state.mcp_imports.previews.lock().unwrap();
        ImportCache::prune(&mut entries);
        if entries.len() >= 128
            || entries
                .values()
                .filter(|p| matches!(p.stage, Stage::Ready(_) | Stage::Applying))
                .count()
                >= 8
        {
            return Err(AppError::Validation("Достигнут лимит предварительных просмотров. Завершите предыдущие или дождитесь истечения срока.".into()));
        }
        let file = File {
            filename: filename.clone(),
            bytes,
            fingerprint,
        };
        entries.insert(
            id,
            Preview {
                actor,
                created: Instant::now(),
                message,
                stage: Stage::Ready(file),
            },
        );
    }
    let cache = Arc::downgrade(&state.mcp_imports);
    tokio::spawn(async move {
        tokio::time::sleep(TTL).await;
        if let Some(cache) = cache.upgrade() {
            ImportCache::prune(&mut cache.previews.lock().unwrap());
        }
    });
    Ok(
        json!({"preview_id":id,"filename":filename,"sha256":sha,"expires_in_seconds":TTL.as_secs(),"plan":plan,"applied":false}),
    )
}

pub(super) fn remaining(state: &AppState, a: Actor, id: Uuid) -> AppResult<f64> {
    let entries = state.mcp_imports.previews.lock().unwrap();
    let preview = entries
        .get(&id)
        .filter(|p| p.actor == a)
        .ok_or(AppError::NotFound)?;
    Ok(TTL.saturating_sub(preview.created.elapsed()).as_secs_f64())
}

pub(super) fn inspect(state: &AppState, a: Actor, id: Uuid) -> AppResult<Result<Plan, Value>> {
    let mut entries = state.mcp_imports.previews.lock().unwrap();
    ImportCache::prune(&mut entries);
    let entry = entries
        .get(&id)
        .filter(|p| p.actor == a)
        .ok_or_else(|| invalid("Просмотр недоступен или истёк. Подготовьте новый просмотр."))?;
    Ok(match &entry.stage {
        Stage::Finished(body) => Err(body.clone()),
        Stage::Applying => Err(json!({"status":"applying","preview_id":id})),
        Stage::Ready(_) => Ok(Plan::simple(
            json!({"preview_id":id,"Импорт":entry.message}),
            &CHOICES,
        )),
    })
}

pub(super) fn decline(state: &AppState, a: Actor, id: Uuid, answer: &Value) {
    let mut entries = state.mcp_imports.previews.lock().unwrap();
    if let Some(entry) = entries
        .get_mut(&id)
        .filter(|p| p.actor == a && matches!(p.stage, Stage::Ready(_)))
    {
        entry.stage = Stage::Finished(answer.clone());
    }
}

pub(super) async fn execute(state: &AppState, a: Actor, id: Uuid) -> AppResult<Value> {
    let file = state
        .mcp_imports
        .claim(a, id)
        .ok_or_else(|| invalid("Просмотр недоступен или импорт уже выполняется."))?;
    Ok(apply(state.clone(), a, id, file).await)
}

fn interrupted() -> Value {
    json!({"error":"Импорт прерван. Возможна частичная запись. Проверьте историю и схему перед новым просмотром."})
}

async fn apply(state: AppState, actor: Actor, id: Uuid, file: File) -> Value {
    use futures_util::FutureExt;
    let operation = ontology_routes::import_file(
        &state,
        actor.kb,
        actor.user,
        Some(actor.token),
        &file.filename,
        &file.bytes,
        Some(&file.fingerprint),
    );
    let body = match std::panic::AssertUnwindSafe(operation).catch_unwind().await {
        Ok(Ok(axum::Json(data))) => json!({
            "preview_id":id,"applied":true,"import_id":data["import_id"],"violations":data["violations"]
        }),
        Ok(Err(crate::error::ApiErr(AppError::Invalid {
            code: "stale_ontology_preview",
            ..
        }))) => json!({"applied":false,"error":"Схема изменилась. Подготовьте новый просмотр."}),
        _ => interrupted(),
    };
    if let Some(entry) = state.mcp_imports.previews.lock().unwrap().get_mut(&id) {
        entry.stage = Stage::Finished(body.clone());
    }
    body
}
