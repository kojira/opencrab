use anyhow::Result;
use async_trait::async_trait;
use futures::stream::BoxStream;

use crate::message::{ChatRequest, ChatResponse, ChatStreamDelta};
use opencrab_llm_types::{LlmExchange, OutputTextSink};

/// Information about an available model.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub context_window: u32,
    pub supports_function_calling: bool,
    pub supports_vision: bool,
}

/// Trait for LLM providers.
///
/// Each provider (OpenAI, Anthropic, Google, etc.) implements this trait
/// to enable unified access through the router.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Returns the display name of this provider (e.g., "openai", "anthropic").
    fn name(&self) -> &str;

    /// Returns the list of models available from this provider.
    async fn available_models(&self) -> Result<Vec<ModelInfo>>;

    /// Perform a chat completion request.
    async fn chat_completion(&self, request: ChatRequest) -> Result<ChatResponse>;

    /// Perform a chat completion and return any provider-executed tool history.
    /// Existing providers remain compatible and report no native tool request.
    async fn chat_completion_with_history(&self, request: ChatRequest) -> Result<LlmExchange> {
        Ok(LlmExchange {
            response: self.chat_completion(request).await?,
            provider_tool_history: Default::default(),
        })
    }

    /// Like [`Self::chat_completion_with_history`], and additionally forwards assistant output
    /// text to `sink` while the response is still arriving (D-1083). The returned exchange is the
    /// same as the unobserved call. Providers that cannot observe text ignore the sink.
    async fn chat_completion_with_history_observed(
        &self,
        request: ChatRequest,
        sink: OutputTextSink,
    ) -> Result<LlmExchange> {
        let _ = sink;
        self.chat_completion_with_history(request).await
    }

    /// Perform a streaming chat completion request.
    ///
    /// Returns a stream of deltas. The default implementation falls back to
    /// a non-streaming call and yields a single synthetic delta.
    async fn chat_completion_stream(
        &self,
        request: ChatRequest,
    ) -> Result<BoxStream<'static, Result<ChatStreamDelta>>> {
        let response = self.chat_completion(request).await?;

        let delta = ChatStreamDelta {
            id: response.id,
            model: response.model,
            choices: response
                .choices
                .into_iter()
                .map(|c| crate::message::StreamChoice {
                    index: c.index,
                    delta: crate::message::DeltaMessage {
                        role: Some(c.message.role),
                        content: c.message.content.map(|mc| match mc {
                            crate::message::MessageContent::Text(s) => s,
                            _ => String::new(),
                        }),
                        function_call: c.message.function_call,
                        tool_calls: c.message.tool_calls,
                    },
                    finish_reason: c.finish_reason,
                })
                .collect(),
        };

        Ok(Box::pin(futures::stream::once(async { Ok(delta) })))
    }

    /// Whether this provider supports function calling / tools.
    fn supports_function_calling(&self) -> bool {
        false
    }

    /// Whether this provider supports vision (image inputs).
    fn supports_vision(&self) -> bool {
        false
    }

    /// Whether this provider forwards `ChatRequest.max_tokens`（出力トークン上限）to its
    /// backend（#676）。
    ///
    /// 出力上限をモデル毎に `model_pricing` へ登録して各リクエストに載せる方針だが、
    /// 上限を**送れない**プロバイダ（例: chatgpt の Responses API は max_output_tokens が
    /// 400。codex / cursor / acp も CLI/ACP で送り口が無い）に登録を強制するのは、実
    /// リクエストの cap を果たさない形式主義になる。そこで「送るか」をプロバイダ自身の
    /// 能力宣言にする。
    ///
    /// **既定は `true`（送る＝登録必須側）**。新しいプロバイダが黙って登録を素通りしない
    /// ように、送れないプロバイダだけがこれを `false` に override して opt-out する。
    fn sends_max_output_tokens(&self) -> bool {
        true
    }

    /// D-1160: how long one attempt may go without receiving anything before the provider abandons
    /// it with an error (which the router retries). `None` = the provider has no such limit.
    fn stall_timeout_secs(&self) -> Option<u64> {
        None
    }

    /// Check if the provider's API endpoint is reachable.
    async fn health_check(&self) -> Result<bool> {
        Ok(true)
    }
}
