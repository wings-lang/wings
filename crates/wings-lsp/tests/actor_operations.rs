mod support;

use support::{URI, open, open_clean, position_json, query_at, server};

#[test]
fn local_handles_are_rejected_at_the_message_parameter() {
    for handle in ["timer", "mon", "req"] {
        let text = format!("actor Peer {{\n  pub on accept(value: {handle}) {{}}\n}}");
        let messages = open(&mut server(), URI, 1, &text);
        let diagnostic = &messages[0]["params"]["diagnostics"][0];
        assert_eq!(diagnostic["code"], "T011", "{diagnostic}");
        assert_eq!(
            diagnostic["message"],
            format!("{handle} is not supported in message parameters")
        );
        assert_eq!(
            diagnostic["range"]["start"],
            position_json(&text, text.find(handle).unwrap()),
            "{diagnostic}"
        );
    }
}

#[test]
fn wrong_receivers_and_local_handles_point_at_the_offending_source() {
    for (body, site) in [
        ("let number = 42\nlet _ = number.demonitor()", "demonitor"),
        (
            "let alarm = self.send_after(1s, tick)\nlet _ = alarm.demonitor()",
            "demonitor",
        ),
        (
            "let alarm = self.send_after(1s, tick)\npeer.tell(accept(alarm))",
            "alarm",
        ),
        (
            "let watch = self.monitor(ended)\npeer.tell(accept(watch))",
            "watch",
        ),
    ] {
        let text = format!(
            "actor Peer {{ pub on accept(value: int) {{}} }}\nactor Main {{ on tick {{}}\non down ended(dead: pid<Main>, reason: ExitReason) {{}}\non start {{ let peer = spawn Peer()\n{body}\n}} }}"
        );
        let messages = open(&mut server(), URI, 1, &text);
        let errors = &messages[0]["params"]["diagnostics"];
        let offset = text.rfind(site).unwrap();
        assert!(
            errors.as_array().unwrap().iter().any(|error| {
                error["severity"] == 1
                    && error["range"]["start"] == position_json(&text, offset)
                    && error["range"]["end"] == position_json(&text, offset + site.len())
            }),
            "{body}: {errors}"
        );
    }
}

#[test]
fn actor_operations_share_return_types_with_hover_and_completion() {
    let text = "actor Main { on tick {} on start { let alarm = self.send_after(1s, tick)
let _ = alarm.cancel()
let watch = self.monitor(ended)
let _ = watch.demonitor() } on down ended(dead: pid<Main>, reason: ExitReason) {} }";
    let mut server = server();
    open_clean(&mut server, text);
    for (name, detail) in [
        ("send_after", "pid.send_after(duration, msg) -> timer"),
        ("monitor", "pid.monitor(handler) -> mon"),
        ("cancel", "timer.cancel() -> bool"),
        ("demonitor", "mon.demonitor() -> bool"),
    ] {
        let offset = text.find(name).unwrap();
        assert_eq!(
            query_at(&mut server, "textDocument/hover", text, offset)["result"]["contents"]["value"],
            detail
        );
        let completion = query_at(&mut server, "textDocument/completion", text, offset);
        assert!(
            completion["result"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == name && item["detail"] == detail),
            "{name}"
        );
    }
}
