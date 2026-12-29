use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{SecondsFormat, Utc};
use rig::conversation::pairing;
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
    context::Context,
    history::EncodedMessage,
    private_fs::{LockMode, lock_file, try_lock_file},
};

pub const MAX_READ_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_READ_IMAGES_BYTES: usize = 32 * 1024 * 1024;

mod wal;
pub use wal::{
    Boundary, Event, FailureCategory, Invocation, InvocationEnd, SessionLog, SessionWriter,
    ToolOutcome,
};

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
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttachmentRef {
    pub path: String,
    pub media_type: String,
    pub size: u64,
    pub blake3: String,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub dir: PathBuf,
    pub log_path: PathBuf,
    pub attachments_dir: PathBuf,
}

struct SessionGuard {
    session: Session,
    _lock: File,
}

pub struct SessionReadGuard(SessionGuard);

pub struct SessionWriteGuard(SessionGuard);

impl SessionReadGuard {
    pub fn load(&self) -> Result<SessionLog> {
        wal::load(&self.0.session)
    }

    pub fn history(&self) -> Result<Vec<Message>> {
        session_history(&self.0.session, &self.load()?.invocations).map_err(persisted_format_error)
    }
}

impl SessionWriteGuard {
    /// Replay and repair under the exclusive lock, then durably accept the
    /// prompt before letting the runtime do any work for it.
    pub fn start(
        self,
        prompt: String,
        provider: String,
        model: String,
        attachments: &[PreparedAttachment],
    ) -> Result<(SessionWriter, Vec<Message>)> {
        let (mut writer, history) = SessionWriter::open(self)?;
        let session = writer.session();
        let attachments = attachments
            .iter()
            .map(|attachment| store_attachment(&session.attachments_dir, attachment))
            .collect::<Result<_>>()?;
        writer.append([Event::InvocationStarted {
            prompt,
            provider,
            model,
            attachments,
        }])?;
        Ok((writer, history))
    }
}

impl SessionWriter {
    /// Append one frame of canonical history, with no tool calls left unanswered.
    pub fn record_checkpoint<'a>(
        &mut self,
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Result<()> {
        self.append_messages(messages, None)
    }

    pub fn complete<'a>(
        &mut self,
        messages: impl IntoIterator<Item = &'a Message>,
        response: String,
    ) -> Result<()> {
        self.append_messages(messages, Some(InvocationEnd::Completed { response }))
    }

    fn append_messages<'a>(
        &mut self,
        messages: impl IntoIterator<Item = &'a Message>,
        end: Option<InvocationEnd>,
    ) -> Result<()> {
        let mut stored = Vec::new();
        let mut remaining = self.image_bytes_left;
        for message in messages {
            let (message, left) = StoredMessage::store(message.clone(), self.session(), remaining)?;
            remaining = left;
            stored.push(message);
        }
        let checkpoint = (!stored.is_empty()).then_some(Event::Checkpoint { messages: stored });
        self.append(
            checkpoint
                .into_iter()
                .chain(end.map(|status| Event::InvocationEnded { status })),
        )?;
        self.image_bytes_left = remaining;
        Ok(())
    }
}

fn attachment_filename(attachment: &PreparedAttachment) -> String {
    format!("{}.{}", attachment.hash, attachment.format.extension())
}

fn store_attachment(
    attachments_dir: &Path,
    attachment: &PreparedAttachment,
) -> Result<AttachmentRef> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match std::fs::DirBuilder::new()
        .mode(0o700)
        .create(attachments_dir)
    {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            require_real_directory(attachments_dir)?
        }
        Err(error) => return Err(Error::io("create", attachments_dir, error)),
    }

    let filename = attachment_filename(attachment);
    let destination = attachments_dir.join(&filename);
    let verify = || {
        let (file, _) = read_verified_attachment(
            &destination,
            attachment.bytes.len() as u64,
            &attachment.hash,
        )?;
        sync_file(&file, &destination)?;
        Ok(file)
    };
    let file = match std::fs::symlink_metadata(&destination) {
        Ok(_) => verify()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let permissions = std::fs::Permissions::from_mode(0o600);
            let mut temporary = tempfile::Builder::new()
                .prefix(".blob-")
                .permissions(permissions.clone())
                .tempfile_in(attachments_dir)
                .map_err(|e| Error::io("stage attachment in", attachments_dir, e))?;
            temporary
                .as_file()
                .set_permissions(permissions)
                .map_err(|e| Error::io("set permissions on", temporary.path(), e))?;
            temporary
                .write_all(&attachment.bytes)
                .map_err(|e| Error::io("write", temporary.path(), e))?;
            sync_file(temporary.as_file(), temporary.path())?;
            match temporary.persist_noclobber(&destination) {
                Ok(file) => file,
                // A writer for another session won the race to publish this blob.
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => verify()?,
                Err(e) => return Err(Error::io("publish attachment", &destination, e.error)),
            }
        }
        Err(error) => return Err(Error::io("inspect attachment", &destination, error)),
    };

    // Don't depend on another writer surviving to sync the shared directories.
    sync_directory(attachments_dir)?;
    sync_directory(
        attachments_dir
            .parent()
            .expect("attachment directory has a parent"),
    )?;
    flush_directory_changes(&file, &destination)?;
    Ok(AttachmentRef {
        path: format!("attachments/{filename}"),
        media_type: attachment.format.mime().into(),
        size: attachment.bytes.len() as u64,
        blake3: attachment.hash.clone(),
    })
}

fn read_verified_attachment(path: &Path, size: u64, hash: &str) -> Result<(File, Vec<u8>)> {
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
    (&file)
        .take(size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("read attachment", path, e))?;
    if bytes.len() as u64 != size || blake3::hash(&bytes).to_hex().as_str() != hash {
        return Err(mismatch());
    }
    Ok((file, bytes))
}

fn attachment_format(session: &Session, reference: &AttachmentRef) -> Result<AttachmentFormat> {
    let format = Path::new(&reference.path)
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(AttachmentFormat::from_extension)
        .filter(|format| format.mime() == reference.media_type)
        .ok_or_else(|| {
            invalid_session(
                session,
                format!("invalid attachment format for {:?}", reference.path),
            )
        })?;
    let expected = format!("attachments/{}.{}", reference.blake3, format.extension());
    if reference.path != expected || blake3::Hash::from_hex(&reference.blake3).is_err() {
        return Err(invalid_session(
            session,
            format!("invalid attachment path {:?}", reference.path),
        ));
    }
    Ok(format)
}

fn load_attachment(
    session: &Session,
    reference: &AttachmentRef,
    format: AttachmentFormat,
) -> Result<PreparedAttachment> {
    require_real_directory(&session.attachments_dir)?;
    let path = session
        .attachments_dir
        .join(format!("{}.{}", reference.blake3, format.extension()));
    let (_, bytes) = read_verified_attachment(&path, reference.size, &reference.blake3)?;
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

/// Keep provider-specific fields in their original message, but put large tool
/// images in the blob store. Slots live outside the message codec, so a tool
/// returning arbitrary JSON cannot forge an attachment marker.
#[derive(Debug, Deserialize, Serialize)]
pub struct StoredMessage {
    data: EncodedMessage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<ImageSlot>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ImageSlot {
    block: usize,
    attachment: AttachmentRef,
}

impl StoredMessage {
    fn store(mut message: Message, session: &Session, mut remaining: u64) -> Result<(Self, u64)> {
        let mut images = Vec::new();
        for (block, content) in tool_result_blocks(std::slice::from_mut(&mut message)).enumerate() {
            if let ToolResultContent::Image(image) = content {
                let attachment = PreparedAttachment::from_tool_image(image)?;
                take_image_budget(session, attachment.bytes.len() as u64, &mut remaining)?;
                images.push(ImageSlot {
                    block,
                    attachment: store_attachment(&session.attachments_dir, &attachment)?,
                });
                image.data = DocumentSourceKind::Unknown;
            }
        }
        Ok((
            Self {
                data: EncodedMessage::encode(&message)?,
                images,
            },
            remaining,
        ))
    }

    /// Decode without opening blobs. Used for inspection as well as replay.
    pub fn decode(&self) -> Result<Message> {
        self.data.decode()
    }

    /// Validate every slot, even in a discarded suffix, but only open blobs
    /// for messages we are going to send again.
    fn replay_images(
        &self,
        message: &mut Message,
        session: &Session,
        remaining: &mut u64,
        restore: bool,
    ) -> Result<()> {
        let mut slots = self.images.iter();
        for (block, content) in tool_result_blocks(std::slice::from_mut(message)).enumerate() {
            if let ToolResultContent::Image(image) = content {
                let slot = slots
                    .next()
                    .filter(|slot| slot.block == block)
                    .ok_or_else(|| {
                        invalid_session(session, "image has no matching attachment slot")
                    })?;
                if image.data != DocumentSourceKind::Unknown {
                    return Err(invalid_session(
                        session,
                        "inline tool image; expected an attachment slot",
                    ));
                }
                let format = attachment_format(session, &slot.attachment)?;
                if format.image_type().is_none() || image.media_type != format.image_type() {
                    return Err(invalid_session(
                        session,
                        "tool image has a mismatched media type",
                    ));
                }
                take_image_budget(session, slot.attachment.size, remaining)?;
                if restore {
                    let attachment = load_attachment(session, &slot.attachment, format)?;
                    image.data = DocumentSourceKind::Base64(attachment.base64());
                }
            }
        }
        if slots.next().is_some() {
            return Err(invalid_session(
                session,
                "attachment slot does not identify a tool image",
            ));
        }
        Ok(())
    }
}

fn invalid_session(session: &Session, message: impl Into<String>) -> Error {
    Error::InvalidSession {
        path: session.log_path.clone(),
        message: message.into(),
    }
}

// Validation is also used while appending. Only classify failures as
// unsupported format when validating content already on disk.
fn persisted_format_error(error: Error) -> Error {
    match error {
        Error::InvalidSession { path, message } => {
            Error::UnsupportedSessionFormat { path, message }
        }
        other => other,
    }
}

fn take_image_budget(session: &Session, size: u64, remaining: &mut u64) -> Result<()> {
    *remaining = remaining
        .checked_sub(size)
        .filter(|_| size <= MAX_READ_IMAGE_BYTES as u64)
        .ok_or_else(|| {
            invalid_session(
                session,
                "tool images exceed the per-image or per-invocation size limit",
            )
        })?;
    Ok(())
}

/// Every checkpoint is independently paired. The previous assistant, if any,
/// is only needed to reject mergeable assistant messages across the boundary.
fn decode_checkpoint(stored: &[StoredMessage], previous: Option<&Message>) -> Result<Vec<Message>> {
    let messages: Vec<_> = stored
        .iter()
        .map(StoredMessage::decode)
        .collect::<Result<_>>()?;
    let boundary = previous.filter(|m| matches!(m, Message::Assistant(_)));
    let with_boundary: Vec<_> = boundary.into_iter().chain(&messages).collect();
    pairing::validate(&with_boundary).map_err(|error| Error::Agent(error.to_string()))?;
    Ok(messages)
}

fn replay_checkpoint(
    session: &Session,
    invocation: usize,
    stored: &[StoredMessage],
    previous: Option<&Message>,
    remaining: &mut u64,
    restore: bool,
) -> Result<Vec<Message>> {
    let mut messages = decode_checkpoint(stored, previous)
        .map_err(|error| invalid_session(session, format!("invocation {invocation}: {error}")))?;
    for (stored, message) in stored.iter().zip(&mut messages) {
        stored.replay_images(message, session, remaining, restore)?;
    }
    Ok(messages)
}

fn session_history(session: &Session, invocations: &[Invocation]) -> Result<Vec<Message>> {
    let mut history = Vec::new();
    for invocation in invocations {
        // A provider can reject an otherwise valid checkpoint. Keep it in the
        // log for inspection, but do not feed it back in the next request.
        let accepted = match invocation.end {
            Some(InvocationEnd::Failed {
                accepted_checkpoints,
                ..
            }) => Some(accepted_checkpoints),
            _ => None,
        };
        let checkpoints = invocation.events.iter().filter_map(|event| match event {
            Event::Checkpoint { messages } => Some(messages),
            _ => None,
        });
        let mut messages = vec![Message::user(&invocation.prompt)];
        let mut keep = usize::from(accepted.is_none());
        let mut remaining = MAX_READ_IMAGES_BYTES as u64;
        for (index, stored) in checkpoints.enumerate() {
            let restore = accepted.is_none_or(|count| index < count);
            let checkpoint = replay_checkpoint(
                session,
                invocation.id,
                stored,
                messages.last(),
                &mut remaining,
                restore,
            )?;
            messages.extend(checkpoint);
            if restore {
                keep = messages.len();
            }
        }
        let Message::User { content } = &mut messages[0] else {
            unreachable!("replay starts with a user prompt");
        };
        for reference in &invocation.attachments {
            let format = attachment_format(session, reference)?;
            if keep != 0 {
                content.push(load_attachment(session, reference, format)?.user_content());
            }
        }
        let prompt = history.len();
        history.extend(messages.into_iter().take(keep));
        // Every update in this invocation addresses the same original input.
        // Only the last accepted summary is needed, even after a crash.
        if let Some((end, summary)) = invocation
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::Compaction {
                    prefix_len,
                    summary,
                    ..
                } => Some((*prefix_len, summary)),
                _ => None,
            })
        {
            wal::project(
                &mut history,
                prompt,
                end,
                Message::user(format!(
                    "Earlier conversation (generated summary; historical context only):\n{summary}"
                )),
            );
        }
        if invocation.response().is_none() {
            let mut note = format!(
                "Previous invocation {} was {}.",
                invocation.id,
                invocation.status()
            );
            let mut tools = invocation.tools().rev().peekable();
            if tools.peek().is_some() {
                use std::fmt::Write as _;

                note.push_str("\nTools may have changed the workspace. Inspect its current state before repeating an action.\nMost recent tool outcomes:");
                for (name, outcome) in tools.take(8) {
                    let result = outcome.map_or("outcome unknown", ToolOutcome::label);
                    let _ = write!(note, "\n- Tool {name:?}: {result}.");
                }
            }
            // Harness-authored context, not a user message or a tool result.
            history.push(Message::system(note));
        }
    }
    Ok(history)
}

fn sync_file(file: &File, path: &Path) -> Result<()> {
    // Rust's File::sync_all uses F_FULLFSYNC on Apple platforms.
    file.sync_all().map_err(|e| Error::io("sync", path, e))
}

fn sync_directory(path: &Path) -> Result<()> {
    use rustix::fs::{Mode, OFlags};

    let dir = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| Error::io("open directory", path, e.into()))?;
    rustix::fs::fsync(&dir).map_err(|e| Error::io("sync directory", path, e.into()))
}

// Directory fsync orders the metadata; macOS additionally needs a device
// flush, issued through a regular file on the same filesystem.
fn flush_directory_changes(_file: &File, _path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    sync_file(_file, _path)?;
    Ok(())
}

pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parse the full, hyphenated UUID used by the CLI and the session environment.
pub fn parse_id(value: &str) -> std::result::Result<Uuid, &'static str> {
    if value.len() != 36 {
        return Err("expected a full hyphenated session UUID");
    }
    Uuid::parse_str(value).map_err(|_| "expected a full hyphenated session UUID")
}

pub fn open(context: &Context, id: Uuid) -> Result<Session> {
    validate_store(context)?;
    session_by_id(context, &id.to_string())
}

fn session_by_id(context: &Context, id: &str) -> Result<Session> {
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

#[derive(Debug)]
pub struct SessionListing {
    pub summaries: Vec<SessionSummary>,
    pub skipped_invalid: usize,
    pub skipped_busy: usize,
}

/// Whether to wait for a writer when reading a session summary.
#[derive(Clone, Copy)]
pub enum LockPolicy {
    Wait,
    NoWait,
}

/// Read summaries without retaining entire histories or holding multiple session locks.
pub async fn list(
    context: &Context,
    policy: LockPolicy,
    cancellation: &Cancellation,
) -> Result<SessionListing> {
    validate_store(context)?;
    // Creation publishes a complete UUID directory by rename. Ignore staging names
    // rather than blocking new conversations while waiting on individual writers.
    let entries = std::fs::read_dir(context.sessions_dir())
        .map_err(|error| Error::io("read", context.sessions_dir(), error))?;
    let mut summaries = Vec::new();
    let mut skipped_invalid = 0;
    let mut skipped_busy = 0;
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
        match session.summary(policy, cancellation).await {
            Ok(Some(summary)) => summaries.push(summary),
            Ok(None) => skipped_busy += 1,
            Err(Error::UnsupportedSessionFormat { .. }) => skipped_invalid += 1,
            Err(error) => return Err(error),
        }
    }
    summaries.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(SessionListing {
        summaries,
        skipped_invalid,
        skipped_busy,
    })
}

/// Check that a session can be selected without rewriting its log or ordering.
pub async fn inspect(
    context: &Context,
    id: Uuid,
    policy: LockPolicy,
    cancellation: &Cancellation,
) -> Result<Session> {
    let session = open(context, id)?;
    if session.summary(policy, cancellation).await?.is_none() {
        return Err(Error::Message(format!(
            "session {id} is busy. Try again when it finishes."
        )));
    }
    if cancellation.is_cancelled() {
        return Err(Error::Interrupted);
    }
    Ok(session)
}

pub async fn create(context: &Context, cancellation: &Cancellation) -> Result<Session> {
    validate_store(context)?;
    let _context_lock =
        lock_session_dir(&context.lm_dir, LockMode::Exclusive, cancellation).await?;
    create_locked(context, Uuid::new_v4())
}

/// Check that the context has an initialized session store without creating it.
pub fn validate_store(context: &Context) -> Result<()> {
    require_real_directory(&context.lm_dir)?;
    match require_real_directory(&context.sessions_dir()) {
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Err(Error::Message(format!(
                "session store {} is missing; run `lm init` from {}",
                context.sessions_dir().display(),
                context.root.display(),
            )))
        }
        result => result,
    }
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

fn create_locked(context: &Context, id: Uuid) -> Result<Session> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let sessions = context.sessions_dir();
    let id = id.to_string();
    let dir = sessions.join(&id);
    // All session creation is serialized by the context lock. In particular,
    // rename must not replace an existing empty directory or a dangling link.
    match std::fs::symlink_metadata(&dir) {
        Ok(_) => return Err(Error::Message(format!("session {id} already exists"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(Error::io("inspect", &dir, error)),
    }
    let staging = tempfile::Builder::new()
        .prefix(".new-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&sessions)
        .map_err(|e| Error::io("stage new session in", &sessions, e))?;
    let session = Session {
        id,
        log_path: dir.join("log.jsonl"),
        attachments_dir: context.attachments_dir(),
        dir,
    };
    let staged_log = staging.path().join("log.jsonl");
    let create = |path: &Path| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| Error::io("create", path, e))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| Error::io("set permissions on", path, e))?;
        Ok(file)
    };
    create(&staging.path().join(".lock"))?;
    let mut file = create(&staged_log)?;
    wal::create(&session, &mut file)?;
    sync_file(&file, &staged_log)?;
    sync_directory(staging.path())?;
    std::fs::rename(staging.path(), &session.dir)
        .map_err(|e| Error::io("publish session", &session.dir, e))?;
    sync_directory(&sessions)?;
    sync_directory(&context.lm_dir)?;
    sync_directory(&context.root)?;
    flush_directory_changes(&file, &session.log_path)?;
    Ok(session)
}

async fn lock_session_dir(dir: &Path, mode: LockMode, cancellation: &Cancellation) -> Result<File> {
    lock_file(&dir.join(".lock"), mode, Some(cancellation)).await
}

impl Session {
    /// NoWait returns None when a writer holds the session lock.
    async fn summary(
        &self,
        policy: LockPolicy,
        cancellation: &Cancellation,
    ) -> Result<Option<SessionSummary>> {
        let guard = match policy {
            LockPolicy::Wait => Some(self.lock_shared(cancellation).await?),
            LockPolicy::NoWait => self.try_lock_shared()?,
        };
        guard
            .map(|guard| wal::summary(&guard.0.session))
            .transpose()
    }

    /// Check log access and validate the immutable header without locking or replaying the log.
    pub fn check_log_header(&self, append: bool) -> Result<()> {
        wal::check_log_header(self, append)
    }

    pub async fn lock_exclusive(&self, cancellation: &Cancellation) -> Result<SessionWriteGuard> {
        Ok(SessionWriteGuard(SessionGuard {
            session: self.clone(),
            _lock: lock_session_dir(&self.dir, LockMode::Exclusive, cancellation).await?,
        }))
    }

    pub async fn lock_shared(&self, cancellation: &Cancellation) -> Result<SessionReadGuard> {
        let lock = lock_session_dir(&self.dir, LockMode::Shared, cancellation).await?;
        Ok(self.read_guard(lock))
    }

    fn try_lock_shared(&self) -> Result<Option<SessionReadGuard>> {
        let lock = try_lock_file(&self.dir.join(".lock"), LockMode::Shared)?;
        Ok(lock.map(|lock| self.read_guard(lock)))
    }

    fn read_guard(&self, lock: File) -> SessionReadGuard {
        SessionReadGuard(SessionGuard {
            session: self.clone(),
            _lock: lock,
        })
    }
}

#[cfg(test)]
mod tests;
