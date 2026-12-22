//! Attribute key tables, one list per concept, in precedence order (first match wins).
//!
//! This is where a new convention or a renamed key is added: most source changes are a
//! one-line edit here plus a fixture test. Order rule: vendor-explicit keys first, then
//! current OTel GenAI keys, then older and legacy forms.

/// Session or conversation id. `langsmith.trace.session_id` is deliberately absent: it is
/// the LangSmith project, not a thread. Pydantic AI's root conversation id comes before
/// `gen_ai.conversation.id` so a nested agent run joins its parent's session.
pub const SESSION: &[&str] = &[
    "langfuse.session.id",
    "session.id",
    "pydantic_ai.root_conversation_id",
    "gen_ai.conversation.id",
    "traceloop.association.properties.session_id",
    "langsmith.metadata.session_id",
    "langsmith.metadata.thread_id",
    "langsmith.metadata.conversation_id",
    "mastra.metadata.threadId",
    "mastra.metadata.sessionId",
    "ai.telemetry.metadata.sessionId",
    "ai.settings.context.sessionId",
    "ai.settings.runtimeContext.sessionId",
    "langfuse.trace.metadata.langfuse_session_id",
    "langfuse.observation.metadata.langfuse_session_id",
    "gcp.vertex.agent.session_id",
    "anthropic.session.id",
    "conversation.id",
    "cursor.conversation.id",
    "conversation_id",
    "thread_id",
    "task_id",
];

/// End user id.
pub(crate) const USER: &[&str] = &[
    "langfuse.user.id",
    "user.id",
    "enduser.id",
    "traceloop.association.properties.user_id",
    "langsmith.metadata.user_id",
    "mastra.metadata.userId",
    "mastra.metadata.resourceId",
    "ai.telemetry.metadata.userId",
    "ai.settings.context.userId",
    "langfuse.trace.metadata.langfuse_user_id",
    "gen_ai.user",
    "llm.user",
    "enduser.pseudo.id",
    "cursor.user.id",
    "user.account_uuid",
    "user.account_id",
    "user.email",
    "cursor.user.email",
];

/// Model that answered.
pub(crate) const RESPONSE_MODEL: &[&str] = &[
    "gen_ai.response.model",
    "llm.response.model_name",
    "ai.response.model",
    "llm.model_name",
];

/// Request parameters as a JSON object (OpenInference); its `model` is the requested model.
pub(crate) const INVOCATION_PARAMETERS: &[&str] = &["llm.invocation_parameters"];

/// Model that was requested.
pub(crate) const REQUEST_MODEL: &[&str] = &[
    "langfuse.observation.model.name",
    "gen_ai.request.model",
    "llm.request.model_name",
    "ai.model.id",
    "llm.model_name",
    "litellm.provider.model",
    "model",
    "model_name",
    "cursor.model.name",
    "cursor.api.request.model",
    "langsmith.metadata.ls_model_name",
    "embedding.model_name",
    "reranker.model_name",
];

/// Provider (hosting or API shape).
pub(crate) const PROVIDER: &[&str] = &[
    "gen_ai.provider.name",
    "llm.provider",
    "gen_ai.system",
    "llm.system",
    "ai.model.provider",
    "langsmith.metadata.ls_provider",
    "provider_name",
    "provider",
];

/// API host or URL the call went to (used for host-specific prices).
pub(crate) const SERVER_ADDRESS: &[&str] = &[
    "server.address",
    "gen_ai.openai.api_base",
    "url.full",
    "http.url",
];

/// Agent name.
pub(crate) const AGENT_NAME: &[&str] = &[
    "gen_ai.agent.name",
    "agent.name",
    "agent_name",
    "gen_ai.workflow.name",
    "agent_type",
    "agent.type",
    "subagent_type",
    "crewai.agent.role",
];

/// Agent id.
pub(crate) const AGENT_ID: &[&str] = &["gen_ai.agent.id", "agent_id", "graph.node.id"];

/// Parent agent id.
pub(crate) const PARENT_AGENT_ID: &[&str] = &["parent_agent_id", "graph.node.parent_id"];

/// Usage keys. Each list mixes dialects; keys never collide in meaning within a list.
pub(crate) const INPUT_TOKENS: &[&str] = &[
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.prompt_tokens",
    "llm.token_count.prompt",
    "ai.usage.inputTokens",
    "ai.usage.promptTokens",
    "input_tokens",
    "input_token_count",
    "cursor.api.request.input_tokens",
    "tokens_in",
    "prompt_tokens",
];
pub(crate) const OUTPUT_TOKENS: &[&str] = &[
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.completion_tokens",
    "llm.token_count.completion",
    "ai.usage.outputTokens",
    "ai.usage.completionTokens",
    "output_tokens",
    "output_token_count",
    "cursor.api.request.output_tokens",
    "tokens_out",
    "completion_tokens",
];
pub(crate) const CACHE_READ_TOKENS: &[&str] = &[
    "gen_ai.usage.cache_read.input_tokens",
    "gen_ai.usage.cache_read_input_tokens",
    "gen_ai.usage.details.cache_read_tokens",
    "llm.token_count.prompt_details.cache_read",
    "ai.usage.inputTokenDetails.cacheReadTokens",
    "ai.usage.cachedInputTokens",
    "cache_read_tokens",
    "cached_token_count",
    "cached_content_token_count",
    "cursor.api.request.cache_read_tokens",
    "cached_tokens",
];
pub(crate) const CACHE_WRITE_TOKENS: &[&str] = &[
    "gen_ai.usage.cache_write.input_tokens",
    "gen_ai.usage.cache_creation.input_tokens",
    "gen_ai.usage.cache_creation_input_tokens",
    "gen_ai.usage.cache_write_input_tokens",
    "gen_ai.usage.details.cache_write_tokens",
    "llm.token_count.prompt_details.cache_write",
    "ai.usage.inputTokenDetails.cacheWriteTokens",
    "cache_creation_tokens",
    "cache_write_token_count",
    "cursor.api.request.cache_creation_tokens",
];
pub(crate) const CACHE_WRITE_SHORT_TOKENS: &[&str] = &[
    "cache_creation_5m_tokens",
    "gen_ai.usage.cache_creation.5m_input_tokens",
];
pub(crate) const CACHE_WRITE_LONG_TOKENS: &[&str] = &[
    "cache_creation_1h_tokens",
    "gen_ai.usage.cache_creation.1h_input_tokens",
];
pub(crate) const REASONING_TOKENS: &[&str] = &[
    "gen_ai.usage.reasoning.output_tokens",
    "gen_ai.usage.reasoning_tokens",
    "llm.usage.reasoning_tokens",
    "gen_ai.usage.details.reasoning_tokens",
    "llm.token_count.completion_details.reasoning",
    "ai.usage.outputTokenDetails.reasoningTokens",
    "ai.usage.reasoningTokens",
    "reasoning_token_count",
    "thoughts_token_count",
];
pub(crate) const TOTAL_TOKENS: &[&str] = &[
    "gen_ai.usage.total_tokens",
    "llm.usage.total_tokens",
    "llm.token_count.total",
    "ai.usage.totalTokens",
    "total_token_count",
];

/// Prefix of Pydantic AI's per-run usage on agent spans (renamed so it is not summed).
pub(crate) const AGGREGATED_USAGE_PREFIX: &str = "gen_ai.aggregated_usage.";

/// Reported cost in USD, single number.
pub(crate) const COST_TOTAL: &[&str] = &[
    "cost_usd",
    "operation.cost",
    "opencode.usage.cost_usd",
    "llm.cost.total",
    "gen_ai.usage.cost",
    "usage.estimated_usd",
];

/// Response finish reasons.
pub(crate) const FINISH_REASONS: &[&str] = &[
    "gen_ai.response.finish_reasons",
    "llm.finish_reason",
    "ai.response.finishReason",
    "gen_ai.response.finish_reason",
    "finish_reasons",
    "stop_reason",
    "anthropic.message.stop_reason",
];

/// Error type.
pub(crate) const ERROR_TYPE: &[&str] = &["error.type", "error_type", "exception.type"];

/// Tool call fields on tool spans and tool events.
pub(crate) const TOOL_NAME: &[&str] = &[
    "gen_ai.tool.name",
    "tool.name",
    "ai.toolCall.name",
    "tool_name",
    "function_name",
];
pub(crate) const TOOL_CALL_ID: &[&str] = &[
    "gen_ai.tool.call.id",
    "tool.id",
    "ai.toolCall.id",
    "tool_use_id",
    "call_id",
    "gen_ai.tool.call_id",
    "tool_call_id",
];
pub(crate) const TOOL_ARGUMENTS: &[&str] = &[
    "gen_ai.tool.call.arguments",
    "ai.toolCall.args",
    "ai.toolCall.input",
    "tool_arguments",
    "gcp.vertex.agent.tool_call_args",
    "tool_parameters",
    "tool_input",
    "function_args",
    "arguments",
];
pub(crate) const TOOL_RESULT: &[&str] = &[
    "gen_ai.tool.call.result",
    "ai.toolCall.result",
    "ai.toolCall.output",
    "tool_response",
    "gcp.vertex.agent.tool_response",
    "output",
];
pub(crate) const TOOL_SUCCESS: &[&str] = &["success"];

/// Free-form input and output of non-LLM spans.
pub(crate) const INPUT_VALUE: &[&str] = &[
    "input.value",
    "traceloop.entity.input",
    "gen_ai.task.input",
    "langfuse.observation.input",
    "langfuse.trace.input",
];
pub(crate) const OUTPUT_VALUE: &[&str] = &[
    "output.value",
    "traceloop.entity.output",
    "gen_ai.task.output",
    "final_result",
    "langfuse.observation.output",
    "langfuse.trace.output",
];

/// Correlation ids.
pub(crate) const PROMPT_ID: &[&str] = &["prompt.id", "prompt_id"];
pub(crate) const REQUEST_ID: &[&str] = &["request_id", "gen_ai.response.id", "requestId"];
pub(crate) const TURN_ID: &[&str] = &["turn.id", "turn_id"];

/// Duration in milliseconds on log events (used to derive the start time).
pub(crate) const DURATION_MS: &[&str] = &["duration_ms", "duration"];
