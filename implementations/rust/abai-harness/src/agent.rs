//! The agent: a model in a loop with the harness's tools.
//!
//! A step starts with something for the agent to look at (a wake from the
//! program, or a line from the user) and ends when the model stops asking
//! for tools. Nothing is put into a step in progress.

use std::time::Instant;

use abai_stub::content::Content;
use abai_stub::manifest::{Manifest, Mode};
use serde_json::Value;

use crate::core::{Core, Options};
use crate::embedded::{Front, RunEnd, Wake};
use crate::model::{Message, Model, ModelError, Picture, Request, Stop, ToolResult, ToolSpec};
use crate::picture::{MAX_AT_ONCE, MAX_KEPT, Pictures};
use crate::prompt::{self, Form};
use crate::tools;

/// The most requests to the model in one step.
pub const MAX_ROUNDS: usize = 40;
/// The most transcript lines a wake shows.
const WAKE_LINES: usize = 40;
/// The most entries the conversation keeps. Past it the oldest whole
/// steps are forgotten: the cells and the transcript are the record, not
/// the conversation.
pub const MAX_MESSAGES: usize = 400;
/// How many times the provider may refuse a request for its pictures
/// before no more are shown in the session. One refusal may be one bad
/// file; a second says the model takes none.
const PICTURE_REFUSALS: u32 = 2;
/// What the agent is told of a picture once that has happened.
const NO_PICTURES: &str =
    "the model's provider refused pictures earlier, and none is shown in this session";

/// The harness's own agent.
pub struct Agent {
    model: Box<dyn Model>,
    system: String,
    tools: Vec<ToolSpec>,
    conversation: Vec<Message>,
    /// Where each step still in the conversation begins.
    steps: Vec<usize>,
    /// Whether the model has answered at least once.
    reached: bool,
    /// The number of the first transcript line the agent has not been shown.
    shown: u64,
    /// How many requests the provider refused for the pictures in them:
    /// each was accepted once sent again without.
    picture_refusals: u32,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("model", &self.model.name())
            .field("messages", &self.conversation.len())
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// An agent for a program, on a model, told the harness's options.
    pub fn new(
        model: Box<dyn Model>,
        manifest: &Manifest,
        content: &Content,
        mode: Mode,
        options: &Options,
    ) -> Self {
        Self {
            model,
            system: prompt::compose_with(manifest, content, mode, Form::Session, options),
            tools: tools::offered(
                mode,
                tools::network_expected(manifest, &|name| std::env::var(name).ok()),
            ),
            conversation: Vec::new(),
            steps: Vec::new(),
            reached: false,
            shown: 0,
            picture_refusals: 0,
        }
    }

    /// The conversation so far.
    pub fn conversation(&self) -> &[Message] {
        &self.conversation
    }

    fn wake_text(&mut self, core: &Core, wake: &Wake) -> String {
        let mut text = wake_message(core, wake);
        text.push_str(&news_since(core, &mut self.shown));
        text
    }

    fn say(core: &mut Core, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        core.transcript.push(format!("agent: {}", text.trim()));
        if let Some(channel) = core.channel() {
            channel.say(text);
        }
    }

    /// What collects the pictures of one act: up to `room` files are
    /// read, or none once the provider has refused them too often.
    fn pictures(&self, room: usize) -> Pictures {
        if self.picture_refusals >= PICTURE_REFUSALS {
            Pictures::closed(NO_PICTURES)
        } else {
            Pictures::with_room(room)
        }
    }

    /// The pictures that come with a wake (contract section 5): the
    /// marked fields of a decision's context, and those of the events
    /// that woke the agent.
    fn wake_pictures(&self, core: &mut Core, wake: &Wake) -> Pictures {
        let mut pictures = self.pictures(MAX_AT_ONCE);
        match wake {
            Wake::Decision { name, context, .. } => {
                let marked: Vec<String> = core
                    .manifest()
                    .decision(name)
                    .map(|decision| {
                        decision
                            .context
                            .0
                            .iter()
                            .filter(|(_, field)| field.is_picture())
                            .map(|(field, _)| field.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                for field in marked {
                    pictures.look(
                        format!("decision {name}, field {field}"),
                        context.get(&field),
                    );
                }
            }
            Wake::Attention { .. } => {
                // the newest are shown; an older one is said, with its path
                let held = core.take_wake_pictures();
                let older = held.len().saturating_sub(MAX_AT_ONCE);
                for (at, (label, path)) in held.into_iter().enumerate() {
                    let path = Value::String(path);
                    if at < older {
                        pictures.pass(label, Some(&path));
                    } else {
                        pictures.look(label, Some(&path));
                    }
                }
            }
            Wake::Turn { .. } | Wake::Install => {}
        }
        pictures
    }

    /// Whether the conversation holds a picture.
    fn holds_pictures(&self) -> bool {
        self.conversation
            .iter()
            .any(|entry| matches!(entry, Message::Pictures(pictures) if !pictures.is_empty()))
    }

    /// Put pictures into the conversation, after the entry they came
    /// with, and let the oldest go: every request sends the whole
    /// conversation, so it holds `MAX_KEPT` pictures at most. Entries go
    /// whole, the newest first to stay, and one that goes leaves a line
    /// naming its files in its place.
    fn show(&mut self, pictures: Vec<Picture>) {
        if pictures.is_empty() {
            return;
        }
        self.conversation.push(Message::Pictures(pictures));
        let mut kept = 0;
        for entry in self.conversation.iter_mut().rev() {
            let Message::Pictures(pictures) = entry else {
                continue;
            };
            if kept + pictures.len() <= MAX_KEPT {
                kept += pictures.len();
            } else {
                // nothing older stays either
                kept = MAX_KEPT;
                *entry = gone(pictures, "older pictures leave your view");
            }
        }
    }

    /// Put the conversation back as it was before its pictures were
    /// taken out for a second try that did not settle anything.
    fn put_back(&mut self, refused: &mut Option<Vec<Message>>) {
        if let Some(conversation) = refused.take() {
            self.conversation = conversation;
        }
    }

    /// Take every picture out of the conversation, leaving the lines.
    fn take_pictures_out(&mut self, why: &str) {
        for entry in &mut self.conversation {
            if let Message::Pictures(pictures) = entry {
                *entry = gone(pictures, why);
            }
        }
    }

    /// Forget the oldest steps, keeping the newest `keep` of them.
    fn forget_oldest(&mut self, keep: usize) {
        if self.steps.len() <= keep {
            return;
        }
        if keep == 0 {
            self.conversation.clear();
            self.steps.clear();
            return;
        }
        let cut = self.steps[self.steps.len() - keep];
        self.conversation.drain(..cut);
        self.steps = self.steps[self.steps.len() - keep..]
            .iter()
            .map(|start| start - cut)
            .collect();
    }

    /// One step: `input` goes to the model, with the pictures that came
    /// with it, and its tool calls are run until it stops asking for any.
    fn step(
        &mut self,
        core: &mut Core,
        mut input: String,
        with: Pictures,
        deadline: Option<Instant>,
    ) -> RunEnd {
        while self.conversation.len() > MAX_MESSAGES && self.steps.len() > 1 {
            self.forget_oldest(self.steps.len() - 1);
        }
        // everything this step adds comes after `start`, so a step that
        // fails can be taken back whole
        let start = self.conversation.len();
        self.steps.push(start);
        note(core, &with);
        input.push_str(&with.lines());
        self.conversation.push(Message::User(input));
        self.show(with.into_shown());
        self.model.cancel_with(core.cancel());
        // the conversation as it was when the provider refused it with
        // pictures in it, while it is being sent again without them
        let mut refused: Option<Vec<Message>> = None;
        for _ in 0..MAX_ROUNDS {
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                self.put_back(&mut refused);
                core.transcript.push("# the step's time is up");
                Self::say(core, "(the time for this step is up)");
                return RunEnd::Done;
            }
            let carried = self.holds_pictures();
            let request = Request {
                system: &self.system,
                tools: &self.tools,
                messages: &self.conversation,
                limit: left,
            };
            let reply = match self.model.complete(&request) {
                Ok(reply) => {
                    if refused.is_some() && reply.stop == Stop::Refusal {
                        // a reply the provider declined says nothing of
                        // the pictures: they are put back, and the step
                        // is taken back below
                        self.put_back(&mut refused);
                    } else if refused.take().is_some() {
                        // accepted without them: the pictures were why
                        self.picture_refusals += 1;
                        if self.picture_refusals >= PICTURE_REFUSALS {
                            core.transcript.push(
                                "# model: the provider refuses pictures: no more are shown in this session",
                            );
                        }
                    } else if carried {
                        // a request with pictures was taken: an earlier
                        // refusal was of one picture, not of pictures
                        self.picture_refusals = 0;
                    }
                    reply
                }
                // a request the provider will not take for what is in it,
                // with pictures in it: they are taken out and it is sent
                // once more. A model that takes no pictures is still a
                // model.
                Err(ModelError::Rejected { status, message })
                    if refused.is_none() && carried && about_content(status) =>
                {
                    core.transcript.push(format!(
                        "# model: the provider refused a request that carried pictures ({status}: {message}); it is sent again without them"
                    ));
                    refused = Some(self.conversation.clone());
                    self.take_pictures_out(
                        "the model's provider refused the request that carried it",
                    );
                    continue;
                }
                Err(error) => {
                    // the request without the pictures did not go through
                    // either: nothing shows they were why, and the
                    // conversation is as it was
                    if refused.is_some() {
                        self.put_back(&mut refused);
                        core.transcript.push(if matches!(error, ModelError::Rejected { .. }) {
                            "# model: it was refused without the pictures too; they are put back"
                        } else {
                            "# model: the request without the pictures failed; they are put back"
                        });
                    }
                    match error {
                        // the harness is ending: the step is taken back,
                        // and the loop that runs this front end sees the
                        // stop next
                        ModelError::Cancelled => {
                            core.transcript
                                .push("# the model request was cut off: the harness is ending");
                            self.conversation.truncate(start);
                            self.steps.pop();
                            return RunEnd::Cut;
                        }
                        // a model that never answered, or cannot be
                        // reached, is a harness without a model: it
                        // detaches (a provider's failure inside an answer
                        // is a model that answered: it ends the step,
                        // below)
                        error
                            if matches!(error, ModelError::Unreachable(_))
                                || (!self.reached && !matches!(error, ModelError::Failed(_))) =>
                        {
                            return RunEnd::Unreachable(error.to_string());
                        }
                        // a later failure ends this step alone, and the
                        // step is taken back so the next one starts from
                        // a sound history
                        error => {
                            core.transcript.push(format!("# model: {error}"));
                            Self::say(core, &format!("({error})"));
                            self.conversation.truncate(start);
                            self.steps.pop();
                            if matches!(error, ModelError::Rejected { .. }) {
                                // a request the provider will not take is
                                // most often a conversation grown past
                                // what it reads
                                let keep = self.steps.len() / 2;
                                self.forget_oldest(keep);
                                core.transcript
                                    .push("# the agent forgot the older half of its conversation");
                            }
                            return RunEnd::Done;
                        }
                    }
                }
            };
            self.reached = true;
            core.spent(reply.usage.input + reply.usage.output);
            match reply.stop {
                Stop::Refusal => {
                    // nothing of a declined step is kept or sent again
                    self.conversation.truncate(start);
                    self.steps.pop();
                    core.transcript
                        .push("# model: the provider declined this request");
                    Self::say(core, "(the model's provider declined this request)");
                    return RunEnd::Done;
                }
                Stop::MaxTokens => {
                    // a tool call in a reply that hit the limit may be cut
                    // short: none of them is run
                    if !reply.text.trim().is_empty() {
                        self.conversation.push(Message::Assistant {
                            text: reply.text,
                            calls: Vec::new(),
                            raw: None,
                        });
                    }
                    self.conversation.push(Message::User(
                        "Your last reply reached the output limit and was cut off. No tool call in it was run. Go on in smaller steps.".to_string(),
                    ));
                }
                Stop::Pause => {
                    // the provider paused a long turn: the same
                    // conversation, sent again, continues it
                    self.conversation.push(reply.into_message());
                }
                Stop::End | Stop::ToolUse | Stop::Other(_) => {
                    let text = reply.text.clone();
                    let calls = reply.calls.clone();
                    if text.trim().is_empty() && calls.is_empty() {
                        // a reply with nothing in it is not kept
                        return RunEnd::Done;
                    }
                    self.conversation.push(reply.into_message());
                    Self::say(core, &text);
                    if calls.is_empty() {
                        return RunEnd::Done;
                    }
                    // every call gets its result, whatever the clock says:
                    // a call without one would break the conversation
                    let mut results = Vec::with_capacity(calls.len());
                    // the pictures of the whole round, which share one limit
                    let (mut shown, mut looked) = (Vec::new(), 0);
                    for call in &calls {
                        let mut pictures = self.pictures(MAX_AT_ONCE.saturating_sub(looked));
                        let outcome =
                            tools::call_showing(core, &call.name, &call.input, &mut pictures);
                        note(core, &pictures);
                        results.push(ToolResult {
                            id: call.id.clone(),
                            content: outcome.content + &pictures.lines(),
                            is_error: outcome.is_error,
                        });
                        looked += pictures.looked();
                        shown.extend(pictures.into_shown());
                    }
                    self.conversation.push(Message::Results(results));
                    self.show(shown);
                }
            }
        }
        self.put_back(&mut refused);
        core.transcript.push(format!(
            "# the step was ended after {MAX_ROUNDS} requests to the model"
        ));
        Self::say(core, "(the step was ended: too many requests to the model)");
        RunEnd::Done
    }
}

/// Whether a provider's refusal may be of what the request holds: a
/// status for a request it cannot take as it is. A key it does not know,
/// a model it does not have and the like are not.
fn about_content(status: u16) -> bool {
    matches!(status, 400 | 413 | 415 | 422)
}

/// The entry that stands where pictures were: a line for each, naming
/// the file and why it is no longer shown.
fn gone(pictures: &[Picture], why: &str) -> Message {
    let lines: Vec<String> = pictures
        .iter()
        .map(|picture| {
            format!(
                "[picture no longer shown: {} ({}): {why}]",
                picture.path, picture.label
            )
        })
        .collect();
    Message::User(lines.join("\n"))
}

/// A transcript line for each marked value that named a file.
fn note(core: &mut Core, pictures: &Pictures) {
    for found in &pictures.found {
        let line = found.line();
        core.transcript
            .push(format!("# {}", line.trim_matches(['[', ']'])));
    }
}

/// What the transcript has gained since `shown`, less what the agent said
/// itself. Moves `shown` to the transcript's end.
pub(crate) fn news_since(core: &Core, shown: &mut u64) -> String {
    let fresh = core.transcript.next().saturating_sub(*shown) as usize;
    let lines: Vec<(u64, &str)> = core
        .transcript
        .read(WAKE_LINES, *shown)
        .into_iter()
        .filter(|(_, line)| !line.starts_with("agent: ") && !line.starts_with("# model: "))
        .collect();
    *shown = core.transcript.next();
    if lines.is_empty() {
        return String::new();
    }
    let mut text = String::from("\nSince you last looked:\n");
    if fresh > WAKE_LINES {
        text.push_str(&format!(
            "({} earlier lines are not shown; abai_transcript has them)\n",
            fresh - WAKE_LINES
        ));
    }
    for (number, line) in lines {
        text.push_str(&format!("{number}\t{line}\n"));
    }
    text
}

/// A wake as the agent reads it: what happened, what is expected, how
/// long there is, and the content slot that goes with it.
pub(crate) fn wake_message(core: &Core, wake: &Wake) -> String {
    let manifest = core.manifest();
    let mut text = match wake {
        Wake::Decision { id, name, context } => {
            let mut text = format!(
                "[abai wake] The program asks the decision {name} (id {id}) and waits for you.\nContext: {context}\n"
            );
            if let Some(decision) = manifest.decision(name) {
                if let Some(options) = &decision.options {
                    text.push_str(&format!("Options: {}\n", options.join(", ")));
                }
                text.push_str(&format!(
                    "Answer with abai_decide before you end this step. If you do not, the default applies: {}\n",
                    decision.default
                ));
            }
            text
        }
        Wake::Turn { name } => {
            let doc = manifest.turn(name).map_or("", |turn| turn.doc.as_str());
            format!(
                "[abai wake] The program gives you the turn {name}. {doc}\nDo what the turn calls for, then end your step: the program waits for you.\n"
            )
        }
        Wake::Install => {
            "[abai wake] The program is being installed. Do what its install content says, then end your step.\n".to_string()
        }
        Wake::Attention { reasons, held } => {
            let mut text = String::from("[abai wake] Something you watch for happened:\n");
            for reason in reasons {
                text.push_str(&format!("- {reason}\n"));
            }
            if *held > 0 {
                text.push_str(&format!(
                    "({held} earlier wakes were held back by the attention budget; the transcript has what happened.)\n"
                ));
            }
            text.push_str("Most wakes need nothing. Act only if this one does, then end your step.\n");
            text
        }
    };
    if let Some(left) = core.time_left() {
        text.push_str(&format!(
            "You have about {} seconds.\n",
            left.as_secs().max(1)
        ));
    }
    let slot = match wake {
        Wake::Install => core.content.install.as_deref(),
        other => other.slot().and_then(|name| core.content.turn(name)),
    };
    if let Some(slot) = slot {
        text.push_str(&format!("\n{}\n", slot.trim()));
    }
    text
}

impl Front for Agent {
    fn run(&mut self, core: &mut Core, wake: &Wake, deadline: Option<Instant>) -> RunEnd {
        let input = self.wake_text(core, wake);
        let with = self.wake_pictures(core, wake);
        self.step(core, input, with, deadline)
    }

    fn user_line(&mut self, core: &mut Core, line: &str) -> RunEnd {
        let mut input = line.to_string();
        input.push_str(&news_since(core, &mut self.shown));
        self.step(core, input, Pictures::default(), None)
    }

    fn greeting(&self, core: &Core) -> String {
        format!(
            "{}: a session with the agent on {}. /quit ends it.",
            core.manifest().name,
            self.model.name()
        )
    }
}

/// The JSON a scripted provider answers with, for tests of the agent.
#[doc(hidden)]
pub fn anthropic_reply(text: &str, calls: &[(&str, &str, Value)], stop: &str) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(serde_json::json!({"type": "text", "text": text}));
    }
    for (id, name, input) in calls {
        content
            .push(serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    }
    serde_json::json!({
        "content": content,
        "stop_reason": stop,
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })
}
