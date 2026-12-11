//! Skiff's sign-in form. Like skiff_find.rs, these read the page itself:
//! there is no browser here.

#[test]
fn the_sign_in_form_stays_until_a_token_is_given() {
    let page = include_str!("../src/web/index.html");
    let chrome = page
        .split_once("function drawChrome() {")
        .expect("drawChrome")
        .1;
    assert!(
        chrome.trim_start().starts_with("if (signingIn) return;"),
        "the 30-second redraw does not put the map over the form"
    );
    assert!(
        page.contains("if (!ws && !signingIn) connect();"),
        "coming back to the page does not reconnect and empty the form"
    );
    let sign_in = page
        .split_once("function signIn(problem) {")
        .expect("signIn")
        .1;
    assert!(sign_in.contains("signingIn = true;"));
    assert!(
        sign_in.contains("keepToken(input.value.trim()); signingIn = false; connect();"),
        "a given token is kept even where storage is refused"
    );
}
