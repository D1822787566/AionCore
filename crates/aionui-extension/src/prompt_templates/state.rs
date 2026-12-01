use super::service::PromptTemplateService;
use std::sync::Arc;

#[derive(Clone)]
pub struct PromptTemplateRouterState {
    pub service: Arc<PromptTemplateService>,
}
