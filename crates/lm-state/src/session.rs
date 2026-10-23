use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};
use rig::message::{
    Document, DocumentMediaType, DocumentSourceKind, ImageMediaType, Message, UserContent,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use lm_core::{
    Cancellation,
    error::{Error, Result},
};

use crate::{
    config::Provider,
    context::Context,
    history::{HistoryDecoder, SCHEMA_VERSION, StoredHistory},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Session {
        version: u32,
        id: String,
        created_at: String,
    },
    Turn {
        #[serde(flatten)]
        turn: Turn,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentMediaType {
    Pdf,
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl AttachmentMediaType {
    fn mime(self) -> &'static str {
        match self {
            Self::Pdf => "application/pdf",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    fn image_type(self) -> Option<ImageMediaType> {
        match self {
            Self::Pdf => None,
            Self::Png => Some(ImageMediaType::PNG),
            Self::Jpeg => Some(ImageMediaType::JPEG),
            Self::Gif => Some(ImageMediaType::GIF),
            Self::Webp => Some(ImageMediaType::WEBP),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PreparedAttachment {
    bytes: Vec<u8>,
    extension: String,
    hash: String,
    media_type: AttachmentMediaType,
}

impl PreparedAttachment {
    pub fn read(path: &Path) -> Result<Self> {
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::Message(format!("attachment {} has no extension", path.display()))
            })?
            .to_ascii_lowercase();
        let media_type = match extension.as_str() {
            "pdf" => AttachmentMediaType::Pdf,
            "png" => AttachmentMediaType::Png,
            "jpg" | "jpeg" => AttachmentMediaType::Jpeg,
            "gif" => AttachmentMediaType::Gif,
            "webp" => AttachmentMediaType::Webp,
            _ => {
                return Err(Error::Message(format!(
                    "unsupported attachment extension .{extension}; expected pdf, png, jpg, jpeg, gif, or webp"
                )));
            }
        };
        let metadata = std::fs::metadata(path)
            .map_err(|error| Error::io("inspect attachment", path, error))?;
        if !metadata.is_file() {
            return Err(Error::Message(format!(
                "attachment {} is not a regular file",
                path.display()
            )));
        }
        let bytes =
            std::fs::read(path).map_err(|error| Error::io("read attachment", path, error))?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        Ok(Self {
            bytes,
            extension,
            hash,
            media_type,
        })
    }

    pub fn user_content(&self) -> UserContent {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(&self.bytes);
        match self.media_type.image_type() {
            Some(media_type) => UserContent::image_base64(data, Some(media_type), None),
            None => UserContent::Document(Document {
                data: DocumentSourceKind::Base64(data),
                media_type: Some(DocumentMediaType::PDF),
                additional_params: None,
            }),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttachmentRef {
    pub path: String,
    pub media_type: String,
    pub size: u64,
    pub blake3: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Turn {
    pub started_at: String,
    pub completed_at: String,
    pub provider: Provider,
    pub model: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    pub response: String,
    pub messages: StoredHistory,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub dir: PathBuf,
    pub log_path: PathBuf,
    pub attachments_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SessionLog {
    version: u32,
    pub id: String,
    pub created_at: String,
    pub turns: Vec<Turn>,
}

struct SessionGuard {
    session: Session,
    _lock: FileLock,
}

pub struct SessionReadGuard(SessionGuard);

pub struct SessionWriteGuard(SessionGuard);

impl SessionGuard {
    fn load(&self) -> Result<SessionLog> {
        let log = load_log(&self.session.log_path)?;
        if log.id != self.session.id {
            return Err(Error::InvalidSession {
                path: self.session.log_path.clone(),
                message: format!(
                    "header ID {:?} does not match directory {:?}",
                    log.id, self.session.id
                ),
            });
        }
        Ok(log)
    }
}

impl SessionReadGuard {
    pub fn load(&self) -> Result<SessionLog> {
        self.0.load()
    }

    pub fn history(&self) -> Result<StoredHistory> {
        let log = self.load()?;
        session_history(
            &self.0.session.dir,
            &self.0.session.attachments_dir,
            &log.turns,
        )
    }
}

impl SessionWriteGuard {
    pub fn load(&self) -> Result<SessionLog> {
        self.0.load()
    }

    pub fn history(&self) -> Result<StoredHistory> {
        let log = self.load()?;
        session_history(
            &self.0.session.dir,
            &self.0.session.attachments_dir,
            &log.turns,
        )
    }

    pub fn store_attachments(
        &self,
        attachments: &[PreparedAttachment],
    ) -> Result<Vec<AttachmentRef>> {
        attachments
            .iter()
            .map(|attachment| store_attachment(&self.0.session.attachments_dir, attachment))
            .collect()
    }

    pub fn append(&self, turn: Turn) -> Result<()> {
        let mut log = self.load()?;
        if log.version == 1 {
            let mut decoder = HistoryDecoder::default();
            for previous in &mut log.turns {
                previous.messages = StoredHistory::encode(decoder.decode(&previous.messages)?)?;
            }
        }
        log.turns.push(turn);
        save_log(&self.0.session.log_path, &log)
    }
}

fn attachment_filename(attachment: &PreparedAttachment) -> String {
    format!("{}.{}", attachment.hash, attachment.extension)
}

fn store_attachment(
    attachments_dir: &Path,
    attachment: &PreparedAttachment,
) -> Result<AttachmentRef> {
    match std::fs::create_dir(attachments_dir) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(attachments_dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|error| Error::io("set permissions on", attachments_dir, error))?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            require_real_directory(attachments_dir)?;
        }
        Err(error) => return Err(Error::io("create", attachments_dir, error)),
    }

    let filename = attachment_filename(attachment);
    let destination = attachments_dir.join(&filename);
    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(Error::Message(format!(
                    "attachment destination {} is not a regular file",
                    destination.display()
                )));
            }
            let existing = std::fs::read(&destination)
                .map_err(|error| Error::io("read attachment", &destination, error))?;
            if existing.len() != attachment.bytes.len()
                || blake3::hash(&existing).to_hex().as_str() != attachment.hash
            {
                return Err(Error::Message(format!(
                    "attachment destination {} does not match its content hash",
                    destination.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let temporary = attachments_dir.join(format!(".{filename}.{}.tmp", Uuid::new_v4()));
            let result = (|| {
                let mut options = OpenOptions::new();
                options.create_new(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options
                    .open(&temporary)
                    .map_err(|error| Error::io("create", &temporary, error))?;
                file.write_all(&attachment.bytes)
                    .map_err(|error| Error::io("write", &temporary, error))?;
                file.sync_all()
                    .map_err(|error| Error::io("flush", &temporary, error))?;
                std::fs::rename(&temporary, &destination)
                    .map_err(|error| Error::io("save attachment to", &destination, error))?;
                if let Ok(directory) = File::open(attachments_dir) {
                    let _ = directory.sync_all();
                }
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            result?;
        }
        Err(error) => return Err(Error::io("inspect attachment", &destination, error)),
    }

    Ok(AttachmentRef {
        path: format!("attachments/{filename}"),
        media_type: attachment.media_type.mime().into(),
        size: attachment.bytes.len() as u64,
        blake3: attachment.hash.clone(),
    })
}

fn load_attachment(
    session_dir: &Path,
    attachments_dir: &Path,
    reference: &AttachmentRef,
) -> Result<UserContent> {
    let extension = match reference.media_type.as_str() {
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" => {
            if reference.path.ends_with(".jpeg") {
                "jpeg"
            } else {
                "jpg"
            }
        }
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => {
            return Err(Error::InvalidSession {
                path: session_dir.join("log.jsonl"),
                message: format!(
                    "unsupported attachment media type {:?}",
                    reference.media_type
                ),
            });
        }
    };
    let expected = format!("attachments/{}.{}", reference.blake3, extension);
    if reference.path != expected {
        return Err(Error::InvalidSession {
            path: session_dir.join("log.jsonl"),
            message: format!("invalid attachment path {:?}", reference.path),
        });
    }
    require_real_directory(attachments_dir)?;
    let path = attachments_dir.join(format!("{}.{}", reference.blake3, extension));
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| Error::io("inspect attachment", &path, error))?;
    if !metadata.file_type().is_file() {
        return Err(Error::Message(format!(
            "attachment {} is not a regular file",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path).map_err(|error| Error::io("read attachment", &path, error))?;
    if bytes.len() as u64 != reference.size
        || blake3::hash(&bytes).to_hex().as_str() != reference.blake3
    {
        return Err(Error::InvalidSession {
            path,
            message: "attachment does not match its logged size and hash".into(),
        });
    }
    let media_type = match reference.media_type.as_str() {
        "application/pdf" => AttachmentMediaType::Pdf,
        "image/png" => AttachmentMediaType::Png,
        "image/jpeg" => AttachmentMediaType::Jpeg,
        "image/gif" => AttachmentMediaType::Gif,
        "image/webp" => AttachmentMediaType::Webp,
        _ => unreachable!(),
    };
    Ok(PreparedAttachment {
        bytes,
        extension: extension.into(),
        hash: reference.blake3.clone(),
        media_type,
    }
    .user_content())
}

fn session_history(
    session_dir: &Path,
    attachments_dir: &Path,
    turns: &[Turn],
) -> Result<StoredHistory> {
    let mut history = StoredHistory::default();
    let mut decoder = HistoryDecoder::default();
    for turn in turns {
        let mut messages = decoder.decode(&turn.messages)?;
        if !turn.attachments.is_empty() {
            let user = messages
                .iter_mut()
                .find_map(|message| match message {
                    Message::User { content } => Some(content),
                    _ => None,
                })
                .ok_or_else(|| Error::InvalidSession {
                    path: session_dir.join("log.jsonl"),
                    message: "turn with attachments has no user message".into(),
                })?;
            for attachment in &turn.attachments {
                user.push(load_attachment(session_dir, attachments_dir, attachment)?);
            }
        }
        history.extend(&StoredHistory::encode(messages)?);
    }
    Ok(history)
}

pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn current(context: &Context) -> Result<Option<Session>> {
    validate_store(context)?;
    let path = context.current_path();
    let target = match std::fs::read_link(&path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io("read", path, error)),
    };
    session_from_target(context, &target).map(Some)
}

fn session_from_target(context: &Context, target: &Path) -> Result<Session> {
    if target.is_absolute() {
        return Err(Error::Message(
            ".lm/current must be a relative symlink".into(),
        ));
    }
    let components: Vec<_> = target.components().collect();
    let id = match components.as_slice() {
        [Component::Normal(sessions), Component::Normal(id)] if *sessions == "sessions" => {
            id.to_string_lossy().into_owned()
        }
        _ => {
            return Err(Error::Message(
                ".lm/current must point to sessions/<session-id>".into(),
            ));
        }
    };
    Uuid::parse_str(&id)
        .map_err(|_| Error::Message(".lm/current contains an invalid session ID".into()))?;
    session_by_id(context, &id).map_err(|_| {
        Error::Message(format!(
            "current session {} does not exist or is not a real directory",
            context.sessions_dir().join(&id).display()
        ))
    })
}

fn session_by_id(context: &Context, id: &str) -> Result<Session> {
    // Validate before joining an untrusted ID into a filesystem path.
    Uuid::parse_str(id)
        .map_err(|_| Error::Message("invalid session ID; expected a full UUID".into()))?;
    let dir = context.sessions_dir().join(id);
    require_real_directory(&dir)?;
    Ok(Session {
        id: id.to_owned(),
        log_path: dir.join("log.jsonl"),
        attachments_dir: context.attachments_dir(),
        dir,
    })
}

#[derive(Debug)]
pub struct SessionSummary {
    pub id: String,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
    pub first_prompt: Option<String>,
}

fn timestamp(value: &str, path: &Path) -> Result<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|error| Error::InvalidSession {
            path: path.to_owned(),
            message: format!("invalid timestamp {value:?}: {error}"),
        })
}

/// Read summaries without retaining entire histories or holding multiple session locks.
pub async fn list(context: &Context, cancellation: &Cancellation) -> Result<Vec<SessionSummary>> {
    validate_store(context)?;
    // Prevent enumeration from observing a newly created session before its log exists.
    let _context_lock = FileLock::shared(&context.lm_dir.join(".lock"), cancellation).await?;
    let entries = std::fs::read_dir(context.sessions_dir())
        .map_err(|error| Error::io("read", context.sessions_dir(), error))?;
    let mut summaries = Vec::new();
    for entry in entries {
        if cancellation.is_cancelled() {
            return Err(Error::Interrupted);
        }
        let entry = entry.map_err(|error| Error::io("read", context.sessions_dir(), error))?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue };
        if Uuid::parse_str(id).is_err() {
            continue;
        }
        let session = session_by_id(context, id)?;
        let guard = session.lock_shared(cancellation).await?;
        let log = guard.load()?;
        let created_at = timestamp(&log.created_at, &session.log_path)?;
        let updated_at = match log.turns.last() {
            Some(turn) => timestamp(&turn.completed_at, &session.log_path)?,
            None => created_at,
        };
        summaries.push(SessionSummary {
            id: log.id,
            created_at,
            updated_at,
            first_prompt: log.turns.first().map(|turn| turn.prompt.clone()),
        });
    }
    summaries.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(summaries)
}

pub async fn switch(context: &Context, id: &str, cancellation: &Cancellation) -> Result<Session> {
    validate_store(context)?;
    let _context_lock = FileLock::exclusive(&context.lm_dir.join(".lock"), cancellation).await?;
    let session = session_by_id(context, id)?;
    let guard = session.lock_shared(cancellation).await?;
    guard.load()?;
    if cancellation.is_cancelled() {
        return Err(Error::Interrupted);
    }
    let target = PathBuf::from("sessions").join(&session.id);
    if std::fs::read_link(context.current_path()).ok().as_ref() != Some(&target) {
        set_current(context, &session)?;
    }
    Ok(session)
}

pub async fn current_or_create(context: &Context, cancellation: &Cancellation) -> Result<Session> {
    validate_store(context)?;
    let _context_lock = FileLock::exclusive(&context.lm_dir.join(".lock"), cancellation).await?;
    match current(context)? {
        Some(session) => Ok(session),
        None => create_locked(context),
    }
}

pub async fn create_current(context: &Context, cancellation: &Cancellation) -> Result<Session> {
    validate_store(context)?;
    let _context_lock = FileLock::exclusive(&context.lm_dir.join(".lock"), cancellation).await?;
    create_locked(context)
}

fn validate_store(context: &Context) -> Result<()> {
    require_real_directory(&context.lm_dir)?;
    require_real_directory(&context.sessions_dir())
}

fn require_real_directory(path: &Path) -> Result<()> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| Error::io("inspect", path, error))?;
    if !metadata.file_type().is_dir() {
        return Err(Error::Message(format!(
            "{} is not a real directory",
            path.display()
        )));
    }
    Ok(())
}

fn create_locked(context: &Context) -> Result<Session> {
    let (id, dir) = loop {
        let id = Uuid::new_v4().to_string();
        let dir = context.sessions_dir().join(&id);
        match std::fs::create_dir(&dir) {
            Ok(()) => break (id, dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::io("create", dir, error)),
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| Error::io("set permissions on", &dir, error))?;
    }

    let session = Session {
        id: id.clone(),
        log_path: dir.join("log.jsonl"),
        attachments_dir: context.attachments_dir(),
        dir,
    };
    let log = SessionLog {
        version: SCHEMA_VERSION,
        id,
        created_at: now(),
        turns: Vec::new(),
    };
    save_log(&session.log_path, &log)?;
    set_current(context, &session)?;
    Ok(session)
}

fn set_current(context: &Context, session: &Session) -> Result<()> {
    let temporary = context
        .lm_dir
        .join(format!(".current.{}.tmp", Uuid::new_v4()));
    let target = PathBuf::from("sessions").join(&session.id);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &temporary)
        .map_err(|error| Error::io("create", &temporary, error))?;
    #[cfg(not(unix))]
    return Err(Error::Message("lm session links require Unix".into()));

    let result = std::fs::rename(&temporary, context.current_path())
        .map_err(|error| Error::io("replace", context.current_path(), error));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

impl Session {
    pub async fn lock_exclusive(&self, cancellation: &Cancellation) -> Result<SessionWriteGuard> {
        Ok(SessionWriteGuard(SessionGuard {
            session: self.clone(),
            _lock: FileLock::exclusive(&self.dir.join(".lock"), cancellation).await?,
        }))
    }

    pub async fn lock_shared(&self, cancellation: &Cancellation) -> Result<SessionReadGuard> {
        Ok(SessionReadGuard(SessionGuard {
            session: self.clone(),
            _lock: FileLock::shared(&self.dir.join(".lock"), cancellation).await?,
        }))
    }
}

fn load_log(path: &Path) -> Result<SessionLog> {
    let contents = std::fs::read_to_string(path).map_err(|error| Error::io("read", path, error))?;
    let mut records = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            return Err(Error::InvalidSession {
                path: path.to_path_buf(),
                message: format!("empty line at {}", index + 1),
            });
        }
        let record =
            serde_json::from_str::<Record>(line).map_err(|error| Error::InvalidSession {
                path: path.to_path_buf(),
                message: format!("line {}: {error}", index + 1),
            })?;
        records.push(record);
    }

    let Some(first) = records.first() else {
        return Err(Error::InvalidSession {
            path: path.to_path_buf(),
            message: "empty log".into(),
        });
    };
    let (version, id, created_at) = match first {
        Record::Session {
            version,
            id,
            created_at,
        } => (*version, id.clone(), created_at.clone()),
        Record::Turn { .. } => {
            return Err(Error::InvalidSession {
                path: path.to_path_buf(),
                message: "first record is not a session header".into(),
            });
        }
    };
    if version != 1 && version != 2 && version != SCHEMA_VERSION {
        return Err(Error::InvalidSession {
            path: path.to_path_buf(),
            message: format!("unsupported schema version {version}"),
        });
    }
    let mut turns = Vec::new();
    for record in records.into_iter().skip(1) {
        match record {
            Record::Turn { mut turn } => {
                turn.messages.set_version(version);
                turns.push(turn);
            }
            Record::Session { .. } => {
                return Err(Error::InvalidSession {
                    path: path.to_path_buf(),
                    message: "duplicate session header".into(),
                });
            }
        }
    }
    Ok(SessionLog {
        version,
        id,
        created_at,
        turns,
    })
}

fn save_log(path: &Path, log: &SessionLog) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Message(format!("invalid session path {}", path.display())))?;
    let temporary = parent.join(format!(".log.{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|error| Error::io("create", &temporary, error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|error| Error::io("set permissions on", &temporary, error))?;
        }
        write_record(
            &mut file,
            &Record::Session {
                version: SCHEMA_VERSION,
                id: log.id.clone(),
                created_at: log.created_at.clone(),
            },
            &temporary,
        )?;
        for turn in &log.turns {
            write_record(&mut file, &Record::Turn { turn: turn.clone() }, &temporary)?;
        }
        file.sync_all()
            .map_err(|error| Error::io("flush", &temporary, error))?;
        if log.version < SCHEMA_VERSION {
            backup_version(path, log.version)?;
        }
        std::fs::rename(&temporary, path).map_err(|error| Error::io("replace", path, error))?;
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Publish a private, complete backup without ever overwriting a previous one.
/// Called under the exclusive session lock, after the replacement is flushed.
fn backup_version(path: &Path, version: u32) -> Result<()> {
    let parent = path.parent().expect("session log has a parent");
    let backup = parent.join(format!("log.v{version}.{}.jsonl", Uuid::new_v4()));
    let mut temporary = tempfile::Builder::new()
        .prefix(".backup.")
        .tempfile_in(parent)
        .map_err(|error| Error::io("create backup of", path, error))?;
    let mut source = File::open(path).map_err(|error| Error::io("read", path, error))?;
    std::io::copy(&mut source, &mut temporary)
        .map_err(|error| Error::io("back up", path, error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| Error::io("flush backup of", path, error))?;
    temporary
        .persist_noclobber(&backup)
        .map_err(|error| Error::io("save backup of", path, error.error))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| Error::io("flush backup directory", parent, error))?;
    Ok(())
}

fn write_record(file: &mut File, record: &Record, path: &Path) -> Result<()> {
    serde_json::to_writer(&mut *file, record)
        .map_err(|error| Error::Message(format!("serialize {}: {error}", path.display())))?;
    file.write_all(b"\n")
        .map_err(|error| Error::io("write", path, error))
}

struct FileLock {
    file: File,
}

impl FileLock {
    async fn exclusive(path: &Path, cancellation: &Cancellation) -> Result<Self> {
        Self::acquire(path, libc::LOCK_EX, cancellation).await
    }

    async fn shared(path: &Path, cancellation: &Cancellation) -> Result<Self> {
        Self::acquire(path, libc::LOCK_SH, cancellation).await
    }

    async fn acquire(
        path: &Path,
        operation: libc::c_int,
        cancellation: &Cancellation,
    ) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options
            .open(path)
            .map_err(|error| Error::io("open", path, error))?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Self { file });
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {},
                        _ = cancellation.cancelled() => return Err(Error::Interrupted),
                    }
                }
                _ => return Err(Error::io("lock", path, error)),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests;
