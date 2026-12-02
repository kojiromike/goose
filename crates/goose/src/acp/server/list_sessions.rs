use super::{
    build_session_info_with_status, is_acp_visible_session_type, meta_string, meta_tags,
    AcpConnection, ResultExt, ACP_VISIBLE_SESSION_TYPES,
};
use crate::session::session_manager::{
    ArchivedFilter, SessionListCursor, SessionListFilters, SessionListPageQuery, SessionType,
};
use agent_client_protocol::schema::v1::{
    ListSessionsRequest, ListSessionsResponse, Meta, SessionInfo,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const SESSION_LIST_PAGE_SIZE: usize = 50;

#[derive(Debug, Serialize, Deserialize)]
struct SessionListCursorToken {
    #[serde(alias = "updated_at")]
    sort_at: chrono::DateTime<chrono::Utc>,
    // Goose stores timestamps with second precision in common write paths, so the
    // cursor needs the full (sort_at, id) sort key to avoid skipping tied rows.
    session_id: String,
    filter_hash: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionListCursorFilters<'a> {
    cwd: Option<String>,
    session_types: Vec<String>,
    keyword: Option<String>,
    // Omitted when empty so cursors issued before tags existed stay valid.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tags: &'a [(String, String)],
    only_sessions_with_messages: bool,
    archived: &'static str,
}

fn invalid_session_list_cursor(message: &'static str) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message)
}

fn session_keyword_from_meta(
    meta: Option<&Meta>,
) -> Result<Option<String>, agent_client_protocol::Error> {
    Ok(meta_string(meta, "query")?
        .map(|keyword| keyword.trim().to_string())
        .filter(|keyword| !keyword.is_empty()))
}

fn session_types_from_meta(
    meta: Option<&Meta>,
) -> Result<Vec<SessionType>, agent_client_protocol::Error> {
    let Some(value) = meta.and_then(|meta| meta.get("types")) else {
        return Ok(ACP_VISIBLE_SESSION_TYPES.to_vec());
    };
    if value.is_null() {
        return Ok(ACP_VISIBLE_SESSION_TYPES.to_vec());
    }

    let session_types =
        serde_json::from_value::<Vec<SessionType>>(value.clone()).map_err(|_| {
            agent_client_protocol::Error::invalid_params()
                .data("types must be an array of session type strings")
        })?;
    if session_types.is_empty() {
        Ok(ACP_VISIBLE_SESSION_TYPES.to_vec())
    } else {
        if session_types
            .iter()
            .any(|session_type| !is_acp_visible_session_type(session_type))
        {
            return Err(agent_client_protocol::Error::invalid_params()
                .data("types may only include user, scheduled, or acp"));
        }
        Ok(session_types)
    }
}

// Empty sessions are normally hidden so freshly created chats stay out of
// listings and search, but an archived session must remain reachable for
// restore even before its first message (e.g. a new chat archived from the
// sidebar), so the explicit Archived listing includes empty sessions.
fn only_sessions_with_messages(archived: ArchivedFilter) -> bool {
    !matches!(archived, ArchivedFilter::Archived)
}

/// Stable identifier for an archived filter, used when binding cursors to filters.
fn archived_filter_key(archived: ArchivedFilter) -> &'static str {
    match archived {
        ArchivedFilter::Active => "active",
        ArchivedFilter::Archived => "archived",
        ArchivedFilter::All => "all",
    }
}

// Archived sessions are hidden by default; clients opt in via `_meta.archived`.
fn archived_filter_from_meta(
    meta: Option<&Meta>,
) -> Result<ArchivedFilter, agent_client_protocol::Error> {
    let Some(value) = meta.and_then(|meta| meta.get("archived")) else {
        return Ok(ArchivedFilter::Active);
    };
    if value.is_null() {
        return Ok(ArchivedFilter::Active);
    }
    match value.as_str() {
        Some("active") => Ok(ArchivedFilter::Active),
        Some("archived") => Ok(ArchivedFilter::Archived),
        Some("all") => Ok(ArchivedFilter::All),
        _ => Err(agent_client_protocol::Error::invalid_params()
            .data("archived must be one of \"active\", \"archived\", or \"all\"")),
    }
}

fn goose_meta_flag(meta: Option<&Meta>, key: &str) -> Result<bool, agent_client_protocol::Error> {
    let Some(value) = meta.and_then(|meta| meta.get("goose")) else {
        return Ok(false);
    };
    if value.is_null() {
        return Ok(false);
    }

    let Some(goose_meta) = value.as_object() else {
        return Err(agent_client_protocol::Error::invalid_params().data("goose must be an object"));
    };
    let Some(value) = goose_meta.get(key) else {
        return Ok(false);
    };
    if value.is_null() {
        return Ok(false);
    }

    value.as_bool().ok_or_else(|| {
        agent_client_protocol::Error::invalid_params()
            .data(format!("goose.{key} must be a boolean"))
    })
}

// bind cursors to the effective filters so they cannot be reused for a different list.
fn session_list_filter_hash(
    cwd: Option<&std::path::Path>,
    session_types: &[SessionType],
    keyword: Option<&str>,
    tags: &[(String, String)],
    archived: ArchivedFilter,
) -> Result<String, agent_client_protocol::Error> {
    let mut session_type_names = session_types
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    session_type_names.sort();
    let filters = SessionListCursorFilters {
        cwd: cwd.map(|path| path.to_string_lossy().to_string()),
        session_types: session_type_names,
        keyword: keyword.map(ToString::to_string),
        tags,
        only_sessions_with_messages: only_sessions_with_messages(archived),
        archived: archived_filter_key(archived),
    };
    let bytes =
        serde_json::to_vec(&filters).internal_err_ctx("Failed to encode session list filters")?;
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(bytes)))
}

fn decode_session_list_cursor(
    cursor: Option<&str>,
    cwd: Option<&std::path::Path>,
    session_types: &[SessionType],
    keyword: Option<&str>,
    tags: &[(String, String)],
    archived: ArchivedFilter,
) -> Result<Option<SessionListCursor>, agent_client_protocol::Error> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };

    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| invalid_session_list_cursor("malformed session list cursor"))?;
    let token: SessionListCursorToken = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_session_list_cursor("malformed session list cursor"))?;

    if token.session_id.is_empty() || token.filter_hash.is_empty() {
        return Err(invalid_session_list_cursor("malformed session list cursor"));
    }

    let expected_filter_hash =
        session_list_filter_hash(cwd, session_types, keyword, tags, archived)?;
    if token.filter_hash != expected_filter_hash {
        return Err(invalid_session_list_cursor(
            "session list cursor does not match filters",
        ));
    }

    Ok(Some(SessionListCursor {
        sort_at: token.sort_at,
        session_id: token.session_id,
    }))
}

fn encode_session_list_cursor(
    cursor: &SessionListCursor,
    cwd: Option<&std::path::Path>,
    session_types: &[SessionType],
    keyword: Option<&str>,
    tags: &[(String, String)],
    archived: ArchivedFilter,
) -> Result<String, agent_client_protocol::Error> {
    let token = SessionListCursorToken {
        sort_at: cursor.sort_at,
        session_id: cursor.session_id.clone(),
        filter_hash: session_list_filter_hash(cwd, session_types, keyword, tags, archived)?,
    };
    let bytes =
        serde_json::to_vec(&token).internal_err_ctx("Failed to encode session list cursor")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl AcpConnection {
    pub(super) async fn on_list_sessions(
        &self,
        req: ListSessionsRequest,
    ) -> Result<ListSessionsResponse, agent_client_protocol::Error> {
        if let Some(cwd) = req.cwd.as_deref() {
            if !cwd.is_absolute() {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("cwd must be an absolute path"));
            }
        }

        let cwd = req.cwd.as_deref();
        let keyword = session_keyword_from_meta(req.meta.as_ref())?;
        let session_types = session_types_from_meta(req.meta.as_ref())?;
        let tags = meta_tags(req.meta.as_ref())?;
        let archived = archived_filter_from_meta(req.meta.as_ref())?;
        let include_last_message_snippet =
            goose_meta_flag(req.meta.as_ref(), "includeLastMessageSnippet")?;
        let include_last_status_line = goose_meta_flag(req.meta.as_ref(), "includeLastStatusLine")?;
        let cursor = decode_session_list_cursor(
            req.cursor.as_deref(),
            cwd,
            &session_types,
            keyword.as_deref(),
            &tags,
            archived,
        )?;

        // ACP clients see their own (Acp) sessions plus legacy User/Scheduled ones.
        let page = self
            .services
            .session_manager
            .list_sessions_paged(SessionListPageQuery {
                filters: SessionListFilters {
                    types: Some(&session_types),
                    working_dir: cwd,
                    keyword: keyword.as_deref(),
                    tags: &tags,
                    only_sessions_with_messages: only_sessions_with_messages(archived),
                    archived,
                },
                cursor: cursor.as_ref(),
                page_size: SESSION_LIST_PAGE_SIZE,
                include_last_message_snippet,
            })
            .await
            .internal_err()?;

        let status_lines = if include_last_status_line {
            let ids: Vec<String> = page.sessions.iter().map(|s| s.id.clone()).collect();
            self.services
                .session_manager
                .last_status_lines(&ids)
                .await
                .internal_err()?
        } else {
            HashMap::new()
        };
        let active_run_ids = self.active_run_session_ids();
        let session_infos: Vec<SessionInfo> = page
            .sessions
            .into_iter()
            .map(|session| {
                let active_run =
                    active_run_ids.contains(&session.id) || self.run_lock_held(&session.id);
                let status_line = status_lines.get(&session.id).map(String::as_str);
                let agent_elsewhere = self.agent_elsewhere(&session.id);
                build_session_info_with_status(session, active_run, status_line, agent_elsewhere)
            })
            .collect();
        let next_cursor = page
            .next_cursor
            .as_ref()
            .map(|cursor| {
                encode_session_list_cursor(
                    cursor,
                    cwd,
                    &session_types,
                    keyword.as_deref(),
                    &tags,
                    archived,
                )
            })
            .transpose()?;
        Ok(ListSessionsResponse::new(session_infos).next_cursor(next_cursor))
    }
}
