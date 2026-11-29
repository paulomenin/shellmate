//! One provider's turn: stream the answer and, while the model asks for tools, run them and ask again.

use super::terminals::ProviderTerminal;
use super::tool_calls::{invalid_native_call, ToolDecision, ToolRun};
use super::{Emit, Engine, ProviderSpec};
use crate::config::Trust;
use crate::conversation::{Kind, Stored};
use crate::response;
use crate::tools::ToolCall;
use shellmate_api::{
    ChatRequest, Error, Message, Next, Role, StreamEvent, ToolChoice, ToolRequest, Usage,
};
use std::time::Instant;

/// How the turn is run, the same for every provider that is tried.
pub(super) struct TurnOptions<'a> {
    /// Show the model's own words as they arrive (`generate` does not).
    pub(super) show_text: bool,
    /// The request carries text written by others.
    pub(super) tainted: bool,
    pub(super) cwd: &'a Option<String>,
    /// A command may be sent to the input line (not for `explain`).
    pub(super) buffer_ok: bool,
}

impl Engine {
    /// One provider's turn: stream the answer, and while the model asks for tools, run them (through
    /// the classifier and the policy) and ask again.
    pub(super) async fn attempt(
        &self,
        spec: &ProviderSpec,
        mut request: ChatRequest,
        turn: TurnOptions<'_>,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> std::result::Result<Attempt, Failure> {
        let TurnOptions {
            show_text,
            mut tainted,
            cwd,
            buffer_ok,
        } = turn;
        let max_rounds = self.cfg.conversation.max_tool_rounds;
        let mut state = TurnState::new(show_text);
        // Secrets fetched on first use (`cmd:`): a failure here is a configuration error, and nothing has
        // been sent or shown yet.
        spec.provider.prepare().await.map_err(|error| Failure {
            error,
            produced: false,
        })?;
        loop {
            let last_round = state.rounds >= max_rounds;
            // the last round answers in words, so a model that keeps calling tools still ends the turn
            if last_round && !request.tools.is_empty() {
                request.tool_choice = ToolChoice::None;
            }
            let round = self.read_round(spec, &request, &mut state, on_text).await?;
            let Some(pending) = self.pending_call(&round, last_round) else {
                return Ok(state.finish(round.full));
            };
            state.rounds += 1;
            // a tool is about to run (or be refused) for this turn, so another provider may not redo it
            state.produced = true;
            let run = match &pending {
                Ok(body) => {
                    self.run_tool(body, cwd.as_deref(), tainted, &destination(spec), buffer_ok)
                        .await
                }
                Err(why) => invalid_native_call(why),
            };
            tainted |= run.untrusted;
            let result = state.record_run(&pending, run, on_text);
            let kept = record_exchange(&mut request, &round, &pending, &result);
            state.stored.push(Stored {
                role: Role::Assistant,
                kind: Kind::ToolCall,
                content: kept,
            });
            state.stored.push(Stored {
                role: Role::User,
                kind: Kind::ToolResult,
                content: result,
            });
        }
    }

    /// Send the request and read one streamed answer, showing its text as it arrives.
    async fn read_round(
        &self,
        spec: &ProviderSpec,
        request: &ChatRequest,
        state: &mut TurnState,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> std::result::Result<Round, Failure> {
        let terminal = ProviderTerminal(spec.provider.as_ref());
        let mut stream = Next::new(&self.layers, &terminal)
            .run(request.clone())
            .await
            .map_err(|error| Failure {
                error,
                produced: state.produced,
            })?;
        let mut round = Round::default();
        loop {
            match stream.next().await {
                Some(Ok(StreamEvent::Text(t))) => state.text(&mut round, &t, on_text),
                Some(Ok(StreamEvent::ToolCall(call))) => round.native_calls.push(call),
                Some(Ok(StreamEvent::Usage(u))) => state.add_usage(u),
                Some(Ok(StreamEvent::Done { .. })) | None => break,
                Some(Err(e)) => {
                    return Err(Failure {
                        error: Error::from(e),
                        produced: state.produced || round.has_output(),
                    });
                }
            }
        }
        let tail = round.filter.finish();
        state.show(&tail, on_text);
        Ok(round)
    }

    /// The call to run: one the provider carried natively, or one written in the text. Either way it is the
    /// same line from here on, so it meets the same parser, classifier and approval. None on the last round.
    fn pending_call(&self, round: &Round, last_round: bool) -> Option<Result<String, String>> {
        if last_round {
            return None;
        }
        if let Some(call) = round.native_calls.first() {
            return Some(self.native_line(call));
        }
        response::parse(&round.full)
            .tool_calls
            .first()
            .map(|b| Ok(b.clone()))
    }
}

/// Where a tool result goes, as told in the approval prompt.
fn destination(spec: &ProviderSpec) -> String {
    let place = if spec.trust == Trust::Local {
        "local"
    } else {
        "remote, after redaction"
    };
    format!("`{}` ({place})", spec.name)
}

/// Add the call and its result to the request, and return the text form the conversation keeps.
///
/// What the conversation keeps is always the text form, so a turn can be replayed to any model, in either
/// mode. What the provider is sent back is the form it speaks.
fn record_exchange(
    request: &mut ChatRequest,
    round: &Round,
    pending: &Result<String, String>,
    result: &str,
) -> String {
    if round.native_calls.is_empty() {
        request
            .messages
            .push(Message::assistant(round.full.clone()));
        request.messages.push(Message::user(result.to_string()));
        return round.full.clone();
    }
    push_native_results(request, round, result);
    let line = match pending {
        Ok(body) => body.clone(),
        Err(_) => {
            let call = &round.native_calls[0];
            format!(
                "{} {}",
                call.name,
                call.arguments.replace(['\n', '\r'], " ")
            )
        }
    };
    let said = if round.full.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n", round.full.trim_end())
    };
    format!("{said}```{}\n{line}\n```", crate::response::TOOL_LABEL)
}

/// Answer every native call, or the provider refuses the next request; only the first one runs.
fn push_native_results(request: &mut ChatRequest, round: &Round, result: &str) {
    request.messages.push(Message::assistant_calling(
        round.full.clone(),
        round.native_calls.clone(),
    ));
    for (i, call) in round.native_calls.iter().enumerate() {
        let content = if i == 0 {
            result.to_string()
        } else {
            "Not run: only one tool call is handled at a time. Ask again if you still need it."
                .to_string()
        };
        request
            .messages
            .push(Message::tool_result(call.id.clone(), content));
    }
}

/// What one streamed answer carried.
#[derive(Default)]
struct Round {
    /// The raw answer text.
    full: String,
    native_calls: Vec<ToolRequest>,
    /// What of the text is shown (tool blocks are not).
    filter: response::DisplayFilter,
}

impl Round {
    fn has_output(&self) -> bool {
        !self.full.is_empty() || !self.native_calls.is_empty()
    }
}

/// What a turn has gathered so far, across its rounds.
struct TurnState {
    show_text: bool,
    started: Instant,
    rounds: usize,
    /// Something reached the user or ran.
    produced: bool,
    at_line_start: bool,
    stored: Vec<Stored>,
    to_buffer: Option<String>,
    tools_used: Vec<(String, ToolDecision)>,
    usage: Option<Usage>,
    first_token_ms: Option<u64>,
    first_token_us: Option<u64>,
}

impl TurnState {
    fn new(show_text: bool) -> Self {
        Self {
            show_text,
            started: Instant::now(),
            rounds: 0,
            produced: false,
            at_line_start: true,
            stored: Vec::new(),
            to_buffer: None,
            tools_used: Vec::new(),
            usage: None,
            first_token_ms: None,
            first_token_us: None,
        }
    }

    /// A piece of answer text arrived.
    fn text(&mut self, round: &mut Round, t: &str, on_text: &mut (dyn FnMut(Emit<'_>) + Send)) {
        if self.first_token_ms.is_none() && !t.is_empty() {
            self.first_token_ms = Some(self.started.elapsed().as_millis() as u64);
            self.first_token_us = Some(self.started.elapsed().as_micros() as u64);
        }
        round.full.push_str(t);
        let shown = round.filter.push(t);
        self.show(&shown, on_text);
    }

    fn show(&mut self, text: &str, on_text: &mut (dyn FnMut(Emit<'_>) + Send)) {
        if self.show_text && !text.is_empty() {
            self.at_line_start = text.ends_with('\n');
            on_text(Emit::Text(text));
        }
    }

    fn add_usage(&mut self, u: Usage) {
        let sum = self.usage.unwrap_or_default();
        self.usage = Some(Usage {
            input_tokens: sum.input_tokens + u.input_tokens,
            output_tokens: sum.output_tokens + u.output_tokens,
        });
    }

    /// Note a tool run, show its notice, and return what the model gets back.
    fn record_run(
        &mut self,
        pending: &Result<String, String>,
        run: ToolRun,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> String {
        let ToolRun {
            mut notice,
            result,
            decision,
            to_buffer,
            ..
        } = run;
        if to_buffer.is_some() {
            self.to_buffer = to_buffer;
        }
        let shown = pending
            .as_ref()
            .ok()
            .and_then(|body| ToolCall::parse(body).ok())
            .map(|c| c.display())
            .unwrap_or_else(|| "invalid".into());
        self.tools_used.push((shown, decision));
        notice.gap = !self.at_line_start;
        on_text(Emit::Notice(&notice));
        self.at_line_start = true;
        result
    }

    fn finish(self, text: String) -> Attempt {
        Attempt {
            text,
            stored: self.stored,
            usage: self.usage,
            tools: self.tools_used,
            to_buffer: self.to_buffer,
            first_token_ms: self.first_token_ms,
            first_token_us: self.first_token_us,
        }
    }
}

pub(super) struct Attempt {
    /// The final answer text (command blocks included).
    pub(super) text: String,
    /// Tool calls and results of this turn, in order.
    pub(super) stored: Vec<Stored>,
    pub(super) usage: Option<Usage>,
    /// (tool call as shown, allowed)
    pub(super) tools: Vec<(String, ToolDecision)>,
    /// A command the user chose to run themselves (`b` at the approval prompt).
    pub(super) to_buffer: Option<String>,
    pub(super) first_token_ms: Option<u64>,
    pub(super) first_token_us: Option<u64>,
}

pub(super) struct Failure {
    pub(super) error: Error,
    /// Something already reached the user or ran, so trying another provider is not allowed.
    pub(super) produced: bool,
}
