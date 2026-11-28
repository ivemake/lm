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

#[tokio::test]
async fn supports_only_the_current_session_schema() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancellation = Cancellation::new();
    let session = create_current(&context, &cancellation).await.unwrap();
    let guard = session.lock_exclusive(&cancellation).await.unwrap();

    guard.append(next_turn()).unwrap();
    let current = std::fs::read_to_string(&session.log_path).unwrap();
    assert!(current.contains(&format!("\"version\":{SCHEMA_VERSION}")));
    assert_eq!(guard.load().unwrap().turns.len(), 1);

    for version in [1, 2, 3, 4, 999] {
        let unsupported = current.replacen(
            &format!("\"version\":{SCHEMA_VERSION}"),
            &format!("\"version\":{version}"),
            1,
        );
        std::fs::write(&session.log_path, &unsupported).unwrap();
        let error = guard.load().unwrap_err();
        assert!(matches!(error, Error::InvalidSession { .. }));
        assert!(
            error
                .to_string()
                .contains(&format!("unsupported schema version {version}"))
        );
        assert!(guard.append(next_turn()).is_err());
        assert_eq!(
            std::fs::read_to_string(&session.log_path).unwrap(),
            unsupported
        );
    }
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
