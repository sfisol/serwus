//! A file uploaded in parts, straight to disk.
//!
//! A proxy in front of the service may take only so much in one request (Cloudflare, f. ex.,
//! 100 MB), and a file may be bigger. A page then sends it in parts, each a
//! `multipart/form-data` form of its own, with three headers: [`CHUNK_ID`] - under which id the
//! server collects the file (none in the first part - the server gives it), [`CHUNK_OFFSET`] -
//! from which byte the part is, and [`CHUNK_TOTAL`] - how many bytes the whole file has. The
//! server appends each part to the file and answers with a [`Part`], until the last one, after
//! which the whole file is on disk. A form without these headers is a whole file at once, as
//! a browser without JavaScript sends it.
//!
//! A part cut off on its way may be sent again from the same byte: the file is cut back to it.
//! One part of a file is received at a time: another one meanwhile is refused as
//! [`ChunkError::Busy`] and may come again in a while, and a part nothing comes of for
//! [`ChunkedUpload::idle_timeout`] is given up. A whole file is moved to `whole` in the
//! directory, where no part reaches it, and is the app's to [`Whole::persist`] where it belongs:
//! dropped, it's removed. A file nobody sends more of stays until another upload starts after
//! [`ChunkedUpload::stale_after`], or until [`ChunkedUpload::remove_stale`].
//!
//! The rest of a refused form is still read, up to [`ChunkedUpload::max_drain`] bytes: a browser
//! shows no answer that comes while it's still sending.
//!
//! A refused part answers with a status that tells the client what to do next ([`ChunkError`]):
//! `408` - send the part again; `409` - go on from the byte the server has, `received` in the
//! answer; `423` - send the part again after `retry_after` seconds of the answer; `410` - the file
//! is no more, f. ex. removed as stale, or whole already when the answer to its last part got
//! lost; any other - not to send the part again as it is.
//!
//! With more than one instance of the service, the parts of a file may come to any of them: the
//! directory is then one they share (f. ex. on NFS, mounted without `local_lock`, so that the lock
//! of a part holds for all of them), or a client comes to the same instance each time.
//!
//! ```no_run
//! use std::io;
//!
//! use actix_web::{HttpRequest, HttpResponse, web};
//! use serwus::utils::chunked_upload::{ChunkError, ChunkedUpload, Received};
//! use serwus::utils::read_bytes::Multipart;
//!
//! async fn upload(request: HttpRequest, mut form: Multipart) -> Result<HttpResponse, ChunkError> {
//!     let uploads = ChunkedUpload::new("/var/lib/app/uploads").max_size(10 << 30);
//!     Ok(match uploads.receive(request.headers(), &mut form).await? {
//!         Some(Received::Part(part)) => part.response(),
//!         Some(Received::Whole(whole)) => {
//!             // check the file, then move it where it belongs - dropped, it's removed
//!             let size = whole.size;
//!             whole
//!                 .persist("/var/lib/app/files/latest")
//!                 .map_err(io::Error::from)?;
//!             HttpResponse::Ok().body(format!("{size} bytes"))
//!         }
//!         None => HttpResponse::BadRequest().body("no file"),
//!     })
//! }
//!
//! let app = actix_web::App::new().route("/upload", web::post().to(upload));
//! ```

use std::{
    error::Error,
    fmt,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Seek, SeekFrom, Write},
    mem,
    path::{Path, PathBuf},
    time::Duration,
};

use actix_multipart::{Field, Multipart, MultipartError};
use actix_web::{
    HttpResponse, ResponseError,
    error::BlockingError,
    http::{
        StatusCode,
        header::{CacheControl, CacheDirective, HeaderMap, HeaderName, RETRY_AFTER},
    },
    rt::time::timeout,
    web,
};
use bytes::Bytes;
use futures::TryStreamExt;
use rand::{RngExt, rng};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::read_bytes::drain;
use crate::server::json_error::{ErrorBuilder, JsonErrorType};

/// The header with the id under which the server collects the file: none in the first part.
pub const CHUNK_ID: HeaderName = HeaderName::from_static("chunk-id");

/// The header with the byte of the file a part is from.
pub const CHUNK_OFFSET: HeaderName = HeaderName::from_static("chunk-offset");

/// The header with how many bytes the whole file has.
pub const CHUNK_TOTAL: HeaderName = HeaderName::from_static("chunk-total");

/// How much of a part is gathered before it's written to disk.
const WRITE_BLOCK: usize = 4 * 1024 * 1024;

/// The longest value of a header of a part worth reading.
const MAX_HEADER: usize = 32;

/// The directory, in that of the uploads, where whole files go.
const WHOLE_DIR: &str = "whole";

/// Where files uploaded in parts go, and how they are received.
#[derive(Clone, Debug)]
pub struct ChunkedUpload {
    dir: PathBuf,
    file_field: String,
    prefix: String,
    suffix: String,
    stale_after: Duration,
    idle_timeout: Duration,
    max_size: u64,
    max_drain: u64,
}

/// What came in a form.
#[derive(Debug)]
pub enum Received {
    /// A part of a file: more are to come.
    Part(Part),
    /// The whole file: sent at once, or its last part.
    Whole(Whole),
}

/// The answer to a part: under which id the server collects the file and how many bytes of it
/// it has. As JSON: `{"id": "...", "received": 33554432}` - also `data` of [`ChunkError::Gap`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Part {
    pub id: String,
    pub received: u64,
}

impl Part {
    /// `200 OK` with the part as JSON, not cached.
    pub fn response(&self) -> HttpResponse {
        HttpResponse::Ok()
            .insert_header(CacheControl(vec![CacheDirective::NoStore]))
            .json(self)
    }
}

/// A whole file on disk, in `whole` in the directory of the uploads, where no part reaches it.
/// It's the app's now, to check and to [`Self::persist`] where it belongs, or to [`Self::keep`]:
/// dropped - f. ex. when the app refuses it, or its request is dropped - it's removed.
#[derive(Debug)]
pub struct Whole {
    path: PathBuf,
    pub size: u64,
    /// The name of the file in the browser, if it gave one. As the client sent it: not a path
    /// to use as it is.
    pub filename: Option<String>,
    /// Moved or kept by the app: not to remove any more.
    kept: bool,
}

impl Whole {
    /// Where the file is, in `whole`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the file to `to`, replacing a file there, after which nothing removes it. A rename:
    /// on the filesystem of the uploads, quick, but on the thread that calls it. A file not moved
    /// comes back in the error, still removed when dropped - f. ex. once copied elsewhere from
    /// [`Self::path`].
    pub fn persist(mut self, to: impl AsRef<Path>) -> Result<(), PersistError> {
        match fs::rename(&self.path, to) {
            Ok(()) => {
                self.kept = true;
                Ok(())
            }
            Err(error) => Err(PersistError { error, whole: self }),
        }
    }

    /// Leaves the file where it is, after which nothing removes it: its path, to the app.
    pub fn keep(mut self) -> PathBuf {
        self.kept = true;
        mem::take(&mut self.path)
    }
}

impl Drop for Whole {
    fn drop(&mut self) {
        if !self.kept {
            remove_soon(mem::take(&mut self.path));
        }
    }
}

/// Why [`Whole::persist`] didn't move the file: `whole` has it still.
#[derive(Debug)]
pub struct PersistError {
    pub error: io::Error,
    pub whole: Whole,
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "moving a whole upload: {}", self.error)
    }
}

impl Error for PersistError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.error)
    }
}

/// The error alone: the file is removed with its [`Whole`].
impl From<PersistError> for io::Error {
    fn from(error: PersistError) -> Self {
        error.error
    }
}

/// Why a form didn't get to disk. As a [`ResponseError`] it answers with its status and
/// a [`JsonError`](crate::server::json_error::JsonError), with what a client goes on with in
/// `data`: `400` - [`Self::Interrupted`], [`Self::BadPart`]; `408` - [`Self::TimedOut`]; `409` -
/// [`Self::Gap`]; `410` - [`Self::Gone`]; `413` - [`Self::TooBig`]; `415` - [`Self::NotForm`];
/// `423` - [`Self::Busy`]; `500` - [`Self::Io`], logged, with no details for the client.
#[derive(Debug)]
pub enum ChunkError {
    /// The browser stopped sending, or the form came cut off: an answer won't reach it.
    Interrupted(String),
    /// Nothing came of a part for [`ChunkedUpload::idle_timeout`]: it may be sent again.
    TimedOut(Duration),
    /// A part that doesn't fit the file on the server, f. ex. past its end, with headers that
    /// make no part, or in a form that can't be read: not to be sent again as it is.
    BadPart(String),
    /// A part from further than the server has of the file `id`: `received` bytes, which the
    /// client goes on from - `data` of the answer, as in [`Part`]. F. ex. after a part sent
    /// before came late, and cut the file back to itself.
    Gap {
        id: String,
        received: u64,
    },
    /// No file under the id any more: removed as stale, or whole already - f. ex. when the
    /// answer to its last part got lost.
    Gone(String),
    /// Another part of the file is being received: this one may be sent again after
    /// `retry_after` - [`ChunkedUpload::idle_timeout`], after which a part cut off without the
    /// server knowing is given up. In seconds, `retry_after` of `data` and `Retry-After`.
    Busy {
        retry_after: Duration,
    },
    /// A file bigger than [`ChunkedUpload::max_size`]; `size` is the one a part declared.
    TooBig {
        size: Option<u64>,
        max: u64,
    },
    /// Something else than a `multipart/form-data` form.
    NotForm(String),
    Io(io::Error),
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupted(error) => write!(f, "upload interrupted: {error}"),
            Self::TimedOut(idle) => write!(f, "nothing came of the part for {idle:?}"),
            Self::BadPart(error) => write!(f, "bad part: {error}"),
            Self::Gap { id, received } => {
                write!(
                    f,
                    "a part after a gap: the server has {received} bytes of {id}"
                )
            }
            Self::Gone(id) => write!(f, "no file {id} any more"),
            Self::Busy { .. } => f.write_str("another part of the file is being received"),
            Self::TooBig {
                size: Some(size),
                max,
            } => write!(f, "file of {size} bytes, over {max}"),
            Self::TooBig { size: None, max } => write!(f, "file over {max} bytes"),
            Self::NotForm(error) => write!(f, "not a form: {error}"),
            Self::Io(error) => write!(f, "upload: {error}"),
        }
    }
}

impl Error for ChunkError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ChunkError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<BlockingError> for ChunkError {
    fn from(error: BlockingError) -> Self {
        Self::Io(io::Error::other(error))
    }
}

impl ResponseError for ChunkError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::Interrupted(_) | Self::BadPart(_) => StatusCode::BAD_REQUEST,
            Self::TimedOut(_) => StatusCode::REQUEST_TIMEOUT,
            Self::Gap { .. } => StatusCode::CONFLICT,
            Self::Gone(_) => StatusCode::GONE,
            Self::Busy { .. } => StatusCode::LOCKED,
            Self::TooBig { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::NotForm(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let status = self.status_code();
        let error = match self {
            Self::Io(error) => {
                log::error!("chunked upload: {error}");
                ErrorBuilder::new(status, JsonErrorType::from(status), "upload failed")
            }
            _ => ErrorBuilder::new(status, JsonErrorType::from(status), self).message(self),
        };
        let error = match self {
            Self::Gap { id, received } => error.data(Part {
                id: id.clone(),
                received: *received,
            }),
            Self::Busy { retry_after } => {
                error.data(json!({ "retry_after": seconds(*retry_after) }))
            }
            _ => error,
        };

        let mut response = HttpResponse::build(status);
        if let Self::Busy { retry_after } = self {
            response.insert_header((RETRY_AFTER, seconds(*retry_after)));
        }
        response.json(error.finish())
    }
}

/// Whole seconds of `duration`, rounded up.
fn seconds(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// The headers of a part, as they came: an empty one as none.
#[derive(Debug)]
struct PartHeaders {
    id: String,
    offset: Option<u64>,
    total: Option<u64>,
}

/// Where the file of a form starts.
#[derive(Debug, PartialEq, Eq)]
enum Start {
    /// The whole file at once, under a new id.
    Whole,
    /// The first part, of a file under a new id.
    First { total: u64 },
    /// A part after the first one, or one again after it was cut off, from `offset` of `id`.
    Next { id: String, offset: u64, total: u64 },
}

impl Start {
    /// The size of the file, as a part declared it.
    fn total(&self) -> Option<u64> {
        match self {
            Self::Whole => None,
            Self::First { total } | Self::Next { total, .. } => Some(*total),
        }
    }
}

impl PartHeaders {
    fn of(headers: &HeaderMap) -> Result<Self, ChunkError> {
        let number = |name: &HeaderName| {
            header(headers, name)?
                .map(|value| {
                    value
                        .parse::<u64>()
                        .map_err(|_| ChunkError::BadPart(format!("{name} not a number: {value:?}")))
                })
                .transpose()
        };
        Ok(Self {
            id: header(headers, &CHUNK_ID)?.unwrap_or_default().to_string(),
            offset: number(&CHUNK_OFFSET)?,
            total: number(&CHUNK_TOTAL)?,
        })
    }

    fn start(&self) -> Result<Start, ChunkError> {
        let bad = |what: &str| Err(ChunkError::BadPart(format!("{what}: {self:?}")));
        match (self.id.as_str(), self.offset, self.total) {
            ("", None, None) => Ok(Start::Whole),
            (_, _, Some(0)) => bad("an empty file"),
            (_, Some(offset), Some(total)) if offset >= total => bad("a part past the end"),
            ("", Some(0), Some(total)) => Ok(Start::First { total }),
            ("", ..) => bad("a part without the id of its file"),
            (id, Some(offset), Some(total)) if is_upload_id(id) => Ok(Start::Next {
                id: id.to_string(),
                offset,
                total,
            }),
            (_, Some(_), Some(_)) => bad("not an id of a file"),
            _ => bad("incomplete headers of a part"),
        }
    }
}

/// The value of the header `name`, trimmed: none when empty.
fn header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a str>, ChunkError> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| ChunkError::BadPart(format!("{name} not text")))?
        .trim();
    if value.len() > MAX_HEADER {
        return Err(ChunkError::BadPart(format!("{name} too long")));
    }
    Ok(Some(value).filter(|value| !value.is_empty()))
}

/// An id [`new_id`] gives: no other gets into a path.
fn is_upload_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn new_id() -> String {
    format!("{:016x}", rng().random::<u64>())
}

/// The file a form goes to, locked for its request, from byte `offset`.
#[derive(Debug)]
struct Upload {
    id: String,
    file: File,
    offset: u64,
    /// The file of a new upload, removed unless the form gets to disk.
    made: Made,
}

impl ChunkedUpload {
    /// Files collected in `dir`, which is made when missing, as `upload-<id>.part`, from the
    /// field `file`. A file may have up to 1 GiB, a part nothing comes of for a minute is given
    /// up, a file nobody sends more of for an hour is stale, and up to 128 MiB of a refused
    /// form is read.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            file_field: "file".to_string(),
            prefix: "upload-".to_string(),
            suffix: ".part".to_string(),
            stale_after: Duration::from_secs(60 * 60),
            idle_timeout: Duration::from_secs(60),
            max_size: 1 << 30,
            max_drain: 128 << 20,
        }
    }

    /// The name of the field with the file.
    #[must_use]
    pub fn file_field(mut self, name: impl Into<String>) -> Self {
        self.file_field = name.into();
        self
    }

    /// The name of a file being collected: `prefix`, its id and `suffix` - also how
    /// [`Self::remove_stale`] tells the files collected here among others in the directory.
    #[must_use]
    pub fn file_names(mut self, prefix: impl Into<String>, suffix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self.suffix = suffix.into();
        self
    }

    /// After how long without a new part a file is given up.
    #[must_use]
    pub fn stale_after(mut self, stale_after: Duration) -> Self {
        self.stale_after = stale_after;
        self
    }

    /// After how long without new bytes a part is given up, so that it may be sent again: a
    /// browser whose connection died may never say so.
    #[must_use]
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// The biggest file taken, in bytes: one declared bigger is refused before its first part
    /// is read, and one sent at once as soon as it grows past it.
    #[must_use]
    pub fn max_size(mut self, max_size: u64) -> Self {
        self.max_size = max_size;
        self
    }

    /// How much of a refused form is still read, in bytes, so that a browser shows the answer.
    #[must_use]
    pub fn max_drain(mut self, max_drain: u64) -> Self {
        self.max_drain = max_drain;
        self
    }

    fn path_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}{id}{}", self.prefix, self.suffix))
    }

    fn whole_path_of(&self, id: &str) -> PathBuf {
        self.dir.join(WHOLE_DIR).join(id)
    }

    /// The file of the form `payload` to disk: whole, or a part appended to the file of the
    /// parts before, as the `headers` of the request tell. The file is the first field named
    /// [`Self::file_field`], with a file name or without: the fields before it are skipped, and
    /// those after it left unread - an app needing a field of its own reads it before the file,
    /// or after. `None` when the form has no file, or an empty one: nothing on disk changes
    /// then.
    ///
    /// A file under a new id - whole, or its first part - that didn't get to disk is removed,
    /// also when the request is dropped half way; a file in parts waits for the part again.
    pub async fn receive(
        &self,
        headers: &HeaderMap,
        payload: &mut Multipart,
    ) -> Result<Option<Received>, ChunkError> {
        let start = match PartHeaders::of(headers).and_then(|part| part.start()) {
            Ok(start) => start,
            Err(error) => return Err(self.refuse(payload, None, error).await),
        };
        if let Some(total) = start.total()
            && total > self.max_size
        {
            let error = ChunkError::TooBig {
                size: Some(total),
                max: self.max_size,
            };
            return Err(self.refuse(payload, None, error).await);
        }

        // an error of the form itself, read no further: past a Content-Type of no form, f. ex.,
        // the form panics when polled again
        while let Some(field) = payload.try_next().await.map_err(form_error)? {
            if field.name() == Some(self.file_field.as_str()) {
                return self.receive_file(start, field, payload).await;
            }
        }
        Ok(None)
    }

    /// The file in `field` of `payload` to disk, from `start`.
    async fn receive_file(
        &self,
        start: Start,
        mut field: Field,
        payload: &mut Multipart,
    ) -> Result<Option<Received>, ChunkError> {
        let filename = field
            .content_disposition()
            .and_then(|disposition| disposition.get_filename())
            .filter(|filename| !filename.is_empty())
            .map(String::from);
        let first = match self.first_bytes(&mut field).await {
            Ok(Some(first)) => first,
            Ok(None) => return Ok(None),
            Err(error) => return Err(self.refuse(payload, Some(field), error).await),
        };

        let total = start.total();
        let opened = match start {
            Start::Whole | Start::First { .. } => self.create().await,
            Start::Next { id, offset, .. } => self.open_blocking(id, offset).await,
        };
        let Upload {
            id,
            file,
            offset,
            made,
        } = match opened {
            Ok(upload) => upload,
            Err(error) => return Err(self.refuse(payload, Some(field), error).await),
        };

        let (file, block, length) = match self.write(&mut field, file, first, offset, total).await {
            Ok(written) => written,
            Err(error) => {
                made.remove().await;
                return Err(self.refuse(payload, Some(field), error).await);
            }
        };
        // read to the end: polled again it would panic, and while it's there the form gives
        // `refuse` no next field
        drop(field);

        match self.finish(&id, file, block, length, total, filename).await {
            Ok(whole) => {
                made.keep();
                Ok(Some(match whole {
                    Some(whole) => Received::Whole(whole),
                    None => Received::Part(Part {
                        id,
                        received: length,
                    }),
                }))
            }
            Err(error) => {
                made.remove().await;
                Err(self.refuse(payload, None, error).await)
            }
        }
    }

    /// The first bytes of the file in `field`: `None` when it's empty.
    async fn first_bytes(&self, field: &mut Field) -> Result<Option<Bytes>, ChunkError> {
        while let Some(chunk) = self.next(field).await? {
            if !chunk.is_empty() {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }

    /// The next bytes of the file in `field`, unless none come for [`Self::idle_timeout`].
    async fn next(&self, field: &mut Field) -> Result<Option<Bytes>, ChunkError> {
        let Ok(next) = timeout(self.idle_timeout, field.try_next()).await else {
            return Err(ChunkError::TimedOut(self.idle_timeout));
        };
        next.map_err(form_error)
    }

    /// The rest of the file in `field`, after its `first` bytes, to `file` - locked for this
    /// request, from byte `offset` - but for its last block, which comes back with the file and
    /// how many bytes it has then. A file in parts may have at most its declared `total` bytes,
    /// any file at most [`Self::max_size`]. An error comes before the end of the field.
    async fn write(
        &self,
        field: &mut Field,
        mut file: File,
        first: Bytes,
        offset: u64,
        total: Option<u64>,
    ) -> Result<(File, Vec<u8>, u64), ChunkError> {
        let mut block = Vec::with_capacity(WRITE_BLOCK);
        let mut length = offset;
        let mut next = Some(first);
        while let Some(chunk) = next {
            length += chunk.len() as u64;
            if let Some(total) = total
                && length > total
            {
                return Err(ChunkError::BadPart(format!(
                    "a part past the end of the file ({length} of {total} bytes)"
                )));
            }
            if length > self.max_size {
                return Err(ChunkError::TooBig {
                    size: None,
                    max: self.max_size,
                });
            }
            block.extend_from_slice(&chunk);
            if block.len() >= WRITE_BLOCK {
                (file, block) = web::block(move || -> io::Result<_> {
                    file.write_all(&block)?;
                    block.clear();
                    Ok((file, block))
                })
                .await??;
            }
            next = self.next(field).await?;
        }
        Ok((file, block, length))
    }

    /// The last `block` of the file of `id` to `file`, which has `length` bytes then, and what
    /// it is: a part, or - with the declared `total` bytes, or when none was - a whole file,
    /// moved to `whole` while it's still locked and given to a [`Whole`] at once.
    async fn finish(
        &self,
        id: &str,
        mut file: File,
        block: Vec<u8>,
        length: u64,
        total: Option<u64>,
        filename: Option<String>,
    ) -> Result<Option<Whole>, ChunkError> {
        let whole = total.is_none_or(|total| length == total);
        let whole_dir = whole.then(|| self.dir.join(WHOLE_DIR));
        let file = web::block(move || -> io::Result<File> {
            file.write_all(&block)?;
            if let Some(dir) = whole_dir {
                fs::create_dir_all(dir)?;
            }
            Ok(file)
        })
        .await??;
        if !whole {
            return Ok(None);
        }

        // here, with no await between the move and the `Whole` which removes the file unless the
        // app takes it: a request dropped half way leaves nothing in `whole` that nobody knows of
        // (a single quick call, on the thread of the request)
        let path = self.whole_path_of(id);
        fs::rename(self.path_of(id), &path)?;
        drop(file);
        Ok(Some(Whole {
            path,
            size: length,
            filename,
            kept: false,
        }))
    }

    /// A file under a new id, locked for this request, made once the stale ones are removed.
    async fn create(&self) -> Result<Upload, ChunkError> {
        let uploads = self.clone();
        web::block(move || -> io::Result<()> {
            fs::create_dir_all(&uploads.dir)?;
            uploads.remove_stale();
            Ok(())
        })
        .await??;

        // here, with no await between making the file and its guard: a request dropped half way
        // leaves no file behind (two quick calls, on the thread of the request)
        let id = new_id();
        let path = self.path_of(&id);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let made = Made(Some(path));
        lock(&file, self.idle_timeout)?;
        Ok(Upload {
            id,
            file,
            offset: 0,
            made,
        })
    }

    /// [`Self::open`], off the thread of the request.
    async fn open_blocking(&self, id: String, offset: u64) -> Result<Upload, ChunkError> {
        let uploads = self.clone();
        let (id, file) =
            web::block(move || uploads.open(&id, offset).map(|file| (id, file))).await??;
        Ok(Upload {
            id,
            file,
            offset,
            made: Made(None),
        })
    }

    /// The file of the parts before of `id`, locked for this request and cut back to `offset`,
    /// ready to write from it. Blocking.
    fn open(&self, id: &str, offset: u64) -> Result<File, ChunkError> {
        let path = self.path_of(id);
        let gone = || ChunkError::Gone(id.to_string());
        let mut file = match OpenOptions::new().write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(gone()),
            Err(error) => return Err(error.into()),
        };
        lock(&file, self.idle_timeout)?;
        // removed as stale, or moved whole, before this request locked it
        if !path.exists() {
            return Err(gone());
        }
        let length = file.metadata()?.len();
        if offset > length {
            return Err(ChunkError::Gap {
                id: id.to_string(),
                received: length,
            });
        }
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        Ok(file)
    }

    /// Removes the files collected here which got no new part for [`Self::stale_after`], f. ex.
    /// of a tab closed during an upload: only those named as [`Self::file_names`] tells, with an
    /// id between, and none a part is being written to. Done when an upload starts; an app may
    /// do it when it starts too. Blocking.
    pub fn remove_stale(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let collected = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(self.prefix.as_str()))
                .and_then(|name| name.strip_suffix(self.suffix.as_str()))
                .is_some_and(is_upload_id);
            if !collected
                || !entry.file_type().is_ok_and(|kind| kind.is_file())
                || !self.is_stale(entry.metadata())
            {
                continue;
            }
            // a part being written keeps its file locked, and may have just written to it; open
            // for writing, as an exclusive lock on NFS needs (a POSIX lock there)
            let path = entry.path();
            if let Ok(file) = OpenOptions::new().write(true).open(&path)
                && file.try_lock().is_ok()
                && self.is_stale(file.metadata())
            {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn is_stale(&self, metadata: io::Result<Metadata>) -> bool {
        metadata
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|idle| idle > self.stale_after)
    }

    /// `error`, once the rest of the form - from `field` - is read and thrown away, up to
    /// [`Self::max_drain`] bytes, so that a browser shows the answer. Not when the browser
    /// stopped sending, nor of something else than a form.
    async fn refuse(
        &self,
        payload: &mut Multipart,
        field: Option<Field>,
        error: ChunkError,
    ) -> ChunkError {
        let read_on = !matches!(
            error,
            ChunkError::Interrupted(_) | ChunkError::TimedOut(_) | ChunkError::NotForm(_)
        );
        if read_on {
            let max_drain = usize::try_from(self.max_drain).unwrap_or(usize::MAX);
            drain(payload, field, max_drain).await;
        }
        error
    }
}

/// Locks `file` for this request: [`ChunkError::Busy`] while another one has it, to come again
/// after `retry_after`.
fn lock(file: &File, retry_after: Duration) -> Result<(), ChunkError> {
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => ChunkError::Busy { retry_after },
        TryLockError::Error(error) => error.into(),
    })
}

/// The file of a new upload, while the request that made it hasn't answered: removed unless
/// kept, also when the request is dropped half way, f. ex. as its connection is reset.
#[derive(Debug)]
struct Made(Option<PathBuf>);

impl Made {
    fn keep(mut self) {
        self.0 = None;
    }

    async fn remove(mut self) {
        if let Some(path) = self.0.take() {
            let _ = web::block(move || fs::remove_file(path)).await;
        }
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            remove_soon(path);
        }
    }
}

/// Removes the file at `path` without waiting, as a drop can't: the runtime removes it in the
/// background, or this thread when there's no runtime any more.
fn remove_soon(path: PathBuf) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn_blocking(move || fs::remove_file(path));
        }
        Err(_) => {
            let _ = fs::remove_file(path);
        }
    }
}

/// What an error of the form says of it: no form at all, one cut off, or one that can't be read.
fn form_error(error: MultipartError) -> ChunkError {
    match error {
        MultipartError::ContentTypeMissing
        | MultipartError::ContentTypeParse
        | MultipartError::ContentTypeIncompatible
        | MultipartError::BoundaryMissing => ChunkError::NotForm(error.to_string()),
        MultipartError::Incomplete | MultipartError::Payload(_) => {
            ChunkError::Interrupted(error.to_string())
        }
        error => ChunkError::BadPart(format!("a form that can't be read: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        rc::Rc,
        sync::atomic::{AtomicUsize, Ordering},
        time::{Instant, SystemTime},
    };

    use actix_multipart::test::{
        TestFormField, create_form_data_payload_and_headers_from_fields_with_boundary,
    };
    use actix_web::{
        body::to_bytes,
        error::PayloadError,
        http::header::{CONTENT_TYPE, HeaderValue},
    };
    use futures::{Stream, StreamExt, stream};

    use super::*;

    /// A directory of its own for a test, empty.
    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("serwus-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// The names of the files being collected in `dir`.
    fn collected(dir: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// The headers and the body of a form of `fields`, with the headers of a part when `part`:
    /// its id, offset and total.
    fn body(part: Option<[&str; 3]>, fields: Vec<TestFormField<'static>>) -> (HeaderMap, Bytes) {
        let (body, mut headers) =
            create_form_data_payload_and_headers_from_fields_with_boundary("boundary", fields);
        for (name, value) in [CHUNK_ID, CHUNK_OFFSET, CHUNK_TOTAL]
            .into_iter()
            .zip(part.into_iter().flatten())
        {
            headers.insert(name, HeaderValue::from_str(value).unwrap());
        }
        (headers, body)
    }

    /// The headers of a request and its form.
    struct Form {
        headers: HeaderMap,
        payload: Multipart,
    }

    impl Form {
        fn new(
            headers: HeaderMap,
            body: impl Stream<Item = Result<Bytes, PayloadError>> + 'static,
        ) -> Self {
            Self {
                payload: Multipart::new(&headers, body),
                headers,
            }
        }

        fn of(part: Option<[&str; 3]>, fields: Vec<TestFormField<'static>>) -> Self {
            let (headers, body) = body(part, fields);
            Self::new(headers, stream::iter([Ok(body)]))
        }

        async fn send(mut self, uploads: &ChunkedUpload) -> Result<Option<Received>, ChunkError> {
            uploads.receive(&self.headers, &mut self.payload).await
        }
    }

    /// A form with a field of the app and then `file` as `notes.txt`, as a part when `part`.
    fn form(part: Option<[&str; 3]>, file: &'static [u8]) -> Form {
        Form::of(
            part,
            vec![
                TestFormField::new("title", "Ala ma kota"),
                TestFormField::new("file", file).filename("notes.txt"),
            ],
        )
    }

    /// A part of a file of 10 bytes.
    fn part(id: &str, offset: &str, data: &'static [u8]) -> Form {
        form(Some([id, offset, "10"]), data)
    }

    /// A form with a file of 100 bytes, as a part when `part`, of which the browser sends 50,
    /// and then the connection fails when `reset`, or goes quiet.
    fn cut_off(part: Option<[&str; 3]>, reset: bool) -> Form {
        let file = TestFormField::new("file", vec![b'~'; 100]).filename("notes.txt");
        let (headers, body) = body(part, vec![file]);
        let start = body.iter().position(|&byte| byte == b'~').unwrap();
        let sent = stream::iter([Ok(body.slice(..start + 50))]);
        if reset {
            let reset = stream::once(async {
                actix_web::rt::time::sleep(Duration::from_millis(50)).await;
                Err(PayloadError::Incomplete(None))
            });
            Form::new(headers, sent.chain(reset))
        } else {
            Form::new(headers, sent.chain(stream::pending()))
        }
    }

    async fn received(uploads: &ChunkedUpload, form: Form) -> Received {
        form.send(uploads).await.unwrap().unwrap()
    }

    async fn refused(uploads: &ChunkedUpload, form: Form) -> ChunkError {
        form.send(uploads).await.unwrap_err()
    }

    /// A whole file of 4 bytes, sent at once.
    async fn whole_at_once(uploads: &ChunkedUpload) -> Whole {
        let Received::Whole(whole) = received(uploads, form(None, b"0123")).await else {
            panic!("a file at once came in a part");
        };
        whole
    }

    /// Waits until `path` is removed: in the background, as when a guard is dropped.
    async fn removed(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() {
            assert!(Instant::now() < deadline, "{} left behind", path.display());
            actix_web::rt::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[actix_web::test]
    async fn a_file_at_once_with_a_field_of_the_app_skipped() {
        let dir = dir("at-once");
        let uploads = ChunkedUpload::new(&dir);

        let Received::Whole(whole) = received(&uploads, form(None, b"Zazolc gesla jazn")).await
        else {
            panic!("a file at once came in a part");
        };

        assert_eq!(whole.size, 17);
        assert_eq!(whole.filename.as_deref(), Some("notes.txt"));
        assert_eq!(fs::read(whole.path()).unwrap(), b"Zazolc gesla jazn");
        assert_eq!(whole.path().parent(), Some(dir.join("whole").as_path()));
        assert!(
            collected(&dir).is_empty(),
            "a whole file is being collected"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_in_parts_with_one_sent_again() {
        let dir = dir("in-parts");
        let uploads = ChunkedUpload::new(&dir);

        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };
        assert_eq!(first.received, 4);
        assert!(is_upload_id(&first.id));

        let Received::Part(second) = received(&uploads, part(&first.id, "4", b"4567")).await else {
            panic!("the second part made a whole file");
        };
        assert_eq!(
            second,
            Part {
                id: first.id.clone(),
                received: 8
            }
        );

        // cut off on its way, so sent again from the same byte
        let Received::Part(again) = received(&uploads, part(&first.id, "4", b"4567")).await else {
            panic!("the part sent again made a whole file");
        };
        assert_eq!(again.received, 8);

        let Received::Whole(whole) = received(&uploads, part(&first.id, "8", b"89")).await else {
            panic!("the last part didn't make a whole file");
        };
        assert_eq!(whole.size, 10);
        assert_eq!(fs::read(whole.path()).unwrap(), b"0123456789");

        // out of the way of the parts, and of removing stale files
        let error = refused(&uploads, part(&first.id, "0", b"EVILEVIL!!")).await;
        assert!(matches!(error, ChunkError::Gone(_)), "{error}");
        uploads.clone().stale_after(Duration::ZERO).remove_stale();
        assert_eq!(fs::read(whole.path()).unwrap(), b"0123456789");
        assert!(collected(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn parts_which_dont_fit_are_refused() {
        let dir = dir("refused");
        let uploads = ChunkedUpload::new(&dir);
        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };

        // with a gap before it: the server tells how much it has, to go on from
        match refused(&uploads, part(&first.id, "9", b"9")).await {
            ChunkError::Gap { id, received } => assert_eq!((id, received), (first.id.clone(), 4)),
            error => panic!("a part after a gap: {error}"),
        }
        for (form, why) in [
            (
                part(&first.id, "4", b"4567890"),
                "a part past the end of the file (11 of 10 bytes)",
            ),
            (
                part("../../etc/passwd", "4", b"4567"),
                "not an id of a file",
            ),
        ] {
            match refused(&uploads, form).await {
                ChunkError::BadPart(error) => assert!(error.starts_with(why), "{error}"),
                error => panic!("{why}: {error}"),
            }
        }
        // no file under an id - and a part from the first byte doesn't make one either
        for offset in ["4", "0"] {
            match refused(&uploads, part("0123456789abcdef", offset, b"4567")).await {
                ChunkError::Gone(id) => assert_eq!(id, "0123456789abcdef"),
                error => panic!("a part of no file, from {offset}: {error}"),
            }
        }
        assert_eq!(collected(&dir), [format!("upload-{}.part", first.id)]);
        assert_eq!(fs::read(uploads.path_of(&first.id)).unwrap(), b"0123");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_over_the_limit_is_refused() {
        let dir = dir("too-big");
        let uploads = ChunkedUpload::new(&dir).max_size(8);

        let error = refused(&uploads, form(None, b"0123456789")).await;
        assert!(
            matches!(error, ChunkError::TooBig { size: None, max: 8 }),
            "{error}"
        );
        assert!(collected(&dir).is_empty(), "the file is left behind");

        let error = refused(&uploads, part("", "0", b"0123")).await;
        assert!(
            matches!(
                error,
                ChunkError::TooBig {
                    size: Some(10),
                    max: 8
                }
            ),
            "{error}"
        );
        assert!(collected(&dir).is_empty(), "a file made for a part refused");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_which_cant_be_moved_whole_is_an_error() {
        let dir = dir("unmovable");
        fs::create_dir_all(&dir).unwrap();
        // no directory for whole files can be made: an error after the field is read to the end
        fs::write(dir.join("whole"), b"").unwrap();
        let uploads = ChunkedUpload::new(&dir);

        let error = refused(&uploads, form(None, b"0123")).await;
        assert!(matches!(error, ChunkError::Io(_)), "{error}");
        assert_eq!(collected(&dir), ["whole"], "a file at once left behind");

        // a file in parts waits for its last part again
        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };
        let error = refused(&uploads, part(&first.id, "4", b"456789")).await;
        assert!(matches!(error, ChunkError::Io(_)), "{error}");
        assert_eq!(fs::read(uploads.path_of(&first.id)).unwrap(), b"0123456789");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_whole_file_is_removed_unless_persisted_or_kept() {
        let dir = dir("whole-guard");
        let uploads = ChunkedUpload::new(&dir);

        // f. ex. refused by the app
        let dropped = whole_at_once(&uploads).await;
        let path = dropped.path().to_path_buf();
        drop(dropped);
        removed(&path).await;

        let persisted = dir.join("persisted.bin");
        whole_at_once(&uploads).await.persist(&persisted).unwrap();
        let kept = whole_at_once(&uploads).await.keep();

        // not moved: still removed when dropped
        let error = whole_at_once(&uploads)
            .await
            .persist(dir.join("nowhere").join("persisted.bin"))
            .unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::NotFound, "{error}");
        let path = error.whole.path().to_path_buf();
        assert_eq!(fs::read(&path).unwrap(), b"0123");
        drop(error);
        removed(&path).await;

        assert_eq!(fs::read(&persisted).unwrap(), b"0123");
        assert_eq!(fs::read(&kept).unwrap(), b"0123");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A form with 64 KiB of the first part of a file of 10 bytes, in chunks of 1 KiB, with how
    /// many of them were taken, and how many there are.
    fn counted() -> (Form, Rc<AtomicUsize>, usize) {
        let file = TestFormField::new("file", vec![b'~'; 64 * 1024]).filename("big.bin");
        let (headers, body) = body(Some(["", "0", "10"]), vec![file]);
        let chunks: Vec<_> = body.chunks(1024).map(Bytes::copy_from_slice).collect();
        let count = chunks.len();
        let taken = Rc::new(AtomicUsize::new(0));
        let counter = taken.clone();
        let stream = stream::iter(chunks).map(move |chunk| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(chunk)
        });
        (Form::new(headers, stream), taken, count)
    }

    #[actix_web::test]
    async fn a_refused_form_is_read_to_the_end() {
        let dir = dir("drained");

        // refused before the file, and half way through it
        for uploads in [
            ChunkedUpload::new(&dir).max_size(8),
            ChunkedUpload::new(&dir),
        ] {
            let (form, taken, chunks) = counted();
            let error = form.send(&uploads).await.unwrap_err();
            assert_eq!(taken.load(Ordering::Relaxed), chunks, "{error}");
        }
        assert!(collected(&dir).is_empty(), "a file made for a part refused");

        // but only so much of it
        let (form, taken, chunks) = counted();
        let uploads = ChunkedUpload::new(&dir).max_size(8).max_drain(0);
        let error = form.send(&uploads).await.unwrap_err();
        assert!(taken.load(Ordering::Relaxed) < chunks, "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn one_part_of_a_file_at_a_time() {
        let dir = dir("busy");
        let uploads = ChunkedUpload::new(&dir);
        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };

        let being_written = uploads.open(&first.id, 4).unwrap();
        let error = refused(&uploads, part(&first.id, "4", b"4567")).await;
        // to come again when one cut off without the server knowing is given up
        assert!(
            matches!(error, ChunkError::Busy { retry_after } if retry_after == Duration::from_secs(60)),
            "{error}"
        );
        uploads.clone().stale_after(Duration::ZERO).remove_stale();
        assert!(uploads.path_of(&first.id).exists(), "removed as stale");

        drop(being_written);
        let Received::Part(second) = received(&uploads, part(&first.id, "4", b"4567")).await else {
            panic!("the second part made a whole file");
        };
        assert_eq!(second.received, 8);
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_part_nothing_comes_of_is_given_up() {
        let dir = dir("idle");
        let uploads = ChunkedUpload::new(&dir).idle_timeout(Duration::from_millis(100));
        let Received::Part(first) = received(&uploads, form(Some(["", "0", "200"]), b"0123")).await
        else {
            panic!("the first part made a whole file");
        };
        let next = Some([first.id.as_str(), "4", "200"]);

        let error = refused(&uploads, cut_off(next, false)).await;
        assert!(matches!(error, ChunkError::TimedOut(_)), "{error}");

        // the file waits for the part again, and nothing keeps it from it
        let Received::Part(again) = received(&uploads, form(next, b"4567")).await else {
            panic!("the part sent again made a whole file");
        };
        assert_eq!(again.received, 8);
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_cut_off_is_removed_but_one_in_parts_waits() {
        let dir = dir("cut-off");
        let uploads = ChunkedUpload::new(&dir);

        let error = refused(&uploads, cut_off(None, true)).await;
        assert!(matches!(error, ChunkError::Interrupted(_)), "{error}");
        assert!(collected(&dir).is_empty(), "a file at once left behind");

        let error = refused(&uploads, cut_off(Some(["", "0", "200"]), true)).await;
        assert!(matches!(error, ChunkError::Interrupted(_)), "{error}");
        assert!(collected(&dir).is_empty(), "a first part left behind");

        let Received::Part(first) = received(&uploads, form(Some(["", "0", "200"]), b"0123")).await
        else {
            panic!("the first part made a whole file");
        };
        let next = Some([first.id.as_str(), "4", "200"]);
        let error = refused(&uploads, cut_off(next, true)).await;
        assert!(matches!(error, ChunkError::Interrupted(_)), "{error}");
        assert!(
            uploads.path_of(&first.id).exists(),
            "the file of the parts removed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_dropped_half_way_is_removed() {
        let dir = dir("dropped");
        let uploads = ChunkedUpload::new(&dir);
        let mut form = cut_off(None, false);
        let mut receiving = Box::pin(uploads.receive(&form.headers, &mut form.payload));

        let deadline = Instant::now() + Duration::from_secs(5);
        while collected(&dir).is_empty() {
            assert!(Instant::now() < deadline, "no file made");
            let polled = timeout(Duration::from_millis(10), &mut receiving).await;
            assert!(polled.is_err(), "the upload ended");
        }
        // as when its connection is reset
        drop(receiving);

        while !collected(&dir).is_empty() {
            assert!(Instant::now() < deadline, "the file is left behind");
            actix_web::rt::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn an_empty_file_changes_nothing() {
        let dir = dir("empty");
        let uploads = ChunkedUpload::new(&dir);

        // a file input with no file chosen, and a field after it, left for the app
        let mut form = Form::of(
            None,
            vec![
                TestFormField::new("file", Bytes::new()).filename(""),
                TestFormField::new("comment", "Ala ma kota"),
            ],
        );
        let answer = uploads.receive(&form.headers, &mut form.payload).await;
        assert!(answer.unwrap().is_none());
        let comment = form.payload.try_next().await.unwrap().unwrap();
        assert_eq!(comment.name(), Some("comment"));
        assert!(collected(&dir).is_empty());

        // an empty part cuts nothing off
        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };
        let empty = part(&first.id, "2", b"").send(&uploads).await;
        assert!(empty.unwrap().is_none());
        assert_eq!(fs::read(uploads.path_of(&first.id)).unwrap(), b"0123");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_without_a_name_is_taken() {
        let dir = dir("no-name");
        let uploads = ChunkedUpload::new(&dir);
        let form = Form::of(None, vec![TestFormField::new("file", &b"0123"[..])]);

        let Received::Whole(whole) = received(&uploads, form).await else {
            panic!("a file at once came in a part");
        };
        assert_eq!(whole.size, 4);
        assert_eq!(whole.filename, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_form_without_a_file_is_none() {
        let dir = dir("no-file");
        let uploads = ChunkedUpload::new(&dir);
        let form = Form::of(None, vec![TestFormField::new("title", "Ala ma kota")]);

        assert!(form.send(&uploads).await.unwrap().is_none());
        assert!(collected(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn the_names_of_the_file_field_and_files_are_the_apps() {
        let dir = dir("names");
        let uploads = ChunkedUpload::new(&dir)
            .file_field("plik")
            .file_names("wgrywana-", ".czesc");
        let form = Form::of(
            Some(["", "0", "10"]),
            vec![
                TestFormField::new("file", &b"nie ten"[..]).filename("inny.bin"),
                TestFormField::new("plik", &b"0123"[..]).filename("kopia.bin"),
            ],
        );

        let Received::Part(first) = received(&uploads, form).await else {
            panic!("the first part made a whole file");
        };
        assert_eq!(first.received, 4);
        assert!(dir.join(format!("wgrywana-{}.czesc", first.id)).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_stale_files_collected_here_are_removed() {
        let dir = dir("stale");
        fs::create_dir_all(&dir).unwrap();
        let uploads = ChunkedUpload::new(&dir).stale_after(Duration::from_secs(60));
        let two_minutes_ago = SystemTime::now() - Duration::from_secs(120);
        let (old, locked, new) = ("0123456789abcdef", "00000000000000aa", "fedcba9876543210");
        let stale = format!("upload-{old}.part");
        let kept = [
            format!("upload-{locked}.part"),
            format!("upload-{new}.part"),
            "upload-old.part".to_string(),
            format!("other-{old}.part"),
            "keep.txt".to_string(),
        ];
        for name in kept.iter().chain([&stale]) {
            let file = File::create(dir.join(name)).unwrap();
            if !name.contains(new) {
                file.set_modified(two_minutes_ago).unwrap();
            }
        }
        let being_written = File::open(dir.join(&kept[0])).unwrap();
        being_written.lock().unwrap();

        uploads.remove_stale();
        // with no prefix and suffix only uploads are removed still
        uploads.clone().file_names("", "").remove_stale();

        assert!(!dir.join(&stale).exists());
        for name in kept {
            assert!(dir.join(&name).exists(), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn headers_of_a_part() {
        fn start(headers: &[(HeaderName, &str)]) -> Result<Start, ChunkError> {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.insert(name.clone(), HeaderValue::from_str(value).unwrap());
            }
            PartHeaders::of(&map).and_then(|part| part.start())
        }
        let id = "0123456789abcdef";

        assert_eq!(start(&[]).ok(), Some(Start::Whole));
        // empty ones as none, f. ex. from a page sending the same headers for a whole file
        assert_eq!(
            start(&[(CHUNK_ID, ""), (CHUNK_OFFSET, " "), (CHUNK_TOTAL, "")]).ok(),
            Some(Start::Whole)
        );
        assert_eq!(
            start(&[(CHUNK_ID, ""), (CHUNK_OFFSET, "0"), (CHUNK_TOTAL, "10")]).ok(),
            Some(Start::First { total: 10 })
        );
        assert_eq!(
            start(&[(CHUNK_ID, id), (CHUNK_OFFSET, "4"), (CHUNK_TOTAL, " 10 ")]).ok(),
            Some(Start::Next {
                id: id.to_string(),
                offset: 4,
                total: 10
            })
        );

        let long = "0".repeat(MAX_HEADER + 1);
        for bad in [
            vec![(CHUNK_OFFSET, "4"), (CHUNK_TOTAL, "10")],
            vec![(CHUNK_OFFSET, "0"), (CHUNK_TOTAL, "0")],
            vec![(CHUNK_OFFSET, "0")],
            vec![(CHUNK_ID, id), (CHUNK_OFFSET, "10"), (CHUNK_TOTAL, "10")],
            vec![(CHUNK_ID, id)],
            vec![
                (CHUNK_ID, "0123456789ABCDEF"),
                (CHUNK_OFFSET, "4"),
                (CHUNK_TOTAL, "10"),
            ],
            vec![(CHUNK_ID, "../x"), (CHUNK_OFFSET, "4"), (CHUNK_TOTAL, "10")],
            vec![(CHUNK_OFFSET, "zero"), (CHUNK_TOTAL, "10")],
            vec![(CHUNK_OFFSET, long.as_str()), (CHUNK_TOTAL, "10")],
        ] {
            assert!(start(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_part_answers_with_its_id_and_bytes() {
        let response = Part {
            id: "0123456789abcdef".to_string(),
            received: 4,
        }
        .response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(actix_web::http::header::CACHE_CONTROL)
                .unwrap(),
            "no-store"
        );
    }

    #[actix_web::test]
    async fn errors_answer_with_their_status_in_json_and_no_details_of_the_server() {
        let id = "0123456789abcdef";
        for (error, status) in [
            (
                ChunkError::Interrupted("stopped".to_string()),
                StatusCode::BAD_REQUEST,
            ),
            (
                ChunkError::TimedOut(Duration::from_secs(60)),
                StatusCode::REQUEST_TIMEOUT,
            ),
            (
                ChunkError::BadPart("past the end".to_string()),
                StatusCode::BAD_REQUEST,
            ),
            (
                ChunkError::Gap {
                    id: id.to_string(),
                    received: 4,
                },
                StatusCode::CONFLICT,
            ),
            (ChunkError::Gone(id.to_string()), StatusCode::GONE),
            (
                ChunkError::Busy {
                    retry_after: Duration::from_millis(1500),
                },
                StatusCode::LOCKED,
            ),
            (
                ChunkError::TooBig { size: None, max: 8 },
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                ChunkError::NotForm("text/plain".to_string()),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                ChunkError::Io(io::Error::other("/var/lib/app: no space left")),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let response = error.error_response();
            assert_eq!(response.status(), status, "{error}");
            let retry_after = response.headers().get(RETRY_AFTER).cloned();
            let body = to_bytes(response.into_body()).await.unwrap();
            assert!(
                !String::from_utf8_lossy(&body).contains("/var/lib"),
                "{error}"
            );

            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["status"], status.as_u16(), "{error}");
            // what a client goes on with, in seconds rounded up
            let data = match &error {
                ChunkError::Gap { .. } => json!({ "id": id, "received": 4 }),
                ChunkError::Busy { .. } => json!({ "retry_after": 2 }),
                _ => serde_json::Value::Null,
            };
            assert_eq!(body["data"], data, "{error}");
            let expected = matches!(error, ChunkError::Busy { .. }).then(|| HeaderValue::from(2));
            assert_eq!(retry_after, expected, "{error}");
        }
    }

    #[actix_web::test]
    async fn a_body_which_isnt_a_form_is_refused() {
        let dir = dir("not-a-form");
        let uploads = ChunkedUpload::new(&dir);
        // the part of a file sent as it is, not in a form
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (CONTENT_TYPE, "application/octet-stream"),
            (CHUNK_OFFSET, "0"),
            (CHUNK_TOTAL, "10"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let form = Form::new(headers, stream::iter([Ok(Bytes::from_static(b"0123"))]));

        let error = refused(&uploads, form).await;
        assert!(matches!(error, ChunkError::NotForm(_)), "{error}");
        assert!(collected(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
