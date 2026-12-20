//! Pictures an agent's reply names, shown to a client: the agent's CLI is
//! driven by hand and says its reply in pieces, as a model does.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, start};
use burrow_provider::ProviderEvent;
use burrow_provider::controlled::ControlledProvider;
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

fn png(tail: &str) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n", tail.as_bytes()].concat()
}

fn scratch(parent: &Path) -> PathBuf {
    let dir = parent.join(format!("burrow-reply-images-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The text of each reply in the agent's timeline, its pieces joined.
async fn replies(client: &mut Client, agent: &str) -> Vec<String> {
    let page = client
        .request(
            json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                   "direction": "tail", "limit": 100, "projection": "canonical"}),
            WITHIN,
        )
        .await
        .expect("timeline");
    let mut replies: Vec<String> = Vec::new();
    let mut last = Value::Null;
    for entry in page["entries"].as_array().unwrap() {
        let item = &entry["item"];
        if item["type"] == "assistant_message" {
            let text = item["text"].as_str().unwrap();
            match replies.last_mut() {
                Some(reply) if last == "assistant_message" => reply.push_str(text),
                _ => replies.push(text.to_string()),
            }
        }
        last = item["type"].clone();
    }
    replies
}

/// What crusteo and Skiff do with a reply: find its images, and read each.
async fn pictures(client: &mut Client, reply: &str, cwd: &Path) -> Vec<Result<String, String>> {
    let (files, _) = fleet::images::markdown_files(reply, cwd.to_str());
    let mut pictures = Vec::new();
    for file in files {
        let answer = client.request(file.request(), WITHIN).await.expect("read");
        pictures.push(fleet::images::image_from_reply(&answer).map(|image| image.data.to_string()));
    }
    pictures
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_sees_the_picture_each_reply_was_written_with() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let cwd = scratch(&std::env::temp_dir());
    let outside = scratch(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let daemon = Daemon::new(Config::ephemeral());
    let (provider, mut sessions) = ControlledProvider::new("controlled");
    daemon.agents.register(Arc::new(provider));
    let running = start(daemon).await.expect("start");
    let mut client = Client::connect(&running.local_addr.to_string())
        .await
        .expect("connect");
    let created = client
        .request(
            json!({"type": "agent.create.request", "labels": {},
                   "config": {"provider": "controlled", "cwd": cwd.to_string_lossy()}}),
            WITHIN,
        )
        .await
        .expect("create");
    let agent = created["agent"]["id"].as_str().unwrap().to_string();

    let shot = cwd.join("shot.png");
    let secret = outside.join("secret.png");
    std::fs::write(&secret, png("secret")).unwrap();
    let mut cli = None;
    for round in ["first", "second"] {
        std::fs::write(&shot, png(round)).unwrap();
        let sent = client
            .request(
                json!({"type": "send_agent_message_request", "agentId": agent, "text": round,
                       "messageId": uuid::Uuid::new_v4().to_string()}),
                WITHIN,
            )
            .await
            .expect("send");
        assert_eq!(sent["accepted"], true, "{sent}");
        if cli.is_none() {
            cli = Some(sessions.next().await);
        }
        let cli = cli.as_mut().unwrap();
        let turn = cli.prompt().await.turn_id;
        cli.started(&turn);
        let reply = format!(
            "Done! ![the {round}](shot.png) and ![no](<{}>).",
            secret.to_string_lossy().replace('\\', "/")
        );
        // Slower than rows are joined, so the link is cut where it falls; and
        // with usage told in the middle of it, as Codex does.
        let letters: Vec<char> = reply.chars().collect();
        for piece in letters.chunks(7) {
            cli.reply(&turn, &piece.iter().collect::<String>());
            cli.emit(ProviderEvent::UsageUpdated { usage: json!({}) });
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        cli.complete(&turn);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while replies(&mut client, &agent)
            .await
            .last()
            .is_none_or(|r| !r.ends_with(")."))
        {
            assert!(tokio::time::Instant::now() < deadline, "no reply");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    // Overwritten by the second reply, and gone by the time anyone looks.
    std::fs::remove_file(&shot).unwrap();

    let replies = replies(&mut client, &agent).await;
    assert_eq!(replies.len(), 2, "{replies:?}");
    for (reply, round) in replies.iter().zip(["first", "second"]) {
        assert!(
            reply.starts_with(&format!("Done! ![the {round}](")),
            "{reply}"
        );
        let pictures = pictures(&mut client, reply, &cwd).await;
        assert_eq!(pictures.len(), 2, "{reply}");
        assert_eq!(pictures[0], Ok(STANDARD.encode(png(round))), "{reply}");
        // Unless the checkout itself is in the temporary folder.
        if !outside.starts_with(std::env::temp_dir()) && !outside.starts_with("/tmp") {
            assert!(pictures[1].is_err(), "a file outside its folders: {reply}");
        }
    }

    client.close().await;
    running.shutdown().await;
    for dir in [cwd, outside] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
