use super::*;
use crate::context;

#[tokio::test]
async fn stores_deduplicates_across_sessions_and_rehydrates_attachments() {
    use rig::message::{DocumentSourceKind, UserContent};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let source = temp.path().join("image.PNG");
    std::fs::write(&source, b"not actually an image, but exact binary bytes").unwrap();
    let attachment = PreparedAttachment::read(&source).unwrap();
    let cancellation = Cancellation::new();
    let first_session = create_current(&context, &cancellation).await.unwrap();
    let first_guard = first_session.lock_exclusive(&cancellation).await.unwrap();

    let first = first_guard
        .store_attachments(std::slice::from_ref(&attachment))
        .unwrap();
    let stored_path = context.lm_dir.join(&first[0].path);
    let modified = std::fs::metadata(&stored_path).unwrap().modified().unwrap();
    assert!(!first_session.dir.join("attachments").exists());
    assert_eq!(std::fs::read(&stored_path).unwrap(), attachment.bytes);
    assert_eq!(
        std::fs::metadata(stored_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&stored_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    first_guard
        .append(Turn {
            started_at: now(),
            completed_at: now(),
            provider: Provider::Openai,
            model: "test-model".into(),
            prompt: "describe it".into(),
            attachments: first.clone(),
            response: "done".into(),
            messages: StoredHistory::encode(vec![rig::completion::Message::user("describe it")])
                .unwrap(),
        })
        .unwrap();
    let decoded = first_guard.history().unwrap().decode().unwrap();
    let rig::completion::Message::User { content } = &decoded[0] else {
        panic!("expected user message")
    };
    assert!(matches!(&content[0], UserContent::Text(text) if text.text == "describe it"));
    assert!(matches!(
        &content[1],
        UserContent::Image(image)
            if matches!(&image.data, DocumentSourceKind::Base64(value) if value == "bm90IGFjdHVhbGx5IGFuIGltYWdlLCBidXQgZXhhY3QgYmluYXJ5IGJ5dGVz")
    ));
    drop(first_guard);

    let second_session = create_current(&context, &cancellation).await.unwrap();
    let second_guard = second_session.lock_exclusive(&cancellation).await.unwrap();
    let second = second_guard
        .store_attachments(std::slice::from_ref(&attachment))
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        std::fs::metadata(&stored_path).unwrap().modified().unwrap(),
        modified
    );
    assert!(!second_session.dir.join("attachments").exists());
    assert_eq!(
        std::fs::read_dir(context.attachments_dir())
            .unwrap()
            .count(),
        1
    );

    let log = std::fs::read_to_string(&first_session.log_path).unwrap();
    assert!(log.contains("attachments/"));
    assert!(!log.contains("bm90IGFjdHVhbGx5"));
}

#[test]
fn attachment_validation_rejects_missing_and_unsupported_extensions() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for name in ["no-extension", "notes.txt"] {
        let path = temp.path().join(name);
        std::fs::write(&path, b"contents").unwrap();
        assert!(PreparedAttachment::read(&path).is_err());
    }
}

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
            attachments: Vec::new(),
            response: "world".into(),
            messages: StoredHistory::from_values(vec![serde_json::json!({"role": "user"})]),
        })
        .unwrap();

    let loaded = guard.load().unwrap();
    assert_eq!(loaded.turns.len(), 1);
    assert_eq!(loaded.turns[0].response, "world");
    assert_eq!(loaded.turns[0].messages.values()[0]["role"], "user");

    let encoded = std::fs::read_to_string(&session.log_path).unwrap();
    let turn: serde_json::Value = serde_json::from_str(encoded.lines().nth(1).unwrap()).unwrap();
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
        attachments: Vec::new(),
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
        serde_json::from_str(include_str!("../../../../tests/fixtures/history-v1.json")).unwrap(),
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
async fn new_sessions_use_v3_and_unknown_versions_fail() {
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
        .replacen("\"version\":3", "\"version\":999", 1);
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
