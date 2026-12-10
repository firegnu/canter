use super::file::{open_workspace_file, read_error};
use crate::http::{ApiError, ApiPath, App, session_files::MAX_BYTES};
use axum::{
    extract::{Query, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use canter_protocol::{ErrorCode, WorkspaceDownloadParams};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::{io::Read, sync::Arc};

pub(in crate::http) async fn download(
    State(app): State<Arc<App>>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<WorkspaceDownloadParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = params.map_err(|_| ApiError::invalid())?;
    let session = app.session(&id).await?;
    if params.path.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidRequest, "path is required"));
    }
    let (settings, _) = session.workspace_context().await;
    tokio::task::spawn_blocking(move || {
        let (path, file, size) = open_workspace_file(&session, &settings, &params.path)?;
        if size > MAX_BYTES {
            return Ok(too_large());
        }
        // Read before sending headers: the file can grow after the metadata check.
        let mut bytes = Vec::with_capacity(size as usize + 1);
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(read_error)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Ok(too_large());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(ApiError::internal)?;
        let mime = mime_guess::from_path(name)
            .first_raw()
            .unwrap_or("application/octet-stream");
        Ok((
            [
                (header::CONTENT_TYPE, mime.to_owned()),
                (header::CONTENT_LENGTH, bytes.len().to_string()),
                (header::CONTENT_DISPOSITION, disposition(name)),
            ],
            bytes,
        )
            .into_response())
    })
    .await
    .map_err(|_| ApiError::internal())?
}

fn too_large() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        ApiError::new(
            ErrorCode::InvalidRequest,
            &format!("file exceeds the download limit of {MAX_BYTES} bytes"),
        ),
    )
        .into_response()
}

fn disposition(name: &str) -> String {
    const ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'.').remove(b'-').remove(b'_');
    let fallback: String = name
        .chars()
        .map(|c| match c {
            ' '..='~' if !matches!(c, '"' | '\\' | '%') => c,
            _ => '_',
        })
        .collect();
    let mut value = format!("attachment; filename=\"{fallback}\"");
    if fallback != name {
        let encoded = utf8_percent_encode(name, ENCODE);
        value.push_str(&format!("; filename*=UTF-8''{encoded}"));
    }
    value
}
