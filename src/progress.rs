use rig::{
    agent::{AgentHook, Flow, HookContext, StepEvent, StepEventKind},
    completion::CompletionModel,
};

#[derive(Clone, Copy, Debug)]
pub struct Progress;

impl<M: CompletionModel> AgentHook<M> for Progress {
    async fn on_event(&self, _context: &HookContext, event: StepEvent<'_, M>) -> Flow {
        match event {
            StepEvent::CompletionCall { turn, .. } => {
                eprintln!("model turn {turn}...");
            }
            StepEvent::ToolCall { tool_name, .. } => {
                eprintln!("tool {tool_name}...");
            }
            StepEvent::ToolResult {
                tool_name, outcome, ..
            } => {
                eprintln!("tool {tool_name}: {}", outcome.as_str());
            }
            StepEvent::InvalidToolCall(_) => {
                eprintln!("model requested an invalid tool call");
            }
            _ => {}
        }
        Flow::cont()
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
                | StepEventKind::ToolCall
                | StepEventKind::ToolResult
                | StepEventKind::InvalidToolCall
        )
    }
}
