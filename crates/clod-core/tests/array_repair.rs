//! Exchange-level behavior of declared-array argument repair: SSE ordering,
//! hold/release bounds, fallbacks, and the JSON path. Schema matching and
//! decoding decisions are unit-tested in `clod-core::repair`.
use clod_core::{
    exchange::{Action, Exchange},
    request,
    session::{MapEffect, SessionMap},
    spawn::Config,
};
use serde_json::{json, Value};

fn exchange(stream: bool, tools: Value) -> Exchange {
    let body = json!({"model":"m","max_tokens":64,"stream":stream,
        "messages":[{"role":"user","content":"offline"}],"tools":tools});
    let parsed = request::parse(body.to_string().as_bytes(), &[]).unwrap();
    Exchange::new(parsed, &SessionMap::default(), Config::new("/empty"), 0).0
}
fn out(e: &mut Exchange, v: Value) -> Vec<Action> {
    e.on_stdout_line(&v.to_string(), 1)
}
fn event(e: &mut Exchange, v: Value) -> Vec<Action> {
    out(
        e,
        json!({"type":"stream_event","session_id":"offline","event":v}),
    )
}
fn begin(e: &mut Exchange) -> Vec<Action> {
    event(
        e,
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[]}}),
    )
}
fn success(e: &mut Exchange) -> Vec<Action> {
    out(
        e,
        json!({"type":"result","subtype":"success","session_id":"offline","usage":{}}),
    )
}
fn record(e: &mut Exchange, name: &str, input: Value) -> Vec<Action> {
    out(
        e,
        json!({"type":"assistant","uuid":"u1","session_id":"offline","message":{"content":[{"type":"tool_use","id":"call","name":name,"input":input}]}}),
    )
}
fn question_schema() -> Value {
    json!({"name":"ask_user_question","description":"ask","input_schema":{"type":"object","properties":{
        "questions":{"type":"array","items":{"type":"object"}}}}})
}
fn emit_sequence(actions: &[Action]) -> Vec<(String, u64)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Emit(ev) => Some((
                ev.event.clone(),
                ev.data["index"].as_u64().unwrap_or_default(),
            )),
            _ => None,
        })
        .collect()
}
fn emitted_deltas(actions: &[Action], index: u64) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Emit(ev)
                if ev.event == "content_block_delta"
                    && ev.data["index"] == index
                    && ev.data["delta"]["type"] == "input_json_delta" =>
            {
                ev.data["delta"]["partial_json"].as_str().map(String::from)
            }
            _ => None,
        })
        .collect()
}
fn effect(a: &[Action]) -> &MapEffect {
    a.iter()
        .find_map(|a| match a {
            Action::Done(f) => Some(&f.map_effect),
            _ => None,
        })
        .expect("Done")
}
fn body(a: &[Action]) -> &Value {
    a.iter()
        .find_map(|a| match a {
            Action::RespondJson(200, value) => Some(value),
            _ => None,
        })
        .expect("JSON response")
}
/// The input carried by the (single) emitted `content_block_start` event.
fn emitted_start(actions: &[Action]) -> Option<&Value> {
    actions.iter().find_map(|a| match a {
        Action::Emit(ev) if ev.event == "content_block_start" => {
            Some(&ev.data["content_block"]["input"])
        }
        _ => None,
    })
}
/// Fragments the argument text the way a real CLI stream may split it.
fn fragmented(input: &str) -> Vec<Value> {
    let (head, tail) = input.split_at(input.len() / 2);
    [head, tail]
        .into_iter()
        .map(|part| {
            json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":part}})
        })
        .collect()
}
#[test]
fn interleaved_block_flushes_held_raw_in_order() {
    let mut e = exchange(
        true,
        json!([question_schema(), {"name":"other","input_schema":{"type":"object"}}]),
    );
    let raw = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
    let mut actions = begin(&mut e);
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
    for delta in fragmented(raw) {
        actions.extend(event(&mut e, delta));
    }
    // A second block starting before the first stops releases the held block
    // raw, in its original position, and does not delay the new content.
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":0}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":1}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(event(&mut e, json!({"type":"message_stop"})));
    actions.extend(record(
        &mut e,
        "ask_user_question",
        serde_json::from_str(raw).unwrap(),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    assert_eq!(
        emit_sequence(&actions),
        [
            ("message_start".into(), 0),
            ("content_block_start".into(), 0),
            ("content_block_delta".into(), 0),
            ("content_block_delta".into(), 0),
            ("content_block_start".into(), 1),
            ("content_block_delta".into(), 1),
            ("content_block_stop".into(), 0),
            ("content_block_stop".into(), 1),
            // The result re-emits the stored terminal events once.
            ("message_delta".into(), 0),
            ("message_stop".into(), 0),
        ],
        "raw order preserved across the interleaving fallback"
    );
    let fragments = emitted_deltas(&actions, 0);
    assert_eq!(
        fragments.concat(),
        raw,
        "exactly the raw bytes, as separately emitted fragments"
    );
    assert_eq!(fragments.len(), 2, "no synthetic whole-argument delta");
    // Nothing was repaired, so the unchanged turn keeps checkpoint eligibility.
    assert!(matches!(effect(&actions), MapEffect::Commit(_)));
}
fn reap(e: &mut Exchange) -> Vec<Action> {
    let mut a = e.on_stdout_eof(2);
    a.extend(e.on_stderr_eof(2));
    a.extend(e.on_exit(0, 3));
    a
}
#[test]
fn missing_stop_flushes_raw_before_boundary_without_repair() {
    let mut e = exchange(true, json!([question_schema()]));
    let raw = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
    let mut actions = begin(&mut e);
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"mcp__oc__ask_user_question","input":{}}})));
    actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":raw}})));
    // No content_block_stop: the still-open block reaches the message boundary.
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(event(&mut e, json!({"type":"message_stop"})));
    actions.extend(record(
        &mut e,
        "mcp__oc__ask_user_question",
        serde_json::from_str(raw).unwrap(),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    let starts = actions
        .iter()
        .filter(|a| {
            matches!(a, Action::Emit(ev)
                if ev.event == "content_block_start"
                    && ev.data["index"] == 0
                    && ev.data["content_block"]["type"] == "tool_use")
        })
        .count();
    assert_eq!(starts, 1, "the original start passes through exactly once");
    assert_eq!(
        emitted_deltas(&actions, 0),
        [raw],
        "original fragments pass through, unrepaired"
    );
    let stops = actions
        .iter()
        .filter(|a| {
            matches!(a, Action::Emit(ev)
                if ev.event == "content_block_stop" && ev.data["index"] == 0)
        })
        .count();
    assert_eq!(stops, 0, "no stop is fabricated");
    // Raw delivery means no repair happened; checkpoint eligibility is kept.
    assert!(matches!(effect(&actions), MapEffect::Commit(_)));
}
#[test]
fn abort_before_stop_keeps_unsuccessful_termination() {
    let mut e = exchange(true, json!([question_schema()]));
    let mut actions = begin(&mut e);
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
    actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"questions":"[""#}})));
    actions.extend(out(
        &mut e,
        json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"offline","errors":["provider aborted the stream"]}),
    ));
    actions.extend(reap(&mut e));
    let content_events = actions
        .iter()
        .filter(|a| {
            matches!(a, Action::Emit(ev)
            if matches!(
                ev.event.as_str(),
                "content_block_start" | "content_block_delta" | "content_block_stop"
            ))
        })
        .count();
    assert_eq!(content_events, 0, "no partial call and no fabricated stop");
    assert!(matches!(effect(&actions), MapEffect::Discard));
}
#[test]
fn empty_deltas_repair_the_start_input() {
    let mut e = exchange(true, json!([question_schema()]));
    let mut actions = begin(&mut e);
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{"questions":"[{\"q\":\"color?\"}]"}}})));
    actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}})));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":0}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(record(
        &mut e,
        "ask_user_question",
        json!({"questions":"[{\"q\":\"color?\"}]"}),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    let start = actions.iter().find_map(|a| match a {
        Action::Emit(ev) if ev.event == "content_block_start" => {
            Some(&ev.data["content_block"]["input"])
        }
        _ => None,
    });
    assert_eq!(
        start,
        Some(&json!({"questions":[{"q":"color?"}]})),
        "corrected arguments travel in the start when no fragments exist"
    );
    assert!(
        emitted_deltas(&actions, 0).is_empty(),
        "no duplicated argument delta"
    );
    assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
}
#[test]
fn undecodable_malformed_and_wrongly_typed_values_stay_raw() {
    let mut e = exchange(false, json!([question_schema()]));
    let cases = [
        // Undecodable string in the declared-array field.
        r#"{"questions":"not json"}"#,
        // Decodes once but not to an array.
        r#"{"questions":"42"}"#,
        // Eligible and repairable.
        r#"{"questions":"[{\"q\":\"color?\"}]"}"#,
        // Malformed outer arguments are never synthesized into an input.
        r##"{"questions":"[""##,
    ];
    let mut actions = begin(&mut e);
    for (index, input) in cases.iter().enumerate() {
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":format!("call_{index}"),"name":"ask_user_question","input":{}}})));
        for delta in fragmented(input) {
            let mut delta = delta;
            delta["index"] = json!(index);
            actions.extend(event(&mut e, delta));
        }
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":index}),
        ));
    }
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(record(&mut e, "ask_user_question", json!({})));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    let content = body(&actions)["content"].as_array().unwrap();
    assert_eq!(content.len(), 4, "identity and order preserved");
    assert_eq!(content[0]["input"], json!({"questions":"not json"}));
    assert_eq!(content[1]["input"], json!({"questions":"42"}));
    assert_eq!(content[2]["input"], json!({"questions":[{"q":"color?"}]}));
    assert_eq!(
        content[3]["input"],
        json!({}),
        "malformed fragments are not resynthesized"
    );
    assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
}
#[test]
fn mixed_batch_repairs_only_declared_array_fields() {
    let tools = json!([
        question_schema(),
        {"name":"log_entry","description":"log","input_schema":{"type":"object","properties":{
            "note":{"type":"string"}}}},
    ]);
    let mut e = exchange(false, tools);
    let mut actions = begin(&mut e);
    let batch = [
        (
            "call_a",
            "ask_user_question",
            r#"{"questions":"[{\"q\":\"color?\"}]"}"#,
        ),
        ("call_b", "log_entry", r#"{"note":"[\"saved\"]"}"#),
    ];
    for (index, (id, name, input)) in batch.iter().enumerate() {
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})));
        for delta in fragmented(input) {
            let mut delta = delta;
            delta["index"] = json!(index);
            actions.extend(event(&mut e, delta));
        }
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":index}),
        ));
    }
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    let content = body(&actions)["content"].as_array().unwrap();
    assert_eq!(content[0]["name"], "ask_user_question");
    assert_eq!(content[0]["input"], json!({"questions":[{"q":"color?"}]}));
    assert_eq!(content[1]["name"], "log_entry");
    assert_eq!(
        content[1]["input"],
        json!({"note":"[\"saved\"]"}),
        "string-typed fields never decode"
    );
    assert_eq!(content[0]["id"], "call_a");
    assert_eq!(content[1]["id"], "call_b");
    assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
}
#[test]
fn foreign_delta_flushes_held_raw_in_order() {
    let mut e = exchange(
        true,
        json!([question_schema(), {"name":"other","input_schema":{"type":"object"}}]),
    );
    let raw = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
    let mut actions = begin(&mut e);
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    ));
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
    for delta in fragmented(raw) {
        let mut delta = delta;
        delta["index"] = json!(1);
        actions.extend(event(&mut e, delta));
    }
    // A foreign delta overtaking the held block releases it raw first, in the
    // CLI's original order, before the foreign event forwards.
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":0}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":1}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(event(&mut e, json!({"type":"message_stop"})));
    actions.extend(record(
        &mut e,
        "ask_user_question",
        serde_json::from_str(raw).unwrap(),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    assert_eq!(
        emit_sequence(&actions),
        [
            ("message_start".into(), 0),
            ("content_block_start".into(), 0),
            ("content_block_start".into(), 1),
            ("content_block_delta".into(), 1),
            ("content_block_delta".into(), 1),
            ("content_block_delta".into(), 0),
            ("content_block_stop".into(), 0),
            ("content_block_stop".into(), 1),
            ("message_delta".into(), 0),
            ("message_stop".into(), 0),
        ],
        "original order preserved across the foreign-delta fallback"
    );
    let fragments = emitted_deltas(&actions, 1);
    assert_eq!(fragments.concat(), raw, "exactly the raw fragments");
    assert_eq!(fragments.len(), 2, "no synthetic whole-argument delta");
    assert!(matches!(effect(&actions), MapEffect::Commit(_)));
}
#[test]
fn foreign_stop_flushes_held_raw_in_order() {
    let mut e = exchange(
        true,
        json!([question_schema(), {"name":"other","input_schema":{"type":"object"}}]),
    );
    let raw = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
    let mut actions = begin(&mut e);
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    ));
    actions.extend(event(&mut e, json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
    for delta in fragmented(raw) {
        let mut delta = delta;
        delta["index"] = json!(1);
        actions.extend(event(&mut e, delta));
    }
    // A foreign stop overtaking the held block releases it raw first, before
    // the foreign stop forwards.
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":0}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"content_block_stop","index":1}),
    ));
    actions.extend(event(
        &mut e,
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
    ));
    actions.extend(event(&mut e, json!({"type":"message_stop"})));
    actions.extend(record(
        &mut e,
        "ask_user_question",
        serde_json::from_str(raw).unwrap(),
    ));
    actions.extend(success(&mut e));
    actions.extend(reap(&mut e));
    assert_eq!(
        emit_sequence(&actions),
        [
            ("message_start".into(), 0),
            ("content_block_start".into(), 0),
            ("content_block_start".into(), 1),
            ("content_block_delta".into(), 1),
            ("content_block_delta".into(), 1),
            ("content_block_stop".into(), 0),
            ("content_block_stop".into(), 1),
            ("message_delta".into(), 0),
            ("message_stop".into(), 0),
        ],
        "original order preserved across the foreign-stop fallback"
    );
    let fragments = emitted_deltas(&actions, 1);
    assert_eq!(fragments.concat(), raw, "exactly the raw fragments");
    assert!(matches!(effect(&actions), MapEffect::Commit(_)));
}
#[test]
fn missing_stop_stays_raw_in_json_delivery() {
    for stream in [false, true] {
        let mut e = exchange(stream, json!([question_schema()]));
        let raw = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
        let mut actions = begin(&mut e);
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
        actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":raw}})));
        // No content_block_stop anywhere: boundary and result both pass the
        // block through raw, so neither transport sees corrected arguments.
        actions.extend(event(
            &mut e,
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        ));
        actions.extend(event(&mut e, json!({"type":"message_stop"})));
        actions.extend(record(
            &mut e,
            "ask_user_question",
            serde_json::from_str(raw).unwrap(),
        ));
        actions.extend(success(&mut e));
        actions.extend(reap(&mut e));
        assert!(
            matches!(effect(&actions), MapEffect::Commit(_)),
            "raw delivery keeps checkpoint eligibility: stream={stream}"
        );
        if !stream {
            assert_eq!(
                body(&actions)["content"][0]["input"],
                json!({"questions":"[{\"q\":\"color?\"}]"}),
                "the incomplete block is never presented repaired"
            );
        }
    }
}
#[test]
fn assistant_record_never_rewrites_a_streamed_tools_schema() {
    // The streamed wire name mcp__oc__q matches only its own string-typed
    // declaration, so the block passes through unrepaired. A later record with
    // the same id under the array-typed mcp__oc__r declaration must not
    // substitute that schema; a record-only call still repairs under its own
    // wire name.
    let tools = json!([
        {"name":"mcp__oc__q","input_schema":{"type":"object","properties":{"value":{"type":"string"}}}},
        {"name":"mcp__oc__r","input_schema":{"type":"object","properties":{"value":{"type":"array"}}}},
    ]);
    let raw = json!({"value":"[]"});
    let normalized = json!({"value":[]});
    for stream in [false, true] {
        for with_events in [false, true] {
            let mut e = exchange(stream, tools.clone());
            let mut actions = vec![];
            if with_events {
                actions.extend(begin(&mut e));
                actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"mcp__oc__q","input":{}}})));
                actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":raw.to_string()}})));
                actions.extend(event(
                    &mut e,
                    json!({"type":"content_block_stop","index":0}),
                ));
                actions.extend(event(
                    &mut e,
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                ));
            }
            actions.extend(record(&mut e, "mcp__oc__r", raw.clone()));
            actions.extend(success(&mut e));
            actions.extend(reap(&mut e));
            if with_events {
                assert!(
                    matches!(effect(&actions), MapEffect::Commit(_)),
                    "the streamed decision stands: stream={stream}"
                );
            } else {
                assert!(
                    matches!(effect(&actions), MapEffect::Discard),
                    "the record-only call repairs under its own wire name: stream={stream}"
                );
            }
            if !stream {
                let expected = if with_events { &raw } else { &normalized };
                assert_eq!(
                    &body(&actions)["content"][0]["input"],
                    expected,
                    "stream={stream}, with_events={with_events}"
                );
            }
        }
    }
}
#[test]
fn malformed_deltas_leave_a_repairable_start_input_raw() {
    let malformed = r#"{"questions":"#;
    let good = r#"{"questions":"[{\"q\":\"color?\"}]"}"#;
    for stream in [false, true] {
        let mut e = exchange(stream, json!([question_schema()]));
        let mut actions = begin(&mut e);
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_0","name":"ask_user_question","input":{"questions":"[{\"q\":\"color?\"}]"}}})));
        actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":malformed}})));
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":0}),
        ));
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"ask_user_question","input":{}}})));
        actions.extend(event(&mut e, json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":good}})));
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":1}),
        ));
        actions.extend(event(
            &mut e,
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        ));
        actions.extend(out(
            &mut e,
            json!({"type":"assistant","uuid":"u2","session_id":"offline","message":{"content":[
                {"type":"tool_use","id":"call_0","name":"ask_user_question","input":{}},
                {"type":"tool_use","id":"call_1","name":"ask_user_question","input":{}}
            ]}}),
        ));
        actions.extend(success(&mut e));
        actions.extend(reap(&mut e));
        if stream {
            assert_eq!(
                emitted_deltas(&actions, 0),
                [malformed],
                "malformed fragments pass through unrepaired"
            );
            assert_eq!(
                emitted_deltas(&actions, 1),
                [json!({"questions":[{"q":"color?"}]}).to_string()],
                "the independently valid sibling still repairs"
            );
        } else {
            let content = body(&actions)["content"].as_array().unwrap();
            assert_eq!(
                content[0]["input"],
                json!({"questions":"[{\"q\":\"color?\"}]"}),
                "the start input is never repaired behind malformed deltas"
            );
            assert_eq!(
                content[1]["input"],
                json!({"questions":[{"q":"color?"}]}),
                "the independently valid sibling still repairs"
            );
        }
        assert!(
            matches!(effect(&actions), MapEffect::Discard),
            "the sibling repair discards the checkpoint: stream={stream}"
        );
    }
}
#[test]
fn numeric_tokens_that_cannot_round_trip_block_repair() {
    // An unrelated wide integer would change tokens when the repaired object
    // travels as one complete delta, so the whole block passes through raw;
    // an integer the configured representation reproduces exactly repairs.
    let wide = r#"{"questions":"[{\"q\":\"color?\"}]","numeric_id":18446744073709551617}"#;
    let exact = r#"{"questions":"[{\"q\":\"color?\"}]","numeric_id":18446744073709551615}"#;
    for (arguments, repaired) in [(wide, false), (exact, true)] {
        for stream in [false, true] {
            let mut e = exchange(stream, json!([question_schema()]));
            let mut actions = begin(&mut e);
            actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
            actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}})));
            actions.extend(event(
                &mut e,
                json!({"type":"content_block_stop","index":0}),
            ));
            actions.extend(event(
                &mut e,
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            ));
            actions.extend(record(
                &mut e,
                "ask_user_question",
                serde_json::from_str(arguments).unwrap(),
            ));
            actions.extend(success(&mut e));
            actions.extend(reap(&mut e));
            if stream {
                let fragments = emitted_deltas(&actions, 0);
                if repaired {
                    let mut expected = serde_json::from_str::<Value>(arguments).unwrap();
                    expected["questions"] = json!([{"q":"color?"}]);
                    assert_eq!(
                        fragments,
                        [expected.to_string()],
                        "corrected arguments travel as one complete delta: {arguments}"
                    );
                } else {
                    assert_eq!(
                        fragments.concat(),
                        arguments,
                        "exact raw tokens pass through unrepaired"
                    );
                }
            } else {
                let input = &body(&actions)["content"][0]["input"];
                if repaired {
                    assert_eq!(input["questions"], json!([{"q":"color?"}]));
                    assert_eq!(input["numeric_id"], json!(18446744073709551615u64));
                } else {
                    assert_eq!(
                        input["questions"],
                        json!("[{\"q\":\"color?\"}]"),
                        "not repaired: {arguments}"
                    );
                    assert!(input["numeric_id"].is_number());
                }
            }
            assert_eq!(
                matches!(effect(&actions), MapEffect::Commit(_)),
                !repaired,
                "stream={stream} {arguments}"
            );
        }
    }
}
#[test]
fn idle_gap_without_a_queued_hook_waits_for_the_real_stop() {
    // The idle backstop belongs to queued hooks only. An argument hold is
    // released by its real stop, the result boundary, or an interleaving
    // block -- never by an idle tick alone.
    let config = Config {
        hold_idle_ms: 1000,
        ..Config::new("/empty")
    };
    let request_for = |stream: bool| {
        request::parse(
            json!({"model":"m","max_tokens":64,"stream":stream,
                "messages":[{"role":"user","content":"offline"}],"tools":[question_schema()]})
            .to_string()
            .as_bytes(),
            &[],
        )
        .unwrap()
    };
    let typed = json!({"questions":[{"q":"color?"}]});
    let repairable = r#"{"questions":"[]"}"#;
    for stream in [false, true] {
        for (start_input, fragment, corrected) in [
            (typed.clone(), None, typed.clone()),
            (
                json!({"questions":"[]"}),
                Some(repairable),
                json!({"questions":[]}),
            ),
        ] {
            let (mut e, _) = Exchange::new(
                request_for(stream),
                &SessionMap::default(),
                config.clone(),
                0,
            );
            let mut actions = begin(&mut e);
            actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":start_input.clone()}})));
            if let Some(text) = fragment {
                actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":text}})));
            }
            let tick = e.on_tick(1500);
            assert!(
                !tick.iter().any(
                    |a| matches!(a, Action::Emit(ev) if ev.event.starts_with("content_block"))
                ),
                "the idle backstop without a queued hook leaves the block held: stream={stream}"
            );
            // The late real stop settles the block exactly like any other.
            actions.extend(event(
                &mut e,
                json!({"type":"content_block_stop","index":0}),
            ));
            actions.extend(event(
                &mut e,
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            ));
            actions.extend(record(&mut e, "ask_user_question", start_input.clone()));
            actions.extend(success(&mut e));
            actions.extend(reap(&mut e));
            if stream {
                if fragment.is_some() {
                    assert_eq!(
                        emitted_deltas(&actions, 0),
                        [corrected.to_string()],
                        "the late stop still repairs: stream={stream}"
                    );
                } else {
                    let start = actions.iter().find_map(|a| match a {
                        Action::Emit(ev) if ev.event == "content_block_start" => {
                            Some(&ev.data["content_block"]["input"])
                        }
                        _ => None,
                    });
                    assert_eq!(start, Some(&corrected));
                }
            } else {
                assert_eq!(
                    &body(&actions)["content"][0]["input"],
                    &corrected,
                    "stream={stream}"
                );
            }
            if fragment.is_some() {
                assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
            } else {
                assert!(
                    matches!(effect(&actions), MapEffect::Commit(_)),
                    "an already-typed call keeps normal checkpoint eligibility: stream={stream}"
                );
                assert_eq!(e.checkpoint_reason(), None);
            }
        }
    }
}
#[test]
fn duplicate_tool_use_ids_keep_arguments_per_block() {
    // Two streamed blocks may share a tool-use id. Correction is bound to the
    // streamed block position, so the ineligible block keeps its own
    // arguments instead of receiving the eligible block's corrected input.
    let tools = json!([
        question_schema(),
        {"name":"other","input_schema":{"type":"object","properties":{"value":{"type":"string"}}}},
    ]);
    for stream in [false, true] {
        let mut e = exchange(stream, tools.clone());
        let mut actions = begin(&mut e);
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{"questions":"[]"}}})));
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":0}),
        ));
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"other","input":{"value":"keep"}}})));
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":1}),
        ));
        actions.extend(event(
            &mut e,
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        ));
        actions.extend(out(
            &mut e,
            json!({"type":"assistant","uuid":"u1","session_id":"offline","message":{"content":[
                {"type":"tool_use","id":"call","name":"ask_user_question","input":{}},
                {"type":"tool_use","id":"call","name":"other","input":{}}
            ]}}),
        ));
        actions.extend(success(&mut e));
        actions.extend(reap(&mut e));
        if stream {
            let starts: Vec<(u64, &Value)> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Emit(ev) if ev.event == "content_block_start" => Some((
                        ev.data["index"].as_u64().unwrap_or_default(),
                        &ev.data["content_block"]["input"],
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(
                starts,
                [(0, &json!({"questions":[]})), (1, &json!({"value":"keep"}))],
                "each position delivers its own arguments: stream={stream}"
            );
        } else {
            let content = body(&actions)["content"].as_array().unwrap();
            assert_eq!(
                content[0]["input"],
                json!({"questions":[]}),
                "the eligible block repairs at its own position"
            );
            assert_eq!(
                content[1]["input"],
                json!({"value":"keep"}),
                "the ineligible block keeps its own arguments"
            );
        }
        assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
    }
}
#[test]
fn duplicate_ids_keep_fragment_accumulation_per_block() {
    // Fragments accumulate by block position too: two normally settled
    // blocks that share a tool-use id repair from their own fragments
    // rather than one concatenated string keyed by that id.
    let tools = json!([
        question_schema(),
        {"name":"second","input_schema":{"type":"object","properties":{
            "items":{"type":"array","items":{"type":"number"}}}}},
    ]);
    let first = r#"{"questions":"[{\"q\":\"a\"}]"}"#;
    let second = r#"{"items":"[1,2]"}"#;
    let (head, tail) = second.split_at(second.len() / 2);
    for stream in [false, true] {
        let mut e = exchange(stream, tools.clone());
        let mut actions = begin(&mut e);
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":{}}})));
        for delta in fragmented(first) {
            actions.extend(event(&mut e, delta));
        }
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":0}),
        ));
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"second","input":{}}})));
        for text in [head, tail] {
            actions.extend(event(&mut e, json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":text}})));
        }
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":1}),
        ));
        actions.extend(event(
            &mut e,
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        ));
        actions.extend(out(
            &mut e,
            json!({"type":"assistant","uuid":"u1","session_id":"offline","message":{"content":[
                {"type":"tool_use","id":"call","name":"ask_user_question","input":{}},
                {"type":"tool_use","id":"call","name":"second","input":{}}
            ]}}),
        ));
        actions.extend(success(&mut e));
        actions.extend(reap(&mut e));
        let corrected_first = json!({"questions":[{"q":"a"}]});
        let corrected_second = json!({"items":[1,2]});
        if stream {
            assert_eq!(
                emitted_deltas(&actions, 0),
                [corrected_first.to_string()],
                "the first block repairs from its own fragments"
            );
            assert_eq!(
                emitted_deltas(&actions, 1),
                [corrected_second.to_string()],
                "the second block repairs from its own fragments, not a shared accumulator"
            );
        } else {
            let content = body(&actions)["content"].as_array().unwrap();
            assert_eq!(content[0]["input"], corrected_first);
            assert_eq!(content[1]["input"], corrected_second);
        }
        assert!(matches!(effect(&actions), MapEffect::Discard), "repaired");
    }
}
#[test]
fn malformed_partial_json_payloads_disable_repair() {
    // An absent or non-string payload is a malformed argument record, not an
    // empty fragment: the repairable start input stays raw everywhere instead
    // of being silently corrected. A present empty string keeps the repair.
    let start = json!({"questions":"[]"});
    let corrected = json!({"questions":[]});
    for stream in [false, true] {
        for (label, partial_json) in [
            ("null payload", Some(json!(null))),
            ("missing payload", None),
            ("non-string payload", Some(json!(5))),
        ] {
            let mut e = exchange(stream, json!([question_schema()]));
            let mut actions = begin(&mut e);
            actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":start.clone()}})));
            let mut delta =
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta"}});
            if let Some(value) = partial_json {
                delta["delta"]["partial_json"] = value;
            }
            actions.extend(event(&mut e, delta));
            actions.extend(event(
                &mut e,
                json!({"type":"content_block_stop","index":0}),
            ));
            actions.extend(event(
                &mut e,
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            ));
            actions.extend(record(&mut e, "ask_user_question", start.clone()));
            actions.extend(success(&mut e));
            actions.extend(reap(&mut e));
            if stream {
                assert_eq!(
                    emitted_start(&actions),
                    Some(&start),
                    "raw start input behind a {label}: stream={stream}"
                );
                assert!(
                    emitted_deltas(&actions, 0).is_empty(),
                    "no corrected delta behind a {label}"
                );
            } else {
                assert_eq!(
                    &body(&actions)["content"][0]["input"],
                    &start,
                    "not repaired behind a {label}"
                );
            }
            assert!(
                matches!(effect(&actions), MapEffect::Commit(_)),
                "unrepaired delivery keeps normal checkpoint eligibility: {label}"
            );
        }
        // The distinction: a present empty string is a valid empty delta and
        // the repairable start input still repairs.
        let mut e = exchange(stream, json!([question_schema()]));
        let mut actions = begin(&mut e);
        actions.extend(event(&mut e, json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"ask_user_question","input":start.clone()}})));
        actions.extend(event(&mut e, json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}})));
        actions.extend(event(
            &mut e,
            json!({"type":"content_block_stop","index":0}),
        ));
        actions.extend(event(
            &mut e,
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        ));
        actions.extend(record(&mut e, "ask_user_question", start.clone()));
        actions.extend(success(&mut e));
        actions.extend(reap(&mut e));
        if stream {
            assert_eq!(
                emitted_start(&actions),
                Some(&corrected),
                "an empty string delta still repairs: stream={stream}"
            );
        } else {
            assert_eq!(
                &body(&actions)["content"][0]["input"],
                &corrected,
                "an empty string delta still repairs"
            );
        }
    }
}
