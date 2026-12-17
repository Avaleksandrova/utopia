//! One human approval covers one exact destination and ordered set of bytes.
use super::{
    admin::{destination, invalid, Plan},
    files,
    forms::Actor,
    ApiResult, AppState,
};
use crate::{api::MAX_UPLOAD_BYTES, owl_import::sha256_hex};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    url: String,
    filename: String,
}

struct Document {
    name: String,
    mime: String,
    bytes: Vec<u8>,
}

pub(super) struct Batch {
    _slot: tokio::sync::SemaphorePermit<'static>,
    docs: Vec<Document>,
    folder: Option<Uuid>,
    single: bool,
}

impl Batch {
    pub async fn prepare(
        state: &AppState,
        a: Actor,
        url: Option<&str>,
        filename: Option<&str>,
        sources: Option<&[Source]>,
        folder: Option<Uuid>,
    ) -> ApiResult<Plan> {
        let single = sources.is_none();
        let inputs: Vec<_> = match (url, filename, sources) {
            (Some(url), Some(name), None) => vec![(url, name)],
            (None, None, Some(rows)) if (1..=10).contains(&rows.len()) => rows
                .iter()
                .map(|f| (f.url.as_str(), f.filename.as_str()))
                .collect(),
            _ => {
                return Err(
                    invalid("Укажите url и filename либо массив files из 1–10 файлов.").into(),
                )
            }
        };
        let dest = destination(state, a, folder).await?;
        let slot = files::DOCUMENT_UPLOADS
            .try_acquire()
            .map_err(|_| invalid("Загрузка занята. Повторите позже."))?;
        let mut docs = vec![];
        let mut manifest = vec![];
        let mut total = 0;
        for (link, name) in inputs {
            let file = files::download(link, name, files::FileKind::Document).await?;
            files::validate_file(files::FileKind::Document, name, &file.mime, &file.bytes)?;
            total += file.bytes.len();
            if total > MAX_UPLOAD_BYTES {
                return Err(invalid("Суммарный размер файлов превышает лимит библиотеки.").into());
            }
            let origin = crate::http_fetch::validate_content_url(link)
                .map_err(|_| invalid("Некорректный адрес."))?
                .origin()
                .ascii_serialization();
            manifest.push(json!({"Документ":name,"Хранилище":origin,"Байт":file.bytes.len(),"sha256":sha256_hex(&file.bytes),"mime":file.mime}));
            docs.push(Document {
                name: name.to_string(),
                mime: file.mime,
                bytes: file.bytes,
            });
        }
        let mut p = Plan::simple(
            json!({"Папка":dest,"Файлы":manifest}),
            &["Отмена", "Загрузить и обработать указанные файлы"],
        );
        p.batch = Some(Self {
            _slot: slot,
            docs,
            folder,
            single,
        });
        Ok(p)
    }

    pub async fn apply(&self, state: &AppState, a: Actor, data: &Value) -> ApiResult<Value> {
        if data["Папка"] != destination(state, a, self.folder).await? {
            return Err(invalid("Папка изменилась.").into());
        }
        let mut results = vec![];
        let mut failed = 0;
        for doc in &self.docs {
            let result =
                files::upload(state, a, &doc.name, self.folder, &doc.mime, &doc.bytes).await;
            if self.single {
                return Ok(result?);
            }
            results.push(match result {
                Ok(v) => v,
                Err(_) => {
                    failed += 1;
                    json!({"filename":doc.name,"error":"Проверьте библиотеку и корзину."})
                }
            });
        }
        let mut body = json!({"documents":results,"failed":failed});
        if failed != 0 {
            body["error"] = json!("Не все файлы загружены. Проверьте результаты перед повтором.")
        }
        Ok(body)
    }
}
