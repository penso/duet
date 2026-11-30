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
