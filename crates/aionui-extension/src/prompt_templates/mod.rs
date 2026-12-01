pub mod routes;
pub mod service;
pub mod state;

pub use routes::prompt_template_routes;
pub use service::{PromptTemplateService, spawn_prompt_template_sync};
pub use state::PromptTemplateRouterState;
