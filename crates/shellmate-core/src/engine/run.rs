//! The lifecycle of one request: resolve the conversation, try the providers in order, check the
//! suggestion, record the turn.

use super::attempt::{Attempt, Failure, TurnOptions};
use super::native::ToolMode;
use super::request::{Built, Convo};
use super::turn::{micros_since, Sent, Timing};
use super::{Action, Emit, Engine, Gathered, Outcome, ProviderSpec, Report};
use crate::conversation::{self, Active};
use crate::envelope::Envelope;
use crate::present::{Remark, Tone};
use crate::response;
use crate::sanitize;
use serde_json::json;
use shellmate_api::{Error, Result};
use std::time::Instant;

impl Engine {
    /// Run the action without incremental output.
    pub async fn run(&self, env: &Envelope) -> Result<Outcome> {
        self.run_streaming(env, &mut |_| {}).await
    }

    pub(super) fn new_conversation(
        &self,
        env: &Envelope,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> Result<Outcome> {
        let (Some(store), Some(session)) = (&self.store, env.session.as_deref()) else {
            return Err(Error::new(
                "conversation.unavailable",
                "there is no conversation to reset here",
            )
            .with_hint("conversations need the shell integration (`shellmate init`) and a store"));
        };
        conversation::start(store, session)?;
        let text = "Started a new conversation.";
        on_text(Emit::Text(&format!("{text}\n")));
        Ok(Outcome {
            text: text.into(),
            notes: Vec::new(),
            buffer: None,
            provider: String::new(),
            report: Report::default(),
        })
    }

    /// Run the action, calling `on_text` with display text (command blocks removed) as it arrives.
    ///
    /// Fallback to the next provider happens only while nothing has been shown: once text is out it
    /// cannot be retracted, so a failure after that point is final.
    pub async fn run_streaming(
        &self,
        env: &Envelope,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> Result<Outcome> {
        self.check_privacy()?;
        let action: Action = env.action.parse()?;
        if action == Action::NewConversation {
            return self.new_conversation(env, on_text);
        }
        self.require_a_provider()?;
        let run_started = Instant::now();
        let gathered = self.prefetch(env).await;
        let context_us = run_started.elapsed().as_micros() as u64;
        // The conversation stays locked for the whole turn, so two requests cannot interleave.
        let mut active = self.resolve_conversation(env, action)?;
        let convo = match &active {
            Some(a) => Convo::from_active(a),
            None => Convo::default(),
        };
        let rid = self.request_id();
        let ctx = json!({
            "session": env.session,
            "conversation": active.as_ref().map(|a| a.id.clone()),
            "request_id": rid,
        });
        self.audit_request_started(&ctx, env, &convo);
        let turn = TurnInput {
            action,
            env,
            convo: &convo,
            gathered: &gathered,
            rid,
            ctx,
            run_started,
            context_us,
            started: Instant::now(),
        };
        let mut last_error = None;
        for spec in &self.providers {
            match self.try_provider(spec, &turn, on_text).await? {
                Tried::FellBack(error) => last_error = Some(error),
                Tried::Answered(answered) => {
                    return self.finish_turn(spec, &turn, &mut active, answered).await
                }
            }
        }
        Err(self.all_providers_failed(last_error))
    }

    /// Ask one provider. A failure before anything was shown or run falls back to the next provider when
    /// the error allows it; any other failure is final.
    async fn try_provider(
        &self,
        spec: &ProviderSpec,
        turn: &TurnInput<'_>,
        on_text: &mut (dyn FnMut(Emit<'_>) + Send),
    ) -> Result<Tried> {
        let mut mode = self.tool_mode(spec, turn.action, true).await;
        loop {
            let mut built =
                self.build_request(turn.action, turn.env, spec, turn.convo, turn.gathered, mode)?;
            built.request.request_id = turn.rid.clone();
            let llm_started = Instant::now();
            let options = TurnOptions {
                // `generate` is command-only: the model's own words are not shown live (tool notices still are).
                show_text: turn.action != Action::Generate,
                tainted: built.tainted,
                cwd: &turn.env.cwd,
                buffer_ok: turn.action != Action::Explain,
            };
            let request = std::mem::take(&mut built.request);
            let failure = match self.attempt(spec, request, options, on_text).await {
                Ok(attempt) => {
                    return Ok(Tried::Answered(Box::new(Answered {
                        built,
                        attempt,
                        llm_started,
                    })))
                }
                Err(f) => f,
            };
            // The server said this model takes tools, and then refused a request that had them: it was wrong.
            // Nothing was shown or run, so ask again in text mode, and remember.
            if native_was_wrong(mode, &failure) {
                self.forget_native(spec);
                mode = ToolMode::TEXT;
                continue;
            }
            let fallback = !failure.produced && failure.error.allows_fallback();
            self.audit_call_failed(&turn.ctx, spec, &failure, llm_started, fallback);
            return if fallback {
                Ok(Tried::FellBack(failure.error))
            } else {
                Err(failure.error)
            };
        }
    }

    /// Turn a provider's answer into the outcome: check the suggestion, report, and record the turn.
    async fn finish_turn(
        &self,
        spec: &ProviderSpec,
        turn: &TurnInput<'_>,
        active: &mut Option<Active>,
        answered: Box<Answered>,
    ) -> Result<Outcome> {
        let Answered {
            built,
            attempt,
            llm_started,
        } = *answered;
        let action = turn.action;
        let llm_us = micros_since(llm_started);
        self.audit_call_ok(&turn.ctx, spec, &attempt, llm_started);
        let mut outcome = finish(action, &attempt.text, &spec.name)?;
        if outcome.buffer.is_none() && matches!(action, Action::Ask | Action::Generate) {
            outcome.buffer = attempt.to_buffer.clone();
        }
        let validate_started = Instant::now();
        self.add_check_notes(action, turn.env, &turn.ctx, &mut outcome)
            .await;
        let timing = Timing {
            context_us: turn.context_us,
            llm_us,
            validate_us: micros_since(validate_started),
            total_us: micros_since(turn.run_started),
        };
        let sent = Sent {
            level: built.level,
            omitted: built.omitted,
            user: built.user,
        };
        outcome.report = self.report(spec, &sent, turn.convo, active, &attempt, &timing);
        self.audit_turn_finished(&turn.ctx, sent.level, turn.started, &outcome);
        if sent.omitted > 0 {
            outcome.notes.push(Remark::labelled(
                Tone::Info,
                "note",
                format!(
                    "{} earlier turn(s) were not sent to {} (restricted to local models)",
                    sent.omitted, spec.name
                ),
            ));
        }
        self.save_turn(active, turn.env, spec, sent, attempt, &mut outcome);
        if let Some(n) = &self.store_note {
            outcome
                .notes
                .push(Remark::labelled(Tone::Warning, "note", n.clone()));
        }
        Ok(outcome)
    }

    fn require_a_provider(&self) -> Result<()> {
        if self.providers.is_empty() {
            return Err(Error::new(
                "config.no_provider",
                "shellmate isn't configured yet (no LLM provider)",
            )
            .with_hint("run `shellmate setup`, or choose a provider in the config (`shellmate config edit`)"));
        }
        Ok(())
    }

    /// The conversation this request continues (locked until the turn is saved), or `None` when the
    /// request is stateless.
    fn resolve_conversation(&self, env: &Envelope, action: Action) -> Result<Option<Active>> {
        match &self.store {
            Some(store) => conversation::resolve(
                store,
                env.session.as_deref(),
                self.cfg.conversation_mode(action),
                self.cfg.idle_timeout(action),
                self.host.clock.unix_secs(),
            ),
            None => Ok(None),
        }
    }

    /// Advisory notes about the suggested command, appended to the trailer. Only `ask` and `generate`
    /// suggest commands.
    async fn add_check_notes(
        &self,
        action: Action,
        env: &Envelope,
        ctx: &serde_json::Value,
        outcome: &mut Outcome,
    ) {
        if let (true, Some(cmd)) = (
            matches!(action, Action::Ask | Action::Generate),
            outcome.buffer.clone(),
        ) {
            for note in self
                .validate_suggestion(&env.buffer, &cmd, &env.shell, ctx)
                .await
            {
                outcome
                    .notes
                    .push(Remark::labelled(Tone::Warning, "check", note.0));
            }
        }
    }

    /// Every provider failed in a way that allows a fallback: report the last error.
    fn all_providers_failed(&self, last: Option<Error>) -> Error {
        let mut e = last.expect("at least one provider was tried");
        if self.providers.len() > 1 {
            e.message = format!(
                "all {} providers failed; last: {}",
                self.providers.len(),
                e.message
            );
        }
        e
    }
}

fn finish(action: Action, text: &str, provider: &str) -> Result<Outcome> {
    let answer = response::parse(text);
    let mut notes = Vec::new();
    let mut buffer = None;
    match action {
        Action::Explain | Action::NewConversation => {}
        Action::Ask | Action::Generate => {
            buffer = answer.commands.first().cloned();
            // `generate` is command-only: whatever else the model wrote is not shown when there is a command.
            if action == Action::Ask && answer.commands.len() > 1 {
                let options = answer.commands[1..]
                    .iter()
                    .map(|c| sanitize::escape(c))
                    .collect();
                notes.push(
                    Remark::new(Tone::Info, format!("{}:", response::OTHER_OPTIONS_LABEL))
                        .with_items(options),
                );
            }
        }
    }
    if answer.rejected > 0 {
        notes.push(Remark::new(
            Tone::Warning,
            format!(
                "(dropped {} suggestion(s) containing control characters)",
                answer.rejected
            ),
        ));
    }
    if answer.prose.is_empty() && buffer.is_none() && notes.is_empty() {
        return Err(
            Error::new("answer.empty", "the model returned an empty answer")
                .with_hint("try again, or use a different model"),
        );
    }
    let text = if action == Action::Generate && buffer.is_some() {
        String::new()
    } else {
        answer.prose
    };
    Ok(Outcome {
        text,
        notes,
        buffer,
        provider: provider.to_string(),
        report: Report::default(),
    })
}

/// What one request carries to each provider it tries.
struct TurnInput<'a> {
    action: Action,
    env: &'a Envelope,
    convo: &'a Convo,
    gathered: &'a Gathered,
    rid: String,
    /// The audit context of the request.
    ctx: serde_json::Value,
    run_started: Instant,
    /// How long gathering context took.
    context_us: u64,
    /// When the providers started to be tried.
    started: Instant,
}

/// A provider's answer and what was sent to get it.
struct Answered {
    built: Built,
    attempt: Attempt,
    llm_started: Instant,
}

enum Tried {
    Answered(Box<Answered>),
    /// The provider failed before anything was shown or run, in a way that lets the next one try.
    FellBack(Error),
}

/// A model the server said takes tools refused a request that had them, before anything was shown or run.
fn native_was_wrong(mode: ToolMode, failure: &Failure) -> bool {
    mode.native && mode.learned && !failure.produced && failure.error.code == "provider.bad_request"
}
