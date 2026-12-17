//! Administrative tools scoped to one knowledge base.
use super::{
    forms::{Actor, Session},
    imports, ok, rpc_err, ApiResult, AppState, HeaderMap, IntoResponse, Response,
};
use crate::{
    api::{documents_routes, ontology_routes, MAX_UPLOAD_BYTES},
    http_fetch::{self, FetchError, Limits},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use utopia_core::{models::Document, AppError, AppResult};
use utopia_store::{documents, ontology, sources};
use uuid::Uuid;

// Bound concurrent downloads while the original is held in memory.
pub(super) static DOCUMENT_UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

const APPLY: &str = "apply_ontology_import";

pub(super) fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({"name":name, "description":description, "inputSchema":{
        "type":"object","properties":props,"required":required,"additionalProperties":false
    }})
}

pub(super) fn tools(interactive: bool) -> Vec<Value> {
    let uuid = json!({"type":"string","format":"uuid"});
    let url = json!({"type":"string","format":"uri","description":"Прямая HTTPS-ссылка на файл с разрешённого сервера."});
    let filename = json!({"type":"string","description":"Исходное имя с расширением, без пути."});
    let upload_description = format!(
        "После согласования загрузить по HTTPS один файл библиотеки (до {} МиБ), включая PDF, офисные документы, текст, таблицы, изображения и аудио. Без folder_id документ попадёт в корень. Запускает штатную обработку. При повторе вернёт существующий документ.",
        MAX_UPLOAD_BYTES / (1024 * 1024)
    );
    let mut list = vec![
        tool(
            "list_folders",
            "Папки текущей базы, их ID, родительские папки и число документов.",
            json!({}),
            &[]
        ),
        tool(
            "list_documents",
            "Документы базы с состоянием обработки. Можно указать папку и часть имени.",
            json!({"folder_id": uuid, "query": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 100}, "offset": {"type": "integer", "minimum": 0}}),
            &[]
        ),
        tool(
            "get_document_status",
            "Проверить индексацию документа (status), извлечение графа (graph_status) и ошибки.",
            json!({"document_id": uuid}),
            &["document_id"]
        ),
        tool(
            "get_ontology",
            "Текущая схема базы: типы сущностей, связей и атрибутов.",
            json!({}),
            &[]
        ),
        tool(
            "preview_ontology_import",
            "Подготовить план импорта схемы OWL в Turtle или RDF/XML (.ttl, .turtle, .n3, .rdf, .owl, .xml) по HTTPS. Не меняет граф. Для согласования нужен preview_id.",
            json!({"url": url, "filename": filename}),
            &["url", "filename"]
        ),
        tool(
            "get_ontology_import_history",
            "Последние 50 импортов онтологии в текущую базу.",
            json!({}),
            &[]
        )
    ];
    if interactive {
        list.extend([        tool(
            "create_folder",
            "После согласования создать папку или вернуть уже существующую. Для подпапки передайте parent_id.",
            json!({"name": {"type": "string"}, "parent_id": uuid}),
            &["name"]
        ),
        tool(
            "upload_document_from_url",
            &upload_description,
            json!({"url": url, "filename": filename, "folder_id": uuid}),
            &["url", "filename"]
        ),
]);
        list.push(tool(
            APPLY,
            "Показать пользователю форму согласования подготовленного импорта. Применить один раз только после явного выбора пользователя.",
            json!({"preview_id": uuid}),
            &["preview_id"]
        ));
    }
    list
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    ListFolders {},
    ListDocuments {
        folder_id: Option<Uuid>,
        query: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
    },
    GetDocumentStatus {
        document_id: Uuid,
    },
    GetOntology {},
    PreviewOntologyImport {
        url: String,
        filename: String,
    },
    ApplyOntologyImport {
        preview_id: Uuid,
    },
    GetOntologyImportHistory {},
}

pub(super) fn is_tool(name: &str) -> bool {
    matches!(
        name,
        "list_folders"
            | "create_folder"
            | "list_documents"
            | "upload_document_from_url"
            | "get_document_status"
            | "get_ontology"
            | "preview_ontology_import"
            | "get_ontology_import_history"
            | APPLY
    )
}

pub(super) async fn call(
    state: &AppState,
    actor: Actor,
    session: Option<Arc<Session>>,
    headers: &HeaderMap,
    id: Option<Value>,
    name: &str,
    args: Value,
) -> ApiResult<Response> {
    if !args.is_object() {
        return Ok(rpc_err(id, -32602, "Expected an object").into_response());
    }
    let Ok(request) = serde_json::from_value::<Request>(json!({(name):args})) else {
        return Ok(rpc_err(id, -32602, "Invalid arguments for file tool").into_response());
    };
    let _ = utopia_store::audit::record(
        &state.pool,
        Some(actor.kb),
        actor.user,
        "mcp.tool_called",
        "personal_token",
        Some(actor.token),
        json!({"tool":name}),
    )
    .await;
    if let Request::ApplyOntologyImport { preview_id } = request {
        let Some(session) = session else {
            return Ok(rpc_err(id, -32601, "Interactive form support required").into_response());
        };
        return imports::confirm(state, actor, session, headers, id, preview_id);
    }
    let response = run(state, actor, request).await;
    let failed = response.is_err();
    let body = match response {
        Ok(v) => v,
        Err(AppError::Validation(message)) => json!({"error":message}),
        Err(AppError::NotFound) => json!({"error":"Документ или папка не найдены в этой базе."}),
        Err(AppError::Conflict(_)) => {
            json!({"error":"Конфликт данных. Проверьте папку и корзину."})
        }
        Err(_) => {
            json!({"error":"Операция не выполнена. Проверьте доступность базы и параметры файла."})
        }
    };
    Ok(result(id, &body, failed))
}

pub(super) fn result(id: Option<Value>, body: &Value, failed: bool) -> Response {
    let payload = json!({
        "content": [{"type": "text", "text": body.to_string()}],
        "structuredContent": body,
        "isError": failed
    });
    ok(id, payload).into_response()
}

fn invalid(message: &str) -> AppError {
    AppError::Validation(message.to_owned())
}

async fn run(state: &AppState, actor: Actor, request: Request) -> AppResult<Value> {
    let kb = actor.kb;
    let pool = &state.pool;
    match request {
        Request::ListFolders {} => {
            let folders: Vec<_> = sources::list(pool, kb)
                .await?
                .into_iter()
                .filter(|s| s.kind == "folder")
                .map(|s| {
                    json!({
                        "folder_id": s.id,
                        "name": s.name,
                        "parent_id": s.config["parent_folder_id"],
                        "documents": s.doc_count
                    })
                })
                .collect();
            Ok(json!({"folders":folders}))
        }
        Request::ListDocuments {
            folder_id,
            query,
            limit,
            offset,
        } => {
            if let Some(id) = folder_id {
                folder(state, kb, id).await?;
            }
            let limit = limit.unwrap_or(25);
            if !(1..=100).contains(&limit) {
                return Err(invalid("limit должен быть от 1 до 100."));
            }
            let page = documents::page(
                pool,
                kb,
                folder_id.map(Some),
                query.as_deref(),
                None,
                false,
                limit.into(),
                offset.unwrap_or(0).into(),
            )
            .await?;
            Ok(
                json!({"total":page.total,"documents":page.docs.iter().map(summary).collect::<Vec<_>>() }),
            )
        }
        Request::GetDocumentStatus { document_id } => {
            let doc = documents::get(pool, document_id).await?;
            if doc.kb_id != kb || doc.deleted_at.is_some() || doc.purged_at.is_some() {
                return Err(AppError::NotFound);
            }
            Ok(summary(&doc))
        }
        Request::GetOntology {} => {
            let (entities, relations) = tokio::try_join!(
                ontology::entity_type_views(pool, kb),
                ontology::relation_type_views(pool, kb)
            )?;
            Ok(json!({"entity_types":entities,"relation_types":relations}))
        }
        Request::GetOntologyImportHistory {} => {
            Ok(json!({"imports":ontology::list_imports(pool,kb).await?}))
        }
        Request::PreviewOntologyImport { url, filename } => {
            let file = download(&url, &filename, FileKind::Ontology).await?;
            validate_file(FileKind::Ontology, &filename, &file.mime, &file.bytes)?;
            imports::preview(state, actor, filename, file.bytes).await
        }
        Request::ApplyOntologyImport { .. } => Err(AppError::Forbidden),
    }
}

pub(super) async fn folder(state: &AppState, kb: Uuid, id: Uuid) -> AppResult<String> {
    let source = sources::get(&state.pool, id).await?;
    if source.kb_id != kb || source.kind != "folder" {
        return Err(AppError::NotFound);
    }
    Ok(source.name)
}

pub(super) async fn create_folder(
    state: &AppState,
    actor: Actor,
    name: &str,
    parent: Option<Uuid>,
) -> AppResult<Value> {
    let name = name.trim();
    if !valid_name(name) {
        return Err(invalid("Нужно имя папки без пути."));
    }
    let _guard = state.mcp_imports.folders.lock().await;
    let path = match parent {
        Some(id) => format!("{} / {name}", folder(state, actor.kb, id).await?),
        None => name.to_owned(),
    };
    if path.len() > 1024 {
        return Err(invalid("Слишком длинный путь."));
    }
    let existing = sources::list(&state.pool, actor.kb)
        .await?
        .into_iter()
        .find(|s| s.kind == "folder" && s.name == path);
    let (id, created) = if let Some(source) = existing {
        if source.config["parent_folder_id"] != json!(parent) {
            return Err(invalid("Это имя уже занято другой папкой."));
        }
        (source.id, false)
    } else {
        let config = json!({"parent_folder_id":parent});
        let source = sources::create(
            &state.pool,
            actor.kb,
            "folder",
            &path,
            &config,
            None,
            None,
            None,
        )
        .await?;
        state.emit_source(actor.kb);
        let _ = utopia_store::audit::record(
            &state.pool,
            Some(actor.kb),
            actor.user,
            "source.created",
            "source",
            Some(source.id),
            utopia_store::audit::via_token(json!({"kind":"folder","name":path}), Some(actor.token)),
        )
        .await;
        (source.id, true)
    };
    Ok(json!({"folder_id":id,"name":path,"parent_id":parent,"created":created}))
}

fn summary(doc: &Document) -> Value {
    json!({"document_id":doc.id,"filename":doc.filename,"source_id":doc.source_id,"sha256":doc.sha256,
           "status":doc.status,"graph_status":doc.graph_status,"chunk_count":doc.chunk_count,
           "error":doc.error,"graph_error":doc.graph_error})
}

pub(super) async fn upload(
    state: &AppState,
    actor: Actor,
    filename: &str,
    folder_id: Option<Uuid>,
    mime: &str,
    bytes: &[u8],
) -> AppResult<Value> {
    if let Some(id) = folder_id {
        folder(state, actor.kb, id).await?;
    }
    validate_file(FileKind::Document, filename, mime, bytes)?;
    let sha = crate::owl_import::sha256_hex(bytes);
    state.blob.put(&sha, bytes).await.map_err(AppError::Other)?;
    let result = documents::insert_new_upload(
        &state.pool,
        actor.kb,
        filename,
        mime,
        bytes.len() as i64,
        &sha,
        folder_id,
        documents_routes::content_time(filename, bytes),
    )
    .await;
    let (doc, duplicate) = match result {
        Ok(doc) => {
            state.emit_document(actor.kb, doc.id);
            (doc, false)
        }
        Err(AppError::Conflict(_)) => {
            let doc = documents::find_by_kb_sha(&state.pool, actor.kb, &sha)
                .await?
                .ok_or(AppError::NotFound)?;
            if doc.deleted_at.is_some() {
                return Err(invalid(
                    "Файл находится в корзине. Восстановите его через интерфейс.",
                ));
            }
            (doc, true)
        }
        Err(e) => return Err(e),
    };
    let mut result = summary(&doc);
    result["duplicate"] = json!(duplicate);
    result["requested_folder_id"] = json!(folder_id);
    Ok(result)
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn allowed(raw: &str, origins: &str) -> bool {
    let Ok(url) = http_fetch::validate_content_url(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url.port().is_none()
        && (origins.trim() == "*"
            || origins.split(',').any(|origin| {
                let origin = origin.trim().trim_end_matches('/');
                !origin.is_empty() && origin == url.origin().ascii_serialization()
            }))
}

const ONTOLOGY_EXTENSIONS: &[&str] = &[".ttl", ".turtle", ".n3", ".rdf", ".owl", ".xml"];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum FileKind {
    Document,
    Ontology,
}

impl FileKind {
    fn limits(self) -> Limits {
        let mut limits = Limits {
            max_redirects: 0,
            ..Limits::default()
        };
        match self {
            Self::Document => {
                limits.max_bytes = MAX_UPLOAD_BYTES;
                limits.overall_timeout = std::time::Duration::from_secs(120);
            }
            Self::Ontology => limits.max_bytes = ontology_routes::MAX_ONTOLOGY_BYTES,
        }
        limits
    }
}

pub(super) async fn download(
    url: &str,
    filename: &str,
    kind: FileKind,
) -> AppResult<http_fetch::Fetched> {
    if !valid_name(filename) {
        return Err(invalid("Нужно имя файла без пути."));
    }
    if kind == FileKind::Ontology {
        let lower = filename.to_ascii_lowercase();
        if !ONTOLOGY_EXTENSIONS
            .iter()
            .any(|ext| lower.len() > ext.len() && lower.ends_with(ext))
        {
            return Err(invalid("Проверьте расширение файла онтологии."));
        }
    }
    let origins = std::env::var("UTOPIA_MCP_FILE_ORIGINS").unwrap_or_default();
    if !allowed(url, &origins) {
        return Err(invalid(
            "Источник не разрешён. Проверьте HTTPS и UTOPIA_MCP_FILE_ORIGINS.",
        ));
    }
    let file = http_fetch::get_file(url, kind.limits())
        .await
        .map_err(|e| match e {
            FetchError::TooLarge(limit) => invalid(&format!(
                "Файл превышает лимит {} МиБ.",
                limit / (1024 * 1024)
            )),
            FetchError::Status(206) => invalid("Хранилище вернуло только часть файла."),
            FetchError::Status(408) => invalid("Истекло время ожидания файла."),
            FetchError::Transport(e) if e.is_timeout() => invalid("Истекло время ожидания файла."),
            FetchError::Status(401 | 403) => {
                invalid("Нет доступа к файлу. Проверьте срок действия ссылки.")
            }
            _ => invalid("Ошибка загрузки. Нужна прямая HTTPS-ссылка без перенаправлений."),
        })?;
    if file
        .content_encoding
        .as_ref()
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(invalid(
            "Хранилище вернуло сжатый ответ. Нужна прямая ссылка на оригинал файла.",
        ));
    }
    Ok(file)
}

pub(super) fn validate_file(
    kind: FileKind,
    filename: &str,
    mime: &str,
    bytes: &[u8],
) -> AppResult<()> {
    if bytes.is_empty() {
        return Err(invalid("Файл пуст."));
    }
    // Inspect only the prefix to detect login pages in binary responses.
    let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let prefix = prefix
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    let html = matches!(mime, "text/html" | "application/xhtml+xml")
        || prefix.starts_with("<!doctype html")
        || prefix.starts_with("<html");
    let name = filename.to_ascii_lowercase();
    if html && !(name.ends_with(".html") || name.ends_with(".htm")) {
        return Err(invalid("Вместо запрошенного файла получена веб-страница."));
    }
    if kind == FileKind::Ontology {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("Нужна онтология в UTF-8."))?;
        if text.trim_start_matches('\u{feff}').trim().is_empty() || text.contains('\0') {
            return Err(invalid("Проверьте содержимое файла онтологии."));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_https() {
        let origins = "https://files.example.org";
        assert!(allowed(
            "https://files.example.org/content?sig=example",
            origins
        ));
        for url in [
            "https://files.example.org.example.com/a.md",
            "http://files.example.org/a",
            "https://user@files.example.org/a",
            "https://files.example.org:444/a",
            "https://files.example.org/a#fragment",
        ] {
            assert!(!allowed(url, origins));
        }
        assert!(!allowed("https://127.0.0.1/a", "https://127.0.0.1"));
        assert!(!allowed("https://files.example.org/a", ""));
        assert!(allowed("https://example.org/a", "*"));
        assert!(!allowed("https://127.0.0.1/a", "*"));
        assert!(!allowed("http://example.org/a", "*"));
    }

    #[test]
    fn library_files_and_ontology_have_separate_limits_and_formats() {
        let doc = FileKind::Document;
        let owl = FileKind::Ontology;
        assert_eq!(doc.limits().max_bytes, MAX_UPLOAD_BYTES);
        assert_eq!(owl.limits().max_bytes, ontology_routes::MAX_ONTOLOGY_BYTES);
        assert_eq!(doc.limits().max_redirects, 0);
        for name in [
            "report.pdf",
            "report.docx",
            "table.xlsx",
            "scan.png",
            "track.mp3",
        ] {
            assert!(validate_file(doc, name, "application/octet-stream", &[0xff, 0, 1]).is_ok());
        }
        assert!(validate_file(doc, "report.md", "text/markdown", b"# Test").is_ok());
        assert!(validate_file(doc, "page.HTML", "text/html", b"<html>Report").is_ok());
        assert!(validate_file(doc, "report.pdf", "text/plain", b" <HTML>login").is_err());
        assert!(validate_file(doc, "empty.docx", "application/octet-stream", b"").is_err());
        assert!(validate_file(owl, "schema.ttl", "text/plain", &[0xff]).is_err());
    }
}
