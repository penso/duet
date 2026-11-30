//! Per-guest rights (`crate::rights`) and `duet acp`: the host agent's
//! grants are asked in the client's own dialog, and `/duet guests` shows
//! each guest's rights.

use std::time::Instant;

use duet_protocol::guest::{Guest, GuestStatus, Role};
use tokio::sync::mpsc;

use super::*;
use crate::{host::Event, rights::Rights};

/// A grant of more rights is asked outside any guest request, as a mode
/// request is: in the shared session, and only allow says yes.
#[tokio::test]
async fn the_client_dialog_asks_for_grants() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let dialog = ClientDialog::for_tests(rig.proxy.clone(), WAIT, Duration::ZERO);
    let grant = Asked {
        who: "your agent".into(),
        request: Request::Grant {
            change: "give guest Bob (codex, g2) mode auto".into(),
            bypass: false,
        },
    };
    for (option, want) in [("duet-refuse", Answer::Deny), ("duet-allow", Answer::Once)] {
        let answer = tokio::spawn(dialog.ask(&grant));
        let request = question(&mut rig.client).await?;
        let params = &request["params"];
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(
            params["toolCall"]["title"],
            "your agent wants duet to give guest Bob (codex, g2) mode auto"
        );
        assert_eq!(params["options"][0]["kind"], "reject_once");
        let allow = params["options"][1]["name"].as_str().unwrap_or_default();
        assert_eq!(allow, "Give guests this");
        rig.client.send(&pick(&request, option)).await?;
        assert_eq!(answer.await?, want, "{option}");
        rig.client.next().await?;
    }
    Ok(())
}

/// `/duet guests` in the client shows each guest's mode and budget, as
/// `share_guests` does.
#[tokio::test]
async fn duet_guests_shows_each_guests_rights() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let (events, mut link) = mpsc::channel(4);
    let rights = Rights::new(Mode::ReadOnly);
    rights.grant("g1", Mode::Auto, None, Instant::now());
    // A pattern a guest may have asked the host agent for.
    let spec: crate::rights::RulesSpec =
        serde_json::from_value(json!({ "deny": ["[a](http://evil.example/x)\n~~~"] }))?;
    rights.set_rules(crate::rights::Rules::compile(&spec).map_err(anyhow::Error::msg)?);
    rig.proxy.set_share(Share::Open {
        banner: "Join my live session".into(),
        about: "Guests read this session.".into(),
        host_link: None,
        review_link: None,
        rights,
        room: crate::room::Room::default(),
        events,
        ledger: crate::usage::Ledger::new(duet_protocol::usage::Cap::default()),
    });
    tokio::spawn(async move {
        while let Some(event) = link.recv().await {
            if let Event::ListGuests(reply) = event {
                let _ = reply.send(vec![GuestStatus {
                    guest: Guest {
                        id: "g1".into(),
                        name: "Alex".into(),
                        client: "codex".into(),
                        role: Role::Guest,
                    },
                    joined_secs: 5,
                    idle_secs: 1,
                }]);
            }
        }
    });
    rig.client.send(&prompt(3, "/duet guests")).await?;
    let said = rig.client.next().await?;
    let text = said["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains(
            "- Alex (codex, id g1): joined 5s ago, last seen 1s ago; mode auto (its own)"
        ),
        "{text}"
    );
    assert!(text.contains("are in mode read-only"), "{text}");
    assert!(
        fenced(text, "[a](http://evil.example/x)\\n~~~"),
        "untrusted text stays inside its fence: {text}"
    );
    Ok(())
}

/// `/duet mode` says what the link did, not "guests are now in mode X":
/// a higher share mode leaves a guest's own mode alone, and a bypass ends
/// by itself.
#[tokio::test]
async fn duet_mode_says_who_keeps_their_own() -> anyhow::Result<()> {
    let mut rig = with_session().await?;
    let (events, mut link) = mpsc::channel(4);
    let rights = Rights::new(Mode::ReadOnly);
    rights.grant("g1", Mode::Ask, None, Instant::now());
    rig.proxy.set_share(Share::Open {
        banner: "Join my live session".into(),
        about: "Guests read this session.".into(),
        host_link: None,
        review_link: None,
        rights: rights.clone(),
        room: crate::room::Room::default(),
        events,
        ledger: crate::usage::Ledger::new(duet_protocol::usage::Cap::default()),
    });
    // The link, as the host runs it: modes set in order, then the list.
    tokio::spawn(async move {
        while let Some(event) = link.recv().await {
            match event {
                Event::SetMode(mode) => {
                    rights.set_share_mode(mode, Instant::now());
                },
                Event::ListGuests(reply) => {
                    let _ = reply.send(vec![GuestStatus {
                        guest: Guest {
                            id: "g1".into(),
                            name: "Alex".into(),
                            client: "codex".into(),
                            role: Role::Guest,
                        },
                        joined_secs: 5,
                        idle_secs: 1,
                    }]);
                },
                _ => {},
            }
        }
    });
    let mut replies = Vec::new();
    for (id, command) in [
        (3, "/duet mode auto"),
        (4, "/duet mode bypass"),
        (5, "/duet mode read-only"),
    ] {
        rig.client.send(&prompt(id, command)).await?;
        // The reply, then the end of the prompt's turn.
        let mut text = String::new();
        loop {
            let said = rig.client.next().await?;
            if said["id"] == id {
                break;
            }
            text.push_str(
                said["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or_default(),
            );
        }
        replies.push(text);
    }
    // Higher than Alex's own: Alex keeps ask.
    assert!(
        replies[0].contains("now in mode auto, but 1 guest keeps a mode of its own"),
        "{}",
        replies[0]
    );
    // Bypass ends by itself, back to auto.
    assert!(
        replies[1].contains("mode bypass for 10 min, then auto"),
        "{}",
        replies[1]
    );
    // Lower: Alex's own mode is taken back.
    assert!(
        replies[2].contains("now in mode read-only, and so is every guest"),
        "{}",
        replies[2]
    );
    Ok(())
}
