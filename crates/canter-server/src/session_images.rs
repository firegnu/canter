use super::{ApiError, ApiPath, App};
use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use canter_protocol::{ErrorCode, MAX_IMAGE_BYTES, image_mime_type};
use rustix::{
    fs::{Mode, OFlags, open, openat},
    io::Errno,
};
use std::{fs::File, io::Read, sync::Arc};

pub(super) async fn read(
    State(app): State<Arc<App>>,
    ApiPath((id, name)): ApiPath<(String, String)>,
) -> Result<Response, ApiError> {
    tokio::task::spawn_blocking(move || {
        let path = app
            .store
            .image_path(&id, &name)
            .map_err(|_| ApiError::invalid())?;
        // Pin the owning directory so a rename cannot redirect the second open.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = open(
            path.parent().ok_or_else(ApiError::internal)?,
            flags | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|error| match error {
            Errno::NOENT | Errno::NOTDIR | Errno::LOOP => {
                ApiError::new(ErrorCode::SessionNotFound, "session not found")
            }
            _ => ApiError::internal(),
        })?;
        let file = match openat(
            dir,
            name.as_str(),
            flags | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => {
                return Ok((
                    StatusCode::NOT_FOUND,
                    ApiError::new(ErrorCode::InvalidRequest, "image not found"),
                )
                    .into_response());
            }
            Err(Errno::LOOP | Errno::NAMETOOLONG) => return Err(ApiError::invalid()),
            Err(_) => return Err(ApiError::internal()),
        };
        if !file.metadata().map_err(|_| ApiError::internal())?.is_file() {
            return Err(ApiError::invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ApiError::internal())?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                "image exceeds the 8 MiB limit",
            ));
        }
        let mime = image_mime_type(&bytes).ok_or_else(|| {
            ApiError::new(
                ErrorCode::InvalidRequest,
                "image must be JPEG, PNG, GIF or WebP",
            )
        })?;
        Ok((
            [
                (header::CONTENT_TYPE, mime.to_owned()),
                (header::CONTENT_LENGTH, bytes.len().to_string()),
                (
                    header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable".into(),
                ),
            ],
            bytes,
        )
            .into_response())
    })
    .await
    .map_err(|_| ApiError::internal())?
}
