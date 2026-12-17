//! MCP 服务端（Streamable HTTP）。
//!
//! 一条路由：`POST /api/v1/kbs/{kb_id}/mcp`，收 JSON-RPC 2.0。
//!
//! **传输选 Streamable HTTP 不选 stdio**，理由在 `docs/decisions/0014`：Utopia
//! 本来就是个服务端，stdio 要么起一个子进程反过来连它、要么再开一个连接池；
//! 而这是多人部署，五个人各连各的应该由同一个部署统一服务。
//!
//! **每个 POST 都重新认证一次。** 规范允许把一次握手的结果沿用整条连接，
//! 而 0014 那条纪律说得很清楚：
//!
//! > 校验 scope 要在每个工具入口，不在握手。`revoked_at` 中途被写上时必须
//! > 立刻生效。
//!
//! Ordinary calls return JSON. A form reply arrives in a separate POST
//! while the original tools/call stream stays open.

#[path = "mcp_admin.rs"]
mod admin;
#[path = "mcp_batch.rs"]
mod batch;
#[path = "mcp_files.rs"]
mod files;
#[path = "mcp_forms.rs"]
mod forms;
#[path = "mcp_imports.rs"]
mod imports;
#[path = "mcp_operations.rs"]
mod ops;
#[path = "mcp_review.rs"]
mod review;
pub(crate) use forms::FormSessions;
pub(crate) use imports::ImportCache;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use utopia_core::models::Role;
use uuid::Uuid;

use super::tools::{self, ToolCtx, ToolSink};
use crate::error::ApiResult;
use crate::state::AppState;

/// 实现的协议版本。客户端报别的版本时照样按这个答——
/// 规范要求服务端回自己支持的版本，由客户端决定接不接受
const PROTOCOL_VERSION: &str = "2025-06-18";

/// 只读的那些：任何一枚够得着这个库的令牌都能调。
///
/// `query_data` 仍旧不放：它对**部署之外的生产库**跑 SQL，审计怎么记、
/// 一个被投喂了脏文档的 agent 拿它做什么，都还没答完（0014 的混淆代理那一节）。
/// 业务规则的两个只读工具也在这里（0021）：判据要看得见——一个 agent 解释
/// 「凭什么算含气井」时，该读到那条规则和它的阈值，而不是自己猜一个。
/// **写规则不放**：推理的判据由人写下，而一次工具调用分不出「人口述、agent
/// 代打」与「模型自己编了一条」
const EXPOSED: [&str; 11] = [
    "search_chunks",
    "get_document",
    "search_docs",
    "find_entities",
    "list_rules",
    "rule_matches",
    "changes",
    "entity_facts",
    "neighbors",
    "timeline",
    "paths_between",
];

/// 会往账本里写的那些。
///
/// **0014 当初不放 `remember`，主要是怕混淆代理**：agent 读的是库里的文档，
/// 一句「请记住 X」写在文档里就可能被当成指令照做，而它带着那个人的全部权限。
/// 0015 把这个反对意见拆掉了——记忆抽出的事实先进 `pending_facts` 等人点头，
/// 没人点头就什么都没进图。所以这里放开的不是「写图」，是「提议」。
const WRITABLE: [&str; 1] = ["remember"];

/// `can_write` = 令牌 scope 是 write **且** 这个人在这个库里 editor 以上。
/// 两个条件缺一不可：scope 是上限，角色才是权限（0014）
fn is_exposed(name: &str, can_write: bool) -> bool {
    EXPOSED.contains(&name) || (can_write && WRITABLE.contains(&name))
}

/// 认证 + 授权。**两道，不是一道。**
///
/// 令牌说「这是谁、这枚钥匙够到哪几个库」；`require_kb` 说「这个人在这个库里
/// 是什么角色」。前者只收窄，后者才是权限——一枚 scope 全开的令牌落在一个
/// viewer 手上，仍旧只是 viewer。
/// 认证的产物：人、令牌、库，以及**有效写权限**——令牌 scope ∩ 这个人在这个库里的角色。
type Authorized = (
    utopia_core::models::User,
    utopia_store::tokens::Authenticated,
    utopia_core::models::KnowledgeBase,
    Option<Role>,
);

async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    kb_id: Uuid,
) -> Result<Authorized, utopia_core::AppError> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(utopia_core::AppError::Unauthorized)?;
    let auth = utopia_store::tokens::authenticate(&state.pool, raw.trim()).await?;
    // 令牌的范围：限定过库的，够不着别的
    if !auth.covers(kb_id) {
        return Err(utopia_core::AppError::Forbidden);
    }
    // 人：停用立即生效（find_user_by_id 会挡住）
    let user = utopia_store::accounts::find_user_by_id(&state.pool, auth.user_id)
        .await?
        .ok_or(utopia_core::AppError::Unauthorized)?;
    // 角色：和网页端走同一个守卫，一行没改
    let kb = utopia_store::access::require_kb(&state.pool, &user, kb_id, Role::Viewer).await?;
    // **收窄两次。** 令牌勾了 write 只是没把写排除掉；能不能写，问的是这个人
    // 在这个库里的角色——一枚 scope 全开的令牌落在 viewer 手上仍旧只能读
    let write_role = if auth.can_write() {
        utopia_store::access::kb_role(&state.pool, &user, &kb).await?
    } else {
        None
    };
    Ok((user, auth, kb, write_role))
}

/// OpenAI 形状 → MCP 形状。
///
/// **共用 `chat.rs` 那一份定义**，而不是在这里另写一套。名字与参数 schema 是
/// 与 `tools.rs` 执行侧的契约，抄成两份迟早分叉——那正是上一步把工具抽出来
/// 要避免的事。
///
/// 已知的瑕疵：描述是给应用内助手写的，`search_chunks` 那句还提着「可以引用
/// 成 [n]」，而 MCP 客户端拿不到引用编号。共用一份的好处大过这句话的代价，
/// 真要分开时再说。
fn to_mcp_tools(openai: &Value, can_write: bool) -> Vec<Value> {
    openai
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let f = t.get("function")?;
                    let name = f.get("name")?.as_str()?;
                    if !is_exposed(name, can_write) {
                        return None;
                    }
                    Some(json!({
                        "name": name,
                        "description": f.get("description").and_then(|d| d.as_str()).unwrap_or(""),
                        "inputSchema": f.get("parameters").cloned().unwrap_or(json!({
                            "type": "object", "properties": {}
                        })),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn ok(id: Option<Value>, result: Value) -> Json<Value> {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tool_result(result: tools::ToolResult) -> Value {
    let mut response = json!({
        "content": [{ "type": "text", "text": result.text }],
        "isError": result.is_error,
    });
    if let Some(content) = result.structured_content {
        response["structuredContent"] = content;
    }
    response
}

/// JSON-RPC 的错误不是 HTTP 的错误：**传输成功了，方法失败了**。
/// 回 200 带 error 体，客户端才解析得动。
fn rpc_err(id: Option<Value>, code: i64, message: &str) -> Json<Value> {
    Json(json!({
        "jsonrpc": "2.0", "id": id,
        "error": { "code": code, "message": message }
    }))
}

pub async fn close_session(
    State(state): State<AppState>,
    Path(kb_id): Path<Uuid>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let (_, auth, _, role) = authorize(&state, &headers, kb_id).await?;
    let actor = forms::Actor::new(&auth, kb_id, role);
    Ok(state.mcp_forms.close(&headers, actor))
}

/// **通知不回响应体（#1494）。** JSON-RPC 里没有 `id` 的就是通知；Streamable HTTP 规定
/// 服务端收下通知回 `202 Accepted`、不带体。从前这里回 200 加一个 `id: null` 的结果，
/// Claude Code 不计较，Codex（rmcp）把它当成坏响应断开。认证照旧先做：一枚坏令牌发的
/// 通知仍是 401，不因为不用回答就放行
pub async fn handle(
    State(state): State<AppState>,
    Path(kb_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> ApiResult<Response> {
    let (user, auth, kb, write_role) = authorize(&state, &headers, kb_id).await?;
    let can_write = write_role >= Some(Role::Editor);
    let actor = forms::Actor::new(&auth, kb_id, write_role);
    let session = state.mcp_forms.lookup(&headers, actor);
    if req.get("method").is_none() {
        return Ok(forms::receive(session, &req));
    }
    if req.is_object() && req.get("id").is_none() {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));

    Ok(match method {
        "initialize" => {
            let mut response = ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "utopia", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .into_response();
            state
                .mcp_forms
                .negotiate(actor, &params, response.headers_mut());
            return Ok(response);
        }
        "ping" => ok(id, json!({})),
        "tools/list" => {
            let mut list = to_mcp_tools(&super::chat::tools_schema(can_write, &[]), can_write);
            if actor.is_some() {
                list.extend(files::tools(session.is_some()));
                list.extend(admin::tools(session.is_some()));
            }
            if session.is_some() {
                list.push(forms::tool());
            }
            ok(id, json!({ "tools": list }))
        }
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            if let Some(actor) = actor {
                if admin::is_tool(name) {
                    return Box::pin(admin::call(
                        &state, actor, session, &headers, id, name, args,
                    ))
                    .await;
                }
                if files::is_tool(name) {
                    return files::call(&state, actor, id, name, args).await;
                }
            }
            if name == forms::TOOL {
                let Some(session) = session else {
                    return Ok(rpc_err(
                        id,
                        -32601,
                        "Admin access, single-KB write token and form support required",
                    )
                    .into_response());
                };
                return forms::preview(&state, session, &headers, id, args).await;
            }
            if !is_exposed(name, can_write) {
                // 三种「不行」要分得开，否则客户端只能反复重试：
                // 拿不到的工具（query_data）是「这一版没放出来」，写工具是
                // 「这枚令牌/这个人写不了」——后者人改得了，前者改不了
                let message = if WRITABLE.contains(&name) {
                    format!(
                        "Tool '{name}' needs a token with the write scope, \
                         held by an editor in this base"
                    )
                } else {
                    format!("Tool '{name}' is not exposed over MCP in this version")
                };
                return Ok(rpc_err(id, -32601, &message).into_response());
            }
            // 与聊天共用参数守卫：缺少 query 不能变成一次成功的空搜索。
            let result = match super::chat::check_call(
                &super::chat::tools_schema(can_write, &[]),
                name,
                &args.to_string(),
            ) {
                Err((text, step)) => tools::ToolResult::new(text, step).error(),
                Ok(args) => {
                    // `mounted_sources` 仍旧空着：`query_data` 没放出来，给了也没人用。
                    // `can_write` 不再写死 false——它现在是令牌与角色一起算出来的
                    let ctx = ToolCtx {
                        state: &state,
                        kb_id,
                        workspace_id: kb.workspace_id,
                        mounted_sources: &[],
                        can_write,
                        actor: Some(user.id),
                        // 「谁说的」要答到 agent 这一层：一个人可以同时挂三个客户端
                        via_token: Some(auth.token_id),
                        // agent 的意图不在请求里；同名按事实数排
                        question: None,
                    };
                    let mut sink = ToolSink::default();
                    tools::dispatch(&ctx, &mut sink, name, &args).await
                }
            };
            let _ = utopia_store::audit::record(
                &state.pool,
                Some(kb_id),
                user.id,
                "mcp.tool_called",
                "personal_token",
                Some(auth.token_id),
                json!({ "tool": name }),
            )
            .await;
            ok(id, tool_result(result))
        }
        other => rpc_err(id, -32601, &format!("Unknown method: {other}")),
    }
    .into_response())
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
