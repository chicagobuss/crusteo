//! Skiff's page is one HTML file. These tests read that file: there is no
//! browser here, and the functions that open a conversation live in it.

#[test]
fn a_find_hit_opens_its_conversation() {
    let page = include_str!("../src/web/index.html");
    let open = page
        .split_once("function openFindHit")
        .expect("openFindHit")
        .1;
    let body = open.split_once("function drawFind").expect("drawFind").0;
    assert!(
        page.contains("row.onclick = () => openFindHit(h)"),
        "a hit's row opens through openFindHit"
    );
    assert!(
        body.contains("enterNear(key, null, title)"),
        "off the conversation, a hit grows into it the way a card does"
    );
    assert!(
        page.contains("n.dataset.at === find.jump.at"),
        "once the entry's time is loaded, the conversation opens there"
    );
}

#[test]
fn a_question_survives_a_hosts_push_and_an_ask_keeps_its_agents() {
    let page = include_str!("../src/web/index.html");
    assert!(
        page.contains(
            "if (findQuestion(draft.value) === null && document.activeElement !== draft)"
        ),
        "a hosts or settings push must not replace a question being typed"
    );
    assert!(
        page.contains("for (const agent of a.agents || [])"),
        "an answer's agents are shown when it has no hits"
    );
    assert!(
        !page.contains("a.answer || find.answer"),
        "a frame that drops the answer must not leave the old one up"
    );
    assert!(
        page.contains("const body = await r.json()"),
        "a slow body is applied only if it is still the query on screen"
    );
    let parsed = page
        .split_once("const body = await r.json()")
        .expect("json")
        .1;
    assert!(
        parsed.contains("if (find.ctrl === ctrl) take(body)"),
        "the query is checked again after the body is read"
    );
}
