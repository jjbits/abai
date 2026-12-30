//! Pictures end to end (contract section 5): a program that gives the
//! agent picture files by each of its doors, the linked harness, the
//! agent loop, and a model provider that is a local server with scripted
//! answers. What is checked is what the provider was sent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use abai_harness::agent::{Agent, anthropic_reply};
use abai_harness::core::{Options, UserChannel};
use abai_harness::embedded::Linked;
use abai_harness::model::anthropic::Anthropic;
use abai_harness::model::fake::{Answer, FakeProvider};
use abai_harness::model::openai::OpenAiCompatible;
use abai_harness::model::{Model, Timing};
use abai_stub::app::Abaigram;
use abai_stub::app::Answer as Decided;
use abai_stub::declare::{Capability, Cell, Decision, Declarations, Event, Turn};
use abai_stub::manifest::{Field, Mode, Schema};
use base64::Engine;
use serde_json::{Value, json};

/// A PNG of 3 by 2 pixels.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAFElEQVR4nGM8ISfHAAZMEIqBgQEAEy4BCM4gtFgAAAAASUVORK5CYII=";

struct Silent;

impl UserChannel for Silent {
    fn say(&mut self, _text: &str) {}

    fn ask(&mut self, _prompt: &str) -> Option<String> {
        None
    }

    fn confirm(&mut self, _question: &str, _timeout: Duration) -> bool {
        true
    }
}

struct Fixture {
    app: Abaigram,
    provider: FakeProvider,
    /// What `capture` answers next.
    capture: Arc<Mutex<Value>>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    /// Write a picture file and give its path.
    fn picture(&self, name: &str) -> String {
        let path = self.dir.join(name);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap();
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// Give the agent a turn with these answers from the model.
    fn turn(&self, answers: Vec<Answer>) {
        self.provider.then(answers);
        assert!(self.app.turn("look").unwrap().give());
    }
}

fn fixture(label: &str, openai: bool) -> Fixture {
    fixture_in(label, openai, Mode::Turns)
}

fn fixture_in(label: &str, openai: bool, mode: Mode) -> Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "abai-pictures-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("abai")).unwrap();
    let dir = dir.canonicalize().unwrap();
    std::fs::write(dir.join("abai/identity.md"), "You watch the renderer.\n").unwrap();

    let capture = Arc::new(Mutex::new(json!({})));
    let answer = capture.clone();
    let shots = ["a", "b", "c", "d", "e"]
        .iter()
        .fold(Schema::new(), |schema, name| {
            schema.field(*name, Field::string().max(512).picture())
        });
    let declarations = Declarations::new("renderer", [mode])
        .root(&dir)
        .audit_path("audit.jsonl")
        .cell(Cell::int("frames", "How many frames were rendered."))
        .cell(
            Cell::string("frame.last", "The last frame rendered, a PNG file.")
                .max(512)
                .picture(),
        )
        .capability(
            Capability::new("capture", "Capture the window as it is now.")
                .result(
                    Schema::new()
                        .field("shot", Field::string().max(512).picture())
                        .field("note", Field::string()),
                )
                .handler(move |_| Ok(answer.lock().unwrap().clone())),
        )
        .capability(
            Capability::new("gallery", "The last five frames.")
                .result(shots)
                .handler({
                    let answer = capture.clone();
                    move |_| Ok(answer.lock().unwrap().clone())
                }),
        )
        .event(
            Event::new("rendered", "A frame is done.")
                .payload(
                    Schema::new()
                        .field("frame", Field::string().max(512).picture())
                        .field("number", Field::int()),
                )
                .wakes_always(),
        )
        .event(
            Event::new("drafted", "A draft frame is done. It does not wake.")
                .payload(Schema::new().field("frame", Field::string().max(512).picture())),
        )
        .decision(
            Decision::options("approve", ["yes", "no"], "no", "5s", "Is the frame good?").context(
                Schema::new()
                    .field("shot", Field::string().max(512).picture())
                    .field("number", Field::int()),
            ),
        )
        .turn(Turn::new("look", "30s", "Look at the picture."));

    let provider = FakeProvider::start(Vec::new());
    let base = provider.url.clone();
    let timing = Timing {
        connect: Duration::from_secs(2),
        total: Duration::from_secs(5),
        retry: Duration::from_millis(5),
    };
    let linked = Linked {
        front: Box::new(move |manifest, content, mode, options| {
            let model: Box<dyn Model> = if openai {
                Box::new(OpenAiCompatible::new("local", &base, Some(""), "m", timing))
            } else {
                Box::new(Anthropic::new(
                    &base,
                    "sk-test",
                    "claude-haiku-5-5",
                    timing,
                    false,
                ))
            };
            Ok(Box::new(Agent::new(
                model, manifest, content, mode, options,
            )))
        }),
        channel: Box::new(|| Some(Box::new(Silent) as Box<dyn UserChannel>)),
        options: Options::default(),
        home: None,
        env: None,
    };
    let none = |_: &str| None;
    let app = Abaigram::with_env(&declarations, &none)
        .unwrap()
        .with_harness(Box::new(linked));
    assert!(app.attach());
    Fixture {
        app,
        provider,
        capture,
        dir,
    }
}

fn say(text: &str) -> Answer {
    Answer::ok(anthropic_reply(text, &[], "end_turn"))
}

fn tool(id: &str, name: &str, input: Value) -> Answer {
    Answer::ok(anthropic_reply("", &[(id, name, input)], "tool_use"))
}

fn call(id: &str, capability: &str) -> Answer {
    tool(
        id,
        "abai_call",
        json!({"capability": capability, "reason": "to see it"}),
    )
}

fn refusal() -> Answer {
    Answer::status(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "this model does not support image input"}}),
    )
}

/// The blocks of the last message of an Anthropic request.
fn last_blocks(request: &Value) -> Vec<Value> {
    request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .clone()
}

fn image() -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}})
}

/// How many image blocks a request carries, in all its messages.
fn images(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "image")
        .count()
}

/// Every text the request carries, joined.
fn texts(request: &Value) -> String {
    request["messages"].to_string()
}

#[test]
fn a_capabilitys_result_shows_the_picture_it_names() {
    let f = fixture("capability", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    f.turn(vec![call("t1", "capture"), say("A red frame.")]);

    let sent = f.provider.requests();
    assert_eq!(sent.len(), 2);
    // the first request is the wake alone
    assert_eq!(images(&sent[0].body), 0);
    let result = format!(
        "{}\n[picture shown: {shot} (capability capture, field shot)]",
        json!({"shot": shot, "note": "frame 7"})
    );
    assert_eq!(
        last_blocks(&sent[1].body),
        [
            json!({"type": "tool_result", "tool_use_id": "t1", "content": result}),
            json!({"type": "text", "text": format!("Picture from capability capture, field shot: {shot}")}),
            image(),
        ]
    );

    // the agent is told what is a picture
    let system = sent[0].body["system"].as_str().unwrap();
    assert!(
        system.contains("## Pictures\n\nThe program gives these values as pictures.")
            && system.contains("- cell frame.last: when you read it by name with abai_cells")
            && system.contains("- capability capture, field shot: with the result of abai_call"),
        "{system}"
    );

    // a file that is not there is said, and the call still stands
    let gone = f.dir.join("gone.png");
    *f.capture.lock().unwrap() = json!({"shot": gone, "note": "frame 8"});
    f.turn(vec![call("t2", "capture"), say("Nothing to see.")]);
    let sent = f.provider.requests();
    let blocks = last_blocks(&sent[3].body);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(blocks[0].get("is_error"), None);
    let content = blocks[0]["content"].as_str().unwrap();
    assert!(
        content.contains(&format!(
            "\n[picture not shown: {} (capability capture, field shot): the file cannot be read: ",
            gone.display()
        )),
        "{content}"
    );
    // the earlier picture is still in the conversation
    assert_eq!(images(&sent[3].body), 1);

    // no path, no picture, and nothing said about one
    *f.capture.lock().unwrap() = json!({"shot": "", "note": "no frame yet"});
    f.turn(vec![call("t3", "capture"), say("No frame.")]);
    let sent = f.provider.requests();
    assert_eq!(
        last_blocks(&sent[5].body),
        [
            json!({"type": "tool_result", "tool_use_id": "t3", "content": json!({"shot": "", "note": "no frame yet"}).to_string()})
        ]
    );
}

#[test]
fn a_cell_shows_its_picture_when_it_is_read_by_name() {
    let f = fixture("cell", false);
    let frame = f.picture("frame-0001.png");
    f.app.text_cell("frame.last").unwrap().set(&frame);

    // a read of every cell gives the path and says how to see it
    f.turn(vec![tool("t1", "abai_cells", json!({})), say("Seen.")]);
    let sent = f.provider.requests();
    let blocks = last_blocks(&sent[1].body);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(
        blocks[0]["content"],
        format!(
            "{}\n[picture not shown: {frame} (cell frame.last): name the cell in abai_cells to see it]",
            json!({"frames": 0, "frame.last": frame})
        )
    );
    assert_eq!(images(&sent[1].body), 0);

    // a read that names it shows it
    f.turn(vec![
        tool("t2", "abai_cells", json!({"names": ["frame.last"]})),
        say("Seen."),
    ]);
    let sent = f.provider.requests();
    assert_eq!(
        last_blocks(&sent[3].body),
        [
            json!({"type": "tool_result", "tool_use_id": "t2", "content": format!(
                "{}\n[picture shown: {frame} (cell frame.last)]",
                json!({"frame.last": frame})
            )}),
            json!({"type": "text", "text": format!("Picture from cell frame.last: {frame}")}),
            image(),
        ]
    );

    // a read that names another cell says nothing of the picture
    f.turn(vec![
        tool("t3", "abai_cells", json!({"names": ["frames"]})),
        say("Seen."),
    ]);
    let sent = f.provider.requests();
    assert_eq!(
        last_blocks(&sent[5].body)[0]["content"],
        json!({"frames": 0}).to_string()
    );
}

#[test]
fn a_few_pictures_are_shown_at_once_and_the_newest_are_kept() {
    let f = fixture("few", false);
    let paths: Vec<String> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|name| f.picture(&format!("{name}.png")))
        .collect();
    let five: Value = ["a", "b", "c", "d", "e"]
        .iter()
        .zip(&paths)
        .map(|(name, path)| (name.to_string(), json!(path)))
        .collect::<serde_json::Map<String, Value>>()
        .into();
    *f.capture.lock().unwrap() = five;

    // five marked fields: four are shown, the fifth is said
    f.turn(vec![call("t1", "gallery"), say("Four frames.")]);
    let sent = f.provider.requests();
    assert_eq!(images(&sent[1].body), 4);
    let content = last_blocks(&sent[1].body)[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(content.matches("\n[picture shown: ").count(), 4);
    assert!(
        content.ends_with(&format!(
            "\n[picture not shown: {} (capability gallery, field e): at most 4 pictures are shown at once]",
            paths[4]
        )),
        "{content}"
    );

    // two calls in one round share the four
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "a": shot, "b": shot, "c": shot, "d": shot});
    f.turn(vec![
        Answer::ok(anthropic_reply(
            "",
            &[
                (
                    "t2",
                    "abai_call",
                    json!({"capability": "capture", "reason": "to see it"}),
                ),
                (
                    "t3",
                    "abai_call",
                    json!({"capability": "gallery", "reason": "to see them"}),
                ),
            ],
            "tool_use",
        )),
        say("Seen."),
    ]);
    let sent = f.provider.requests();
    let blocks = last_blocks(&sent[3].body);
    let kinds: Vec<&str> = blocks
        .iter()
        .map(|block| block["type"].as_str().unwrap())
        .collect();
    // two results, then four pictures, each after its line
    assert_eq!(
        kinds,
        [
            "tool_result",
            "tool_result",
            "text",
            "image",
            "text",
            "image",
            "text",
            "image",
            "text",
            "image"
        ]
    );
    let second = blocks[1]["content"].as_str().unwrap();
    assert_eq!(second.matches("\n[picture shown: ").count(), 3, "{second}");
    assert_eq!(
        second
            .matches("at most 4 pictures are shown at once")
            .count(),
        1,
        "{second}"
    );

    // the conversation holds four pictures: the first round's are gone,
    // and a line stands where each was
    assert_eq!(images(&sent[3].body), 4);
    let all = texts(&sent[3].body);
    for path in &paths[..4] {
        assert!(
            all.contains(&format!(
                "[picture no longer shown: {path} (capability gallery, field"
            )),
            "{path}"
        );
    }
    assert!(all.contains("older pictures leave your view"));
    // the lines came with the round that pushed them out, not before
    assert!(!texts(&sent[2].body).contains("no longer shown"));
}

#[test]
fn a_provider_that_refuses_pictures_is_asked_again_without_them() {
    let f = fixture("refused", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});

    // the request with the picture is refused; it goes again without
    f.turn(vec![
        call("t1", "capture"),
        refusal(),
        say("I cannot see it."),
    ]);
    assert!(f.app.region().attached());
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 3);
    assert_eq!(images(&sent[1].body), 1);
    assert_eq!(images(&sent[2].body), 0);
    let blocks = last_blocks(&sent[2].body);
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(
        blocks[1],
        json!({"type": "text", "text": format!(
            "[picture no longer shown: {shot} (capability capture, field shot): the model's provider refused the request that carried it]"
        )})
    );

    // once may be one bad file: the next picture is shown again
    f.turn(vec![call("t2", "capture"), refusal(), say("Still not.")]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 6);
    assert_eq!(images(&sent[4].body), 1);
    assert_eq!(images(&sent[5].body), 0);

    // twice is a model that takes none: no more is shown, and the agent
    // is told with the path
    f.turn(vec![call("t3", "capture"), say("So be it.")]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 8);
    assert_eq!(images(&sent[7].body), 0);
    let content = last_blocks(&sent[7].body)[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        content.ends_with(&format!(
            "\n[picture not shown: {shot} (capability capture, field shot): the model's provider refused pictures earlier, and none is shown in this session]"
        )),
        "{content}"
    );
}

#[test]
fn a_refusal_that_was_not_about_pictures_leaves_them_on() {
    let f = fixture("other", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    // a step before, so that a refused one has something to forget
    f.turn(vec![say("Ready.")]);
    // refused with the picture and refused again without: the step is
    // taken back as any refused step is
    for _ in 0..3 {
        f.turn(vec![call("t1", "capture"), refusal(), refusal()]);
    }
    assert!(f.app.region().attached());
    // pictures were never shown to be the cause, so they are still shown
    f.turn(vec![call("t2", "capture"), say("A red frame.")]);
    let sent = f.provider.requests();
    assert_eq!(images(&sent.last().unwrap().body), 1);
}

#[test]
fn a_step_refused_with_and_without_pictures_leaves_the_earlier_ones() {
    let f = fixture("restored", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    f.turn(vec![say("Ready.")]);
    f.turn(vec![call("t1", "capture"), say("A red frame.")]);
    // the next step is refused with the earlier picture and without it:
    // the step is taken back and the older half forgotten, as ever
    f.turn(vec![refusal(), refusal()]);
    assert!(f.app.region().attached());
    // the picture of the step that stays is still in the conversation
    f.turn(vec![say("Still red.")]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 6);
    assert_eq!(images(&sent[4].body), 0);
    let last = &sent[5].body;
    assert_eq!(images(last), 1);
    assert!(!texts(last).contains("no longer shown"), "{last}");
    assert!(!texts(last).contains("Ready."), "{last}");
}

#[test]
fn a_reply_the_provider_declines_says_nothing_of_the_pictures() {
    let f = fixture("declined", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    f.turn(vec![call("t1", "capture"), say("A red frame.")]);
    // refused with the picture; without it the provider answers, and
    // declines: the step is taken back and the picture put back
    f.turn(vec![
        refusal(),
        Answer::ok(anthropic_reply("", &[], "refusal")),
    ]);
    f.turn(vec![say("Still red.")]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 5);
    assert_eq!((images(&sent[2].body), images(&sent[3].body)), (1, 0));
    let last = &sent[4].body;
    assert_eq!(images(last), 1);
    assert!(!texts(last).contains("no longer shown"), "{last}");
}

#[test]
fn a_refusal_that_is_not_of_the_request_is_not_tried_again() {
    let f = fixture("key", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    f.turn(vec![
        call("t1", "capture"),
        Answer::status(
            401,
            json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        ),
    ]);
    // the request with the picture went once, and not again without it
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(images(&sent[1].body), 1);
}

#[test]
fn a_picture_the_provider_takes_clears_an_earlier_refusal() {
    let f = fixture("cleared", false);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    // refused once, taken once, refused once: never twice in a row
    f.turn(vec![call("t1", "capture"), refusal(), say("Not seen.")]);
    f.turn(vec![call("t2", "capture"), say("A red frame.")]);
    f.turn(vec![call("t3", "capture"), refusal(), say("Not seen.")]);
    // so pictures are still shown
    f.turn(vec![call("t4", "capture"), say("A red frame.")]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 10);
    assert!(images(&sent[9].body) >= 1);
    assert!(!texts(&sent[9].body).contains("none is shown in this session"));
}

#[test]
fn the_newest_pictures_are_kept_whole_rounds_at_a_time() {
    let f = fixture("kept", false);
    let paths: Vec<String> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|name| f.picture(&format!("{name}.png")))
        .collect();
    let gallery = |names: &[usize]| -> Value {
        let mut answer = json!({"a": "", "b": "", "c": "", "d": "", "e": ""});
        for at in names {
            answer[["a", "b", "c", "d", "e"][*at]] = json!(paths[*at]);
        }
        answer
    };
    // three, then two: five are one too many, and the three go together
    *f.capture.lock().unwrap() = gallery(&[0, 1, 2]);
    f.turn(vec![call("t1", "gallery"), say("Three.")]);
    *f.capture.lock().unwrap() = gallery(&[3, 4]);
    f.turn(vec![call("t2", "gallery"), say("Two.")]);
    // then two more: four fit, and both rounds stay
    *f.capture.lock().unwrap() = gallery(&[0, 1]);
    f.turn(vec![call("t3", "gallery"), say("Two more.")]);
    let sent = f.provider.requests();
    assert_eq!(images(&sent[1].body), 3);
    assert_eq!(images(&sent[3].body), 2);
    assert_eq!(texts(&sent[3].body).matches("no longer shown").count(), 3);
    assert_eq!(images(&sent[5].body), 4);
    assert_eq!(texts(&sent[5].body).matches("no longer shown").count(), 3);
}

#[test]
fn an_openai_compatible_provider_gets_the_picture_after_the_results() {
    let f = fixture("openai", true);
    let shot = f.picture("shot.png");
    *f.capture.lock().unwrap() = json!({"shot": shot, "note": "frame 7"});
    f.turn(vec![
        Answer::ok(
            json!({"choices": [{"finish_reason": "tool_calls", "message": {
                "content": null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {
                    "name": "abai_call",
                    "arguments": json!({"capability": "capture", "reason": "to see it"}).to_string()
                }}]
            }}]}),
        ),
        Answer::ok(
            json!({"choices": [{"finish_reason": "stop", "message": {"content": "A red frame."}}]}),
        ),
    ]);
    let sent = f.provider.requests();
    assert_eq!(sent.len(), 2);
    let messages = sent[1].body["messages"].as_array().unwrap();
    let count = messages.len();
    assert_eq!(messages[count - 2]["role"], "tool");
    assert_eq!(
        messages[count - 2]["content"],
        format!(
            "{}\n[picture shown: {shot} (capability capture, field shot)]",
            json!({"shot": shot, "note": "frame 7"})
        )
    );
    assert_eq!(
        messages[count - 1],
        json!({"role": "user", "content": [
            {"type": "text", "text": format!("Picture from capability capture, field shot: {shot}")},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
        ]})
    );
}

/// Wait until the provider has had `count` requests, and give them.
fn requests(f: &Fixture, count: usize) -> Vec<Value> {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let sent = f.provider.requests();
        if sent.len() >= count {
            // the answer to the last one is on its way back: let the step end
            std::thread::sleep(Duration::from_millis(50));
            return sent.into_iter().map(|request| request.body).collect();
        }
        assert!(
            std::time::Instant::now() < until,
            "{} requests, {count} awaited",
            sent.len()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_decision_shows_the_picture_in_its_context_with_the_question() {
    let f = fixture("decision", false);
    let shot = f.picture("shot.png");
    f.provider.then(vec![
        tool(
            "t1",
            "abai_decide",
            json!({"id": "d1", "answer": "yes", "reason": "it is red, as asked"}),
        ),
        say("Approved."),
    ]);
    let approve = f.app.decision("approve").unwrap();
    assert_eq!(
        approve.ask(&json!({"shot": shot, "number": 7})),
        Decided::Agent(json!("yes"))
    );
    let sent = f.provider.requests();
    let blocks = last_blocks(&sent[0].body);
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    let wake = blocks[0]["text"].as_str().unwrap();
    assert!(
        wake.starts_with("[abai wake] The program asks the decision approve (id d1)")
            && wake.ends_with(&format!(
                "\n[picture shown: {shot} (decision approve, field shot)]"
            )),
        "{wake}"
    );
    assert_eq!(
        blocks[1..],
        [
            json!({"type": "text", "text": format!("Picture from decision approve, field shot: {shot}")}),
            image(),
        ]
    );
    let system = sent[0].body["system"].as_str().unwrap();
    assert!(
        system.contains("- decision approve, field shot: with the question"),
        "{system}"
    );
    // no event wakes the agent in turns mode, so none is promised
    assert!(!system.contains("- event rendered"), "{system}");

    // a question with no picture is the question alone
    f.provider.then(vec![say("No frame, no approval.")]);
    assert_eq!(
        approve.ask(&json!({"shot": "", "number": 8})),
        Decided::Default(&json!("no"))
    );
    let sent = f.provider.requests();
    let blocks = last_blocks(&sent[2].body);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(!blocks[0]["text"].as_str().unwrap().contains("[picture"));
}

#[test]
fn a_model_that_refuses_the_first_picture_it_is_ever_sent_is_still_a_model() {
    // the first request of all carries a picture and is refused: the
    // harness does not take that for a model it cannot reach
    let f = fixture("first", false);
    let shot = f.picture("shot.png");
    f.provider.then(vec![
        refusal(),
        tool(
            "t1",
            "abai_decide",
            json!({"id": "d1", "answer": "yes", "reason": "on its number alone"}),
        ),
        say("Approved unseen."),
    ]);
    let approve = f.app.decision("approve").unwrap();
    assert_eq!(
        approve.ask(&json!({"shot": shot, "number": 7})),
        Decided::Agent(json!("yes"))
    );
    assert!(f.app.region().attached());
    let sent = f.provider.requests();
    assert_eq!((images(&sent[0].body), images(&sent[1].body)), (1, 0));
    assert!(
        texts(&sent[1].body).contains("the model's provider refused the request that carried it")
    );

    // a provider that refuses everything is still one that cannot be used
    let f = fixture("never", false);
    let shot = f.picture("shot.png");
    f.provider.then(vec![refusal(), refusal()]);
    let approve = f.app.decision("approve").unwrap();
    assert_eq!(
        approve.ask(&json!({"shot": shot, "number": 7})),
        Decided::Default(&json!("no"))
    );
    assert!(!f.app.region().attached());
}

#[test]
fn an_event_that_wakes_the_agent_shows_its_picture() {
    let f = fixture_in("event", false, Mode::Thread);
    let first = f.picture("frame-0001.png");
    let draft = f.picture("draft-0002.png");
    let second = f.picture("frame-0002.png");
    let rendered = f.app.event("rendered").unwrap();
    let drafted = f.app.event("drafted").unwrap();

    f.provider.then(vec![say("A red frame.")]);
    rendered.emit(|p| {
        p.text("frame", &first);
        p.int("number", 1);
    });
    let sent = requests(&f, 1);
    let blocks = last_blocks(&sent[0]);
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    let wake = blocks[0]["text"].as_str().unwrap();
    assert!(
        wake.starts_with("[abai wake] Something you watch for happened:\n- event rendered ")
            && wake.ends_with(&format!(
                "\n[picture shown: {first} (event rendered, field frame)]"
            )),
        "{wake}"
    );
    assert_eq!(
        blocks[1..],
        [
            json!({"type": "text", "text": format!("Picture from event rendered, field frame: {first}")}),
            image(),
        ]
    );
    let system = sent[0]["system"].as_str().unwrap();
    assert!(
        system.contains("- event rendered, field frame: when the event wakes you"),
        "{system}"
    );

    // an event that does not wake shows nothing: its path is in the
    // transcript, which the next wake brings
    f.provider.then(vec![say("Another red frame.")]);
    drafted.emit(|p| p.text("frame", &draft));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(f.provider.requests().len(), 1);
    rendered.emit(|p| {
        p.text("frame", &second);
        p.int("number", 2);
    });
    let sent = requests(&f, 2);
    let blocks = last_blocks(&sent[1]);
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    let wake = blocks[0]["text"].as_str().unwrap();
    assert!(wake.contains(&draft), "{wake}");
    assert!(
        !wake.contains(&format!("[picture shown: {draft}"))
            && wake.ends_with(&format!(
                "\n[picture shown: {second} (event rendered, field frame)]"
            )),
        "{wake}"
    );
    // both wakes' pictures are in the conversation, and only those
    assert_eq!(images(&sent[1]), 2);
}

#[test]
fn a_wake_shows_the_newest_few_pictures_and_says_the_rest() {
    let f = fixture_in("many", false, Mode::Thread);
    let first = f.picture("frame-0000.png");
    let frames: Vec<String> = (1..=5)
        .map(|number| f.picture(&format!("frame-{number:04}.png")))
        .collect();
    let rendered = f.app.event("rendered").unwrap();

    // while the model is answering the first wake, six more events come:
    // five files, the first of them given twice
    f.provider.set_delay(Duration::from_millis(300));
    f.provider
        .then(vec![say("A red frame."), say("More red frames.")]);
    rendered.emit(|p| p.text("frame", &first));
    requests_started(&f, 1);
    for path in frames.iter().chain([&frames[0]]) {
        rendered.emit(|p| p.text("frame", path));
    }
    let sent = requests(&f, 2);
    let wake = last_blocks(&sent[1])[0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    // the oldest of the five is said, the newest four are shown, and the
    // file given twice is one picture
    assert!(
        wake.contains(&format!(
            "\n[picture not shown: {} (event rendered, field frame): at most 4 pictures are shown at once]",
            frames[1]
        )),
        "{wake}"
    );
    assert_eq!(wake.matches("\n[picture shown: ").count(), 4, "{wake}");
    assert_eq!(wake.matches("\n[picture not shown: ").count(), 1, "{wake}");
    assert!(
        wake.ends_with(&format!(
            "\n[picture shown: {} (event rendered, field frame)]",
            frames[0]
        )),
        "{wake}"
    );
    assert_eq!(images(&sent[1]), 4);
}

/// Wait until the provider has been sent `count` requests.
fn requests_started(f: &Fixture, count: usize) {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while f.provider.requests().len() < count {
        assert!(
            std::time::Instant::now() < until,
            "{count} requests awaited"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
