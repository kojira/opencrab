pub mod error;
pub mod image_generation;
pub mod image_input;
pub mod message;
pub mod metrics;
pub mod providers;
pub mod repetition_guard;
pub mod router;
pub mod traits;

// Re-export primary types for convenience.
pub use error::{api_error, LlmError};
pub use image_generation::{
    GeneratedImage, ImageGenerationError, ImageGenerationRequest, ImageGenerator,
};
pub use message::{
    ChatRequest, ChatResponse, ChatStreamDelta, Choice, ContentPart, DeltaMessage, FinishReason,
    FunctionCall, FunctionCallBehavior, FunctionDefinition, ImageUrl, Message, MessageContent,
    Role, StreamChoice, ToolCall, Usage,
};
pub use metrics::MetricsCollector;
pub use repetition_guard::{RepetitionGuardConfig, RepetitionStop};
pub use router::LlmRouter;
pub use traits::{LlmProvider, ModelInfo};

// Re-export providers.
pub use providers::{
    AcpProvider, AnthropicProvider, CodexProvider, CursorProvider, GoogleProvider,
    LlamaCppProvider, OllamaProvider, OpenAiProvider, OpenRouterProvider,
};
