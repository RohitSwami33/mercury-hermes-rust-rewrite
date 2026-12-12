use super::*;

#[test]
fn stock_refresh_keeps_the_live_suffix_and_continues_after_a_correction() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut rows: Vec<_> = (0..100).map(|i| json!({"role":"user","content":"repeat",
            "display_metadata":{"submission_id":i.to_string()}})).collect();
        rows.extend([
            json!({"role":"user","content":"saved prompt","display_metadata":"{\"submission_id\":\"current\"}"}),
            json!({"role":"assistant","content":"🌒 look","tool_calls":[{"id":"tool","function":{"name":"read"}}]}),
            json!({"role":"tool","tool_call_id":"tool","content":"ok"}),
            json!({"role":"user","content":"redirect","display_kind":"steer"}),
        ]);
        let snap = json!({"running":true,"messages":rows,"inflight":{"user":"repeat","display_metadata":{"submission_id":"current"},
            "assistant":"🌒 look\n\nstartnext","corrections":["redirect"],"correction_offsets":[13]}});
        let history = remote::history(&snap).unwrap();
        assert_eq!(history.turns.len(),101);
        assert_eq!(history.turns.last().unwrap().prompt,"saved prompt");
        let native = json!({"native_history": history, "running":true, "messages":[], "inflight":{"user":"foreign","assistant":"foreign"}});
        assert_eq!(remote::history(&native).unwrap(),history);
        app.accept_snapshot(history);
        let _ = app.gateway_update(remote::Update::Deltas(vec![json!({"payload":{"offset":4,"text":"!"}})]));
        let turn = app.history.turns.last().unwrap();
        assert!(matches!(&turn.entries[..], [
            Entry::Assistant{text:comment, calls,..},Entry::Tool{id,..},Entry::Assistant{text:before,..},
            Entry::User{text:redirect},Entry::Assistant{text:after,..}
        ] if comment=="🌒 look" && calls.len()==1 && id=="tool" && before=="start" && redirect=="redirect" && after=="next!"));
        let separate = remote::history(&json!({"running":true,
            "messages":[{"role":"user","content":"repeat","display_metadata":{"submission_id":"old"}}],
            "inflight":{"user":"repeat","assistant":"new","display_metadata":{"submission_id":"new"}}})).unwrap();
        assert_eq!(separate.turns.len(),2);
        assert!(separate.turns[0].entries.is_empty());
    });
}
