use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{SecondsFormat, Utc};
use rig::message::{
    DocumentMediaType, DocumentSourceKind, Image, ImageMediaType, Message, MimeType,
    ToolResultContent, UserContent,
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
    history::{PREVIOUS_SCHEMA_VERSION, SCHEMA_VERSION, StoredHistory},
};

pub const MAX_READ_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_READ_IMAGES_BYTES: usize = 32 * 1024 * 1024;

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

/// Supported on-disk formats. Keep both JPEG suffixes because they are part of
/// the content-addressed filename in existing sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentFormat {
    Pdf,
    Png,
    Jpg,
    Jpeg,
    Gif,
    Webp,
}

impl AttachmentFormat {
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "pdf" => Some(Self::Pdf),
            "png" => Some(Self::Png),
            "jpg" => Some(Self::Jpg),
            "jpeg" => Some(Self::Jpeg),
            "gif" => Some(Self::Gif),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Png => "png",
            Self::Jpg => "jpg",
            Self::Jpeg => "jpeg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }

    pub fn image_type(self) -> Option<ImageMediaType> {
        match self {
            Self::Pdf => None,
            Self::Png => Some(ImageMediaType::PNG),
            Self::Jpg | Self::Jpeg => Some(ImageMediaType::JPEG),
            Self::Gif => Some(ImageMediaType::GIF),
            Self::Webp => Some(ImageMediaType::WEBP),
        }
    }

    pub fn mime(self) -> &'static str {
        self.image_type()
            .map_or("application/pdf", |image| image.to_mime_type())
    }
}

#[derive(Clone, Debug)]
pub struct PreparedAttachment {
    bytes: Vec<u8>,
    format: AttachmentFormat,
    hash: String,
}

impl PreparedAttachment {
    pub fn read(path: &Path) -> Result<Self> {
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::Message(format!("attachment {} has no extension", path.display()))
            })?;
        let format = AttachmentFormat::from_extension(extension).ok_or_else(|| {
            Error::Message(format!(
                "unsupported attachment extension .{extension}; expected pdf, png, jpg, jpeg, gif, or webp"
            ))
        })?;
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
        Ok(Self::from_bytes(format, bytes))
    }

    fn from_bytes(format: AttachmentFormat, bytes: Vec<u8>) -> Self {
        Self {
            hash: blake3::hash(&bytes).to_hex().to_string(),
            bytes,
            format,
        }
    }

    fn from_tool_image(image: &Image) -> Result<Self> {
        let (DocumentSourceKind::Base64(data), Some(media_type)) = (&image.data, &image.media_type)
        else {
            return Err(Error::Agent(
                "expected a base64 tool image with a media type".into(),
            ));
        };
        let format = AttachmentFormat::from_extension(media_type.extension())
            .ok_or_else(|| Error::Agent("unsupported tool image format".into()))?;
        let bytes = STANDARD
            .decode(data)
            .map_err(|e| Error::Agent(format!("decode tool image: {e}")))?;
        Ok(Self::from_bytes(format, bytes))
    }

    fn base64(&self) -> String {
        STANDARD.encode(&self.bytes)
    }

    pub fn user_content(&self) -> UserContent {
        match self.format.image_type() {
            Some(image) => UserContent::image_base64(self.base64(), Some(image), None),
            None => UserContent::document_base64(self.base64(), Some(DocumentMediaType::PDF)),
        }
    }

    fn tool_image(&self) -> Option<ToolResultContent> {
        let image = self.format.image_type()?;
        Some(ToolResultContent::image_base64(
            self.base64(),
            Some(image),
            None,
        ))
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

    pub fn history(&self) -> Result<Vec<Message>> {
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

    pub fn history(&self) -> Result<Vec<Message>> {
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

    /// Externalize each image at its position in the completed transcript.
    pub fn store_messages(&self, mut messages: Vec<Message>) -> Result<StoredHistory> {
        for block in tool_result_blocks(&mut messages) {
            if let ToolResultContent::Image(image) = block {
                let attachment = PreparedAttachment::from_tool_image(image)?;
                let reference = store_attachment(&self.0.session.attachments_dir, &attachment)?;
                *block = ToolResultContent::json(
                    serde_json::json!({"$lm": TOOL_IMAGE_MARKER, "attachment": reference}),
                );
            }
        }
        StoredHistory::encode(messages)
    }

    pub fn append(&self, turn: Turn) -> Result<()> {
        let mut log = self.load()?;
        log.turns.push(turn);
        save_log(&self.0.session.log_path, &log)
    }
}

fn attachment_filename(attachment: &PreparedAttachment) -> String {
    format!("{}.{}", attachment.hash, attachment.format.extension())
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
        Ok(_) => {
            read_verified_attachment(
                &destination,
                attachment.bytes.len() as u64,
                &attachment.hash,
            )?;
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
        media_type: attachment.format.mime().into(),
        size: attachment.bytes.len() as u64,
        blake3: attachment.hash.clone(),
    })
}

fn read_verified_attachment(path: &Path, size: u64, hash: &str) -> Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io("open attachment", path, e))?;
    let metadata = file
        .metadata()
        .map_err(|e| Error::io("inspect attachment", path, e))?;
    let mismatch = || Error::InvalidSession {
        path: path.to_owned(),
        message: "attachment does not match its logged size and hash".into(),
    };
    if !metadata.is_file() || metadata.len() != size {
        return Err(mismatch());
    }
    // The file can grow between stat and read. One extra byte detects that
    // without ever allocating in proportion to the unexpected contents.
    let mut bytes = Vec::new();
    file.take(size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("read attachment", path, e))?;
    if bytes.len() as u64 != size || blake3::hash(&bytes).to_hex().as_str() != hash {
        return Err(mismatch());
    }
    Ok(bytes)
}

fn load_attachment(
    session_dir: &Path,
    attachments_dir: &Path,
    reference: &AttachmentRef,
) -> Result<PreparedAttachment> {
    let format = Path::new(&reference.path)
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(AttachmentFormat::from_extension)
        .filter(|format| format.mime() == reference.media_type)
        .ok_or_else(|| Error::InvalidSession {
            path: session_dir.join("log.jsonl"),
            message: format!("invalid attachment format for {:?}", reference.path),
        })?;
    let extension = format.extension();
    let expected = format!("attachments/{}.{}", reference.blake3, extension);
    if reference.path != expected || blake3::Hash::from_hex(&reference.blake3).is_err() {
        return Err(Error::InvalidSession {
            path: session_dir.join("log.jsonl"),
            message: format!("invalid attachment path {:?}", reference.path),
        });
    }
    require_real_directory(attachments_dir)?;
    let path = attachments_dir.join(format!("{}.{}", reference.blake3, extension));
    let bytes = read_verified_attachment(&path, reference.size, &reference.blake3)?;
    Ok(PreparedAttachment {
        bytes,
        format,
        hash: reference.blake3.clone(),
    })
}

fn tool_result_blocks(messages: &mut [Message]) -> impl Iterator<Item = &mut ToolResultContent> {
    messages
        .iter_mut()
        .filter_map(|message| match message {
            Message::User { content } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|block| match block {
            UserContent::ToolResult(result) => Some(&mut result.content),
            _ => None,
        })
        .flatten()
}

const TOOL_IMAGE_MARKER: &str = "stored_tool_image";

fn restore_tool_images(
    messages: &mut [Message],
    session_dir: &Path,
    attachments_dir: &Path,
) -> Result<()> {
    let invalid = |message: &str| Error::InvalidSession {
        path: session_dir.join("log.jsonl"),
        message: message.into(),
    };
    // Validate the whole turn's budget before opening the first image.
    let mut remaining = MAX_READ_IMAGES_BYTES as u64;
    let mut images = Vec::new();
    for block in tool_result_blocks(messages) {
        if matches!(block, ToolResultContent::Image(_)) {
            return Err(invalid(
                "inline tool image; expected an attachment reference",
            ));
        }
        let Some(marker) = block
            .as_json()
            .filter(|value| value["$lm"] == TOOL_IMAGE_MARKER)
        else {
            continue;
        };
        let reference = AttachmentRef::deserialize(&marker["attachment"])
            .map_err(|e| invalid(&format!("invalid tool image reference: {e}")))?;
        if reference.size > MAX_READ_IMAGE_BYTES as u64 || reference.size > remaining {
            return Err(invalid(
                "tool images exceed the per-image or per-turn size limit",
            ));
        }
        remaining -= reference.size;
        images.push((block, reference));
    }
    for (block, reference) in images {
        *block = load_attachment(session_dir, attachments_dir, &reference)?
            .tool_image()
            .ok_or_else(|| invalid("a tool image reference is not an image"))?;
    }
    Ok(())
}

fn session_history(
    session_dir: &Path,
    attachments_dir: &Path,
    turns: &[Turn],
) -> Result<Vec<Message>> {
    let mut history = Vec::new();
    for turn in turns {
        let mut messages = turn.messages.decode()?;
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
                user.push(
                    load_attachment(session_dir, attachments_dir, attachment)?.user_content(),
                );
            }
        }
        restore_tool_images(&mut messages, session_dir, attachments_dir)?;
        history.extend(messages);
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
    if version != SCHEMA_VERSION && version != PREVIOUS_SCHEMA_VERSION {
        return Err(Error::InvalidSession {
            path: path.to_path_buf(),
            message: format!(
                "unsupported schema version {version}; expected {PREVIOUS_SCHEMA_VERSION} or {SCHEMA_VERSION}"
            ),
        });
    }
    let mut turns = Vec::new();
    for record in records.into_iter().skip(1) {
        match record {
            Record::Turn { turn } => {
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
