//! LLM-driven agent engine.

pub mod promotion_gate;
pub mod skill_engine;
pub mod types;
pub mod xml_parser;

pub use promotion_gate::{PromotionGate, StoppedAtGatedTool};
pub use skill_engine::{PartialTextEvent, PartialTextGate, PartialTextHook, SkillEngine};
pub use types::{
    ActionExecutor, ActionResult, ChatRequest, ChatResponse, DispatchOutcome, EngineResult,
    ExecutorRun, ExplicitTermination, FoldedInbound, FunctionDefinition, LiveInboundSource,
    LlmCallFailed, LlmCallLog, LlmClient, LlmExchange, LlmExchangeLog, OutputTextEvent,
    OutputTextSink, ProviderToolHistory, ToolCall, ToolDispatcher, WorkHandoff,
    SYSTEM_SEGMENT_BREAK,
};
pub use xml_parser::parse_xml_tool_calls;
