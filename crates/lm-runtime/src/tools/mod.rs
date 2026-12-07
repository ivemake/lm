pub mod bash;
pub mod files;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use lm_state::session::MAX_READ_IMAGES_BYTES;
use rig::{
    message::{MimeType, ToolResultContent},
    tool::{Tool, ToolContext, ToolExecutionError, ToolOutput},
};
use rig_agent::tool::ToolSet;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use self::{
    bash::{BashArgs, run as run_bash},
    files::{EditArgs, ReadArgs, ReadOutput, WriteArgs},
};
use lm_core::{EventSink, ProgressEvent};

use crate::sandbox::SandboxTurn;

const IMAGE_BUDGET_ERROR: &str = "image reads exceed the 32 MiB limit for this agent turn";

#[derive(Clone)]
struct ReadTool {
    sandbox: SandboxTurn,
    image_bytes: Arc<AtomicUsize>,
}

impl ReadTool {
    fn charge_image(&self, bytes: usize) -> Result<(), ToolExecutionError> {
        self.image_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= MAX_READ_IMAGES_BYTES)
            })
            .map(|_| ())
            .map_err(|_| ToolExecutionError::other(IMAGE_BUDGET_ERROR))
    }
}

impl Tool for ReadTool {
    const NAME: &'static str = "read";
    type Error = ToolExecutionError;
    type Args = ReadArgs;
    type Output = ToolOutput;

    fn description(&self) -> String {
        "Read a bounded UTF-8 text file or inspect a PNG, JPEG, GIF, or WebP image. Paths are resolved from the invocation directory. Text reads support one-based line offsets.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let remaining = MAX_READ_IMAGES_BYTES - self.image_bytes.load(Ordering::Relaxed);
        match files::read(&self.sandbox, args, remaining)
            .await
            .map_err(ToolExecutionError::other)?
        {
            ReadOutput::Text(text) => Ok(ToolOutput::text(text)),
            ReadOutput::Image {
                bytes,
                media_type,
                path,
            } => {
                self.charge_image(bytes.len())?;
                let description = format!(
                    "{path} — {}, {} bytes",
                    media_type.to_mime_type(),
                    bytes.len()
                );
                let image =
                    ToolResultContent::image_base64(STANDARD.encode(bytes), Some(media_type), None);
                ToolOutput::content(vec![ToolResultContent::text(description), image])
            }
        }
    }
}

#[derive(Clone)]
struct WriteTool {
    sandbox: SandboxTurn,
}

impl Tool for WriteTool {
    const NAME: &'static str = "write";
    type Error = ToolExecutionError;
    type Args = WriteArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create or completely overwrite a file. Missing parent directories are not created. Paths are resolved from the invocation directory.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        files::write(&self.sandbox, args)
            .await
            .map_err(ToolExecutionError::other)
    }
}

#[derive(Clone)]
struct EditTool {
    sandbox: SandboxTurn,
    events: EventSink,
}

impl Tool for EditTool {
    const NAME: &'static str = "edit";
    type Error = ToolExecutionError;
    type Args = EditArgs;
    type Output = String;

    fn description(&self) -> String {
        "Replace exact text in a UTF-8 file. old_text must occur exactly once. Paths are resolved from the invocation directory.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let (result, snapshot) = files::edit_with_snapshot(&self.sandbox, args)
            .await
            .map_err(ToolExecutionError::other)?;
        self.events.emit(ProgressEvent::EditPreview(snapshot));
        Ok(result)
    }
}

#[derive(Clone)]
struct BashTool {
    sandbox: SandboxTurn,
    events: EventSink,
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";
    type Error = ToolExecutionError;
    type Args = BashArgs;
    type Output = ToolOutput;

    fn description(&self) -> String {
        "Execute a command with /bin/sh -lc in the sandbox invocation directory. The model receives a combined stdout/stderr tail in receive order, capped at 2,000 lines and 50 KiB. A truncation notice points to the full log when saved; the log is accessible only during this prompt. The guest process is killed on timeout.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        run_bash(&self.sandbox, args, Some(&self.events))
            .await
            .map(ToolOutput::text)
            .map_err(ToolExecutionError::other)
    }
}

pub fn default_tools(sandbox: SandboxTurn, events: EventSink) -> ToolSet {
    let mut tools = ToolSet::default();
    tools.add_tool(ReadTool {
        sandbox: sandbox.clone(),
        image_bytes: Arc::new(AtomicUsize::new(0)),
    });
    tools.add_tool(WriteTool {
        sandbox: sandbox.clone(),
    });
    tools.add_tool(EditTool {
        sandbox: sandbox.clone(),
        events: events.clone(),
    });
    tools.add_tool(BashTool { sandbox, events });
    tools
}

#[cfg(test)]
mod tests {
    use rig_agent::tool::ToolContext;
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_schemas_preserve_argument_contracts() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(SandboxTurn::for_test(temp.path()), EventSink::new(progress));
        let expected = [
            ("read", vec!["path"], vec!["path", "offset", "limit"]),
            ("write", vec!["path", "content"], vec!["path", "content"]),
            (
                "edit",
                vec!["path", "old_text", "new_text"],
                vec!["path", "old_text", "new_text"],
            ),
            ("bash", vec!["command"], vec!["command", "timeout_seconds"]),
        ];
        let definitions = tools.tool_definitions();
        assert_eq!(definitions.len(), expected.len());
        for (tool, (name, required, fields)) in definitions.iter().zip(expected) {
            assert_eq!(tool.name, name);
            let schema = &tool.parameters;
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            assert_eq!(schema["required"], json!(required));
            let properties = schema["properties"].as_object().unwrap();
            assert_eq!(properties.len(), fields.len());
            for field in fields {
                let expected_type = match field {
                    "offset" | "limit" | "timeout_seconds" => "integer",
                    _ => "string",
                };
                assert_eq!(properties[field]["type"], expected_type, "{name}.{field}");
            }
        }
        let read = &definitions[0].parameters;
        assert_eq!(
            read["properties"]["path"]["description"],
            "Relative or absolute file path"
        );
        let bash = &definitions[3].parameters;
        for (schema, field, default, maximum) in [
            (&read, "offset", 1, None),
            (&read, "limit", 2000, Some(2000.0)),
            (&bash, "timeout_seconds", 120, Some(3600.0)),
        ] {
            let property = &schema["properties"][field];
            assert_eq!(property["default"], default);
            assert_eq!(property["minimum"].as_f64(), Some(1.0));
            assert_eq!(property["maximum"].as_f64(), maximum);
        }
    }

    #[test]
    fn image_budget_is_shared_by_read_tool_clones() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let tool = ReadTool {
            sandbox: SandboxTurn::for_test(temp.path()),
            image_bytes: Arc::new(AtomicUsize::new(0)),
        };
        let clone = tool.clone();
        tool.charge_image(MAX_READ_IMAGES_BYTES).unwrap();
        assert!(clone.charge_image(1).is_err());
    }

    #[test]
    fn argument_defaults_match_advertised_defaults() {
        let read: ReadArgs = serde_json::from_value(json!({"path": "file"})).unwrap();
        assert_eq!(read.offset, 1);
        assert_eq!(read.limit, 2000);
        let bash: BashArgs = serde_json::from_value(json!({"command": "true"})).unwrap();
        assert_eq!(bash.timeout_seconds, 120);

        assert!(serde_json::from_value::<ReadArgs>(json!({})).is_err());
        assert!(serde_json::from_value::<WriteArgs>(json!({"path": "file"})).is_err());
        assert!(
            serde_json::from_value::<EditArgs>(json!({"path": "file", "old_text": "old"})).is_err()
        );
        assert!(serde_json::from_value::<BashArgs>(json!({})).is_err());
    }

    #[tokio::test]
    async fn tool_errors_keep_actionable_model_feedback() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("file"), "original").unwrap();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(SandboxTurn::for_test(temp.path()), EventSink::new(progress));
        let mut context = ToolContext::default();
        let result = tools
            .execute(
                "edit",
                json!({
                    "path":"file", "old_text":"not present", "new_text":"new"
                })
                .to_string(),
                &mut context,
            )
            .await;
        assert!(result.is_error());
        let feedback = result.output().as_text().unwrap();
        assert!(feedback.contains("old_text"), "{feedback}");
        assert_eq!(feedback, result.error().unwrap().message());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("file")).unwrap(),
            "original"
        );
        let invalid = tools.execute("read", "{}", &mut context).await;
        assert!(invalid.is_error());
        assert!(invalid.output().as_text().unwrap().contains("path"));
    }

    #[tokio::test]
    async fn registered_tools_preserve_execution_and_progress() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(
            SandboxTurn::for_test_with_allow_writes(temp.path(), true),
            EventSink::new(progress),
        );
        let mut context = ToolContext::default();
        assert!(
            tools
                .execute(
                    "write",
                    json!({"path": "file", "content": "old"}).to_string(),
                    &mut context
                )
                .await
                .is_success()
        );
        assert!(
            tools
                .execute(
                    "edit",
                    json!({"path": "file", "old_text": "old", "new_text": "new"}).to_string(),
                    &mut context
                )
                .await
                .is_success()
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            ProgressEvent::EditPreview(_)
        ));
        assert_eq!(
            tools
                .execute("read", json!({"path": "file"}).to_string(), &mut context)
                .await
                .output()
                .as_text(),
            Some("new")
        );
        let result = tools
            .execute(
                "bash",
                json!({"command": "printf hello"}).to_string(),
                &mut context,
            )
            .await;
        assert!(result.is_success());
        let output = result.output().as_text().unwrap();
        assert!(output.contains("status: 0"));
        assert!(output.contains("hello"));
        let mut finished = false;
        while let Ok(event) = events.try_recv() {
            finished |= matches!(event, ProgressEvent::BashFinished(_));
        }
        assert!(finished);
    }
}
