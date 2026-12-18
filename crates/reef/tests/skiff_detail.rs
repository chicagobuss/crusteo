//! Skiff's detail boxes, under a tool call or a message between agents. Like
//! skiff_find.rs, these read the page itself: there is no browser here.

#[test]
fn a_detail_wraps_and_scrolls_down_in_a_box_of_its_own() {
    let page = include_str!("../src/web/index.html");
    let rule = page
        .lines()
        .find(|line| line.starts_with(".detail pre {"))
        .expect("the detail box's own rule");
    for part in [
        "white-space: pre-wrap",
        "overflow: hidden auto",
        "max-height:",
    ] {
        assert!(rule.contains(part), "{part} is missing from {rule}");
    }
}

#[test]
fn a_redraw_keeps_where_a_detail_was_scrolled_to() {
    let page = include_str!("../src/web/index.html");
    let draw = page
        .split_once("function drawConv() {")
        .expect("drawConv")
        .1;
    assert!(
        draw.contains("if (held(pane) || boxMoving || selectingIn("),
        "a redraw waits while a box scrolls"
    );
    assert!(
        draw.contains("box.scrollTop = box.section.top || 0"),
        "a box made anew goes back to where it was"
    );
}
