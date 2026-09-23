pub mod bash;
pub mod files;

use rig::tool::{Tool, ToolDyn};
use tokio::sync::mpsc::UnboundedSender;

use self::{
    bash::{BashArgs, run as run_bash},
    files::{EditArgs, ReadArgs, WriteArgs},
};
use crate::{event::ProgressEvent, sandbox::SandboxTurn};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ToolError(String);

#[derive(Clone)]
struct ReadTool {
    sandbox: SandboxTurn,
}

impl Tool for ReadTool {
    const NAME: &'static str = "read";
    type Error = ToolError;
    type Args = ReadArgs;
    type Output = String;

    fn description(&self) -> String {
        "Read a UTF-8 text file. Paths are resolved from the invocation directory. Supports one-based line offsets and bounded output.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        files::read(&self.sandbox, args).await.map_err(ToolError)
    }
}

#[derive(Clone)]
struct WriteTool {
    sandbox: SandboxTurn,
}

impl Tool for WriteTool {
    const NAME: &'static str = "write";
    type Error = ToolError;
    type Args = WriteArgs;
    type Output = String;

    fn description(&self) -> String {
        "Create or completely overwrite a file. Missing parent directories are not created. Paths are resolved from the invocation directory.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        files::write(&self.sandbox, args).await.map_err(ToolError)
    }
}

#[derive(Clone)]
struct EditTool {
    sandbox: SandboxTurn,
    progress: UnboundedSender<ProgressEvent>,
}

impl Tool for EditTool {
    const NAME: &'static str = "edit";
    type Error = ToolError;
    type Args = EditArgs;
    type Output = String;

    fn description(&self) -> String {
        "Replace exact text in a UTF-8 file. old_text must occur exactly once. Paths are resolved from the invocation directory.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let (result, snapshot) = files::edit_with_snapshot(&self.sandbox, args)
            .await
            .map_err(ToolError)?;
        let _ = self.progress.send(ProgressEvent::EditPreview(snapshot));
        Ok(result)
    }
}

#[derive(Clone)]
struct BashTool {
    sandbox: SandboxTurn,
    progress: UnboundedSender<ProgressEvent>,
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";
    type Error = ToolError;
    type Args = BashArgs;
    type Output = String;

    fn description(&self) -> String {
        "Execute a command with /bin/sh -lc in the sandbox invocation directory. Output is bounded and the guest process is killed on timeout.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        run_bash(&self.sandbox, args, Some(&self.progress))
            .await
            .map_err(ToolError)
    }
}

pub fn default_tools(
    sandbox: SandboxTurn,
    progress: UnboundedSender<ProgressEvent>,
) -> Vec<Box<dyn ToolDyn>> {
    vec![
        Box::new(ReadTool {
            sandbox: sandbox.clone(),
        }),
        Box::new(WriteTool {
            sandbox: sandbox.clone(),
        }),
        Box::new(EditTool {
            sandbox: sandbox.clone(),
            progress: progress.clone(),
        }),
        Box::new(BashTool { sandbox, progress }),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_schemas_preserve_argument_contracts() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(SandboxTurn::for_test(temp.path()), progress);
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
        assert_eq!(tools.len(), expected.len());
        for (tool, (name, required, fields)) in tools.iter().zip(expected) {
            assert_eq!(tool.name(), name);
            let schema = tool.parameters();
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
        let read = tools[0].parameters();
        assert_eq!(
            read["properties"]["path"]["description"],
            "Relative or absolute file path"
        );
        let bash = tools[3].parameters();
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
    async fn registered_tools_preserve_execution_and_progress() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(
            SandboxTurn::for_test_with_allow_writes(temp.path(), true),
            progress,
        );
        tools[1]
            .call(json!({"path": "file", "content": "old"}).to_string())
            .await
            .unwrap();
        tools[2]
            .call(json!({"path": "file", "old_text": "old", "new_text": "new"}).to_string())
            .await
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            ProgressEvent::EditPreview(_)
        ));
        assert_eq!(
            tools[0]
                .call(json!({"path": "file"}).to_string())
                .await
                .unwrap(),
            "new"
        );
        let output = tools[3]
            .call(json!({"command": "printf hello"}).to_string())
            .await
            .unwrap();
        assert!(output.contains("status: 0"));
        assert!(output.contains("hello"));
        let mut finished = false;
        while let Ok(event) = events.try_recv() {
            finished |= matches!(event, ProgressEvent::BashFinished(_));
        }
        assert!(finished);
    }

    #[test]
    fn tool_error_preserves_message() {
        assert_eq!(ToolError("failure".into()).to_string(), "failure");
    }
}
