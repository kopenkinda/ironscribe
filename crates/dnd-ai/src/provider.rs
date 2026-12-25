use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAiCompatible,
    Anthropic,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Router,
    DungeonMaster,
    Summarizer,
    Builder,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Opaque provider-specific metadata (e.g. Gemini `google.thought_signature`)
    /// that must be echoed back verbatim in multi-turn tool-calling loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmStage {
    StakesRouter,
    AnswerQuestion,
    #[default]
    DmResolve,
    PublicStory,
    ScenarioPitch,
    ScenarioGraph,
    Summary,
}

impl LlmStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StakesRouter => "stakes_router",
            Self::AnswerQuestion => "answer_question",
            Self::DmResolve => "dm_resolve",
            Self::PublicStory => "public_story",
            Self::ScenarioPitch => "scenario_pitch",
            Self::ScenarioGraph => "scenario_graph",
            Self::Summary => "summary",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    Required,
    Function(String),
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub stage: LlmStage,
    pub chat_id: Option<i64>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub max_tokens: u32,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompletionResponse {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cached_tokens: u32,
    pub reasoning_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpFailureKind {
    Timeout,
    Connect,
    BodyTooLarge { limit: usize },
    Transport,
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("provider HTTP {kind_label} error: {message}")]
    Http {
        kind: HttpFailureKind,
        kind_label: &'static str,
        message: String,
    },
    #[error("provider returned invalid response: {0}")]
    InvalidResponse(String),
    #[error("provider response was truncated at max_tokens: {0}")]
    Truncated(String),
    #[error("quota exceeded for campaign or user")]
    QuotaExceeded,
    #[error("provider billing or quota exhausted: {0}")]
    BillingExhausted(String),
}

impl LlmError {
    /// Convert a `reqwest::Error` into a URL-redacted [`LlmError::Http`].
    #[must_use]
    pub fn from_reqwest(err: reqwest::Error) -> Self {
        let (kind, kind_label) = if err.is_timeout() {
            (HttpFailureKind::Timeout, "timeout")
        } else if err.is_connect() {
            (HttpFailureKind::Connect, "connect")
        } else {
            (HttpFailureKind::Transport, "transport")
        };
        Self::Http {
            kind,
            kind_label,
            message: err.without_url().to_string(),
        }
    }

    #[must_use]
    pub fn response_too_large(limit: usize) -> Self {
        Self::Http {
            kind: HttpFailureKind::BodyTooLarge { limit },
            kind_label: "response_too_large",
            message: format!("response body exceeded {limit} bytes limit"),
        }
    }

    #[must_use]
    pub const fn is_timeout(&self) -> bool {
        matches!(
            self,
            Self::Http {
                kind: HttpFailureKind::Timeout,
                ..
            }
        )
    }
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError>;
}
