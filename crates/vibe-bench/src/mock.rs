//! Loopback SSE mock provider — the bench-side port of the `MockServer`
//! pattern from `crates/vibe-harness/tests/{session,compaction,safety}.rs`
//! (those are test-local and not importable from a sibling crate, so the
//! same wire behavior is reproduced here with a scriptable streaming shape).
//!
//! One OS-assigned port, one request per connection. Requests are answered
//! as `text/event-stream` completions the harness SSE parser consumes
//! incrementally, write by write, so first-token latency measures the real
//! streaming path (HTTP connect → request → first delta event emitted).
//!
//! Script selection per request:
//! - compaction summarize requests (system prompt contains
//!   `# VibeCode3 compaction summary`) get the summarize script;
//! - otherwise the [`ScriptPlan`] decides, which keeps a tool-call session
//!   self-correcting (a follow-up completion after tool results is detected
//!   from the trailing `tool` role message instead of a consumed queue).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const SUMMARIZE_MARKER: &str = "# VibeCode3 compaction summary";

/// One scripted tool call: (id, name, arguments-as-JSON-text).
#[derive(Clone, Debug)]
pub struct MockToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// The streaming shape of one assistant completion.
#[derive(Clone, Debug)]
pub struct TurnScript {
    /// Hold before the first SSE byte (simulated provider time-to-first-byte).
    pub first_byte_delay_ms: u64,
    /// Hold between SSE chunk writes (simulated provider inter-chunk time).
    pub inter_chunk_delay_ms: u64,
    /// `reasoning_content` deltas, each `reasoning_chunk_chars` long.
    pub reasoning_chunks: usize,
    pub reasoning_chunk_chars: usize,
    /// `content` deltas, each `text_chunk_chars` long.
    pub text_chunks: usize,
    pub text_chunk_chars: usize,
    pub tool_calls: Vec<MockToolCall>,
}

impl TurnScript {
    pub fn text(chunks: usize, chunk_chars: usize) -> Self {
        Self {
            first_byte_delay_ms: 0,
            inter_chunk_delay_ms: 0,
            reasoning_chunks: 0,
            reasoning_chunk_chars: 0,
            text_chunks: chunks,
            text_chunk_chars: chunk_chars,
            tool_calls: Vec::new(),
        }
    }

    pub fn reasoning(
        reasoning_chunks: usize,
        reasoning_chunk_chars: usize,
        text_chunks: usize,
    ) -> Self {
        let mut script = Self::text(text_chunks, 48);
        script.reasoning_chunks = reasoning_chunks;
        script.reasoning_chunk_chars = reasoning_chunk_chars;
        script
    }

    pub fn tool_calls(calls: Vec<MockToolCall>) -> Self {
        Self {
            first_byte_delay_ms: 0,
            inter_chunk_delay_ms: 0,
            reasoning_chunks: 0,
            reasoning_chunk_chars: 0,
            text_chunks: 0,
            text_chunk_chars: 0,
            tool_calls: calls,
        }
    }

    pub fn with_delays(mut self, first_byte_ms: u64, inter_chunk_ms: u64) -> Self {
        self.first_byte_delay_ms = first_byte_ms;
        self.inter_chunk_delay_ms = inter_chunk_ms;
        self
    }

    /// The SSE events of this completion, in wire order.
    fn render_events(&self) -> Vec<String> {
        let mut events = Vec::new();
        for chunk in 0..self.reasoning_chunks {
            let text = "r".repeat(self.reasoning_chunk_chars.max(1));
            let _ = chunk;
            events.push(sse(json!({
                "choices": [{"delta": {"reasoning_content": text}}]
            })));
        }
        for _ in 0..self.text_chunks {
            events.push(sse(json!({
                "choices": [{"delta": {"content": "x".repeat(self.text_chunk_chars.max(1))}}]
            })));
        }
        for (index, call) in self.tool_calls.iter().enumerate() {
            events.push(sse(json!({
                "choices": [{"delta": {"role": "assistant", "tool_calls": [
                    {"index": index, "id": call.id, "type": "function",
                     "function": {"name": call.name, "arguments": call.arguments}}
                ]}}]
            })));
        }
        let finish = if self.tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        events.push(sse(json!({
            "choices": [{"delta": {}, "finish_reason": finish}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 50}
        })));
        events.push("data: [DONE]\n\n".into());
        events
    }
}

/// Which script answers a (non-summarize) request.
#[derive(Clone)]
pub enum ScriptPlan {
    /// Every request gets this script (reasoning/text-only sessions).
    Always(TurnScript),
    /// First completion of a turn answers with `tool`, the follow-up after
    /// the tool results answers with `reply` — detected from the trailing
    /// `tool`-role message, so the plan survives any request recount.
    ToolThenReply { tool: TurnScript, reply: TurnScript },
}

impl ScriptPlan {
    /// Apply simulated provider pacing to every script in the plan.
    pub fn with_delays(self, first_byte_ms: u64, inter_chunk_ms: u64) -> Self {
        match self {
            ScriptPlan::Always(script) => {
                ScriptPlan::Always(script.with_delays(first_byte_ms, inter_chunk_ms))
            }
            ScriptPlan::ToolThenReply { tool, reply } => ScriptPlan::ToolThenReply {
                tool: tool.with_delays(first_byte_ms, inter_chunk_ms),
                reply: reply.with_delays(first_byte_ms, inter_chunk_ms),
            },
        }
    }
}

fn sse(value: Value) -> String {
    format!("data: {value}\n\n")
}

/// Unit-testable selection rule shared with the serve loop.
fn pick_script<'a>(plan: &'a ScriptPlan, body: &Value) -> &'a TurnScript {
    let trailing_tool_role = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.last())
        .map(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .unwrap_or(false);
    match plan {
        ScriptPlan::Always(script) => script,
        ScriptPlan::ToolThenReply { tool, reply } => {
            if trailing_tool_role {
                reply
            } else {
                tool
            }
        }
    }
}

pub struct MockProvider {
    pub base_url: String,
    normal_count: Arc<AtomicUsize>,
    summarize_count: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MockProvider {
    /// Bind the loopback listener. `plan` answers normal completions;
    /// `summarize` answers compaction summarize requests.
    pub async fn start(plan: ScriptPlan, summarize: TurnScript) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock provider");
        let port = listener.local_addr().expect("mock provider port").port();
        let normal_count = Arc::new(AtomicUsize::new(0));
        let summarize_count = Arc::new(AtomicUsize::new(0));
        let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let server_normal = Arc::clone(&normal_count);
        let server_summarize = Arc::clone(&summarize_count);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = listener.accept() => result,
                };
                let Ok((mut socket, _)) = accepted else { break };
                let plan = plan.clone();
                let summarize = summarize.clone();
                let normal_count = Arc::clone(&server_normal);
                let summarize_count = Arc::clone(&server_summarize);
                tokio::spawn(async move {
                    if let Some(body) = read_request(&mut socket).await {
                        serve_completion(
                            &mut socket,
                            &body,
                            &plan,
                            &summarize,
                            &normal_count,
                            &summarize_count,
                        )
                        .await;
                    }
                });
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            normal_count,
            summarize_count,
            shutdown: Some(shutdown),
        }
    }

    pub fn normal_count(&self) -> usize {
        self.normal_count.load(Ordering::SeqCst)
    }

    pub fn summarize_count(&self) -> usize {
        self.summarize_count.load(Ordering::SeqCst)
    }
    pub fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Read one HTTP request head plus its Content-Length body (the harness
/// always posts JSON; SSE responses are written back on the same socket).
async fn read_request(socket: &mut TcpStream) -> Option<Value> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 16_384];
    loop {
        let read = socket.read(&mut temp).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 16_000_000 {
            break;
        }
    }
    let header_end = buffer.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = header_text
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = socket.read(&mut temp).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
    }
    let body_bytes = &buffer[header_end..(header_end + content_length).min(buffer.len())];
    serde_json::from_slice::<Value>(body_bytes).ok()
}

async fn serve_completion(
    socket: &mut TcpStream,
    body: &Value,
    plan: &ScriptPlan,
    summarize: &TurnScript,
    normal_count: &AtomicUsize,
    summarize_count: &AtomicUsize,
) {
    let system = body
        .pointer("/messages/0/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let script = if system.contains(SUMMARIZE_MARKER) {
        summarize_count.fetch_add(1, Ordering::SeqCst);
        summarize
    } else {
        normal_count.fetch_add(1, Ordering::SeqCst);
        pick_script(plan, body)
    };
    if script.first_byte_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(script.first_byte_delay_ms)).await;
    }
    // Response preamble first (the harness's streaming client waits for
    // the status line before parsing SSE frames).
    let _ = socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .await;
    let events = script.render_events();
    for (index, event) in events.iter().enumerate() {
        let _ = socket.write_all(event.as_bytes()).await;
        let _ = socket.flush().await;
        if index + 1 < events.len() && script.inter_chunk_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(script.inter_chunk_delay_ms)).await;
        }
    }
    let _ = socket.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_call(id: &str) -> MockToolCall {
        MockToolCall {
            id: id.into(),
            name: "run_shell".into(),
            arguments: "{\"command\":\"echo hi\"}".into(),
        }
    }

    #[test]
    fn plain_script_finishes_with_stop_and_no_tool_calls() {
        let events = TurnScript::text(2, 10).render_events();
        assert_eq!(events.len(), 2 + 2); // text + finish + [DONE]
        assert!(events[0].contains("\"content\""));
        assert!(events[2].contains("\"finish_reason\":\"stop\""));
        assert!(events[3].contains("[DONE]"));
    }

    #[test]
    fn reasoning_script_leads_with_reasoning_deltas() {
        let events = TurnScript::reasoning(3, 8, 1).render_events();
        assert!(events[0].contains("\"reasoning_content\""));
        assert!(events[3].contains("\"content\""));
    }

    #[test]
    fn tool_script_finishes_with_tool_calls_reason() {
        let events = TurnScript::tool_calls(vec![tool_call("c1")]).render_events();
        assert_eq!(events.len(), 3); // tool delta + finish + [DONE]
        assert!(events[0].contains("\"tool_calls\""));
        assert!(events[0].contains("run_shell"));
        assert!(events[1].contains("\"finish_reason\":\"tool_calls\""));
    }

    #[test]
    fn plan_picks_reply_after_a_trailing_tool_result() {
        let plan = ScriptPlan::ToolThenReply {
            tool: TurnScript::tool_calls(vec![tool_call("c1")]),
            reply: TurnScript::text(1, 5),
        };
        let fresh = json!({"messages": [{"role": "system"}, {"role": "user"}]});
        let after_tool = json!({"messages": [
            {"role": "user"}, {"role": "assistant"}, {"role": "tool"}
        ]});
        assert!(pick_script(&plan, &fresh).tool_calls.len() == 1);
        assert!(pick_script(&plan, &after_tool).text_chunks == 1);
    }

    #[test]
    fn always_plan_ignores_the_trailing_role() {
        let plan = ScriptPlan::Always(TurnScript::reasoning(2, 4, 2));
        let body = json!({"messages": [{"role": "tool"}]});
        assert_eq!(pick_script(&plan, &body).reasoning_chunks, 2);
    }

    /// End-to-end: the serve loop answers a real HTTP POST with the
    /// scripted SSE stream, counts it, and routes summarize requests to
    /// the summarize script. This pins the wire behavior the whole suite
    /// depends on (same loopback shape as the harness integration tests).
    #[tokio::test]
    async fn serve_loop_streams_scripted_sse_and_counts() {
        let mut mock = MockProvider::start(
            ScriptPlan::Always(TurnScript::text(2, 5)),
            TurnScript::text(1, 3),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/chat/completions", mock.base_url);

        let normal_body = json!({"messages": [
            {"role": "system", "content": "you are a bench"},
            {"role": "user", "content": "hi"}
        ]});
        let response = client
            .post(&url)
            .json(&normal_body)
            .send()
            .await
            .expect("request");
        let text = response.text().await.expect("body");
        assert_eq!(mock.normal_count(), 1);
        assert_eq!(mock.summarize_count(), 0);
        assert_eq!(text.matches("data: ").count(), 4); // 2 text + finish + DONE
        assert!(text.contains("xxxxx"));

        let summarize_body = json!({"messages": [
            {"role": "system", "content": "# VibeCode3 compaction summary\nYou are summarizing…"},
            {"role": "user", "content": "Summarize the following earlier conversation:\n\n…"}
        ]});
        let _ = client
            .post(&url)
            .json(&summarize_body)
            .send()
            .await
            .expect("summarize request");
        assert_eq!(mock.normal_count(), 1);
        assert_eq!(mock.summarize_count(), 1);

        mock.stop();
    }
}
