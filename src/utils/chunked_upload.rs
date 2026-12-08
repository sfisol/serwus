//! A file uploaded in parts, straight to disk.
//!
//! A proxy in front of the service may take only so much in one request (Cloudflare, f. ex.,
//! 100 MB), and a file may be bigger. A page then sends it in parts, each a
//! `multipart/form-data` form of its own, with three fields before the file (see
//! [`ChunkFields`]): under which id the server collects the file (empty in the first part - the
//! server gives it), from which byte the part is and how many bytes the whole file has. The
//! server appends each part to the file and answers with a [`Part`], until the last one, after
//! which the whole file is on disk. A form without these fields is a whole file at once, as
//! a browser without JavaScript sends it.
//!
//! A part cut off on its way may be sent again from the same byte: the file is cut back to it.
//! A file nobody sends more of stays until another upload starts after
//! [`ChunkedUpload::stale_after`], or until [`ChunkedUpload::remove_stale`].
//!
//! ```no_run
//! use actix_web::{HttpResponse, web};
//! use serwus::utils::chunked_upload::{ChunkedUpload, Received};
//! use serwus::utils::read_bytes::Multipart;
//!
//! async fn upload(mut form: Multipart) -> HttpResponse {
//!     let uploads = ChunkedUpload::new("/var/lib/app/uploads").max_size(10 << 30);
//!     match uploads.receive(&mut form).await {
//!         Ok(Some(Received::Part(part))) => part.response(),
//!         Ok(Some(Received::Whole(whole))) => {
//!             // check the file, move it where it belongs
//!             HttpResponse::Ok().body(format!("{} bytes", whole.size))
//!         }
//!         Ok(None) => HttpResponse::BadRequest().body("no file"),
//!         Err(error) => HttpResponse::BadRequest().body(error.to_string()),
//!     }
//! }
//!
//! let app = actix_web::App::new().route("/upload", web::post().to(upload));
//! ```

use std::{
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use actix_multipart::Multipart;
use actix_web::{
    HttpResponse,
    error::BlockingError,
    http::header::{CacheControl, CacheDirective},
    web,
};
use bytes::Bytes;
use futures::{TryStream, TryStreamExt};
use rand::{RngExt, rng};
use serde::{Deserialize, Serialize};

/// How much of a part is gathered before it's written to disk.
const WRITE_BLOCK: usize = 4 * 1024 * 1024;

/// The longest value of a field of a part worth reading.
const MAX_FIELD: usize = 32;

/// Names of the fields of a part, which come before the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkFields {
    /// Under which id the server collects the file: empty in the first part.
    pub id: String,
    /// From which byte of the file the part is.
    pub offset: String,
    /// How many bytes the whole file has.
    pub total: String,
}

impl Default for ChunkFields {
    /// `chunk_id`, `chunk_offset` and `chunk_total`.
    fn default() -> Self {
        Self {
            id: "chunk_id".to_string(),
            offset: "chunk_offset".to_string(),
            total: "chunk_total".to_string(),
        }
    }
}

/// Where files uploaded in parts go, and how they are received.
#[derive(Clone, Debug)]
pub struct ChunkedUpload {
    dir: PathBuf,
    file_field: String,
    fields: ChunkFields,
    prefix: String,
    suffix: String,
    stale_after: Duration,
    max_size: Option<u64>,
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
/// it has. As JSON: `{"id": "...", "received": 33554432}`.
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

/// A whole file on disk. It's the app's now: to check, to move where it belongs, or to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Whole {
    pub path: PathBuf,
    pub size: u64,
    /// The name of the file in the browser, if it gave one.
    pub filename: Option<String>,
}

/// Why a form didn't get to disk.
#[derive(Debug)]
pub enum ChunkError {
    /// The browser stopped sending, or sent something else than a form with a file. A part
    /// may be sent again.
    Interrupted(String),
    /// A part that doesn't fit the file on the server, f. ex. with a gap before it, past its
    /// end, or of a file there is no more.
    BadPart(String),
    /// A file bigger than [`ChunkedUpload::max_size`].
    TooBig {
        size: u64,
        max: u64,
    },
    Io(io::Error),
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupted(error) => write!(f, "upload interrupted: {error}"),
            Self::BadPart(error) => write!(f, "bad part: {error}"),
            Self::TooBig { size, max } => write!(f, "file of {size} bytes, over {max}"),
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

/// The fields of a part, as they came.
#[derive(Debug, Default)]
struct PartFields {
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

impl PartFields {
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
            _ => bad("incomplete fields of a part"),
        }
    }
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

impl ChunkedUpload {
    /// Files collected in `dir`, which is made when missing, as `upload-<id>.part`, from the
    /// field `file`, with the fields of a part of [`ChunkFields::default`]. A file nobody
    /// sends more of for an hour is stale.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            file_field: "file".to_string(),
            fields: ChunkFields::default(),
            prefix: "upload-".to_string(),
            suffix: ".part".to_string(),
            stale_after: Duration::from_secs(60 * 60),
            max_size: None,
        }
    }

    /// The name of the field with the file.
    #[must_use]
    pub fn file_field(mut self, name: impl Into<String>) -> Self {
        self.file_field = name.into();
        self
    }

    /// The names of the fields of a part.
    #[must_use]
    pub fn fields(mut self, fields: ChunkFields) -> Self {
        self.fields = fields;
        self
    }

    /// The name of a collected file: `prefix`, its id and `suffix` - also how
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

    /// The biggest file taken, in bytes: one declared bigger is refused at its first part, and
    /// one sent at once as soon as it grows past it.
    #[must_use]
    pub fn max_size(mut self, max_size: u64) -> Self {
        self.max_size = Some(max_size);
        self
    }

    fn path_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}{id}{}", self.prefix, self.suffix))
    }

    /// The file of the form `payload` to disk: whole, or a part appended to the file of the
    /// parts before. Fields before the file other than those of a part are skipped, and the
    /// fields after it left unread - an app needing a field of its own reads it first, before
    /// the file. `None` when the form has no file, or an empty one.
    ///
    /// A file sent at once that didn't get to disk whole is removed, a file in parts waits for
    /// the part again.
    pub async fn receive(&self, payload: &mut Multipart) -> Result<Option<Received>, ChunkError> {
        let mut fields = PartFields::default();
        while let Some(mut field) = payload.try_next().await.map_err(interrupted)? {
            let name = field.name().unwrap_or_default();
            if name == self.fields.id {
                fields.id = read_value(&mut field).await?;
                continue;
            }
            if name == self.fields.offset {
                fields.offset = Some(number(&read_value(&mut field).await?)?);
                continue;
            }
            if name == self.fields.total {
                fields.total = Some(number(&read_value(&mut field).await?)?);
                continue;
            }

            let filename = field
                .content_disposition()
                .and_then(|disposition| disposition.get_filename())
                .map(String::from);
            if name != self.file_field || filename.as_deref().is_none_or(str::is_empty) {
                continue;
            }

            let (id, offset, total) = match fields.start()? {
                Start::Whole => (new_id(), 0, None),
                Start::First { total } => (new_id(), 0, Some(total)),
                Start::Next { id, offset, total } => (id, offset, Some(total)),
            };
            if let (Some(max), Some(total)) = (self.max_size, total)
                && total > max
            {
                return Err(ChunkError::TooBig { size: total, max });
            }

            let path = self.path_of(&id);
            let saved = self.save(&mut field, path.clone(), offset, total).await;
            return match (saved, total) {
                (Ok(0), _) => {
                    let _ = fs::remove_file(&path);
                    Ok(None)
                }
                (Ok(received), Some(total)) if received < total => {
                    Ok(Some(Received::Part(Part { id, received })))
                }
                (Ok(size), _) => Ok(Some(Received::Whole(Whole {
                    path,
                    size,
                    filename,
                }))),
                (Err(error), None) => {
                    let _ = fs::remove_file(&path);
                    Err(error)
                }
                (Err(error), Some(_)) => Err(error),
            };
        }
        Ok(None)
    }

    /// The file of `field` to `path` from byte `offset` - how many bytes the file has then. The
    /// first part and a whole file make the file anew, a part after it cuts it back to
    /// `offset`, so a part cut off may come again. A file in parts may have at most its
    /// declared `total` bytes, any file at most [`Self::max_size`].
    async fn save<S>(
        &self,
        field: &mut S,
        path: PathBuf,
        offset: u64,
        total: Option<u64>,
    ) -> Result<u64, ChunkError>
    where
        S: TryStream<Ok = Bytes> + Unpin,
        S::Error: fmt::Display,
    {
        let uploads = self.clone();
        let mut file = Some(web::block(move || uploads.open(&path, offset)).await??);

        let mut block = Vec::with_capacity(WRITE_BLOCK);
        let mut length = offset;
        loop {
            let chunk = field.try_next().await.map_err(interrupted)?;
            let last = chunk.is_none();
            if let Some(chunk) = chunk {
                length += chunk.len() as u64;
                if let Some(total) = total
                    && length > total
                {
                    return Err(ChunkError::BadPart(format!(
                        "a part past the end of the file ({length} of {total} bytes)"
                    )));
                }
                if let Some(max) = self.max_size
                    && length > max
                {
                    return Err(ChunkError::TooBig { size: length, max });
                }
                block.extend_from_slice(&chunk);
            }
            if block.len() >= WRITE_BLOCK || (last && !block.is_empty()) {
                let (mut written, mut full) = (file.take(), std::mem::take(&mut block));
                (file, block) = web::block(move || -> io::Result<_> {
                    if let Some(written) = written.as_mut() {
                        written.write_all(&full)?;
                    }
                    full.clear();
                    Ok((written, full))
                })
                .await??;
            }
            if last {
                return Ok(length);
            }
        }
    }

    /// The file at `path`, ready to write from `offset`.
    fn open(&self, path: &Path, offset: u64) -> Result<File, ChunkError> {
        if offset == 0 {
            fs::create_dir_all(&self.dir)?;
            self.remove_stale();
            return Ok(File::create(path)?);
        }

        let mut file = match OpenOptions::new().write(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ChunkError::BadPart(format!(
                    "no file {} any more",
                    path.display()
                )));
            }
            Err(error) => return Err(error.into()),
        };
        let length = file.metadata()?.len();
        if offset > length {
            return Err(ChunkError::BadPart(format!(
                "a part from byte {offset} of a file of {length}"
            )));
        }
        file.set_len(offset)?;
        file.seek(SeekFrom::End(0))?;
        Ok(file)
    }

    /// Removes the files collected here which got no new part for [`Self::stale_after`], f. ex.
    /// of a tab closed during an upload. Done when an upload starts; an app may do it when it
    /// starts too. Blocking.
    pub fn remove_stale(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let collected = name.starts_with(&self.prefix) && name.ends_with(&self.suffix);
            let stale = collected
                && entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|idle| idle > self.stale_after);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn interrupted(error: impl fmt::Display) -> ChunkError {
    ChunkError::Interrupted(error.to_string())
}

/// The value of a short field as text.
async fn read_value<S>(field: &mut S) -> Result<String, ChunkError>
where
    S: TryStream<Ok = Bytes> + Unpin,
    S::Error: fmt::Display,
{
    let mut value = Vec::new();
    while let Some(chunk) = field.try_next().await.map_err(interrupted)? {
        value.extend_from_slice(&chunk);
        if value.len() > MAX_FIELD {
            return Err(ChunkError::BadPart(
                "a field of a part too long".to_string(),
            ));
        }
    }
    String::from_utf8(value).map_err(|_| ChunkError::BadPart("a field of a part not text".into()))
}

fn number(value: &str) -> Result<u64, ChunkError> {
    value
        .trim()
        .parse()
        .map_err(|_| ChunkError::BadPart(format!("a field of a part not a number: {value:?}")))
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use actix_multipart::test::{
        TestFormField, create_form_data_payload_and_headers_from_fields_with_boundary,
    };
    use actix_web::error::PayloadError;
    use futures::stream;

    use super::*;

    /// A directory of its own for a test, empty.
    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("serwus-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// A form of text `fields`, and then `file` under the name `notes.txt`.
    fn form(fields: &[(&str, &str)], file: &'static [u8]) -> Multipart {
        let mut parts: Vec<_> = fields
            .iter()
            .map(|(name, value)| TestFormField::new(name.to_string(), value.to_string()))
            .collect();
        parts.push(TestFormField::new("file", file).filename("notes.txt"));
        let (body, headers) =
            create_form_data_payload_and_headers_from_fields_with_boundary("boundary", parts);
        Multipart::new(&headers, stream::iter([Ok::<_, PayloadError>(body)]))
    }

    fn part(id: &str, offset: &str, data: &'static [u8]) -> Multipart {
        form(
            &[
                ("chunk_id", id),
                ("chunk_offset", offset),
                ("chunk_total", "10"),
            ],
            data,
        )
    }

    async fn received(uploads: &ChunkedUpload, mut form: Multipart) -> Received {
        uploads.receive(&mut form).await.unwrap().unwrap()
    }

    async fn refused(uploads: &ChunkedUpload, mut form: Multipart) -> ChunkError {
        uploads.receive(&mut form).await.unwrap_err()
    }

    #[actix_web::test]
    async fn a_file_at_once_with_other_fields_skipped() {
        let dir = dir("at-once");
        let uploads = ChunkedUpload::new(&dir);

        let Received::Whole(whole) = received(
            &uploads,
            form(&[("title", "Ala ma kota")], b"Zazolc gesla jazn"),
        )
        .await
        else {
            panic!("a file at once came in a part");
        };

        assert_eq!(whole.size, 17);
        assert_eq!(whole.filename.as_deref(), Some("notes.txt"));
        assert_eq!(fs::read(&whole.path).unwrap(), b"Zazolc gesla jazn");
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
        assert_eq!(fs::read(&whole.path).unwrap(), b"0123456789");
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn parts_which_dont_fit_are_refused() {
        let dir = dir("refused");
        let uploads = ChunkedUpload::new(&dir);
        let Received::Part(first) = received(&uploads, part("", "0", b"0123")).await else {
            panic!("the first part made a whole file");
        };

        for (form, why) in [
            (part(&first.id, "9", b"9"), "a gap before the part"),
            (part(&first.id, "8", b"8901"), "a part past the end"),
            (
                part("0123456789abcdef", "4", b"4567"),
                "a file there is no more",
            ),
            (
                part("../../etc/passwd", "4", b"4567"),
                "an id out of the directory",
            ),
        ] {
            assert!(
                matches!(refused(&uploads, form).await, ChunkError::BadPart(_)),
                "{why}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_file_over_the_limit_is_refused() {
        let dir = dir("too-big");
        let uploads = ChunkedUpload::new(&dir).max_size(8);

        let error = refused(&uploads, form(&[], b"0123456789")).await;
        assert!(
            matches!(error, ChunkError::TooBig { size: 10, max: 8 }),
            "{error}"
        );
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "the file is left behind"
        );

        let error = refused(&uploads, part("", "0", b"0123")).await;
        assert!(
            matches!(error, ChunkError::TooBig { size: 10, max: 8 }),
            "{error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn the_names_of_the_fields_and_files_are_the_apps() {
        let dir = dir("names");
        let uploads = ChunkedUpload::new(&dir)
            .file_field("plik")
            .fields(ChunkFields {
                id: "czesc_id".to_string(),
                offset: "czesc_od".to_string(),
                total: "czesc_rozmiar".to_string(),
            })
            .file_names("wgrywana-", ".czesc");

        let fields = [("czesc_id", ""), ("czesc_od", "0"), ("czesc_rozmiar", "10")];
        let mut parts: Vec<_> = fields
            .iter()
            .map(|(name, value)| TestFormField::new(name.to_string(), value.to_string()))
            .collect();
        parts.push(TestFormField::new("plik", &b"0123"[..]).filename("kopia.bin"));
        let (body, headers) =
            create_form_data_payload_and_headers_from_fields_with_boundary("boundary", parts);
        let form = Multipart::new(&headers, stream::iter([Ok::<_, PayloadError>(body)]));

        let Received::Part(first) = received(&uploads, form).await else {
            panic!("the first part made a whole file");
        };
        assert!(dir.join(format!("wgrywana-{}.czesc", first.id)).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[actix_web::test]
    async fn a_form_without_a_file_is_none() {
        let dir = dir("no-file");
        let uploads = ChunkedUpload::new(&dir);

        assert!(
            uploads
                .receive(&mut form(&[], b""))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(&dir).map_or(0, Iterator::count), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_stale_files_collected_here_are_removed() {
        let dir = dir("stale");
        fs::create_dir_all(&dir).unwrap();
        let uploads = ChunkedUpload::new(&dir).stale_after(Duration::from_secs(60));
        let two_minutes_ago = SystemTime::now() - Duration::from_secs(120);

        for name in ["upload-old.part", "other-old.part", "upload-new.part"] {
            let file = File::create(dir.join(name)).unwrap();
            if name.contains("old") {
                file.set_modified(two_minutes_ago).unwrap();
            }
        }

        uploads.remove_stale();

        assert!(!dir.join("upload-old.part").exists());
        assert!(dir.join("other-old.part").exists());
        assert!(dir.join("upload-new.part").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fields_of_a_part() {
        let fields = |id: &str, offset, total| PartFields {
            id: id.to_string(),
            offset,
            total,
        };
        let id = "0123456789abcdef";
        assert_eq!(fields("", None, None).start().ok(), Some(Start::Whole));
        assert_eq!(
            fields("", Some(0), Some(10)).start().ok(),
            Some(Start::First { total: 10 })
        );
        assert_eq!(
            fields(id, Some(4), Some(10)).start().ok(),
            Some(Start::Next {
                id: id.to_string(),
                offset: 4,
                total: 10
            })
        );
        for bad in [
            fields("", Some(4), Some(10)),
            fields("", Some(0), Some(0)),
            fields("", Some(0), None),
            fields(id, Some(10), Some(10)),
            fields(id, None, None),
            fields("0123456789ABCDEF", Some(4), Some(10)),
            fields("../x", Some(4), Some(10)),
        ] {
            assert!(bad.start().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_part_answers_with_its_id_and_bytes() {
        let response = Part {
            id: "0123456789abcdef".to_string(),
            received: 4,
        }
        .response();
        assert_eq!(response.status(), actix_web::http::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(actix_web::http::header::CACHE_CONTROL)
                .unwrap(),
            "no-store"
        );
    }
}
