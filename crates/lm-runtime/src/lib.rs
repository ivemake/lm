mod agent;
mod oauth;
mod progress;
mod retry;
mod sandbox;
mod sandbox_forward;
#[cfg(test)]
mod sandbox_host;
mod sandbox_image;
mod sandbox_network;
mod tools;

// Private compatibility namespaces keep implementation modules independent of
// the workspace layout while the public facade stays deliberately small.
mod cancellation {
    pub use lm_core::cancellation::*;
}
mod cli {
    pub use lm_core::{
        PortMapping, ReasoningEffort, RemotePortMapping, validate_ports, validate_remote_ports,
    };
}
mod config {
    pub use lm_state::config::*;
}
mod error {
    pub use lm_core::error::*;
}
mod event {
    pub use lm_core::event::*;
}
mod history {
    pub use lm_state::history::*;
}
mod session {
    pub use lm_state::session::*;
}

pub use agent::{AgentOutcome, AgentRequest, run};
pub use oauth::login as login_codex;
