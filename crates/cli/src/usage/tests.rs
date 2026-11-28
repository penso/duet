use tma_protocol::usage::{Budget, Cap, Tokens};

use super::*;
use crate::sink::frame_guest_prompt;

fn guest(id: &str, name: &str) -> Guest {
    Guest {
        id: id.into(),
        name: name.into(),
        client: "codex".into(),
    }
}

fn spent(input: u64, output: u64, cost: Option<u64>) -> Spent {
    Spent {
        tokens: Tokens { input, output },
        cost_micros: cost,
    }
}

#[test]
fn turns_are_charged_to_the_guest_whose_prompt_started_them() {
    let ledger = Ledger::new(Cap::default());
    ledger.set_measures(Measures::TOKENS_AND_COST);
    let alex = guest("g1", "Alex");
    let bo = guest("g2", "Bo");
    let mut meter = Meter::new(&ledger);

    ledger.delivered(Some(&alex), "run the tests", true);
    ledger.delivered(Some(&bo), "fix the lint", true);
    // The person's own turn is charged to nobody.
    meter.prompt("what changed?");
    meter.spend(Some("m0"), spent(500, 50, Some(10)));
    // Bo's prompt lands first, framed as a channel message.
    meter.prompt(&format!(
        "<channel source=\"tma\">{}</channel>",
        frame_guest_prompt("fix the lint")
    ));
    meter.spend(Some("m1"), spent(1_000, 10, Some(100)));
    // The same message reported again as it grows: only the rest counts.
    meter.spend(Some("m1"), spent(1_000, 40, Some(130)));
    meter.spend(Some("m2"), spent(2_000, 60, Some(200)));
    // Alex's, typed into a terminal as written.
    meter.prompt("run the tests");
    meter.spend(None, spent(300, 3, Some(5)));

    let (_, bo_usage) = ledger.budget(Some(&bo));
    assert_eq!(bo_usage.prompts, 1);
    assert_eq!(
        bo_usage.tokens,
        Some(Tokens {
            input: 3_000,
            output: 100
        })
    );
    assert_eq!(bo_usage.cost_micros, Some(330));
    let (_, alex_usage) = ledger.budget(Some(&alex));
    assert_eq!(alex_usage.tokens.map(|t| t.total()), Some(303));
    // Each delivery is claimed once: the person typing the same words
    // again is the person.
    meter.prompt("run the tests");
    meter.spend(None, spent(1, 1, Some(1)));
    assert_eq!(
        ledger.budget(Some(&alex)).1.tokens.map(|t| t.total()),
        Some(303)
    );
}

#[test]
fn a_frame_is_not_enough_to_claim_another_guests_turn() {
    let ledger = Ledger::new(Cap::default());
    ledger.set_measures(Measures::TOKENS);
    let alex = guest("g1", "Alex");
    ledger.delivered(Some(&alex), "deploy", true);
    let mut meter = Meter::new(&ledger);
    // Someone pastes tma's frame with other words: not Alex's prompt.
    meter.prompt(&frame_guest_prompt("deploy now"));
    meter.spend(None, spent(10, 10, None));
    assert_eq!(
        ledger.budget(Some(&alex)).1.tokens.map(|t| t.total()),
        Some(0)
    );
    // Inbox deliveries count the prompt but start no turn.
    ledger.delivered(Some(&alex), "later", false);
    meter.prompt("later");
    meter.spend(None, spent(10, 10, None));
    let usage = ledger.budget(Some(&alex)).1;
    assert_eq!(
        (usage.prompts, usage.tokens.map(|t| t.total())),
        (2, Some(0))
    );
}

#[test]
fn unknown_usage_stays_unknown() {
    let ledger = Ledger::new(Cap::default());
    let alex = guest("g1", "Alex");
    ledger.delivered(Some(&alex), "hi", true);
    let usage = ledger.budget(Some(&alex)).1;
    assert_eq!(
        (usage.prompts, usage.tokens, usage.cost_micros),
        (1, None, None)
    );
    assert!(
        ledger.report().contains("tokens and cost are unknown"),
        "{}",
        ledger.report()
    );
    // A cap on what is not measured is refused up front.
    let tokens = Cap {
        tokens: Some(1_000),
        cost_micros: None,
    };
    assert!(ledger.set_cap(None, tokens).is_err());
    ledger.set_measures(Measures::TOKENS);
    assert!(ledger.set_cap(None, tokens).is_ok());
    let cost = Cap {
        tokens: None,
        cost_micros: Some(1),
    };
    assert!(
        ledger
            .set_cap(Some(&alex), cost)
            .is_err_and(|e| e.contains("no cost"))
    );
}

#[test]
fn reaching_a_cap_is_told_once_and_refuses() {
    let ledger = Ledger::new(Cap {
        tokens: Some(1_000),
        cost_micros: None,
    });
    ledger.set_measures(Measures::TOKENS);
    let alex = guest("g1", "Alex");
    let bo = guest("g2", "Bo");
    ledger.delivered(Some(&alex), "go", true);
    let mut meter = Meter::new(&ledger);
    meter.prompt("go");
    meter.spend(None, spent(900, 50, None));
    let changes = ledger.take_changes();
    assert!(changes.iter().all(|change| !change.reached));
    assert_eq!(ledger.budget(Some(&alex)).0, Budget::Within);
    meter.spend(None, spent(40, 10, None));
    let changes = ledger.take_changes();
    assert_eq!(changes.len(), 1);
    assert!(changes[0].reached && changes[0].who == "guest Alex (codex, g1)");
    assert_eq!(ledger.budget(Some(&alex)).0, Budget::Reached);
    meter.spend(None, spent(1, 0, None));
    assert!(ledger.take_changes().iter().all(|change| !change.reached));
    // Bo has its own account; a cap of its own overrides the default.
    assert_eq!(ledger.budget(Some(&bo)).0, Budget::Within);
    let raised = Cap {
        tokens: Some(5_000),
        cost_micros: None,
    };
    assert!(ledger.set_cap(Some(&alex), raised).is_ok());
    assert_eq!(ledger.budget(Some(&alex)).0, Budget::Within);
    assert!(
        ledger
            .describe("g1")
            .is_some_and(|line| line.contains("cap 5k tokens"))
    );
    assert!(
        ledger.report().contains("Each guest's cap: 1k tokens"),
        "{}",
        ledger.report()
    );
}

#[test]
fn a_meter_outlives_its_share_harmlessly() {
    let ledger = Ledger::new(Cap::default());
    let mut meter = Meter::new(&ledger);
    assert!(meter.alive());
    drop(ledger);
    assert!(!meter.alive());
    meter.prompt("hi");
    meter.spend(None, spent(1, 1, None));
    assert!(!Meter::none().alive());
}

#[test]
fn guests_past_their_cap_are_refused_but_may_interrupt() {
    let ledger = Ledger::new(Cap {
        tokens: Some(100),
        cost_micros: None,
    });
    let alex = guest("g1", "Alex");
    let hi = Input::Prompt { text: "hi".into() };
    // Nothing measured yet: a token cap cannot be checked, so it refuses.
    let unmeasured = refusal(&hi, Some(&alex), &ledger).map(|(_, note)| note);
    assert!(
        unmeasured
            .as_deref()
            .is_some_and(|note| note.contains("does not report")),
        "{unmeasured:?}"
    );
    ledger.set_measures(Measures::TOKENS);
    assert!(refusal(&hi, Some(&alex), &ledger).is_none());
    ledger.delivered(Some(&alex), "hi", true);
    let mut meter = Meter::new(&ledger);
    meter.prompt("hi");
    meter.spend(None, spent(90, 10, None));
    let Some((usage, note)) = refusal(&hi, Some(&alex), &ledger) else {
        panic!("a guest at its cap is refused");
    };
    assert_eq!(usage.budget(), Budget::Reached);
    assert!(refusal(&Input::Interrupt, Some(&alex), &ledger).is_none());
    assert_eq!(
        note,
        "refused guest Alex (codex, g1)'s input: it reached its cap of 100 tokens (1 prompt, \
         100 tokens (90 in, 10 out), cost unknown, cap 100 tokens)"
    );
}
