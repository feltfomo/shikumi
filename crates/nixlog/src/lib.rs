//! what the CLI transport, the gate and the benchmark harness's `cores record` read from Nix's
//! `--log-format internal-json` stderr, and what Nix prints for the same events without it. the
//! lines are as Lix 2.95.4's `JSONLogger` in `lix/libutil/logging.cc` writes them.

use serde_json::Value;

/// the build activity's type, `actBuild` in Lix 2.95.4's `lix/libutil/logging.hh`. its first
/// field is the derivation's path.
const ACT_BUILD: u64 = 105;

/// a substitution's activity type, `actSubstitute` in the same file. its first field is the store
/// path fetched.
const ACT_SUBSTITUTE: u64 = 108;

/// the least important level Nix prints at unless it's asked for more, `lvlInfo` in the same file.
const LEVEL_INFO: u64 = 3;

/// the build log line's result type, `resBuildLogLine` in the same file. its one field is the
/// line.
const RESULT_LOG_LINE: u64 = 101;

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    BuildStart {
        id: u64,
        derivation: String,
    },
    SubstituteStart {
        path: String,
    },
    Stop {
        id: u64,
    },
    Message(String),
    LogLine {
        id: u64,
        text: String,
    },
    /// an internal-json line nothing here times or shows, as Nix wouldn't have printed it.
    Other,
}

/// the event an `@nix` line holds, or `None` for any other line, or one that doesn't parse, so the
/// caller passes it on as it came.
///
/// a line is `@nix ` and one JSON object, whose `"action"` is one of:
///
/// - `start`, with `id`, `type` and a `fields` array;
/// - `stop`, with `id`;
/// - `result`, with `id`, `type` and `fields`;
/// - `msg`, with `msg`.
pub fn event(line: &[u8]) -> Option<Event> {
    let object = object(line)?;
    // an id is read as a `u64`, which serde_json keeps exact, since activity ids pass 2^53.
    let number = |name: &str| object.get(name).and_then(Value::as_u64);
    let first_text = || first_field(&object).map(str::to_owned);
    let action = object.get("action").and_then(Value::as_str)?;
    let event = match (action, number("id"), number("type")) {
        ("start", Some(id), Some(ACT_BUILD)) => match first_text() {
            Some(derivation) => Event::BuildStart { id, derivation },
            None => Event::Other,
        },
        ("start", _, Some(ACT_SUBSTITUTE)) => match first_text() {
            Some(path) => Event::SubstituteStart { path },
            None => Event::Other,
        },
        ("stop", Some(id), _) => Event::Stop { id },
        ("result", Some(id), Some(RESULT_LOG_LINE)) => match first_text() {
            Some(text) => Event::LogLine { id, text },
            None => Event::Other,
        },
        ("msg", _, _) => match object.get("msg").and_then(Value::as_str) {
            Some(msg) => Event::Message(msg.to_owned()),
            None => Event::Other,
        },
        _ => Event::Other,
    };
    Some(event)
}

/// the object an `@nix` line holds.
fn object(line: &[u8]) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_slice(line.strip_prefix(b"@nix ")?) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// an activity's or a result's first field, where it's text.
fn first_field(object: &serde_json::Map<String, Value>) -> Option<&str> {
    object.get("fields")?.as_array()?.first()?.as_str()
}

/// what `nix-store` prints on stderr where it writes `line` under internal-json, ending in a
/// newline. that's a message as it is, a builder's line bare, and an activity's own words where
/// it's important enough to print (Lix 2.95.4 `lix/libutil/logging.cc`, `SimpleLogger`). none for
/// an event it prints nothing for. a line that isn't internal-json is printed as it came.
pub fn plain(line: &[u8]) -> Option<String> {
    let Some(object) = object(line) else {
        return (!line.is_empty()).then(|| format!("{}\n", String::from_utf8_lossy(line)));
    };
    let text = |name: &str| object.get(name).and_then(Value::as_str);
    let number = |name: &str| object.get(name).and_then(Value::as_u64);
    match text("action")? {
        "msg" => text("msg").map(|msg| format!("{msg}\n")),
        "result" if number("type") == Some(RESULT_LOG_LINE) => {
            first_field(&object).map(|line| format!("{line}\n"))
        }
        "start" if number("level").is_some_and(|level| level <= LEVEL_INFO) => text("text")
            .filter(|text| !text.is_empty())
            .map(|text| format!("{text}...\n")),
        _ => None,
    }
}

/// what Nix prints for `event` without internal-json, ending in a newline. a message is shown as
/// it is. a build's log line is shown under the name `running` gives its build. a log line whose
/// build `running` doesn't know, and any other event, shows nothing.
pub fn shown<'a>(event: &Event, running: impl FnOnce(u64) -> Option<&'a str>) -> Option<String> {
    match event {
        Event::Message(msg) => Some(format!("{msg}\n")),
        Event::LogLine { id, text } => running(*id).map(|name| format!("{name}> {text}\n")),
        Event::BuildStart { .. }
        | Event::SubstituteStart { .. }
        | Event::Stop { .. }
        | Event::Other => None,
    }
}

/// a derivation's name as Nix prefixes its build log lines. that's the store path's name without
/// its hash or its `.drv`.
pub fn shown_name(derivation: &str) -> &str {
    let name = derivation.rsplit('/').next().unwrap_or(derivation);
    let name = name.split_once('-').map_or(name, |(_, rest)| rest);
    name.strip_suffix(".drv").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a build's start, its log line, its stop, a substitution's start and a message, as Lix writes
    // them. an id past 2^53 comes back whole.
    #[test]
    fn a_build_s_lines_and_a_message_are_read() {
        let start = br#"@nix {"action":"start","fields":["/nix/store/abc-nextest.drv","",1,1],"id":17365699533996346,"level":3,"parent":0,"text":"building '/nix/store/abc-nextest.drv'","type":105}"#;
        assert_eq!(
            event(start),
            Some(Event::BuildStart {
                id: 17365699533996346,
                derivation: "/nix/store/abc-nextest.drv".to_owned()
            })
        );
        let log = br#"@nix {"action":"result","fields":["test result: ok"],"id":7,"type":101}"#;
        assert_eq!(
            event(log),
            Some(Event::LogLine {
                id: 7,
                text: "test result: ok".to_owned()
            })
        );
        assert_eq!(
            event(b"@nix {\"action\":\"stop\",\"id\":7}\n"),
            Some(Event::Stop { id: 7 })
        );
        let substitute = br#"@nix {"action":"start","fields":["/nix/store/x","https://cache"],"id":8,"level":3,"text":"copying path '/nix/store/x' from 'https://cache'","type":108}"#;
        assert_eq!(
            event(substitute),
            Some(Event::SubstituteStart {
                path: "/nix/store/x".to_owned()
            })
        );
        let msg = br#"@nix {"action":"msg","level":0,"msg":"error: builder failed"}"#;
        assert_eq!(
            event(msg),
            Some(Event::Message("error: builder failed".to_owned()))
        );
    }

    // every escape RFC 8259 names comes back as its character, a surrogate pair as one.
    #[test]
    fn escapes_come_back_as_their_characters() {
        let msg =
            br#"@nix {"action":"msg","msg":"a\"b\\c\/d\b\f\n\r\t\u00e9\ud83d\ude00\u001b[1m"}"#;
        assert_eq!(
            event(msg),
            Some(Event::Message(
                "a\"b\\c/d\u{8}\u{c}\n\r\t\u{e9}\u{1f600}\u{1b}[1m".to_owned()
            ))
        );
    }

    // a message and a running build's log line are shown as Nix prints them without internal-json.
    // a log line of a build nobody saw start, and every other event, isn't.
    #[test]
    fn messages_and_running_builds_log_lines_are_shown() {
        let message = Event::Message("error: builder failed".to_owned());
        assert_eq!(
            shown(&message, |_| None),
            Some("error: builder failed\n".to_owned())
        );
        let log = Event::LogLine {
            id: 7,
            text: "test result: ok".to_owned(),
        };
        assert_eq!(
            shown(&log, |id| (id == 7).then_some("nextest")),
            Some("nextest> test result: ok\n".to_owned())
        );
        assert_eq!(shown(&log, |_| None), None);
        for event in [
            Event::BuildStart {
                id: 7,
                derivation: "/nix/store/abc-nextest.drv".to_owned(),
            },
            Event::Stop { id: 7 },
            Event::Other,
        ] {
            assert_eq!(shown(&event, |_| Some("nextest")), None, "{event:?}");
        }
    }

    // a phase result, another activity's start and an unknown action are read but not used.
    #[test]
    fn lines_nothing_here_uses_are_other() {
        for line in [
            &br#"@nix {"action":"result","fields":["buildPhase"],"id":7,"type":104}"#[..],
            br#"@nix {"action":"start","fields":[1],"id":8,"type":104}"#,
            br#"@nix {"action":"later","nested":{"a":[true,false,null,-1.5e3]}}"#,
        ] {
            assert_eq!(event(line), Some(Event::Other), "{line:?}");
        }
    }

    // a structured log reads back as what `nix-store` prints without one: an activity's words, a
    // builder's lines bare, its messages, and anything else on stderr as it came. an activity it
    // keeps quiet about, for having no words or too low a level, stays quiet.
    #[test]
    fn a_structured_log_reads_back_as_the_plain_one() {
        let lines = [
            &br#"@nix {"action":"start","fields":[],"id":1,"level":0,"text":"","type":104}"#[..],
            br#"@nix {"action":"start","fields":[],"id":2,"level":4,"text":"querying","type":109}"#,
            br#"@nix {"action":"start","fields":["/nix/store/abc-a.drv","",1,1],"id":7,"level":3,"text":"building '/nix/store/abc-a.drv'","type":105}"#,
            br#"@nix {"action":"result","fields":["compiling"],"id":7,"type":101}"#,
            b"a warning of the shell's own",
            br#"@nix {"action":"stop","id":7}"#,
            br#"@nix {"action":"msg","level":0,"msg":"error: builder failed"}"#,
            b"",
        ];
        assert_eq!(
            lines.into_iter().filter_map(plain).collect::<String>(),
            "building '/nix/store/abc-a.drv'...\ncompiling\na warning of the shell's own\n\
             error: builder failed\n"
        );
    }

    // a line that isn't internal-json, or is broken, is passed on as it came rather than lost.
    #[test]
    fn a_plain_or_broken_line_is_no_event() {
        for line in [
            &b"warning: Git tree is dirty\n"[..],
            b"@nix {\"action\":\"stop\",\"id\":7",
            b"@nix {\"action\":\"stop\",\"id\":7} trailing",
            b"@nix {\"action\":\"msg\",\"msg\":\"\\ud83d\"}",
            b"@nix {\"action\":\"msg\",\"msg\":\"\\u+0e9\"}",
            b"@nix {\"action\":\"msg\",\"msg\":\"tab\there\"}",
            b"@nix [1]",
        ] {
            assert_eq!(event(line), None, "{line:?}");
        }
    }

    #[test]
    fn a_derivation_s_shown_name_drops_its_hash_and_drv() {
        assert_eq!(
            shown_name("/nix/store/9xwwnwnsc5gzcl7rvl5dpifhm5rwrzd6-shikumi-binaries-0.1.0.drv"),
            "shikumi-binaries-0.1.0"
        );
    }
}
