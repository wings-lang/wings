use super::{assert_error, checked};

#[test]
fn stop_only_terminates_self_in_a_handler_without_reply() {
    checked("actor P { on done { self.stop() } }");
    assert_error(
        "actor P { on done { let other = spawn P(); other.stop() } }",
        "T012",
        "unknown method",
    );
    assert_error("actor P { on done { self.stop(1) } }", "T013", "expects 0");
    assert_error(
        "actor P { on done -> () { self.stop() } }",
        "T018",
        "without a reply",
    );
    assert_error(
        "actor P { on done -> int { self.stop(); 1 } }",
        "T018",
        "without a reply",
    );
    assert_error(
        "actor P { fn bad() { self.stop() } on done {} }",
        "T018",
        "only supported in handlers",
    );
}
