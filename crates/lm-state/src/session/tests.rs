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
            provider: "openai".into(),
            model: "test-model".into(),
            prompt: "describe it".into(),
            attachments: first.clone(),
            response: "done".into(),
            messages: StoredHistory::encode(vec![rig::completion::Message::user("describe it")])
                .unwrap(),
        })
        .unwrap();
    let decoded = first_guard.history().unwrap();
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
            provider: "openrouter".into(),
            model: "anthropic/test-model".into(),
            prompt: "hello".into(),
            attachments: Vec::new(),
            response: "world".into(),
            messages: StoredHistory::from_values(vec![serde_json::json!({"role": "user"})]),
        })
        .unwrap();

    let loaded = guard.load().unwrap();
    assert_eq!(loaded.turns.len(), 1);
    assert_eq!(loaded.turns[0].provider, "openrouter");
    assert_eq!(loaded.turns[0].response, "world");
    assert_eq!(loaded.turns[0].messages.values()[0]["role"], "user");

    let encoded = std::fs::read_to_string(&session.log_path).unwrap();
    let turn: serde_json::Value = serde_json::from_str(encoded.lines().nth(1).unwrap()).unwrap();
    assert_eq!(turn["provider"], "openrouter");
    assert_eq!(turn["model"], "anthropic/test-model");
}

fn next_turn() -> Turn {
    Turn {
        started_at: now(),
        completed_at: now(),
        provider: "codex".into(),
        model: "test-model".into(),
        prompt: "next".into(),
        attachments: Vec::new(),
        response: "done".into(),
        messages: StoredHistory::encode(vec![rig::completion::Message::user("next")]).unwrap(),
    }
}

fn read_result(id: &str, content: Vec<ToolResultContent>) -> UserContent {
    use rig::message::{CallId, ToolName};
    UserContent::tool_result(
        CallId::from_wire(id),
        ToolName::new("read").unwrap(),
        content,
    )
}

#[tokio::test]
async fn stores_and_restores_two_images_in_their_original_tool_results() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancel = Cancellation::new();
    let session = create_current(&context, &cancel).await.unwrap();
    let guard = session.lock_exclusive(&cancel).await.unwrap();
    let expected = vec![Message::User {
        content: [("first", "aGVsbG8="), ("second", "d29ybGQ=")]
            .into_iter()
            .map(|(id, data)| {
                read_result(
                    id,
                    vec![
                        ToolResultContent::json(serde_json::json!({"source": id})),
                        ToolResultContent::image_base64(data, Some(ImageMediaType::PNG), None),
                    ],
                )
            })
            .collect(),
    }];
    guard
        .append(Turn {
            messages: guard.store_messages(expected.clone()).unwrap(),
            ..next_turn()
        })
        .unwrap();
    let log = std::fs::read_to_string(&session.log_path).unwrap();
    assert_eq!(log.matches(TOOL_IMAGE_MARKER).count(), 2);
    assert!(!log.contains("aGVsbG8=") && !log.contains("d29ybGQ="));
    assert_eq!(guard.history().unwrap(), expected);
}

fn replay_error(content: Vec<ToolResultContent>) -> Error {
    let temp = tempfile::tempdir().unwrap();
    let turn = Turn {
        messages: StoredHistory::encode(vec![Message::User {
            content: vec![read_result("call", content)],
        }])
        .unwrap(),
        ..next_turn()
    };
    session_history(temp.path(), temp.path(), &[turn]).unwrap_err()
}

#[test]
fn replay_rejects_inline_tool_images() {
    let image = ToolResultContent::image_base64("aGVsbG8=", Some(ImageMediaType::PNG), None);
    assert!(
        matches!(replay_error(vec![image]), Error::InvalidSession { message, .. } if message.contains("inline tool image"))
    );
}

#[test]
fn replay_rejects_malformed_tool_image_references() {
    let block = ToolResultContent::json(serde_json::json!({"$lm": TOOL_IMAGE_MARKER}));
    assert!(
        matches!(replay_error(vec![block]), Error::InvalidSession { message, .. } if message.contains("invalid tool image reference"))
    );
}

#[test]
fn replay_checks_image_limits_before_opening_files() {
    let placeholder = |size| {
        let reference = AttachmentRef {
            path: "unused".into(),
            media_type: "image/png".into(),
            size,
            blake3: String::new(),
        };
        ToolResultContent::json(
            serde_json::json!({"$lm": TOOL_IMAGE_MARKER, "attachment": reference}),
        )
    };
    let limit = MAX_READ_IMAGE_BYTES as u64;
    for blocks in [vec![placeholder(limit + 1)], vec![placeholder(limit); 4]] {
        assert!(
            matches!(replay_error(blocks), Error::InvalidSession { message, .. } if message.contains("size limit"))
        );
    }
}

#[test]
fn tool_image_limit_does_not_apply_to_prompt_attachments() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("attachments");
    let size = MAX_READ_IMAGE_BYTES + 1;
    let attachment = PreparedAttachment::from_bytes(AttachmentFormat::Png, vec![0; size]);
    let turn = Turn {
        attachments: vec![store_attachment(&dir, &attachment).unwrap()],
        ..next_turn()
    };
    let history = session_history(temp.path(), &dir, &[turn]).unwrap();
    let image = history[0].images().next().unwrap();
    assert!(
        matches!(&image.data, DocumentSourceKind::Base64(data) if data.len() == size.div_ceil(3) * 4)
    );
}

#[test]
fn rejects_a_stored_file_that_outgrew_its_reference() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("attachments");
    let image = PreparedAttachment::from_bytes(AttachmentFormat::Jpeg, vec![0xff, 0xd8, 0xff]);
    let reference = store_attachment(&dir, &image).unwrap();
    assert!(reference.path.ends_with(".jpeg"));
    let path = temp.path().join(&reference.path);
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(MAX_READ_IMAGE_BYTES as u64 + 1)
        .unwrap();
    let error = load_attachment(temp.path(), &dir, &reference).unwrap_err();
    assert!(error.to_string().contains("logged size"));
    assert!(store_attachment(&dir, &image).is_err());
}

#[tokio::test]
async fn supports_current_and_previous_session_schemas() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancellation = Cancellation::new();
    let session = create_current(&context, &cancellation).await.unwrap();
    let guard = session.lock_exclusive(&cancellation).await.unwrap();

    guard.append(next_turn()).unwrap();
    let mut current = std::fs::read_to_string(&session.log_path).unwrap();
    assert!(current.contains(&format!("\"version\":{SCHEMA_VERSION}")));
    assert_eq!(guard.load().unwrap().turns.len(), 1);

    let previous = current.replacen(
        &format!("\"version\":{SCHEMA_VERSION}"),
        &format!("\"version\":{PREVIOUS_SCHEMA_VERSION}"),
        1,
    );
    std::fs::write(&session.log_path, previous).unwrap();
    assert_eq!(guard.load().unwrap().turns.len(), 1);
    guard.append(next_turn()).unwrap();
    current = std::fs::read_to_string(&session.log_path).unwrap();
    assert!(current.contains(&format!("\"version\":{SCHEMA_VERSION}")));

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
        SessionLog {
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
