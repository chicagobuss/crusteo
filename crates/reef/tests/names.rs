//! The agents a conversation's rows name, whatever the rows call them by.

mod support;

use reef::fake::{self, FakeDaemon};
use serde_json::{Value, json};
use support::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_row_names_an_agent_on_another_host_by_the_start_of_its_id() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    let b = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&b, "b");
    b.upsert_agent(fake::agent(
        "2360e770-a4e6-489d",
        "wks_b_1",
        "Prepare the release",
        "2026-10-17T09:00:00.000Z",
        json!({}),
    ));
    for (n, to) in ["2360e770", "agt_a_sub", "Prepare the release", "0badf00d-1"]
        .iter()
        .enumerate()
    {
        a.seed_row(
            "agt_a_orch",
            "autonomous-turn-9",
            &format!("2026-10-17T09:4{n}:00.000Z"),
            json!({"type": "tool_call", "callId": format!("c-to-{n}"),
                "name": "mcp__paseo__send_agent_prompt",
                "detail": {"type": "unknown", "input": {"agentId": to, "prompt": "Go."},
                           "output": {"status": "accepted"}},
                "status": "completed", "error": null}),
        );
    }
    let addr = reef_with(&[("example-a", &a), ("example-b", &b)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("both hosts", |p| p.keys("all").len() == 11)
        .await;
    phone
        .send(
            json!({"type": "subscribe", "id": "conv", "view": "conversation",
                     "host": "example-a", "agent": "agt_a_orch", "turns": 20}),
        )
        .await;
    let named = |p: &Phone| -> Vec<Value> {
        let Some(view) = p.views.get("conv") else {
            return Vec::new();
        };
        (view.parts.iter())
            .flat_map(|turn| turn["items"].as_array().unwrap())
            .map(|item| item["agent"].clone())
            .filter(|agent| agent.is_object())
            .collect()
    };
    phone.until("the rows", |p| named(p).len() == 4).await;
    let there = json!({"id": "2360e770-a4e6-489d", "title": "Prepare the release",
                       "host": "example-b", "lead": false, "known": true});
    assert_eq!(
        named(&phone),
        [
            there.clone(),
            json!({"id": "agt_a_sub", "title": "Check the invoice totals", "lead": false,
                   "known": true}),
            there,
            json!({"id": "0badf00d-1", "title": "0badf00d", "lead": false, "known": false}),
        ]
    );
}
