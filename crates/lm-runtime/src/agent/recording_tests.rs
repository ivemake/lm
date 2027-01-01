use super::*;
use rig::test_utils::{MockCompletionModel, MockError, MockStreamEvent};

pub(super) async fn start_recording(
    root: &Path,
    prompt: &str,
) -> (lm_state::session::Session, SessionWriter, Vec<Message>) {
    let context = lm_state::context::initialize(root).unwrap();
    let cancel = Cancellation::new();
    let session = lm_state::session::create(&context, &cancel).await.unwrap();
    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start(prompt.into(), "mock".into(), "test".into(), &[])
        .unwrap();
    (session, writer, history)
}

#[tokio::test]
async fn wal_intent_failure_prevents_tool_side_effects() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let path = workspace.path().join("note.txt");
    std::fs::write(&path, "original").unwrap();
    let (session, mut writer, history) = start_recording(workspace.path(), "Edit the note").await;
    // Rig assigns ID 1 to the model request and ID 2 to its first tool call.
    // Reserve ID 2 so the writer is healthy until the dispatch hook appends its intent.
    writer
        .record_tool_intent(
            2,
            1,
            "seeded".into(),
            "bash".into(),
            serde_json::json!({"command":"true"}),
        )
        .unwrap();
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([vec![
        MockStreamEvent::tool_call(
            "update-note",
            "bash",
            serde_json::json!({
                "command": "printf changed > note.txt"
            }),
        ),
        MockStreamEvent::final_response_with_total_tokens(0),
    ]]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model,
        SandboxTurn::for_test_with_allow_writes(workspace.path(), true),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "Edit the note",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    assert!(result.is_err());
    let error = recording.finish(&result).unwrap_err();
    assert!(
        matches!(&error, Error::InvalidSession { message, .. } if message == "duplicate tool intent"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
}

#[tokio::test]
async fn wal_preserves_canonical_tool_batch_messages() {
    use lm_state::session::Event;

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(workspace.path().join("other.txt"), "second").unwrap();
    std::fs::write(workspace.path().join("note.txt"), "contents").unwrap();
    let (session, writer, history) = start_recording(workspace.path(), "Check both files").await;
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::text("I'll inspect the two files."),
            MockStreamEvent::tool_call(
                "cat-first",
                "bash",
                serde_json::json!({"command":"cat other.txt"}),
            ),
            MockStreamEvent::tool_call(
                "cat-second",
                "bash",
                serde_json::json!({"command":"cat note.txt"}),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::text("Done."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
    ]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model,
        SandboxTurn::for_test(workspace.path()),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "Check both files",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    recording.finish(&result).unwrap();
    drop(recording);
    let guard = session.lock_shared(&Cancellation::new()).await.unwrap();
    assert_eq!(guard.history().unwrap(), result.unwrap().messages);
    let log = guard.load().unwrap();
    let invocation = &log.invocations[0];
    use Event::{Checkpoint, ToolIntent, ToolOutcome};
    assert!(matches!(invocation.events.as_slice(), [
            ToolIntent { dispatch_id: a, .. }, ToolOutcome { dispatch_id: b, .. },
            ToolIntent { dispatch_id: c, .. }, ToolOutcome { dispatch_id: d, .. },
            Checkpoint { messages: batch }, Checkpoint { messages: reply },
        ] if a == b && c == d && a != c && batch.len() == 2 && reply.len() == 1));
    assert_eq!(invocation.response(), Some("Done."));
}

#[tokio::test]
async fn rejected_input_stays_in_the_log_but_not_in_the_next_model_request() {
    use lm_state::session::PreparedAttachment;

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let (session, mut writer, _) = start_recording(workspace.path(), "earlier prompt").await;
    writer
        .complete(
            [&Message::assistant("earlier reply")],
            "earlier reply".into(),
        )
        .unwrap();
    drop(writer);

    let cancel = Cancellation::new();
    let path = workspace.path().join("reject.pdf");
    std::fs::write(&path, "%PDF-1.0\n").unwrap();
    let attachments = [PreparedAttachment::read(&path).unwrap()];
    let rejected_prompt = "rejected prompt";
    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start(
            rejected_prompt.into(),
            "mock".into(),
            "test".into(),
            &attachments,
        )
        .unwrap();
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([vec![MockStreamEvent::Error(
        MockError::Request("unsupported document".into()),
    )]]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test(workspace.path()),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: rejected_prompt,
            attachments: &attachments,
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    assert!(
        result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("unsupported document")
    );
    // The failed request did carry the document.
    let rejected = serde_json::to_string(&model.requests()[0].chat_history).unwrap();
    assert!(rejected.contains("JVBERi0xLjAK"));
    recording.finish(&result).unwrap();
    drop(recording);

    let guard = session.lock_shared(&cancel).await.unwrap();
    let log = guard.load().unwrap();
    let failed = &log.invocations[1];
    assert_eq!(failed.id, 2);
    assert_eq!(failed.prompt, rejected_prompt);
    assert_eq!(failed.attachments.len(), 1);
    assert_eq!(failed.status(), "failed (model or agent)");
    let read_only_history = guard.history().unwrap();
    drop(guard);

    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start("next prompt".into(), "mock".into(), "test".into(), &[])
        .unwrap();
    assert_eq!(history, read_only_history);
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([vec![
        MockStreamEvent::text("Done."),
        MockStreamEvent::final_response_with_total_tokens(0),
    ]]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test(workspace.path()),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "next prompt",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    assert!(result.is_ok());
    recording.finish(&result).unwrap();
    let sent = serde_json::to_string(&model.requests()[0].chat_history).unwrap();
    assert!(sent.contains("earlier prompt") && sent.contains("earlier reply"));
    assert!(sent.contains("Previous invocation 2 was failed") && sent.contains("next prompt"));
    assert!(!sent.contains(rejected_prompt) && !sent.contains("JVBERi0xLjAK"));
}

#[tokio::test]
async fn rejected_tool_result_stays_in_the_log_but_not_in_the_next_model_request() {
    use lm_state::session::{Event, InvocationEnd, ToolOutcome};

    const REJECTED: &str = "rejected tool output";
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let root = workspace.path();
    std::fs::write(root.join("note.txt"), "previously accepted result").unwrap();
    std::fs::write(root.join("other.txt"), REJECTED).unwrap();
    let (session, writer, history) = start_recording(root, "Inspect both files").await;
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "text-call",
                "bash",
                serde_json::json!({"command":"cat note.txt"}),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::tool_call(
                "second-call",
                "bash",
                serde_json::json!({"command":"cat other.txt"}),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![MockStreamEvent::Error(MockError::Request(
            "unsupported input".into(),
        ))],
    ]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test(root),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "Inspect both files",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    assert!(
        result
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("unsupported input")
    );
    let rejected = serde_json::to_string(&model.requests()[2].chat_history).unwrap();
    assert!(rejected.contains(REJECTED));
    recording.finish(&result).unwrap();
    drop(recording);

    let cancel = Cancellation::new();
    let guard = session.lock_shared(&cancel).await.unwrap();
    let log = guard.load().unwrap();
    let failed = &log.invocations[0];
    assert!(matches!(
        failed.end,
        Some(InvocationEnd::Failed {
            accepted_checkpoints: 1,
            ..
        })
    ));
    assert_eq!(
        failed.tools().collect::<Vec<_>>(),
        [("bash", Some(ToolOutcome::Success)); 2]
    );
    assert_eq!(
        failed
            .events
            .iter()
            .filter(|e| matches!(e, Event::Checkpoint { .. }))
            .count(),
        2
    );
    let read_only_history = guard.history().unwrap();
    drop(guard);

    let (_writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start(
            "What did the note say?".into(),
            "mock".into(),
            "test".into(),
            &[],
        )
        .unwrap();
    assert_eq!(history, read_only_history);
    let model = MockCompletionModel::from_stream_turns([vec![
        MockStreamEvent::text("Done."),
        MockStreamEvent::final_response_with_total_tokens(0),
    ]]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    run_with_model(
        model.clone(),
        SandboxTurn::for_test(root),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "What did the note say?",
            attachments: &[],
            recording: None,
        },
        EventSink::new(events),
    )
    .await
    .unwrap();
    let sent = serde_json::to_string(&model.requests()[0].chat_history).unwrap();
    assert!(sent.contains("previously accepted result") && sent.contains("2 tools succeeded"));
    assert!(!sent.contains("second-call") && !sent.contains(REJECTED));
}

#[tokio::test]
async fn tool_result_over_budget_is_recorded_but_not_sent_or_replayed() {
    use lm_state::session::{InvocationEnd, ToolOutcome};

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let root = workspace.path();
    let large_result = "private file contents\n".repeat(1_500);
    std::fs::write(root.join("note.txt"), &large_result).unwrap();
    let (session, writer, history) = start_recording(root, "Inspect note.txt").await;
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([vec![
        MockStreamEvent::tool_call(
            "cat-note",
            "bash",
            serde_json::json!({"command":"cat note.txt"}),
        ),
        MockStreamEvent::final_response_with_total_tokens(0),
    ]]);
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test(root),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(NonZeroU32::new(4_000)),
            history,
            project: None,
            skill_catalog: None,
            user: "Inspect note.txt",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(sender),
    )
    .await;
    let error = result.as_ref().unwrap_err().to_string();
    assert!(error.contains("configured input limit 4000"), "{error}");
    assert!(!error.contains("private file contents"));
    assert_eq!(model.request_count(), 1);
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, ProgressEvent::LlmRequestRetry { .. }))
    );
    recording.finish(&result).unwrap();
    drop(recording);

    let guard = session.lock_shared(&Cancellation::new()).await.unwrap();
    let log = guard.load().unwrap();
    let failed = &log.invocations[0];
    assert!(matches!(
        failed.end,
        Some(InvocationEnd::Failed {
            accepted_checkpoints: 0,
            ..
        })
    ));
    assert_eq!(
        failed.tools().collect::<Vec<_>>(),
        [("bash", Some(ToolOutcome::Success))]
    );
    let replay = serde_json::to_string(&guard.history().unwrap()).unwrap();
    assert!(replay.contains("Previous invocation 1 was failed"));
    assert!(!replay.contains("private file contents"));
}

async fn cancelled_edit_is_remembered(workspace: &Path, sandbox: SandboxTurn) {
    let (session, writer, history) = start_recording(workspace, "Edit the note").await;
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "update-note",
                "bash",
                serde_json::json!({
                    "command": "printf changed > note.txt"
                }),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![MockStreamEvent::Error(MockError::ProviderResponse(
            rig::ProviderResponseError::new(reqwest::StatusCode::SERVICE_UNAVAILABLE, "retry me"),
        ))],
    ]);
    let heading = heading(workspace);
    let cancel = Cancellation::new();
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let cancel_during_retry = async {
        while let Some(event) = events.recv().await {
            if matches!(event, ProgressEvent::LlmRequestRetry { .. }) {
                cancel.cancel();
                return;
            }
        }
    };
    let run = run_started(
        sandbox,
        heading,
        EventSink::new(sender),
        cancel.clone(),
        Some(&recording),
        |sandbox, events| {
            run_with_model(
                model,
                sandbox,
                None,
                InvocationPrompt {
                    cache_key: session.id.clone(),
                    budget: ContextBudget::for_test(None),
                    history,
                    project: None,
                    skill_catalog: None,
                    user: "Edit the note",
                    attachments: &[],
                    recording: Some(recording.clone()),
                },
                events,
            )
        },
    );
    let (result, ()) = tokio::join!(run, cancel_during_retry);
    assert!(matches!(result, Err(Error::Interrupted)));
    drop(recording);
    assert_eq!(
        std::fs::read_to_string(workspace.join("note.txt")).unwrap(),
        "changed"
    );

    let guard = session.lock_shared(&Cancellation::new()).await.unwrap();
    assert_eq!(
        guard.load().unwrap().invocations[0].status(),
        "interrupted; 1 tool succeeded"
    );
    let history = guard.history().unwrap();
    assert_eq!(history[0], Message::user("Edit the note"));
    assert_eq!(history.iter().flat_map(Message::results).count(), 1);
    let model = MockCompletionModel::from_stream_turns([vec![
        MockStreamEvent::text("Done."),
        MockStreamEvent::final_response_with_total_tokens(0),
    ]]);
    let (sender, _) = tokio::sync::mpsc::unbounded_channel();
    run_with_model(
        model.clone(),
        SandboxTurn::for_test(workspace),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "What changed?",
            attachments: &[],
            recording: None,
        },
        EventSink::new(sender),
    )
    .await
    .unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let sent = serde_json::to_string(&requests[0].chat_history).unwrap();
    assert!(sent.contains("Previous invocation 1 was interrupted"));
    assert!(sent.contains("Edit the note"));
    assert!(sent.contains("What changed?"));
}

#[tokio::test]
async fn wal_remembers_a_cancelled_edit() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(workspace.path().join("note.txt"), "original").unwrap();
    cancelled_edit_is_remembered(
        workspace.path(),
        SandboxTurn::for_test_with_allow_writes(workspace.path(), true),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires the microsandbox runtime and hardware virtualization"]
async fn real_microvm_wal_remembers_a_cancelled_edit() {
    use lm_state::config::SandboxImageSource;

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    lm_state::context::initialize(workspace.path()).unwrap();
    std::fs::write(workspace.path().join("note.txt"), "original").unwrap();
    let config = EffectiveSandboxConfig {
        image: SandboxImageSource::Oci("alpine".into()),
        memory_mib: 512,
        vcpus: 1,
        network: Default::default(),
        network_allowlist: Vec::new(),
        dns_nameservers: Vec::new(),
    };
    let sandbox = SandboxTurn::start(&config, workspace.path(), workspace.path(), true, &[])
        .await
        .unwrap();
    cancelled_edit_is_remembered(workspace.path(), sandbox).await;
}

pub(super) fn heading(workspace: &Path) -> InvocationHeading {
    InvocationHeading {
        workspace_root: workspace.to_owned(),
        session: None,
        model: "openai/test".into(),
        effort: Some(ReasoningEffort::High),
        allow_writes: false,
        ports: Vec::new(),
        remote_ports: Vec::new(),
        prompt: "Read the note".into(),
        attachment_paths: Vec::new(),
        mounts: Vec::new(),
    }
}

#[tokio::test]
async fn overflow_compaction_preserves_replay_and_does_not_rerun_completed_tools() {
    use lm_state::session::{Event, PreparedAttachment};

    const SUMMARY: &str = "Current request progress: note.txt was updated successfully.";

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(workspace.path().join("note.txt"), "unique tool result").unwrap();
    let pdf = workspace.path().join("request.pdf");
    std::fs::write(&pdf, "%PDF-1.0\n").unwrap();
    let attachments = [PreparedAttachment::read(&pdf).unwrap()];
    let old_prompt = format!("old raw history {}", "x".repeat(6_000));
    let (session, mut writer, _) = start_recording(workspace.path(), &old_prompt).await;
    writer
        .complete([&Message::assistant("old response")], "old response".into())
        .unwrap();
    drop(writer);

    let cancel = Cancellation::new();
    let prompt = "  update the note\nthen read it back  ";
    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start(prompt.into(), "mock".into(), "test".into(), &attachments)
        .unwrap();
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            // Make the edit exchange large enough that the planner evicts it
            // along with prior history, rather than retaining it verbatim.
            MockStreamEvent::text("x".repeat(5_000)),
            MockStreamEvent::tool_call(
                "update-note",
                "bash",
                serde_json::json!({
                    "command":"grep -qx 'unique tool result' note.txt && printf 'updated tool result' > note.txt && printf 'updated %s' note.txt"
                }),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::tool_call(
                "cat-first",
                "bash",
                serde_json::json!({"command":"cat note.txt"}),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::text("discarded partial answer"),
            MockStreamEvent::Error(MockError::ProviderResponse(
                rig::ProviderResponseError::new(
                    reqwest::StatusCode::BAD_REQUEST,
                    "maximum context length exceeded",
                ),
            )),
        ],
        vec![
            MockStreamEvent::text(format!("SUMMARY: {SUMMARY}")),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::text("Finished."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
    ]);
    let (events, mut progress) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test_with_allow_writes(workspace.path(), true),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: prompt,
            attachments: &attachments,
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    recording.finish(&result).unwrap();
    drop(recording);
    assert_eq!(result.unwrap().output, "Finished.");

    let sent = model.requests();
    assert_eq!(sent.len(), 5);
    let Message::User {
        content: current_user,
    } = sent[0].chat_history.last().unwrap().as_ref()
    else {
        panic!("expected user prompt")
    };
    let contains_current_user = |index: usize| {
        sent[index]
            .chat_history
            .iter()
            .any(|message| match message.as_ref() {
                Message::User { content } => content
                    .windows(current_user.len())
                    .any(|part| part == current_user),
                _ => false,
            })
    };
    assert!(contains_current_user(4));
    assert!(!contains_current_user(3));
    assert_eq!(sent[4].chat_history.last(), sent[2].chat_history.last());
    let summary_input = sent[3].chat_history.last().unwrap().rag_text().unwrap();
    let (historical, current) = summary_input
        .split_once("<current-request-progress>")
        .unwrap();
    assert!(historical.contains("old raw history") && !historical.contains("updated note.txt"));
    assert!(
        current.contains("updated note.txt") && !current.contains("old raw history"),
        "{current}"
    );
    let serialized = serde_json::to_string(&sent[4].chat_history).unwrap();
    assert!(serialized.contains("includes progress on the current request"));
    assert!(!serialized.contains("update-note"));
    assert!(serialized.contains(SUMMARY) && !serialized.contains("old raw history"));
    let events: Vec<_> = std::iter::from_fn(|| progress.try_recv().ok()).collect();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProgressEvent::TextDelta(text) if text.contains(SUMMARY)))
    );
    assert!(events.iter().any(|event| matches!(event, ProgressEvent::LlmRequestRetry { reason, .. } if reason.contains("context overflow"))));

    let guard = session.lock_shared(&cancel).await.unwrap();
    let log = guard.load().unwrap();
    assert_eq!(
        log.invocations[1]
            .events
            .iter()
            .filter(|event| matches!(event, Event::ToolIntent { .. }))
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "updated tool result"
    );
    let replay = serde_json::to_string(&guard.history().unwrap()).unwrap();
    assert!(
        !replay.contains("old raw history")
            && !replay.contains("updated note.txt")
            && replay.contains("updated tool result")
    );
    assert!(!replay.contains("SUMMARY:"));
    assert!(replay.contains(SUMMARY) && !replay.contains("discarded partial answer"));
    assert_eq!(log.invocations[0].prompt, old_prompt);
    assert_eq!(log.invocations[1].attachments.len(), 1);
    assert!(
        serde_json::to_string(&log.invocations[1].events)
            .unwrap()
            .contains("updated note.txt")
    );
}

#[tokio::test]
async fn read_only_compaction_rolls_up_saved_summary_without_writing() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let (session, mut writer, _) = start_recording(workspace.path(), "original").await;
    writer
        .complete([&Message::assistant("raw answer")], "raw answer".into())
        .unwrap();
    drop(writer);
    let cancel = Cancellation::new();
    let (mut writer, _) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start("later".into(), "mock".into(), "test".into(), &[])
        .unwrap();
    writer
        .record_compaction(2, format!("saved summary {}", "x".repeat(6000)))
        .unwrap();
    writer
        .complete([&Message::assistant("later answer")], "later answer".into())
        .unwrap();
    drop(writer);
    let before = std::fs::read(&session.log_path).unwrap();
    let history = session
        .lock_shared(&cancel)
        .await
        .unwrap()
        .history()
        .unwrap();
    let model = MockCompletionModel::from_stream_turns([
        vec![MockStreamEvent::Error(MockError::ProviderResponse(
            rig::ProviderResponseError::new(
                reqwest::StatusCode::BAD_REQUEST,
                "maximum context length exceeded",
            ),
        ))],
        vec![
            MockStreamEvent::text("SUMMARY: ephemeral summary"),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::text("aside"),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
    ]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test_with_allow_writes(workspace.path(), false),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "aside",
            attachments: &[],
            recording: None,
        },
        EventSink::new(events),
    )
    .await
    .unwrap();
    assert_eq!(result.output, "aside");
    let requests = model.requests();
    let input = requests[1].chat_history.last().unwrap().rag_text().unwrap();
    assert!(input.contains("saved summary") && !input.contains("raw answer"));
    assert!(
        serde_json::to_string(&requests[2].chat_history)
            .unwrap()
            .contains("ephemeral summary")
    );
    assert_eq!(std::fs::read(&session.log_path).unwrap(), before);
}

#[tokio::test]
async fn refused_overflow_summary_leaves_recorded_history_intact() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let (session, mut writer, _) = start_recording(workspace.path(), &"old ".repeat(1500)).await;
    writer
        .complete([&Message::assistant("raw answer")], "raw answer".into())
        .unwrap();
    drop(writer);
    let cancel = Cancellation::new();
    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start("next".into(), "mock".into(), "test".into(), &[])
        .unwrap();
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![MockStreamEvent::Error(MockError::ProviderResponse(
            rig::ProviderResponseError::new(
                reqwest::StatusCode::BAD_REQUEST,
                "maximum context length exceeded",
            ),
        ))],
        vec![
            MockStreamEvent::text("I cannot summarize this."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
    ]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model.clone(),
        SandboxTurn::for_test_with_allow_writes(workspace.path(), false),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history: history.clone(),
            project: None,
            skill_catalog: None,
            user: "next",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    recording.finish(&result).unwrap();
    drop(recording);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("tool-free summary")
    );
    assert_eq!(model.request_count(), 2);
    let guard = session.lock_shared(&cancel).await.unwrap();
    assert_eq!(&guard.history().unwrap()[..2], history);
    assert!(guard.load().unwrap().invocations[1].events.is_empty());
}

#[tokio::test]
async fn cancellation_before_model_acceptance_discards_pending_compaction() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let (session, mut writer, _) = start_recording(workspace.path(), "original").await;
    writer
        .complete([&Message::assistant("raw answer")], "raw answer".into())
        .unwrap();
    drop(writer);
    let cancel = Cancellation::new();
    let (writer, history) = session
        .lock_exclusive(&cancel)
        .await
        .unwrap()
        .start("next".into(), "mock".into(), "test".into(), &[])
        .unwrap();
    let recording = Recording::new(writer, history.len());
    recording.stage_compaction(2, "unaccepted".into());
    recording.finish(&Err(Error::Interrupted)).unwrap();
    drop(recording);
    let guard = session.lock_shared(&cancel).await.unwrap();
    assert_eq!(&guard.history().unwrap()[..2], history);
    assert!(guard.load().unwrap().invocations[1].events.is_empty());
}

#[tokio::test]
#[ignore = "requires hardware virtualization"]
async fn real_microvm_agent_records_only_the_secret_placeholder() {
    use lm_state::config;
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let root = workspace.path();
    let (session, writer, history) = start_recording(root, "Check access").await;
    let home = tempfile::tempdir().unwrap();
    let paths = config::ConfigPaths {
        global: home.path().join("config.toml"),
    };
    std::fs::write(
        &paths.global,
        r#"
[sandbox]
image = "alpine"
network_allowlist = ["api.example.com:443"]
# Cargo provides a nonempty host variable without mutating the test process.
[secrets.CARGO_MANIFEST_DIR]
allow = ["api.example.com"]
"#,
    )
    .unwrap();
    let config = config::effective(&paths, None).unwrap();
    let grants = config.grants(&["CARGO_MANIFEST_DIR".into()]).unwrap();
    let sandbox = SandboxTurn::start_cancellable(
        SandboxStart {
            config: &config.sandbox,
            secrets: &grants,
            workspace_root: root,
            cwd: root,
            ports: &[],
            remote_ports: &[],
            allow_writes: false,
            skills: None,
            mounts: &Default::default(),
        },
        &Cancellation::new(),
    )
    .await
    .unwrap();
    let recording = Recording::new(writer, history.len());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "check",
                "bash",
                serde_json::json!({"command": "printenv CARGO_MANIFEST_DIR"}),
            ),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
        vec![
            MockStreamEvent::text("Checked."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ],
    ]);
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let result = run_with_model(
        model,
        sandbox.clone(),
        None,
        InvocationPrompt {
            cache_key: session.id.clone(),
            budget: ContextBudget::for_test(None),
            history,
            project: None,
            skill_catalog: None,
            user: "Check access",
            attachments: &[],
            recording: Some(recording.clone()),
        },
        EventSink::new(events),
    )
    .await;
    sandbox.shutdown().await.unwrap();
    recording.finish(&result).unwrap();
    result.unwrap();
    let log = std::fs::read_to_string(session.log_path).unwrap();
    assert!(log.contains("$LM_CARGO_MANIFEST_DIR$"));
    assert!(!log.contains(&std::env::var("CARGO_MANIFEST_DIR").unwrap()));
}
