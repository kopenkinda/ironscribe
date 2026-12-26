use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::provider::{
    CompletionRequest, CompletionResponse, GeneratedImage, ImageGenRequest, ImageGenerator,
    LlmError, LlmProvider, ProviderKind,
};

/// Deterministic in-memory LLM provider for tests.
pub struct MockLlmProvider {
    responses: Mutex<VecDeque<CompletionResponse>>,
    recorded: Mutex<Vec<CompletionRequest>>,
    image_responses: Mutex<VecDeque<Result<GeneratedImage, String>>>,
    recorded_images: Mutex<Vec<ImageGenRequest>>,
    kind: ProviderKind,
}

impl MockLlmProvider {
    #[must_use]
    pub fn new(responses: Vec<CompletionResponse>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::from(responses)),
            recorded: Mutex::new(Vec::new()),
            image_responses: Mutex::new(VecDeque::new()),
            recorded_images: Mutex::new(Vec::new()),
            kind: ProviderKind::OpenAiCompatible,
        }
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.responses.lock().expect("mock poisoned").len()
    }

    #[must_use]
    pub fn recorded_requests(&self) -> Vec<CompletionRequest> {
        self.recorded.lock().expect("mock poisoned").clone()
    }

    pub fn push_response(&self, response: CompletionResponse) {
        self.responses
            .lock()
            .expect("mock poisoned")
            .push_back(response);
    }

    pub fn push_image_ok(&self, image: GeneratedImage) {
        self.image_responses
            .lock()
            .expect("mock poisoned")
            .push_back(Ok(image));
    }

    pub fn push_image_err(&self, message: impl Into<String>) {
        self.image_responses
            .lock()
            .expect("mock poisoned")
            .push_back(Err(message.into()));
    }

    #[must_use]
    pub fn recorded_image_requests(&self) -> Vec<ImageGenRequest> {
        self.recorded_images.lock().expect("mock poisoned").clone()
    }
}

#[async_trait]
impl ImageGenerator for MockLlmProvider {
    async fn generate_image(&self, request: ImageGenRequest) -> Result<GeneratedImage, LlmError> {
        self.recorded_images
            .lock()
            .expect("mock poisoned")
            .push(request);
        match self
            .image_responses
            .lock()
            .expect("mock poisoned")
            .pop_front()
        {
            Some(Ok(img)) => Ok(img),
            Some(Err(msg)) => Err(LlmError::InvalidResponse(msg)),
            None => Err(LlmError::InvalidResponse(
                "MockLlmProvider: image response queue exhausted".into(),
            )),
        }
    }
}

#[async_trait]
impl LlmProvider for MockLlmProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.recorded.lock().expect("mock poisoned").push(request);

        self.responses
            .lock()
            .expect("mock poisoned")
            .pop_front()
            .ok_or_else(|| {
                LlmError::InvalidResponse("MockLlmProvider: response queue exhausted".into())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatMessage, LlmStage, ToolCall};

    fn text_response(text: &str) -> CompletionResponse {
        CompletionResponse {
            text: Some(text.to_string()),
            tool_calls: vec![],
            finish_reason: None,
            input_tokens: 1,
            output_tokens: 2,
            cached_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    fn request(model: &str, content: &str) -> CompletionRequest {
        CompletionRequest {
            model: model.to_string(),
            stage: LlmStage::DmResolve,
            chat_id: None,
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: content.to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
            }],
            tools: vec![],
            tool_choice: None,
            max_tokens: 256,
            reasoning_effort: None,
        }
    }

    #[tokio::test]
    async fn serves_queued_responses_in_order_and_records_requests() {
        let mock = MockLlmProvider::new(vec![
            text_response("first"),
            CompletionResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "roll_dice".to_string(),
                    arguments: serde_json::json!({"sides": 20}),
                    extra_content: None,
                }],
                finish_reason: None,
                input_tokens: 3,
                output_tokens: 4,
                cached_tokens: 0,
                reasoning_tokens: 0,
            },
        ]);

        let r1 = mock.complete(request("m", "a")).await.unwrap();
        let r2 = mock.complete(request("m", "b")).await.unwrap();

        assert_eq!(r1.text.as_deref(), Some("first"));
        assert_eq!(r2.tool_calls[0].name, "roll_dice");
        assert_eq!(mock.recorded_requests().len(), 2);
        assert_eq!(mock.remaining(), 0);
    }
}
