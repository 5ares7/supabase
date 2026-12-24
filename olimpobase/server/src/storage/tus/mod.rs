//! Resumable uploads: TUS 1.0.0 with creation, creation-with-upload,
//! termination and expiration.
//!
//! The offset is the size of the partial file, so it survives a restart. Only
//! the identity that started an upload may continue it; the URL alone is not
//! enough.

mod headers;
mod state;

use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
};
use uuid::Uuid;

use self::state::Upload;
use super::{
    db::{self, Actor, Mode},
    error::StorageError,
    files::Store,
    signed,
    upload::{self, Destination},
    validate,
};
use crate::{AppState, auth::AuthContext};

const PATH: &str = "/storage/v1/upload/resumable";

/// How requests of a route prove they may write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    /// The caller's token, subject to Row Level Security.
    Caller,
    /// The `x-signature` of a signed upload URL.
    Signature,
}

fn routes(base: &str, authority: Authority) -> Router<AppState> {
    Router::new().route(base, any(collection)).route(&format!("{base}/{{id}}"), any(member)).layer(Extension(authority))
}

pub fn router() -> Router<AppState> {
    routes("/upload/resumable", Authority::Caller)
        .merge(routes("/upload/resumable/sign", Authority::Signature))
        .layer(middleware::map_response(versioned))
}

async fn versioned(mut response: Response) -> Response {
    response.headers_mut().insert("tus-resumable", HeaderValue::from_static(headers::VERSION));
    response
}

fn set(response: &mut Response, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(HeaderName::from_static(name), value);
    }
}

/// Server capabilities. CORS preflight handling answers `OPTIONS` before any
/// route runs, so these are added around it.
pub async fn discovery(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let applies = request.method() == Method::OPTIONS && request.uri().path().starts_with(PATH);
    let mut response = next.run(request).await;
    if applies {
        set(&mut response, "tus-resumable", headers::VERSION);
        set(&mut response, "tus-version", headers::VERSION);
        set(&mut response, "tus-extension", headers::EXTENSIONS);
        set(&mut response, "tus-max-size", &app.config.storage.max_object_bytes.to_string());
    }
    response
}

/// `X-HTTP-Method-Override` lets clients behind restrictive proxies use `POST`.
fn effective(method: &Method, headers: &HeaderMap) -> Method {
    headers
        .get("x-http-method-override")
        .filter(|_| *method == Method::POST)
        .and_then(|v| Method::from_bytes(v.as_bytes()).ok())
        .unwrap_or_else(|| method.clone())
}

fn method_not_allowed() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn collection(
    State(app): State<AppState>,
    Extension(authority): Extension<Authority>,
    request: Request,
) -> Result<Response, StorageError> {
    if effective(request.method(), request.headers()) != Method::POST {
        return Ok(method_not_allowed());
    }
    create(&app, authority, request).await
}

async fn member(
    State(app): State<AppState>,
    Extension(authority): Extension<Authority>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, StorageError> {
    let method = effective(request.method(), request.headers());
    if ![Method::HEAD, Method::PATCH, Method::DELETE].contains(&method) {
        return Ok(method_not_allowed());
    }
    headers::require_version(request.headers())?;
    let upload = authorized(&app, authority, &id, request.headers()).await?;
    match method {
        Method::HEAD => status(&app, &upload).await,
        Method::PATCH => patch(&app, authority, upload, request).await,
        _ => terminate(&app, upload).await,
    }
}

fn caller(app: &AppState, headers: &HeaderMap) -> Result<AuthContext, StorageError> {
    app.verifier.authenticate(headers).map_err(|_| StorageError::unauthorized())
}

fn signature(headers: &HeaderMap) -> Result<&str, StorageError> {
    headers.get("x-signature").and_then(|v| v.to_str().ok()).ok_or_else(StorageError::bad_signature)
}

/// The upload, if this request may act on it. Someone else's looks missing.
async fn authorized(
    app: &AppState,
    authority: Authority,
    id: &str,
    headers: &HeaderMap,
) -> Result<Upload, StorageError> {
    let missing = || StorageError::not_found("Upload");
    // Authenticate before looking the id up.
    let auth = match authority {
        Authority::Caller => Some(caller(app, headers)?),
        Authority::Signature => None,
    };
    let id = Uuid::parse_str(id).map_err(|_| missing())?;
    let upload = state::find(app, id).await?.ok_or_else(missing)?;
    match auth {
        Some(auth) => {
            if upload.signed || upload.role != auth.role || upload.owner_id.as_deref() != auth.claim("sub") {
                return Err(missing());
            }
        }
        None => {
            signed::upload_grant(&app.config.jwt_secret, signature(headers)?, &upload.bucket, &upload.name)?;
            if !upload.signed {
                return Err(missing());
            }
        }
    }
    if upload.expires_at <= chrono::Utc::now() {
        return Err(StorageError::protocol(StatusCode::GONE, "expired", "The upload has expired"));
    }
    Ok(upload)
}

async fn create(app: &AppState, authority: Authority, request: Request) -> Result<Response, StorageError> {
    let headers = request.headers();
    headers::require_version(headers)?;
    let described = headers::metadata(headers)?;
    let (role, owner_id, mode, auth) = match authority {
        Authority::Caller => {
            let auth = caller(app, headers)?;
            let owner = auth.claim("sub").map(str::to_owned);
            (auth.role.to_owned(), owner, upload::create_mode(headers), Some(auth))
        }
        Authority::Signature => {
            let token = signature(headers)?;
            let (owner, mode) =
                signed::upload_grant(&app.config.jwt_secret, token, &described.bucket, &described.name)?;
            (String::new(), owner, mode, None)
        }
    };
    let length = headers::number(headers, "upload-length")?;
    validate::object_name(&described.name)?;
    let bucket = db::bucket(app, &described.bucket).await?;
    upload::check_type(&bucket, &described.content_type)?;
    check_size(app, &bucket, length)?;
    let actor = auth.as_ref().map_or(Actor::Server, Actor::Caller);
    let destination =
        Destination { actor, owner: owner_id.as_deref(), bucket: &described.bucket, name: &described.name, mode };
    upload::probe(app, &destination).await?;

    let new = Upload {
        id: Uuid::new_v4(),
        bucket: described.bucket,
        name: described.name,
        role,
        owner_id,
        signed: authority == Authority::Signature,
        upsert: mode == Mode::Upsert,
        length,
        content_type: described.content_type,
        cache_control: described.cache_control,
        user_metadata: described.user,
        upload_metadata: described.raw,
        completed: false,
        expires_at: chrono::Utc::now() + state::LIFETIME,
    };
    let store = Store::new(&app.config.storage.root);
    store.create_partial(new.id).await?;
    state::insert(app, &new).await?;

    let location = match authority {
        Authority::Caller => format!("{PATH}/{}", new.id),
        Authority::Signature => format!("{PATH}/sign/{}", new.id),
    };
    // creation-with-upload, and the empty file that needs no chunk at all.
    let offset = if headers::is_chunk(request.headers()) || length == 0 {
        receive(app, auth.as_ref(), &new, 0, request.into_body()).await?
    } else {
        0
    };
    let mut response = StatusCode::CREATED.into_response();
    set(&mut response, "location", &location);
    set(&mut response, "upload-offset", &offset.to_string());
    set(&mut response, "upload-expires", &http_date(&new));
    Ok(response)
}

fn check_size(app: &AppState, bucket: &db::Bucket, length: u64) -> Result<(), StorageError> {
    let server = app.config.storage.max_object_bytes;
    let limit = bucket.file_size_limit.and_then(|l| u64::try_from(l).ok()).map_or(server, |l| l.min(server));
    if length > limit { Err(StorageError::too_large()) } else { Ok(()) }
}

fn http_date(upload: &Upload) -> String {
    upload.expires_at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

async fn offset(app: &AppState, upload: &Upload) -> Result<u64, StorageError> {
    if upload.completed {
        return Ok(upload.length);
    }
    let path = Store::new(&app.config.storage.root).partial(upload.id);
    Ok(tokio::fs::metadata(path).await?.len())
}

async fn status(app: &AppState, upload: &Upload) -> Result<Response, StorageError> {
    let mut response = StatusCode::OK.into_response();
    set(&mut response, "upload-offset", &offset(app, upload).await?.to_string());
    set(&mut response, "upload-length", &upload.length.to_string());
    set(&mut response, "upload-metadata", &upload.upload_metadata);
    set(&mut response, "upload-expires", &http_date(upload));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn conflict() -> StorageError {
    StorageError::protocol(StatusCode::CONFLICT, "offset_conflict", "Upload-Offset does not match the upload")
}

/// Append `body` at `offset`, and create the object once every byte is here.
async fn receive(
    app: &AppState,
    auth: Option<&AuthContext>,
    upload: &Upload,
    offset: u64,
    body: Body,
) -> Result<u64, StorageError> {
    let store = Store::new(&app.config.storage.root);
    if upload.completed {
        return if offset == upload.length { Ok(offset) } else { Err(conflict()) };
    }
    let path = store.partial(upload.id);
    // Held until the object exists, so that two requests cannot both finish it.
    let _lock = state::lock(&path).await?;
    if tokio::fs::metadata(&path).await?.len() != offset {
        return Err(conflict());
    }
    let end = state::append(&path, offset, upload.length, body).await?;
    if end == upload.length {
        finish(app, auth, upload, &store).await?;
    }
    Ok(end)
}

async fn finish(
    app: &AppState,
    auth: Option<&AuthContext>,
    upload: &Upload,
    store: &Store,
) -> Result<(), StorageError> {
    // The bucket's rules may have changed since the upload started.
    let bucket = db::bucket(app, &upload.bucket).await?;
    upload::check_type(&bucket, &upload.content_type)?;
    check_size(app, &bucket, upload.length)?;
    let destination = Destination {
        actor: auth.map_or(Actor::Server, Actor::Caller),
        owner: upload.owner_id.as_deref(),
        bucket: &upload.bucket,
        name: &upload.name,
        mode: if upload.upsert { Mode::Upsert } else { Mode::Create },
    };
    let received = upload::Upload {
        file: store.adopt(&store.partial(upload.id)).await?,
        content_type: upload.content_type.clone(),
        cache_control: upload.cache_control.clone(),
        user_metadata: upload.user_metadata.clone(),
    };
    upload::commit(app, &destination, received).await?;
    state::complete(app, upload.id).await?;
    store.remove_partial(upload.id).await;
    Ok(())
}

async fn patch(
    app: &AppState,
    authority: Authority,
    upload: Upload,
    request: Request,
) -> Result<Response, StorageError> {
    if !headers::is_chunk(request.headers()) {
        return Err(StorageError::protocol(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_content_type",
            "Content-Type must be application/offset+octet-stream",
        ));
    }
    let offset = headers::number(request.headers(), "upload-offset")?;
    let auth = match authority {
        Authority::Caller => Some(caller(app, request.headers())?),
        Authority::Signature => None,
    };
    let end = receive(app, auth.as_ref(), &upload, offset, request.into_body()).await?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    set(&mut response, "upload-offset", &end.to_string());
    set(&mut response, "upload-expires", &http_date(&upload));
    Ok(response)
}

/// Discard an upload. The object a finished one created stays.
async fn terminate(app: &AppState, upload: Upload) -> Result<Response, StorageError> {
    let store = Store::new(&app.config.storage.root);
    let _lock = match upload.completed {
        true => None,
        false => Some(state::lock(&store.partial(upload.id)).await?),
    };
    state::delete(app, upload.id).await?;
    store.remove_partial(upload.id).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Forget expired uploads and the bytes they hold.
pub async fn expire(app: &AppState, store: &Store) -> Result<(), StorageError> {
    state::expire(app, store).await
}
