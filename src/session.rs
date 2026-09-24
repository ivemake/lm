use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    cancellation::Cancellation,
    config::Provider,
    context::Context,
    error::{Error, Result},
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Turn {
    pub started_at: String,
    pub completed_at: String,
    pub provider: Provider,
    pub model: String,
    pub prompt: String,
    pub response: String,
    pub messages: StoredHistory,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub dir: PathBuf,
    pub log_path: PathBuf,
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
}

impl SessionWriteGuard {
    pub fn load(&self) -> Result<SessionLog> {
        self.0.load()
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
    if version != 1 && version != SCHEMA_VERSION {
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
        if log.version == 1 {
            backup_v1(path)?;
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
fn backup_v1(path: &Path) -> Result<()> {
    let parent = path.parent().expect("session log has a parent");
    let backup = parent.join(format!("log.v1.{}.jsonl", Uuid::new_v4()));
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
mod tests {
    use super::*;
    use crate::context;

    #[tokio::test]
    async fn creates_long_current_session_id() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let session = create_current(&context, &Cancellation::new())
            .await
            .unwrap();
        assert_eq!(session.id.len(), 36);
        assert_eq!(current(&context).unwrap().unwrap().id, session.id);
        assert!(session.log_path.is_file());
    }

    #[tokio::test]
    async fn appends_and_roundtrips_a_complete_turn() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let session = create_current(&context, &Cancellation::new())
            .await
            .unwrap();
        let guard = session.lock_exclusive(&Cancellation::new()).await.unwrap();
        guard
            .append(Turn {
                started_at: now(),
                completed_at: now(),
                provider: Provider::Openai,
                model: "test-model".into(),
                prompt: "hello".into(),
                response: "world".into(),
                messages: StoredHistory::from_values(vec![serde_json::json!({"role": "user"})]),
            })
            .unwrap();

        let loaded = guard.load().unwrap();
        assert_eq!(loaded.turns.len(), 1);
        assert_eq!(loaded.turns[0].response, "world");
        assert_eq!(loaded.turns[0].messages.values()[0]["role"], "user");

        let encoded = std::fs::read_to_string(&session.log_path).unwrap();
        let turn: serde_json::Value =
            serde_json::from_str(encoded.lines().nth(1).unwrap()).unwrap();
        assert_eq!(turn["provider"], "openai");
        assert_eq!(turn["model"], "test-model");
    }

    fn write_legacy_session(session: &Session, messages: serde_json::Value) -> String {
        let header = serde_json::json!({
            "type":"session", "version":1, "id":session.id, "created_at":"2026-01-01T00:00:00Z"
        });
        let turn = serde_json::json!({
            "type":"turn", "started_at":"2026-01-01T00:00:01Z", "completed_at":"2026-01-01T00:00:02Z",
            "provider":"openai", "model":"test-model", "prompt":"Read note.txt", "response":"Done.", "messages":messages
        });
        let contents = format!("{header}\n{turn}\n");
        std::fs::write(&session.log_path, &contents).unwrap();
        contents
    }

    fn next_turn() -> Turn {
        Turn {
            started_at: now(),
            completed_at: now(),
            provider: Provider::Openai,
            model: "test-model".into(),
            prompt: "next".into(),
            response: "done".into(),
            messages: StoredHistory::encode(vec![rig::completion::Message::user("next")]).unwrap(),
        }
    }

    fn backups(session: &Session) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(&session.dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("log.v1.")
            })
            .collect()
    }

    #[tokio::test]
    async fn upgrades_only_on_successful_append_with_private_exact_backup() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let session = create_current(&context, &cancellation).await.unwrap();
        let original = write_legacy_session(
            &session,
            serde_json::from_str(include_str!("../tests/fixtures/history-v1.json")).unwrap(),
        );
        let original_turn = {
            let guard = session.lock_shared(&cancellation).await.unwrap();
            let log = guard.load().unwrap();
            assert_eq!(log.version, 1);
            assert!(log.turns[0].messages.decode().is_ok());
            log.turns[0].clone()
        };
        // Reading/decoding for --btw must neither migrate nor create a backup.
        assert_eq!(
            std::fs::read_to_string(&session.log_path).unwrap(),
            original
        );
        assert!(backups(&session).is_empty());
        let guard = session.lock_exclusive(&cancellation).await.unwrap();
        guard.append(next_turn()).unwrap();
        let loaded = guard.load().unwrap();
        assert_eq!(loaded.version, SCHEMA_VERSION);
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.created_at, "2026-01-01T00:00:00Z");
        assert_eq!(loaded.turns.len(), 2);
        let migrated = &loaded.turns[0];
        assert_eq!(migrated.started_at, original_turn.started_at);
        assert_eq!(migrated.completed_at, original_turn.completed_at);
        assert_eq!(migrated.prompt, original_turn.prompt);
        assert_eq!(migrated.response, original_turn.response);
        assert_eq!(
            migrated.messages.decode().unwrap(),
            original_turn.messages.decode().unwrap()
        );
        let backups = backups(&session);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&session.log_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        guard.append(next_turn()).unwrap();
        assert_eq!(guard.load().unwrap().turns.len(), 3);
        assert_eq!(self::backups(&session), backups);
    }

    #[tokio::test]
    async fn failed_history_upgrade_preserves_log_and_current_pointer() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let session = create_current(&context, &cancellation).await.unwrap();
        let original = write_legacy_session(
            &session,
            serde_json::json!([
                {"role":"assistant", "content":[{"text":"text", "function":{"name":"read","arguments":{}}}]}
            ]),
        );
        let guard = session.lock_exclusive(&cancellation).await.unwrap();
        assert!(guard.append(next_turn()).is_err());
        assert_eq!(
            std::fs::read_to_string(&session.log_path).unwrap(),
            original
        );
        assert_eq!(current(&context).unwrap().unwrap().id, session.id);
        assert!(backups(&session).is_empty());
        assert_eq!(std::fs::read_dir(&session.dir).unwrap().count(), 2); // log and lock
    }

    #[tokio::test]
    async fn new_sessions_use_v2_and_unknown_versions_fail() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let session = create_current(&context, &cancellation).await.unwrap();
        let guard = session.lock_exclusive(&cancellation).await.unwrap();
        assert_eq!(guard.load().unwrap().version, SCHEMA_VERSION);
        guard.append(next_turn()).unwrap();
        assert!(backups(&session).is_empty());
        let contents = std::fs::read_to_string(&session.log_path)
            .unwrap()
            .replacen("\"version\":2", "\"version\":999", 1);
        std::fs::write(&session.log_path, contents).unwrap();
        assert!(matches!(guard.load(), Err(Error::InvalidSession { .. })));
    }

    #[tokio::test]
    async fn listing_and_switching_cancel_while_waiting_for_session_lock() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let target = create_current(&context, &cancellation).await.unwrap();
        let original = create_current(&context, &cancellation).await.unwrap();
        let _held = target.lock_exclusive(&cancellation).await.unwrap();
        for switching in [false, true] {
            let waiting = Cancellation::new();
            let trigger = waiting.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                trigger.cancel();
            });
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                if switching {
                    switch(&context, &target.id, &waiting).await.map(|_| ())
                } else {
                    list(&context, &waiting).await.map(|_| ())
                }
            })
            .await
            .unwrap();
            assert!(matches!(result, Err(Error::Interrupted)));
            assert_eq!(current(&context).unwrap().unwrap().id, original.id);
        }
    }

    #[tokio::test]
    async fn summaries_ignore_unrelated_entries_and_reject_bad_timestamps() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        std::fs::write(context.sessions_dir().join("notes"), "ignored").unwrap();
        let session = create_current(&context, &cancellation).await.unwrap();
        assert_eq!(list(&context, &cancellation).await.unwrap().len(), 1);
        save_log(
            &session.log_path,
            &SessionLog {
                version: SCHEMA_VERSION,
                id: session.id.clone(),
                created_at: "invalid".into(),
                turns: Vec::new(),
            },
        )
        .unwrap();
        assert!(matches!(
            list(&context, &cancellation).await,
            Err(Error::InvalidSession { .. })
        ));
    }

    #[tokio::test]
    async fn contended_lock_can_be_cancelled() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let session = create_current(&context, &cancellation).await.unwrap();
        let _held = session.lock_exclusive(&cancellation).await.unwrap();
        let waiting_cancellation = Cancellation::new();
        let trigger = waiting_cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            trigger.cancel();
        });

        let error = session
            .lock_shared(&waiting_cancellation)
            .await
            .err()
            .expect("cancelled lock should fail");
        assert!(matches!(error, Error::Interrupted));
    }
}
