use super::*;
use crate::context;
use rig::conversation::pairing;
use rig::message::{AssistantContent, AssistantMessage, CallId, ToolCall, ToolFunction, ToolName};

async fn session(root: &Path) -> Session {
    create(&context::initialize(root).unwrap(), &Cancellation::new())
        .await
        .unwrap()
}

async fn start(
    session: &Session,
    attachments: &[PreparedAttachment],
) -> (SessionWriter, Vec<Message>) {
    session
        .lock_exclusive(&Cancellation::new())
        .await
        .unwrap()
        .start(
            "hello".into(),
            "openrouter".into(),
            "anthropic/test-model".into(),
            attachments,
        )
        .unwrap()
}

async fn read(session: &Session) -> SessionReadGuard {
    session.lock_shared(&Cancellation::new()).await.unwrap()
}

fn completed() -> Event {
    Event::InvocationEnded {
        status: InvocationEnd::Completed {
            response: "done".into(),
        },
    }
}

fn intent(id: u64) -> Event {
    Event::ToolIntent {
        dispatch_id: id,
        step: 1,
        call_id: id.to_string(),
        name: "bash".into(),
        args: serde_json::json!({"command":"true"}),
    }
}

fn outcome(id: u64) -> Event {
    Event::ToolOutcome {
        dispatch_id: id,
        outcome: ToolOutcome::Success,
    }
}

fn calls(ids: &[&str]) -> Message {
    Message::Assistant(AssistantMessage::new(
        ids.iter()
            .map(|id| {
                AssistantContent::ToolCall(ToolCall::from_wire(
                    *id,
                    ToolFunction::new(
                        ToolName::new("bash").unwrap(),
                        serde_json::json!({"command":"true"}),
                    ),
                ))
            })
            .collect(),
    ))
}

#[tokio::test]
async fn appends_without_replacing_the_log_and_recovers_torn_tail() {
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let file = File::open(&session.log_path).unwrap();
    let inode = file.metadata().unwrap().ino();
    let (mut writer, history) = start(&session, &[]).await;
    assert!(history.is_empty());
    writer
        .record_checkpoint([&Message::assistant("done")])
        .unwrap();
    writer.append([completed()]).unwrap();
    drop(writer);
    let accepted = std::fs::read(&session.log_path).unwrap();
    let mut torn = accepted.clone();
    torn.extend(b"{\"type\":\"message_\xf0\x9f");
    std::fs::write(&session.log_path, &torn).unwrap();
    assert_eq!(
        read(&session).await.history().unwrap(),
        [Message::user("hello"), Message::assistant("done")]
    );
    assert_eq!(std::fs::read(&session.log_path).unwrap(), torn);
    let (mut writer, _) = start(&session, &[]).await;
    writer.append([completed()]).unwrap();
    drop(writer);
    assert_eq!(std::fs::metadata(&session.log_path).unwrap().ino(), inode);
    let after = std::fs::read(&session.log_path).unwrap();
    assert!(after.starts_with(&accepted));
    assert!(!after.starts_with(&torn));
    let log = read(&session).await.load().unwrap();
    assert_eq!(
        log.invocations.iter().map(|inv| inv.id).collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(log.invocations[0].model, "anthropic/test-model");
}

#[tokio::test]
async fn torn_checkpoint_drops_the_whole_batch_but_keeps_tool_outcomes() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let (mut writer, _) = start(&session, &[]).await;
    let closed = [
        calls(&["a"]),
        Message::tool_result(
            CallId::from_wire("a"),
            ToolName::new("bash").unwrap(),
            "known result",
        ),
    ];
    writer.append([intent(1), outcome(1)]).unwrap();
    writer.record_checkpoint(&closed).unwrap();
    writer.append([intent(2), outcome(2)]).unwrap();
    let prefix = std::fs::read(&session.log_path).unwrap();
    let batch = [
        calls(&["b"]),
        Message::tool_result(
            CallId::from_wire("b"),
            ToolName::new("bash").unwrap(),
            "result from second batch",
        ),
    ];
    writer.record_checkpoint(&batch).unwrap();
    drop(writer);

    let mut torn = std::fs::read(&session.log_path).unwrap();
    assert_eq!(torn.pop(), Some(b'\n'));
    assert!(!torn[prefix.len()..].contains(&b'\n'));
    std::fs::write(&session.log_path, &torn).unwrap();

    let guard = read(&session).await;
    let log = guard.load().unwrap();
    assert_eq!(
        log.invocations[0].status(),
        "interrupted; 2 tools succeeded"
    );
    assert!(log.invocations[0].end.is_none());
    let history = guard.history().unwrap();
    assert_eq!(history[0], Message::user("hello"));
    assert_eq!(history[1..3], closed);
    let [.., Message::System { content }] = history.as_slice() else {
        panic!("missing interruption context")
    };
    assert!(content.contains("Tool \"bash\": succeeded"));
    assert!(content.contains("Inspect its current state"));
    assert_eq!(history.len(), 4);
    drop(guard);

    assert_eq!(std::fs::read(&session.log_path).unwrap(), torn);
    let (next, replayed) = start(&session, &[]).await;
    assert_eq!(replayed, history);
    drop(next);
    let repaired = std::fs::read(&session.log_path).unwrap();
    assert!(repaired.starts_with(&prefix) && !repaired.starts_with(&torn));
    let log = read(&session).await.load().unwrap();
    assert!(matches!(
        log.invocations[0].end,
        Some(InvocationEnd::Interrupted)
    ));
    assert_eq!(log.invocations[1].id, 2);
}

#[tokio::test]
async fn unsupported_logs_are_never_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let header = std::fs::read_to_string(&session.log_path).unwrap();
    let attempt = serde_json::json!({
        "type": "invocation_started", "seq": 1, "invocation": 1,
        "at": now(), "prompt": "test", "provider": "openai", "model": "test-model",
    });
    for (contents, expected) in [
        (
            header.replacen("\"version\":8", "\"version\":7", 1),
            "unexpected header version",
        ),
        (format!("{header}{{\n{attempt}\n"), "line 2"),
        (
            format!("{header}{attempt}\n{attempt}\n"),
            "nonconsecutive sequence",
        ),
        (
            format!(
                "{header}{attempt}\n{}\n",
                serde_json::json!({
                    "type": "tool_outcome", "seq": 2, "invocation": 1, "at": now(),
                    "dispatch_id": 9, "outcome": "success",
                })
            ),
            "no matching pending intent",
        ),
        (
            format!(
                "{header}{attempt}\n{}\n",
                serde_json::json!({
                    "type": "invocation_ended", "seq": 2, "invocation": 1, "at": now(),
                    "status": "failed", "category": "model_or_agent", "accepted_checkpoints": 1,
                })
            ),
            "accepted checkpoint count exceeds committed history",
        ),
    ] {
        std::fs::write(&session.log_path, &contents).unwrap();
        let error = read(&session).await.load().unwrap_err();
        assert!(matches!(error, Error::UnsupportedSessionFormat { .. }));
        assert!(error.to_string().contains(expected), "{error}");
        let guard = session.lock_exclusive(&Cancellation::new()).await.unwrap();
        let error = guard
            .start("next".into(), "p".into(), "m".into(), &[])
            .err()
            .expect("invalid log must prevent resuming");
        assert!(matches!(error, Error::UnsupportedSessionFormat { .. }));
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(
            std::fs::read_to_string(&session.log_path).unwrap(),
            contents
        );
    }
}

#[tokio::test]
async fn a_semantically_invalid_record_prevents_tail_repair_and_settlement() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let (writer, _) = start(&session, &[]).await;
    drop(writer);
    let appended = serde_json::json!({
        "seq": 2, "invocation": 1, "at": now(),
        "type": "checkpoint", "messages": [null],
    });
    let mut damaged = std::fs::read(&session.log_path).unwrap();
    damaged.extend_from_slice(format!("{appended}\n{{\"torn").as_bytes());
    std::fs::write(&session.log_path, &damaged).unwrap();
    let guard = session.lock_exclusive(&Cancellation::new()).await.unwrap();
    let error = guard
        .start("next".into(), "p".into(), "m".into(), &[])
        .err()
        .expect("invalid message should prevent acceptance");
    assert!(matches!(error, Error::UnsupportedSessionFormat { .. }));
    assert!(
        error
            .to_string()
            .contains("invocation 1: agent failed: decode session message")
    );
    assert_eq!(std::fs::read(&session.log_path).unwrap(), damaged);
}

fn impossible_tool_histories() -> [(Vec<Message>, &'static str); 5] {
    let orphan = || {
        Message::tool_result(
            CallId::from_wire("orphan"),
            ToolName::new("bash").unwrap(),
            "no corresponding call",
        )
    };
    [
        (vec![calls(&["unanswered"])], "has no result"),
        (vec![orphan()], "answers no call"),
        (vec![calls(&["unanswered"]), orphan()], "answers no call"),
        (
            vec![calls(&["unanswered"]), Message::user("later prompt")],
            "has no result",
        ),
        (
            vec![Message::assistant("first"), Message::assistant("second")],
            "consecutive assistant messages",
        ),
    ]
}

#[tokio::test]
async fn writer_rejects_impossible_tool_history_without_writing_the_batch() {
    for (messages, expected) in impossible_tool_histories() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path()).await;
        let (mut writer, _) = start(&session, &[]).await;
        let original = std::fs::read(&session.log_path).unwrap();
        let error = writer.record_checkpoint(&messages).unwrap_err();
        assert!(matches!(error, Error::InvalidSession { .. }));
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(std::fs::read(&session.log_path).unwrap(), original);
    }
}

#[tokio::test]
async fn recovery_rejects_impossible_tool_history_without_touching_the_log() {
    for (messages, expected) in impossible_tool_histories() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path()).await;
        let (writer, _) = start(&session, &[]).await;
        drop(writer);
        // Bypass append validation to simulate an already-corrupt log.
        let mut original = std::fs::read(&session.log_path).unwrap();
        let record = serde_json::json!({
            "type": "checkpoint", "seq": 2, "invocation": 1, "at": now(), "messages": messages,
        });
        writeln!(original, "{record}").unwrap();
        original.extend_from_slice(b"{\"torn");
        std::fs::write(&session.log_path, &original).unwrap();

        let guard = session.lock_exclusive(&Cancellation::new()).await.unwrap();
        let error = guard
            .start("next".into(), "p".into(), "m".into(), &[])
            .err()
            .expect("impossible history must not be repaired");
        assert!(matches!(error, Error::UnsupportedSessionFormat { .. }));
        assert!(error.to_string().contains(expected), "{error}");
        let error = wal::summary(&session).unwrap_err();
        assert!(matches!(error, Error::UnsupportedSessionFormat { .. }));
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(std::fs::read(&session.log_path).unwrap(), original);
    }
}

#[tokio::test]
async fn replay_omits_failed_first_exchange_but_keeps_tool_warning_and_accepted_batches() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let (mut writer, _) = start(&session, &[]).await;
    writer.append([intent(1)]).unwrap();
    writer.fail(FailureCategory::ModelOrAgent).unwrap();
    drop(writer);

    let (mut writer, history) = start(&session, &[]).await;
    let [Message::System { content }] = history.as_slice() else {
        panic!("the first invocation has no complete exchange: {history:?}");
    };
    assert!(content.contains("Previous invocation 1 was failed"));
    assert!(content.contains("Tool \"bash\": outcome unknown"));
    let closed = [
        calls(&["cat-note"]),
        Message::tool_result(
            CallId::from_wire("cat-note"),
            ToolName::new("bash").unwrap(),
            "saved result",
        ),
    ];
    writer.append([intent(1), outcome(1)]).unwrap();
    writer.record_checkpoint(&closed).unwrap();
    writer.mark_checkpoint_accepted().unwrap();
    writer.fail(FailureCategory::ModelOrAgent).unwrap();
    drop(writer);

    let guard = read(&session).await;
    let history = guard.history().unwrap();
    assert_eq!(history[1], Message::user("hello"));
    assert_eq!(history[2..4], closed);
    assert!(
        matches!(&history[4], Message::System { content } if content.contains("Previous invocation 2 was failed"))
    );
    assert!(pairing::validate(&history).is_ok());
}

#[tokio::test]
async fn log_must_be_a_real_file() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let target = temp.path().join("target");
    std::fs::rename(&session.log_path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &session.log_path).unwrap();
    assert!(read(&session).await.load().is_err());
    let guard = session.lock_exclusive(&Cancellation::new()).await.unwrap();
    assert!(
        guard
            .start("next".into(), "p".into(), "m".into(), &[])
            .is_err()
    );
}

#[tokio::test]
async fn deduplicates_and_rehydrates_prompt_attachments() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let first = session(temp.path()).await;
    let data = b"exact binary bytes".to_vec();
    let image = PreparedAttachment::from_bytes(AttachmentFormat::Png, data.clone());
    let (mut writer, _) = start(&first, std::slice::from_ref(&image)).await;
    writer.append([completed()]).unwrap();
    drop(writer);
    let second = session(temp.path()).await;
    let (mut writer, _) = start(&second, std::slice::from_ref(&image)).await;
    writer.append([completed()]).unwrap();
    drop(writer);
    let log = read(&first).await.load().unwrap();
    let attachments = &log.invocations[0].attachments;
    let blob = temp.path().join(".lm").join(&attachments[0].path);
    assert_eq!(std::fs::read(&blob).unwrap(), data);
    assert_eq!(
        std::fs::metadata(&blob).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&first.dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&first.log_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::read_dir(&second.attachments_dir).unwrap().count(),
        1
    );
    assert_eq!(
        read(&second).await.load().unwrap().invocations[0].attachments,
        *attachments
    );
    let expected = Message::User {
        content: vec![UserContent::text("hello"), image.user_content()],
    };
    assert_eq!(read(&first).await.history().unwrap(), [expected]);
}

#[tokio::test]
async fn compacted_prompt_attachments_are_validated_without_opening_blobs() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let attachment = PreparedAttachment::from_bytes(AttachmentFormat::Png, b"prompt".to_vec());
    let (mut writer, _) = start(&session, &[attachment]).await;
    writer
        .record_checkpoint(&[
            calls(&["a"]),
            Message::tool_result(
                CallId::from_wire("a"),
                ToolName::new("bash").unwrap(),
                "done",
            ),
        ])
        .unwrap();
    writer.append([completed()]).unwrap();
    drop(writer);
    let (mut writer, _) = start(&session, &[]).await;
    writer.record_compaction(3, "saved".into()).unwrap();
    writer.append([completed()]).unwrap();
    drop(writer);

    std::fs::remove_dir_all(&session.attachments_dir).unwrap();
    let history = read(&session).await.history().unwrap();
    assert_eq!(history.len(), 2);
    assert!(history[0].rag_text().unwrap().ends_with("saved"));
    let (writer, resumed) = start(&session, &[]).await;
    assert_eq!(resumed, history);
    drop(writer);

    let log = std::fs::read_to_string(&session.log_path).unwrap();
    let damaged = log.replace("image/png", "image/jpeg");
    assert_ne!(damaged, log);
    std::fs::write(&session.log_path, damaged).unwrap();
    assert!(
        read(&session)
            .await
            .history()
            .unwrap_err()
            .to_string()
            .contains("invalid attachment format")
    );
}

#[test]
fn attachment_validation_rejects_missing_and_unsupported_extensions() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["no-extension", "notes.txt"] {
        let path = temp.path().join(name);
        std::fs::write(&path, b"contents").unwrap();
        assert!(PreparedAttachment::read(&path).is_err());
    }
}

#[tokio::test]
async fn rejects_a_stored_file_that_outgrew_its_reference() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let dir = &session.attachments_dir;
    let image = PreparedAttachment::from_bytes(AttachmentFormat::Jpeg, vec![0xff, 0xd8, 0xff]);
    let reference = store_attachment(dir, &image).unwrap();
    assert!(reference.path.ends_with(".jpeg"));
    let path = dir.parent().unwrap().join(&reference.path);
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(reference.size + 1)
        .unwrap();
    let error = load_attachment(&session, &reference).unwrap_err();
    assert!(error.to_string().contains("logged size"));
    assert!(store_attachment(dir, &image).is_err());
}

#[tokio::test]
async fn session_creation_does_not_replace_an_existing_path() {
    let temp = tempfile::tempdir().unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancellation = Cancellation::new();
    let id = Uuid::new_v4();
    let dir = context.sessions_dir().join(id.to_string());

    std::fs::create_dir(&dir).unwrap();
    assert!(create_locked(&context, id, Fork::default(), &Cancellation::new()).is_err());
    assert_eq!(dir.read_dir().unwrap().count(), 0);
    std::fs::remove_dir(&dir).unwrap();

    let missing = temp.path().join("missing");
    std::os::unix::fs::symlink(&missing, &dir).unwrap();
    assert!(create_locked(&context, id, Fork::default(), &Cancellation::new()).is_err());
    assert_eq!(std::fs::read_link(&dir).unwrap(), missing);
    std::fs::remove_file(&dir).unwrap();

    let session = create_locked(&context, id, Fork::default(), &Cancellation::new()).unwrap();
    assert_eq!(session.dir, dir);
    assert_eq!(
        inspect(&context, id, LockPolicy::Wait, &cancellation)
            .await
            .unwrap()
            .id,
        id.to_string()
    );
}

#[tokio::test]
async fn listing_waiting_on_a_writer_does_not_block_creation() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancel = Cancellation::new();
    let busy = create(&context, &cancel).await.unwrap();
    let held = busy.lock_exclusive(&cancel).await.unwrap();
    let listing = list(&context, LockPolicy::Wait, &cancel);
    tokio::pin!(listing);
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut listing)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), create(&context, &cancel))
        .await
        .unwrap()
        .unwrap();
    drop(held);
    listing.await.unwrap();
}

#[tokio::test]
async fn listing_and_switching_cancel_while_waiting_for_session_lock() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancellation = Cancellation::new();
    let target = create(&context, &cancellation).await.unwrap();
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
                inspect(
                    &context,
                    parse_id(&target.id).unwrap(),
                    LockPolicy::Wait,
                    &waiting,
                )
                .await
                .map(|_| ())
            } else {
                list(&context, LockPolicy::Wait, &waiting).await.map(|_| ())
            }
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(Error::Interrupted)));
    }
}

#[tokio::test]
async fn contended_lock_can_be_cancelled() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let context = context::initialize(temp.path()).unwrap();
    let cancellation = Cancellation::new();
    let session = create(&context, &cancellation).await.unwrap();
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

#[tokio::test]
async fn recovers_after_killing_a_writer_at_durable_boundaries() {
    use std::{process::Stdio, time::Duration};

    const ROOT: &str = "LM_TEST_WAL_CRASH_ROOT";
    const ID: &str = "LM_TEST_WAL_CRASH_ID";
    const BOUNDARY: &str = "LM_TEST_WAL_CRASH_BOUNDARY";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let boundary = std::env::var(BOUNDARY).unwrap();
        let id = parse_id(&std::env::var(ID).unwrap()).unwrap();
        let session = open(&Context::at(root.clone()), id).unwrap();
        let (mut writer, _) = start(&session, &[]).await;
        if boundary != "prompt" {
            writer.append([intent(1)]).unwrap();
        }
        if matches!(boundary.as_str(), "outcome" | "complete") {
            std::fs::write(root.join("edit.txt"), "changed").unwrap();
            writer.append([outcome(1)]).unwrap();
        }
        if boundary == "complete" {
            writer
                .record_checkpoint([&Message::assistant("done")])
                .unwrap();
            writer.append([completed()]).unwrap();
        }
        // Don't release the lock, close the invocation, or run destructors.
        std::fs::write(root.join("ready"), "").unwrap();
        std::future::pending::<()>().await;
        drop(writer);
        return;
    }

    for (boundary, tools, complete) in [
        ("prompt", &[][..], false),
        ("intent", &[("bash", None)][..], false),
        (
            "outcome",
            &[("bash", Some(ToolOutcome::Success))][..],
            false,
        ),
        (
            "complete",
            &[("bash", Some(ToolOutcome::Success))][..],
            true,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let session = session(root).await;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session::tests::recovers_after_killing_a_writer_at_durable_boundaries",
            ])
            .env(ROOT, root)
            .env(ID, &session.id)
            .env(BOUNDARY, boundary)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !root.join("ready").exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "writer exited before {boundary}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        child.kill().await.unwrap();
        let log = read(&session).await.load().unwrap();
        let inv = &log.invocations[0];
        assert_eq!(inv.tools().collect::<Vec<_>>(), tools);
        assert_eq!(inv.response().is_some(), complete);
        let (writer, history) = start(&session, &[]).await;
        assert_eq!(history[0], Message::user("hello"));
        drop(writer);
        assert_eq!(
            root.join("edit.txt").exists(),
            matches!(boundary, "outcome" | "complete")
        );
        assert_eq!(read(&session).await.load().unwrap().invocations[1].id, 2);
    }
}

#[tokio::test]
async fn compaction_recovery_uses_the_last_complete_frame_and_stable_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let attachment = PreparedAttachment::from_bytes(AttachmentFormat::Pdf, b"file".to_vec());
    let (mut writer, _) = start(&session, std::slice::from_ref(&attachment)).await;
    writer
        .complete([&Message::assistant("raw")], "raw".into())
        .unwrap();
    drop(writer);
    let original = std::fs::read(&session.log_path).unwrap();

    let (mut writer, _) = start(&session, &[]).await;
    writer.record_compaction(2, "first".into()).unwrap();
    writer
        .record_checkpoint([&Message::assistant("progress")])
        .unwrap();
    writer.mark_checkpoint_accepted().unwrap();
    writer.record_compaction(4, "replacement".into()).unwrap();
    drop(writer);
    let mut bytes = std::fs::read(&session.log_path).unwrap();
    assert!(bytes.starts_with(&original));
    assert_eq!(bytes.pop(), Some(b'\n'));
    std::fs::write(&session.log_path, &bytes).unwrap();
    let interrupted = read(&session).await.history().unwrap();
    assert!(interrupted[0].rag_text().unwrap().ends_with("first"));
    assert_eq!(interrupted[1], Message::user("hello"));
    assert_eq!(interrupted[2], Message::assistant("progress"));
    assert!(matches!(interrupted[3], Message::System { .. }));
    assert_eq!(std::fs::read(&session.log_path).unwrap(), bytes);

    let (mut writer, recovered) = start(&session, &[]).await;
    assert_eq!(recovered, interrupted);
    writer.record_compaction(1, "shorter".into()).unwrap();
    writer.record_compaction(4, "rolled".into()).unwrap();
    drop(writer); // Crash after a complete summary but before settlement.
    let (mut writer, history) = start(&session, &[]).await;
    assert_eq!(history.len(), 3);
    assert!(history[0].rag_text().unwrap().ends_with("rolled"));
    assert_eq!(history[1], Message::user("hello"));
    assert!(matches!(history[2], Message::System { .. }));
    writer.interrupt().unwrap();
    drop(writer);
    let log = read(&session).await.load().unwrap();
    assert_eq!(log.invocations[0].response(), Some("raw"));
    assert_eq!(
        std::fs::read(
            session
                .attachments_dir
                .join(attachment_filename(&attachment))
        )
        .unwrap(),
        b"file"
    );
}

#[tokio::test]
async fn invalid_compaction_frames_prevent_repair() {
    for field in ["version", "through", "prefix_len", "summary"] {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path()).await;
        let (mut writer, _) = start(&session, &[]).await;
        writer
            .record_checkpoint([&Message::assistant("progress")])
            .unwrap();
        writer.mark_checkpoint_accepted().unwrap();
        writer.record_compaction(2, "summary".into()).unwrap();
        drop(writer);
        let mut bytes = std::fs::read(&session.log_path).unwrap();
        bytes.pop();
        let start = bytes.iter().rposition(|b| *b == b'\n').unwrap() + 1;
        let mut frame: serde_json::Value = serde_json::from_slice(&bytes[start..]).unwrap();
        match field {
            "through" => frame[field]["seq"] = 999.into(),
            "summary" => frame[field] = " ".into(),
            _ => frame[field] = 999.into(),
        }
        bytes.truncate(start);
        writeln!(bytes, "{frame}").unwrap();
        bytes.extend_from_slice(b"{");
        std::fs::write(&session.log_path, &bytes).unwrap();
        assert!(matches!(
            read(&session).await.history(),
            Err(Error::UnsupportedSessionFormat { .. })
        ));
        assert_eq!(std::fs::read(&session.log_path).unwrap(), bytes);
    }
}

#[tokio::test]
async fn compaction_cannot_split_a_tool_batch() {
    let temp = tempfile::tempdir().unwrap();
    let session = session(temp.path()).await;
    let (mut writer, _) = start(&session, &[]).await;
    let batch = [
        calls(&["a"]),
        Message::tool_result(
            CallId::from_wire("a"),
            ToolName::new("bash").unwrap(),
            "result",
        ),
    ];
    writer.record_checkpoint(&batch).unwrap();
    writer.mark_checkpoint_accepted().unwrap();
    let original = std::fs::read(&session.log_path).unwrap();
    assert!(writer.record_compaction(2, "split".into()).is_err());
    assert_eq!(std::fs::read(&session.log_path).unwrap(), original);
    writer.record_compaction(3, "accepted".into()).unwrap();
    writer
        .record_checkpoint([&Message::assistant("rejected")])
        .unwrap();
    writer.fail(FailureCategory::ModelOrAgent).unwrap();
    drop(writer);
    let history = read(&session).await.history().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0], Message::user("hello"));
    assert!(history[1].rag_text().unwrap().ends_with("accepted"));
    assert!(matches!(history[2], Message::System { .. }));
}

#[test]
fn fork_bounds_are_inclusive_and_checked() {
    use wal::bounds;
    assert_eq!(bounds(5, None, None).unwrap(), (1, 5));
    assert_eq!(bounds(5, Some(-2), Some(-1)).unwrap(), (3, 4));
    assert_eq!(bounds(5, Some(3), Some(-2)).unwrap(), (3, 3));
    assert_eq!(
        bounds(usize::MAX, None, Some(-1)).unwrap(),
        (1, usize::MAX - 1)
    );
    for n in [0, -5, 6, isize::MIN, isize::MAX] {
        assert!(bounds(5, Some(n), None).is_err());
        assert!(bounds(5, None, Some(n)).is_err());
    }
    assert!(bounds(0, None, None).is_err());
    assert!(bounds(5, Some(4), Some(3)).is_err());
}

#[tokio::test]
async fn fork_preserves_history_and_rebuilds_trimmed_context() {
    let temp = tempfile::tempdir().unwrap();
    let source = session(temp.path()).await;
    let context = context::discover(temp.path()).unwrap().unwrap();
    let (mut writer, _) = start(&source, &[]).await;
    writer
        .complete([&Message::assistant("discard")], "discard".into())
        .unwrap();
    drop(writer);
    let attachment = PreparedAttachment::from_bytes(AttachmentFormat::Pdf, b"saved".to_vec());
    let (mut writer, _) = start(&source, &[attachment]).await;
    writer.record_compaction(2, "old summary".into()).unwrap();
    writer.append([intent(1), outcome(1)]).unwrap();
    writer
        .complete([&Message::assistant("retain")], "retain".into())
        .unwrap();
    drop(writer);
    let (mut writer, _) = start(&source, &[]).await;
    writer.fail(FailureCategory::Sandbox).unwrap();
    drop(writer);
    let (mut writer, _) = start(&source, &[]).await;
    writer.append([intent(2)]).unwrap();
    drop(writer);
    let original = std::fs::read(&source.log_path).unwrap();
    let cancel = Cancellation::new();
    let guard = read(&source).await;
    let (full, _) = guard.fork(None, None, false).unwrap();
    let full = create_fork(&context, full, &cancel).await.unwrap();
    assert_ne!(source.id, full.id);
    assert_eq!(
        read(&full).await.history().unwrap(),
        guard.history().unwrap()
    );
    let (trimmed, _) = guard.fork(Some(2), None, false).unwrap();
    drop(guard);
    let trimmed = create_fork(&context, trimmed, &cancel).await.unwrap();
    let turns = read(&trimmed).await.load().unwrap().invocations;
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0].id, 1);
    assert_eq!(turns[0].provider, "openrouter");
    assert_eq!(turns[0].model, "anthropic/test-model");
    assert_eq!(turns[0].attachments.len(), 1);
    assert_eq!(turns[0].response(), Some("retain"));
    assert_eq!(
        turns[0].tools().next(),
        Some(("bash", Some(ToolOutcome::Success)))
    );
    assert!(matches!(
        turns[1].end,
        Some(InvocationEnd::Failed {
            category: FailureCategory::Sandbox,
            ..
        })
    ));
    assert!(matches!(turns[2].end, Some(InvocationEnd::Interrupted)));
    let (mut writer, history) = start(&trimmed, &[]).await;
    assert_eq!(history.len(), 5);
    assert_eq!(history[1], Message::assistant("retain"));
    writer
        .complete([&Message::assistant("next")], "next".into())
        .unwrap();
    drop(writer);
    assert_eq!(read(&trimmed).await.load().unwrap().invocations[3].id, 4);
    let log = std::fs::read_to_string(trimmed.log_path).unwrap();
    assert!(!log.contains("discard") && !log.contains("old summary"));
    assert_eq!(std::fs::read(source.log_path).unwrap(), original);
}
