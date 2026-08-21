pub mod bash;
pub mod files;

use std::{fmt, path::PathBuf};

use rig::tool::{Tool, ToolDyn};
use serde_json::json;

use self::{
    bash::{BashArgs, run as run_bash},
    files::{EditArgs, ReadArgs, WriteArgs},
};

#[derive(Debug)]
pub struct ToolError(String);

impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

#[derive(Clone)]
struct ReadTool {
    cwd: PathBuf,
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
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative or absolute file path" },
                "offset": { "type": "integer", "minimum": 1, "default": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 2000 }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        files::read(&self.cwd, args).map_err(ToolError)
    }
}

#[derive(Clone)]
struct WriteTool {
    cwd: PathBuf,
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
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        files::write(&self.cwd, args).map_err(ToolError)
    }
}

#[derive(Clone)]
struct EditTool {
    cwd: PathBuf,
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
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" }
            },
            "required": ["path", "old_text", "new_text"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        files::edit(&self.cwd, args).map_err(ToolError)
    }
}

#[derive(Clone)]
struct BashTool {
    cwd: PathBuf,
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";
    type Error = ToolError;
    type Args = BashArgs;
    type Output = String;

    fn description(&self) -> String {
        "Execute a command with /bin/sh -lc in the invocation directory. Output is bounded and the process group is killed on timeout.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 120 }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        run_bash(&self.cwd, args).await.map_err(ToolError)
    }
}

pub fn default_tools(cwd: PathBuf) -> Vec<Box<dyn ToolDyn>> {
    vec![
        Box::new(ReadTool { cwd: cwd.clone() }),
        Box::new(WriteTool { cwd: cwd.clone() }),
        Box::new(EditTool { cwd: cwd.clone() }),
        Box::new(BashTool { cwd }),
    ]
}
