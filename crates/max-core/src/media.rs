//! Attachments: what a message carries, downloading photos and files, uploading and sending them.
//!
//! Layouts from `core.dll` ([`max_proto::schema`]): `PHOTO_UPLOAD {count}` -> `{url}`,
//! `FILE_UPLOAD {count}` -> `{info: [{fileId, url, token}]}`, `FILE_DOWNLOAD {fileId, chatId,
//! messageId}` -> `{url}`, `NOTIF_ATTACH {fileId, error}`. The desktop builds photo uploads as
//! `multipart/form-data` (`form-data; name="%1"; filename="%2"`, `network.dll`) and reads a JSON
//! answer with `photos` (`core.dll` `FUN_18151d2a0`). The form field name `file`, the raw-body
//! file upload with `Content-Disposition` / `Content-Range`, and waiting for `NOTIF_ATTACH`
//! follow PyMax and are unverified until a logged-in test.

use std::time::Instant;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use max_proto::Opcode;
use max_proto::redact::redact_urls;
use max_proto::schema::Any;
use max_proto::schema::packets::attachments::{
    audio_play, file_download, file_upload, photo_upload, video_play, video_upload,
};
use max_proto::schema::packets::events::notification_attach_data;
use max_proto::schema::packets::messaging::send;
use max_proto::schema::packets::transcribe_media;
use max_proto::schema::types::OutgoingMessage;
use max_transport::{Response, Transport, http_tls_config};
use rmpv::Value;
use tracing::{debug, info, warn};

use crate::messages::{Message, SendResponse};
use crate::{CoreError, Result};

/// Largest download the client accepts (photos, files).
pub const MAX_DOWNLOAD: usize = 200 * 1024 * 1024;

/// Largest video the player downloads before playback.
pub const MAX_VIDEO: usize = 512 * 1024 * 1024;

/// What a message attachment is, as far as the client shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Attachment {
    /// A photo at `url` (`baseUrl`).
    Photo {
        /// Photo id, if given.
        photo_id: Option<i64>,
        /// Image address.
        url: String,
        /// Pixel width (0 if unknown).
        width: i32,
        /// Pixel height (0 if unknown).
        height: i32,
    },
    /// A file, downloaded through [`file_download_url`].
    File {
        /// File id.
        file_id: i64,
        /// File name.
        name: String,
        /// Size in bytes.
        size: i64,
    },
    /// A video, shown by its preview image (`VIDEO` attach: `videoId`, `thumbnail`, `width`,
    /// `height`, `duration` in ms; names in `core.dll`, the unit from PyMax).
    Video {
        /// Video id, for `VIDEO_PLAY`.
        video_id: i64,
        /// Playback token, when the server sent one.
        token: Option<String>,
        /// Preview image address, if given.
        thumbnail: Option<String>,
        /// Pixel width (0 if unknown).
        width: i32,
        /// Pixel height (0 if unknown).
        height: i32,
        /// Length in ms (0 if unknown).
        duration: i64,
    },
    /// A voice/audio message (`AUDIO`: `audioId`, `duration` in ms, optional `token` and `url`).
    Audio {
        /// Audio id, for `AUDIO_PLAY`.
        audio_id: i64,
        /// Playback token, when the server sent one.
        token: Option<String>,
        /// Length in ms (0 if unknown).
        duration: i64,
        /// Direct media address, when the server put one in the message.
        url: Option<String>,
    },
    /// A sticker image.
    Sticker {
        /// Image address.
        url: String,
    },
    /// A link preview (`SHARE`: `url`, `title`, `description`, `host`, `image`, `isSensitive`).
    /// The server attaches it to a message; the image stays hidden while `sensitive`.
    Share {
        /// Where a click goes.
        url: String,
        /// Page or chat title. Empty when the server sent none.
        title: String,
        /// Short text under the title.
        description: String,
        /// Site shown under the text. Empty when the server sent none.
        host: String,
        /// Preview image, when there is one.
        image: Option<String>,
        /// The image is not shown until the user asks.
        sensitive: bool,
    },
    /// Anything else, by its `_type`.
    Other {
        /// The `_type` value.
        kind: String,
    },
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, v)| v)
}

fn text(v: &Value, key: &str) -> Option<String> {
    field(v, key).and_then(Value::as_str).map(str::to_string)
}

fn int(v: &Value, key: &str) -> Option<i64> {
    field(v, key).and_then(Value::as_i64)
}

fn flag(v: &Value, key: &str) -> bool {
    match field(v, key) {
        Some(Value::Boolean(on)) => *on,
        Some(v) => v.as_i64() == Some(1),
        None => false,
    }
}

/// A `SHARE` attachment: the link card the server stored with the message.
fn share(v: &Value) -> Attachment {
    let url = text(v, "url").unwrap_or_default();
    let image = field(v, "image").and_then(|image| {
        text(image, "baseUrl")
            .or_else(|| text(image, "url"))
            .or_else(|| text(image, "previewUrl"))
            .or_else(|| image.as_str().map(str::to_string))
    });
    if url.is_empty() && image.is_none() && text(v, "title").is_none() {
        return Attachment::Other {
            kind: "SHARE".into(),
        };
    }
    Attachment::Share {
        url,
        title: text(v, "title").unwrap_or_default(),
        description: text(v, "description").unwrap_or_default(),
        host: text(v, "host").unwrap_or_default(),
        image: image.filter(|u| !u.is_empty()),
        sensitive: flag(v, "isSensitive"),
    }
}

/// The attachments of a message.
pub fn attachments(m: &Message) -> Vec<Attachment> {
    m.attaches
        .iter()
        .flatten()
        .map(|Any(v)| {
            let kind = text(v, "_type").unwrap_or_default();
            match kind.as_str() {
                "PHOTO" => match text(v, "baseUrl").or_else(|| text(v, "url")) {
                    Some(url) => Attachment::Photo {
                        photo_id: int(v, "photoId"),
                        url,
                        width: int(v, "width")
                            .and_then(|w| i32::try_from(w).ok())
                            .unwrap_or(0),
                        height: int(v, "height")
                            .and_then(|h| i32::try_from(h).ok())
                            .unwrap_or(0),
                    },
                    None => Attachment::Other { kind },
                },
                "FILE" => Attachment::File {
                    file_id: int(v, "fileId").unwrap_or(0),
                    name: text(v, "name").unwrap_or_else(|| "файл".into()),
                    size: int(v, "size").unwrap_or(0),
                },
                "VIDEO" => Attachment::Video {
                    video_id: int(v, "videoId").unwrap_or(0),
                    token: text(v, "token").filter(|t| !t.is_empty()),
                    thumbnail: text(v, "thumbnail").filter(|u| !u.is_empty()),
                    width: int(v, "width")
                        .and_then(|w| i32::try_from(w).ok())
                        .unwrap_or(0),
                    height: int(v, "height")
                        .and_then(|h| i32::try_from(h).ok())
                        .unwrap_or(0),
                    duration: int(v, "duration").unwrap_or(0),
                },
                "AUDIO" => Attachment::Audio {
                    audio_id: int(v, "audioId").unwrap_or(0),
                    token: text(v, "token").filter(|t| !t.is_empty()),
                    duration: int(v, "duration").unwrap_or(0),
                    url: text(v, "url").filter(|u| !u.is_empty()),
                },
                "STICKER" => match text(v, "url") {
                    Some(url) => Attachment::Sticker { url },
                    None => Attachment::Other { kind },
                },
                "SHARE" => share(v),
                _ => Attachment::Other { kind },
            }
        })
        .collect()
}

/// An HTTP failure with its whole cause chain (reqwest's own text hides TLS and connect causes).
fn http_error(e: reqwest::Error) -> CoreError {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    CoreError::Http(text)
}

/// The host of `url`, without its path or query, for a log line.
fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

/// HTTPS for media and uploads, with the certificate rules of ADR-011 and the desktop user agent.
#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    /// A client that sends `user_agent` (`ClientVersion::http_user_agent`).
    pub fn new(user_agent: &str) -> Result<Http> {
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(http_tls_config()?)
            .user_agent(user_agent)
            .build()
            .map_err(http_error)?;
        Ok(Http { client })
    }

    /// GET `url`, at most `max` bytes.
    pub async fn download(&self, url: &str, max: usize) -> Result<Bytes> {
        let started = Instant::now();
        let host = host(url);
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| {
                warn!(
                    host = %host,
                    error = %redact_urls(&e.to_string()),
                    "download failed"
                );
                http_error(e)
            })?;
        if resp.content_length().is_some_and(|n| n > max as u64) {
            warn!(host = %host, max, "download is too large");
            return Err(CoreError::Http(format!("{url}: larger than {max} bytes")));
        }
        let body = resp.bytes().await.map_err(|e| {
            warn!(
                host = %host,
                error = %redact_urls(&e.to_string()),
                "download body failed"
            );
            http_error(e)
        })?;
        if body.len() > max {
            warn!(host = %host, bytes = body.len(), max, "download is too large");
            return Err(CoreError::Http(format!("{url}: larger than {max} bytes")));
        }
        debug!(
            host = %host,
            bytes = body.len(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "downloaded"
        );
        Ok(body)
    }

    /// GET `url` into `path`, at most `max` bytes. `progress` gets the bytes written so far and
    /// the expected total when the server sent `Content-Length`.
    pub async fn download_file(
        &self,
        url: &str,
        max: usize,
        path: &std::path::Path,
        progress: impl FnMut(u64, Option<u64>),
    ) -> Result<u64> {
        let never = CancellationToken::new();
        match self
            .download_file_until(url, max, path, progress, &never)
            .await?
        {
            Some(bytes) => Ok(bytes),
            None => Err(CoreError::Http(format!("{url}: download cancelled"))),
        }
    }

    /// Like [`Http::download_file`], but stops when `cancel` is cancelled. A cancelled
    /// download removes its partial file and returns `Ok(None)`.
    pub async fn download_file_until(
        &self,
        url: &str,
        max: usize,
        path: &std::path::Path,
        mut progress: impl FnMut(u64, Option<u64>),
        cancel: &CancellationToken,
    ) -> Result<Option<u64>> {
        let started = Instant::now();
        let host = host(url);
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            response = self.client.get(url).send() => Some(response),
        };
        let Some(response) = sent else {
            debug!(host = %host, "download cancelled");
            return Ok(None);
        };
        let mut resp = response
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| {
                warn!(
                    host = %host,
                    error = %redact_urls(&e.to_string()),
                    "download failed"
                );
                http_error(e)
            })?;
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let total = resp.content_length();
        if total.is_some_and(|n| n > max as u64) {
            warn!(host = %host, max, "download is too large");
            return Err(CoreError::Http(format!("{url}: larger than {max} bytes")));
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| CoreError::Http(format!("cannot create {}: {e}", path.display())))?;
        let mut received = 0u64;
        loop {
            let step = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                chunk = resp.chunk() => Some(chunk),
            };
            let chunk = match step {
                None => {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    debug!(host = %host, bytes = received, "download cancelled");
                    return Ok(None);
                }
                Some(Ok(Some(chunk))) => chunk,
                Some(Ok(None)) => break,
                Some(Err(e)) => {
                    warn!(
                        host = %host,
                        error = %redact_urls(&e.to_string()),
                        "download body failed"
                    );
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(http_error(e));
                }
            };
            received += chunk.len() as u64;
            if received > max as u64 {
                warn!(host = %host, bytes = received, max, "download is too large");
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(CoreError::Http(format!("{url}: larger than {max} bytes")));
            }
            if let Err(e) = std::io::Write::write_all(&mut file, &chunk) {
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(CoreError::Http(format!(
                    "cannot write {}: {e}",
                    path.display()
                )));
            }
            progress(received, total);
        }
        if let Err(e) = std::io::Write::flush(&mut file) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(CoreError::Http(format!(
                "cannot finish {}: {e}",
                path.display()
            )));
        }
        debug!(
            host = %host,
            bytes = received,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "downloaded to file"
        );
        Ok(Some(received))
    }
}

/// The address to download a file attachment from (`FILE_DOWNLOAD`).
pub async fn file_download_url(
    transport: &Transport,
    chat_id: i64,
    message_id: i64,
    file_id: i64,
) -> Result<String> {
    let params = file_download::Parameters {
        file_id,
        chat_id,
        post_id: None,
        message_id,
    };
    let r: file_download::Response = transport.call(Opcode::FileDownload, &params).await?;
    Ok(r.url)
}

/// Upload an image and return its `photoToken` for [`OutgoingAttachment::Photo`].
pub async fn upload_photo(
    transport: &Transport,
    http: &Http,
    data: Bytes,
    file_name: &str,
    mime: &str,
) -> Result<String> {
    let started = Instant::now();
    let size = data.len();
    let r: photo_upload::Response = transport
        .call(
            Opcode::PhotoUpload,
            &photo_upload::Parameters {
                count: 1,
                profile: None,
            },
        )
        .await?;
    let host = host(&r.url);
    let part = reqwest::multipart::Part::stream(data)
        .file_name(file_name.to_string())
        .mime_str(mime)
        .map_err(http_error)?;
    let form = reqwest::multipart::Form::new().part("file", part);
    info!(host = %host, bytes = size, mime = %mime, "photo upload");
    let response = http
        .client
        .post(&r.url)
        .multipart(form)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| {
            warn!(
                host = %host,
                bytes = size,
                error = %redact_urls(&e.to_string()),
                "photo upload failed"
            );
            http_error(e)
        })?;
    let body: serde_json::Value = response.json().await.map_err(|e| {
        warn!(
            host = %host,
            bytes = size,
            error = %redact_urls(&e.to_string()),
            "photo upload answer failed"
        );
        http_error(e)
    })?;
    debug!(
        host = %host,
        bytes = size,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "photo uploaded"
    );
    photo_token(&body)
}

/// The token in a photo upload answer: `{"photos": {"<id>": {"token": "..."}}}`.
pub fn photo_token(body: &serde_json::Value) -> Result<String> {
    body.get("photos")
        .and_then(serde_json::Value::as_object)
        .and_then(|photos| photos.values().next())
        .and_then(|p| p.get("token"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CoreError::Http(format!("photo upload answer without a token: {body}")))
}

/// Upload a file and return its `fileId`. The server confirms processing with a
/// `NOTIF_ATTACH` push ([`attach_ready`]); send the message after that.
pub async fn upload_file(
    transport: &Transport,
    http: &Http,
    data: Bytes,
    file_name: &str,
) -> Result<i64> {
    let started = Instant::now();
    let size = data.len();
    let r: file_upload::Response = transport
        .call(Opcode::FileUpload, &file_upload::Parameters { count: 1 })
        .await?;
    let info = r
        .info
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::Http("FILE_UPLOAD answer without upload info".into()))?;
    let host = host(&info.url);
    let last = size.saturating_sub(1);
    info!(host = %host, bytes = size, "file upload");
    http.client
        .post(&info.url)
        .header(
            "Content-Disposition",
            format!("attachment; filename={}", urlencoding(file_name)),
        )
        .header("Content-Range", format!("0-{last}/{size}"))
        .header("Content-Type", "application/octet-stream")
        .body(data)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| {
            warn!(
                host = %host,
                bytes = size,
                error = %redact_urls(&e.to_string()),
                "file upload failed"
            );
            http_error(e)
        })?;
    debug!(
        host = %host,
        bytes = size,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "file uploaded"
    );
    Ok(info.file_id)
}

/// Upload one voice file (`VIDEO_UPLOAD` with `type` 2 and `uploaderType` 1) and return its token.
///
/// PyMax `upload_voice` uses the video upload slot for audio; the reply's `videoId` is only used
/// to match the `NOTIF_ATTACH` signal, the message itself sends `token`, `duration` and `wave`.
pub async fn upload_voice(
    transport: &Transport,
    http: &Http,
    data: Bytes,
    file_name: &str,
) -> Result<String> {
    let started = Instant::now();
    let size = data.len();
    let r: video_upload::Response = transport
        .call(
            Opcode::VideoUpload,
            &video_upload::Parameters {
                count: 1,
                type_: Some(2),
                uploader_type: Some(1),
            },
        )
        .await?;
    let info = r
        .info
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::Http("VIDEO_UPLOAD answer without upload info".into()))?;
    let host = host(&info.url);
    let last = size.saturating_sub(1);
    info!(host = %host, bytes = size, "voice upload");
    http.client
        .post(&info.url)
        .header(
            "Content-Disposition",
            format!("attachment; filename={}", urlencoding(file_name)),
        )
        .header("Content-Range", format!("0-{last}/{size}"))
        .header("Content-Type", "application/octet-stream")
        .body(data)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| {
            warn!(
                host = %host,
                bytes = size,
                error = %redact_urls(&e.to_string()),
                "voice upload failed"
            );
            http_error(e)
        })?;
    debug!(
        host = %host,
        bytes = size,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "voice uploaded"
    );
    Ok(info.token)
}

/// Send one voice message (`MSG_SEND` with an `AUDIO` attachment).
pub async fn send_voice(
    transport: &Transport,
    chat_id: i64,
    token: &str,
    duration: i64,
    cid: i64,
) -> Result<SendResponse> {
    send_attachment(
        transport,
        chat_id,
        &OutgoingAttachment::Voice {
            token: token.to_string(),
            duration,
        },
        None,
        cid,
    )
    .await
}

/// Ask for playable URLs of an audio message (`AUDIO_PLAY` 301). MP3 is preferred.
pub async fn audio_url(
    transport: &Transport,
    chat_id: i64,
    message_id: i64,
    audio_id: i64,
    token: Option<&str>,
) -> Result<Option<String>> {
    let params = audio_play::Parameters {
        audio_id,
        chat_id: Some(chat_id),
        message_id: (message_id != 0).then_some(message_id),
        token: token.map(str::to_string),
    };
    let r: audio_play::Response = transport.call(Opcode::AudioPlay, &params).await?;
    Ok(r.mp3.or(r.m4a).or(r.opus).map(absolute_url))
}

/// Ask for MP4 URLs of a video (`VIDEO_PLAY` 83). 720p is preferred; the player scales it down.
pub async fn video_url(
    transport: &Transport,
    chat_id: i64,
    message_id: i64,
    video_id: i64,
    token: Option<&str>,
) -> Result<Option<String>> {
    let params = video_play::Parameters {
        video_id,
        chat_id: Some(chat_id),
        post_id: None,
        message_id: (message_id != 0).then_some(message_id),
        token: token.map(str::to_string),
        item_type: None,
    };
    let r: video_play::Response = transport.call(Opcode::VideoPlay, &params).await?;
    Ok(best_mp4(&r).map(absolute_url))
}

/// The best progressive MP4 in a `VIDEO_PLAY` answer, best first.
fn best_mp4(r: &video_play::Response) -> Option<String> {
    [
        r.mp4_720.as_ref(),
        r.mp4_480.as_ref(),
        r.mp4_360.as_ref(),
        r.mp4_240.as_ref(),
        r.mp4_144.as_ref(),
    ]
    .into_iter()
    .flatten()
    .next()
    .cloned()
}

/// Ask the server to transcribe a voice message (`TRANSCRIBE_MEDIA` 202).
///
/// The reply may already carry the text; when it does not, `NOTIF_TRANSCRIPTION` 293 follows.
pub async fn transcribe(
    transport: &Transport,
    chat_id: i64,
    message_id: i64,
    audio_id: i64,
) -> Result<(Option<String>, i8)> {
    let params = transcribe_media::Parameters {
        chat_id,
        message_id,
        media_id: audio_id,
    };
    let r: transcribe_media::Response = transport.call(Opcode::TranscribeMedia, &params).await?;
    Ok((r.transcription, r.transcription_status))
}

/// A CDN address as an absolute HTTPS URL.
fn absolute_url(url: String) -> String {
    if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix('/') {
        format!("https://max.ru/{rest}")
    } else {
        url
    }
}

/// Percent-encode a file name for a header (RFC 3986 unreserved characters stay).
fn urlencoding(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The file id a `NOTIF_ATTACH` push confirms, with the server's error if processing failed.
pub fn attach_ready(push: &Response) -> Option<(i64, Option<String>)> {
    if push.header.opcode() != Some(Opcode::NotificationAttach) {
        return None;
    }
    let r: notification_attach_data::Response = push.decode().ok()?;
    r.file_id.map(|id| (id, r.error))
}

/// Outgoing `attachments` list for `MSG_EDIT` that keeps the message's existing
/// media attachments. Returns `None` when an attachment cannot be referenced by a
/// server id, so the caller never offers an edit that would silently drop it.
/// Server-generated `SHARE` link cards are omitted: the server rebuilds link
/// previews from the edited text.
pub fn edit_attachment_values(attachments: &[Attachment]) -> Option<Vec<Any>> {
    let mut out = Vec::new();
    for a in attachments {
        let map = match a {
            Attachment::Photo {
                photo_id: Some(id), ..
            } if *id != 0 => vec![
                ("_type".into(), "PHOTO".into()),
                ("photoId".into(), Value::from(*id)),
            ],
            Attachment::File { file_id, .. } if *file_id != 0 => vec![
                ("_type".into(), "FILE".into()),
                ("fileId".into(), Value::from(*file_id)),
            ],
            Attachment::Video {
                video_id,
                token: Some(token),
                ..
            } if *video_id != 0 && !token.is_empty() => vec![
                ("_type".into(), "VIDEO".into()),
                ("videoId".into(), Value::from(*video_id)),
                ("token".into(), token.as_str().into()),
            ],
            Attachment::Share { .. } => continue,
            _ => return None,
        };
        out.push(Any(Value::Map(map)));
    }
    Some(out)
}

/// An attachment to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutgoingAttachment {
    /// A photo uploaded with [`upload_photo`].
    Photo {
        /// `photoToken`.
        token: String,
    },
    /// A file uploaded with [`upload_file`].
    File {
        /// `fileId`.
        file_id: i64,
    },
    /// A sticker from the account's sets.
    Sticker {
        /// `stickerId`.
        sticker_id: i64,
    },
    /// A voice message uploaded with [`upload_voice`].
    Voice {
        /// Upload token.
        token: String,
        /// Length in ms.
        duration: i64,
    },
}

impl OutgoingAttachment {
    fn to_value(&self) -> Value {
        match self {
            OutgoingAttachment::Photo { token } => Value::Map(vec![
                ("_type".into(), "PHOTO".into()),
                ("photoToken".into(), token.as_str().into()),
            ]),
            OutgoingAttachment::File { file_id } => Value::Map(vec![
                ("_type".into(), "FILE".into()),
                ("fileId".into(), Value::from(*file_id)),
            ]),
            OutgoingAttachment::Sticker { sticker_id } => Value::Map(vec![
                ("_type".into(), "STICKER".into()),
                ("stickerId".into(), Value::from(*sticker_id)),
            ]),
            OutgoingAttachment::Voice { token, duration } => Value::Map(vec![
                ("_type".into(), "AUDIO".into()),
                ("token".into(), token.as_str().into()),
                ("duration".into(), Value::from(*duration)),
                ("wave".into(), Value::Binary(vec![0; 80])),
            ]),
        }
    }
}

/// Send a message with one attachment and optional text.
pub async fn send_attachment(
    transport: &Transport,
    chat_id: i64,
    attachment: &OutgoingAttachment,
    caption: Option<&str>,
    cid: i64,
) -> Result<SendResponse> {
    send_attachments(
        transport,
        chat_id,
        std::slice::from_ref(attachment),
        caption,
        None,
        &[],
        cid,
    )
    .await
}

/// Send a message with one or more attachments, an optional caption, a reply link
/// and `ANIMOJI` elements for the caption (`MSG_SEND` with several `attaches`).
pub async fn send_attachments(
    transport: &Transport,
    chat_id: i64,
    attachments: &[OutgoingAttachment],
    caption: Option<&str>,
    reply_to: Option<i64>,
    elements: &[max_proto::schema::types::MessageElement],
    cid: i64,
) -> Result<SendResponse> {
    let link = reply_to.map(|message_id| {
        max_proto::schema::types::outgoing_message::OutgoingMessageLink {
            type_: crate::messages::LINK_REPLY.to_string(),
            message_id,
            ..max_proto::schema::types::outgoing_message::OutgoingMessageLink::default()
        }
    });
    let params = send::Parameters {
        chat_id: Some(chat_id),
        notify: Some(true),
        message: OutgoingMessage {
            cid: Some(cid),
            text: caption.filter(|text| !text.is_empty()).map(str::to_string),
            link,
            attaches: Some(attachments.iter().map(|a| Any(a.to_value())).collect()),
            elements: (!elements.is_empty()).then(|| elements.to_vec()),
            ..OutgoingMessage::default()
        },
        ..send::Parameters::default()
    };
    Ok(transport.call(Opcode::MessagingSend, &params).await?)
}

/// Send one sticker (`MSG_SEND` with a `STICKER` attachment and no text).
pub async fn send_sticker(
    transport: &Transport,
    chat_id: i64,
    sticker_id: i64,
    cid: i64,
) -> Result<SendResponse> {
    send_attachment(
        transport,
        chat_id,
        &OutgoingAttachment::Sticker { sticker_id },
        None,
        cid,
    )
    .await
}

/// Whether a file name looks like an image the server takes as a photo.
pub fn is_photo_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".heic"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// MIME type for a photo file name.
pub fn photo_mime(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    match lower.rsplit('.').next() {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("heic") => "image/heic",
        _ => "image/jpeg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (Value::from(*k), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn reads_photo_file_sticker_and_other() {
        let m = Message {
            attaches: Some(vec![
                Any(map(&[
                    ("_type", "PHOTO".into()),
                    ("baseUrl", "https://i.example/p".into()),
                    ("width", 800.into()),
                    ("height", 600.into()),
                    ("photoId", 5.into()),
                ])),
                Any(map(&[
                    ("_type", "FILE".into()),
                    ("fileId", 9.into()),
                    ("name", "a.pdf".into()),
                    ("size", 1234.into()),
                ])),
                Any(map(&[
                    ("_type", "STICKER".into()),
                    ("url", "https://i.example/s".into()),
                ])),
                Any(map(&[
                    ("_type", "AUDIO".into()),
                    ("audioId", 12.into()),
                    ("token", "tok".into()),
                    ("duration", 3_500.into()),
                ])),
                Any(map(&[("_type", "POLL".into())])),
            ]),
            ..Message::default()
        };
        assert_eq!(
            attachments(&m),
            [
                Attachment::Photo {
                    photo_id: Some(5),
                    url: "https://i.example/p".into(),
                    width: 800,
                    height: 600
                },
                Attachment::File {
                    file_id: 9,
                    name: "a.pdf".into(),
                    size: 1234
                },
                Attachment::Sticker {
                    url: "https://i.example/s".into()
                },
                Attachment::Audio {
                    audio_id: 12,
                    token: Some("tok".into()),
                    duration: 3_500,
                    url: None
                },
                Attachment::Other {
                    kind: "POLL".into()
                },
            ]
        );
    }

    #[test]
    fn reads_a_link_preview() {
        let image = map(&[("baseUrl", "https://i.example/p".into())]);
        let m = Message {
            attaches: Some(vec![
                Any(map(&[
                    ("_type", "SHARE".into()),
                    ("url", "https://example.com/a".into()),
                    ("title", "Заголовок".into()),
                    ("description", "Текст".into()),
                    ("host", "example.com".into()),
                    ("isSensitive", true.into()),
                    ("image", image),
                ])),
                Any(map(&[("_type", "SHARE".into())])),
            ]),
            ..Message::default()
        };
        assert_eq!(
            attachments(&m),
            [
                Attachment::Share {
                    url: "https://example.com/a".into(),
                    title: "Заголовок".into(),
                    description: "Текст".into(),
                    host: "example.com".into(),
                    image: Some("https://i.example/p".into()),
                    sensitive: true,
                },
                Attachment::Other {
                    kind: "SHARE".into()
                },
            ]
        );
    }

    #[test]
    fn reads_video_previews() {
        let m = Message {
            attaches: Some(vec![
                Any(map(&[
                    ("_type", "VIDEO".into()),
                    ("videoId", 77.into()),
                    ("token", "vt".into()),
                    ("thumbnail", "https://i.example/t".into()),
                    ("width", 1280.into()),
                    ("height", 720.into()),
                    ("duration", 42_000.into()),
                ])),
                Any(map(&[("_type", "VIDEO".into()), ("thumbnail", "".into())])),
            ]),
            ..Message::default()
        };
        assert_eq!(
            attachments(&m),
            [
                Attachment::Video {
                    video_id: 77,
                    token: Some("vt".into()),
                    thumbnail: Some("https://i.example/t".into()),
                    width: 1280,
                    height: 720,
                    duration: 42_000
                },
                Attachment::Video {
                    video_id: 0,
                    token: None,
                    thumbnail: None,
                    width: 0,
                    height: 0,
                    duration: 0
                },
            ]
        );
    }

    #[test]
    fn picks_the_best_mp4() {
        let r = video_play::Response {
            mp4_144: Some("//cdn/144".into()),
            mp4_360: Some("//cdn/360".into()),
            mp4_720: Some("//cdn/720".into()),
            ..video_play::Response::default()
        };
        assert_eq!(best_mp4(&r).as_deref(), Some("//cdn/720"));
        assert_eq!(best_mp4(&video_play::Response::default()), None);
    }

    #[test]
    fn photo_token_from_answer() {
        let body = serde_json::json!({"photos": {"123": {"token": "tok"}}});
        assert_eq!(photo_token(&body).unwrap(), "tok");
        assert!(photo_token(&serde_json::json!({"error_field": "x"})).is_err());
    }

    #[test]
    fn outgoing_attachment_shapes() {
        let photo = OutgoingAttachment::Photo { token: "t".into() }.to_value();
        assert_eq!(
            field(&photo, "_type").and_then(Value::as_str),
            Some("PHOTO")
        );
        assert_eq!(
            field(&photo, "photoToken").and_then(Value::as_str),
            Some("t")
        );
        let file = OutgoingAttachment::File { file_id: 7 }.to_value();
        assert_eq!(field(&file, "fileId").and_then(Value::as_i64), Some(7));
        let sticker = OutgoingAttachment::Sticker { sticker_id: 42 }.to_value();
        assert_eq!(
            field(&sticker, "_type").and_then(Value::as_str),
            Some("STICKER")
        );
        assert_eq!(
            field(&sticker, "stickerId").and_then(Value::as_i64),
            Some(42)
        );
        let voice = OutgoingAttachment::Voice {
            token: "a".into(),
            duration: 1_500,
        }
        .to_value();
        assert_eq!(
            field(&voice, "_type").and_then(Value::as_str),
            Some("AUDIO")
        );
        assert_eq!(field(&voice, "token").and_then(Value::as_str), Some("a"));
        assert_eq!(
            field(&voice, "duration").and_then(Value::as_i64),
            Some(1_500)
        );
        let wave = match field(&voice, "wave") {
            Some(Value::Binary(bytes)) => bytes.len(),
            _ => 0,
        };
        assert_eq!(wave, 80);
    }

    #[test]
    fn names_and_types() {
        assert!(is_photo_name("IMG_1.JPG") && !is_photo_name("doc.pdf"));
        assert_eq!(photo_mime("a.png"), "image/png");
        assert_eq!(
            urlencoding("отчёт 1.pdf"),
            "%D0%BE%D1%82%D1%87%D1%91%D1%82%201.pdf"
        );
    }
}

#[cfg(test)]
mod edit_attachment_tests {
    use super::{Attachment, edit_attachment_values};
    use rmpv::Value;

    fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
        v.as_map()?
            .iter()
            .find(|(k, _)| k.as_str() == Some(key))
            .map(|(_, val)| val)
    }

    #[test]
    fn media_attachments_are_referenced_by_server_ids() {
        let items = vec![
            Attachment::Photo {
                photo_id: Some(55),
                url: "https://i/x".into(),
                width: 10,
                height: 10,
            },
            Attachment::File {
                file_id: 88,
                name: "a.pdf".into(),
                size: 10,
            },
            Attachment::Video {
                video_id: 99,
                token: Some("vt".into()),
                thumbnail: None,
                width: 0,
                height: 0,
                duration: 1000,
            },
            Attachment::Share {
                url: "https://example.com".into(),
                title: "T".into(),
                description: String::new(),
                host: "example.com".into(),
                image: None,
                sensitive: false,
            },
        ];
        let out = edit_attachment_values(&items).expect("all media representable");
        assert_eq!(
            out.len(),
            3,
            "SHARE cards are regenerated from text, not sent"
        );
        assert_eq!(
            field(&out[0].0, "_type").and_then(Value::as_str),
            Some("PHOTO")
        );
        assert_eq!(
            field(&out[0].0, "photoId").and_then(Value::as_i64),
            Some(55)
        );
        assert_eq!(field(&out[1].0, "fileId").and_then(Value::as_i64), Some(88));
        assert_eq!(
            field(&out[2].0, "token").and_then(Value::as_str),
            Some("vt")
        );
    }

    #[test]
    fn unreferenced_attachments_forbid_caption_edit_instead_of_dropping() {
        assert!(
            edit_attachment_values(&[Attachment::Photo {
                photo_id: None,
                url: "https://i/x".into(),
                width: 10,
                height: 10,
            }])
            .is_none()
        );
        assert!(edit_attachment_values(&[Attachment::Sticker { url: "s".into() }]).is_none());
        assert!(edit_attachment_values(&[]).unwrap().is_empty());
    }
}
