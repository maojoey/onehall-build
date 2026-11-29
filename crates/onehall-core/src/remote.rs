// 来源：feat/hall 62e8bdb4c src-tauri/src/models/remote_workspace_connection.rs
// 和 src-tauri/src/db/service/remote_workspace_connection_service.rs（去掉 delete/reorder）
//! Saved connections to another host (headquarters or branch): URL, token
//! and custom headers. Branch registration owns some of them.
use chrono::{DateTime, Utc};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkspaceHeader {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

impl RemoteWorkspaceHeader {
    pub fn to_header_pair(&self) -> Result<(HeaderName, HeaderValue), http::Error> {
        let name: HeaderName = self.name.trim().try_into()?;
        let mut value: HeaderValue = self.value.trim().try_into()?;
        // A custom header on a remote connection normally carries a credential
        // (a Cloudflare Access service token, a proxy secret), so it gets the
        // same treatment `reqwest` gives its own `bearer_auth` value: never
        // added to the HTTP/2 HPACK dynamic table, and redacted from `Debug`.
        value.set_sensitive(true);
        Ok((name, value))
    }
}

pub trait ToHeaderMap {
    fn to_header_map(&self) -> HeaderMap;
}

impl ToHeaderMap for [RemoteWorkspaceHeader] {
    fn to_header_map(&self) -> HeaderMap {
        self.iter()
            .filter_map(|header| header.to_header_pair().ok())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteWorkspaceConnectionInfo {
    pub id: i32,
    pub name: String,
    pub base_url: String,
    pub token: String,
    #[serde(default)]
    pub headers: Vec<RemoteWorkspaceHeader>,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub mod service {
use chrono::Utc;
use sea_orm::DatabaseConnection;
use sea_orm::{
    ActiveModelTrait, ActiveValue::NotSet, ConnectionTrait, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder, Set,
};

use crate::error::HallError;
use onehall_store::entities::remote_workspace_connection;
use onehall_store::StoreError;
use super::{RemoteWorkspaceConnectionInfo, RemoteWorkspaceHeader};

/// Names the client sets itself, on the HTTP calls and on the WebSocket
/// handshake. The save fails rather than silently drop what the user typed.
/// A slice, not a fixed-size array: the length is one more thing to forget to
/// bump when a name is added.
const RESERVED_HEADER_NAMES: &[&str] = &[
    "authorization",
    "content-type",
    "content-length",
    // `hyper` frames the body itself and picks chunked for the streaming
    // workspace upload. A user-supplied framing header contradicts it, and it
    // is also the header a request-smuggling attempt rides in on — which is
    // the one thing not to hand to a fronting proxy.
    "transfer-encoding",
    "host",
    "connection",
    "upgrade",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
];

fn to_info(model: remote_workspace_connection::Model) -> RemoteWorkspaceConnectionInfo {
    RemoteWorkspaceConnectionInfo {
        id: model.id,
        name: model.name,
        base_url: model.base_url,
        token: model.token,
        headers: serde_json::from_str(&model.headers).unwrap_or_default(),
        sort_order: model.sort_order,
        created_at: model.created_at,
        updated_at: model.updated_at,
    }
}

pub fn validate_headers(
    headers: &[RemoteWorkspaceHeader],
) -> Result<Vec<RemoteWorkspaceHeader>, HallError> {
    let mut result = Vec::with_capacity(headers.len());
    for header in headers {
        let name = header.name.trim();
        let value = header.value.trim();
        if name.is_empty() && value.is_empty() {
            continue;
        }
        if name.is_empty() {
            return Err(HallError::invalid_input(
                "Custom header name is required",
            ));
        }
        if RESERVED_HEADER_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
            return Err(HallError::invalid_input(format!(
                "Custom header \"{name}\" is reserved by OneHall"
            )));
        }
        header.to_header_pair().map_err(|e| {
            HallError::invalid_input(format!("Custom header \"{name}\" is invalid"))
                .with_detail(e.to_string())
        })?;
        result.push(RemoteWorkspaceHeader {
            name: name.to_string(),
            value: value.to_string(),
        });
    }
    Ok(result)
}

fn serialize_headers(headers: &[RemoteWorkspaceHeader]) -> Result<String, HallError> {
    serde_json::to_string(headers).map_err(|e| {
        HallError::invalid_input("Failed to store custom headers").with_detail(e.to_string())
    })
}

pub fn normalize_base_url(raw: &str) -> Result<String, HallError> {
    let trimmed = raw.trim().trim_end_matches('/').to_string();
    let parsed = reqwest::Url::parse(&trimmed).map_err(|e| {
        HallError::invalid_input("Remote Workspace URL is invalid").with_detail(e.to_string())
    })?;
    match parsed.scheme() {
        "http" | "https" => Ok(trimmed),
        _ => Err(HallError::invalid_input(
            "Remote Workspace URL must use http or https",
        )),
    }
}

fn validate_name(name: &str) -> Result<String, HallError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(HallError::invalid_input(
            "Remote connection name is required",
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_token(token: &str) -> Result<String, HallError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(HallError::invalid_input(
            "Remote connection token is required",
        ));
    }
    Ok(trimmed.to_string())
}

pub async fn list(
    conn: &DatabaseConnection,
) -> Result<Vec<RemoteWorkspaceConnectionInfo>, StoreError> {
    let rows = remote_workspace_connection::Entity::find()
        // Branch credentials belong to the registry, never the desktop list DTO.
        .filter(sea_orm::sea_query::Expr::cust(
            "id NOT IN (SELECT connection_id FROM hall_branch)",
        ))
        .order_by_asc(remote_workspace_connection::Column::SortOrder)
        .order_by_asc(remote_workspace_connection::Column::Name)
        .all(conn)
        .await?;
    Ok(rows.into_iter().map(to_info).collect())
}

pub async fn get<C: ConnectionTrait>(
    conn: &C,
    id: i32,
) -> Result<Option<RemoteWorkspaceConnectionInfo>, StoreError> {
    let row = remote_workspace_connection::Entity::find_by_id(id)
        .filter(sea_orm::sea_query::Expr::cust(
            "id NOT IN (SELECT connection_id FROM hall_branch)",
        ))
        .one(conn)
        .await?;
    Ok(row.map(to_info))
}

/// Credentials owned by headquarters registration. Only server-side branch
/// resolution uses this lookup; never return it from a desktop/web command.
pub async fn get_registered(
    conn: &DatabaseConnection,
    id: i32,
) -> Result<Option<RemoteWorkspaceConnectionInfo>, StoreError> {
    let row = remote_workspace_connection::Entity::find_by_id(id)
        .one(conn)
        .await?;
    Ok(row.map(to_info))
}

pub async fn create<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    base_url: &str,
    token: &str,
    headers: &[RemoteWorkspaceHeader],
) -> Result<RemoteWorkspaceConnectionInfo, HallError> {
    let now = Utc::now();
    let headers = serialize_headers(&validate_headers(headers)?)?;
    let max_order = remote_workspace_connection::Entity::find()
        .order_by_desc(remote_workspace_connection::Column::SortOrder)
        .one(conn)
        .await
        .map_err(StoreError::from)
        .map_err(HallError::db)?
        .map(|m| m.sort_order)
        .unwrap_or(-1);
    let active = remote_workspace_connection::ActiveModel {
        id: NotSet,
        name: Set(validate_name(name)?),
        base_url: Set(normalize_base_url(base_url)?),
        token: Set(validate_token(token)?),
        headers: Set(headers),
        sort_order: Set(max_order + 1),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let model = active
        .insert(conn)
        .await
        .map_err(StoreError::from)
        .map_err(HallError::db)?;
    Ok(to_info(model))
}

pub async fn update<C: ConnectionTrait>(
    conn: &C,
    id: i32,
    name: &str,
    base_url: &str,
    token: &str,
    headers: &[RemoteWorkspaceHeader],
) -> Result<RemoteWorkspaceConnectionInfo, HallError> {
    let headers = serialize_headers(&validate_headers(headers)?)?;
    let row = remote_workspace_connection::Entity::find_by_id(id)
        .filter(sea_orm::sea_query::Expr::cust(
            "id NOT IN (SELECT connection_id FROM hall_branch)",
        ))
        .one(conn)
        .await
        .map_err(StoreError::from)
        .map_err(HallError::db)?
        .ok_or_else(|| HallError::not_found(format!("Remote connection {id} not found")))?;

    let mut active = row.into_active_model();
    active.name = Set(validate_name(name)?);
    active.base_url = Set(normalize_base_url(base_url)?);
    active.token = Set(validate_token(token)?);
    active.headers = Set(headers);
    active.updated_at = Set(Utc::now());
    let model = active
        .update(conn)
        .await
        .map_err(StoreError::from)
        .map_err(HallError::db)?;
    Ok(to_info(model))
}

}
