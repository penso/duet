//! What guests cost the host: the model tokens (and money, when the
//! shared session prices them) spent on turns their approved prompts
//! started, and the caps past which their prompts are refused.
//!
//! The host measures and decides; the relay only shows a guest its own
//! figures. Where the shared session reports no usage, it is unknown:
//! `None`, never a guess or a zero.

use serde::{Deserialize, Serialize};

use crate::Input;

/// Tokens the host's agent spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Everything the model read, cached context included.
    pub input: u64,
    /// Everything it wrote, reasoning included.
    pub output: u64,
}

impl Tokens {
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    #[must_use]
    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
        }
    }
}

/// Limits on one guest's usage. Absent limits do not apply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// In millionths of a US dollar, so it compares exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micros: Option<u64>,
}

impl Cap {
    #[must_use]
    pub fn is_none(&self) -> bool {
        self.tokens.is_none() && self.cost_micros.is_none()
    }
}

/// One guest's usage so far, as the host counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestUsage {
    /// The guest's prompts that reached the session (or the inbox).
    pub prompts: u32,
    /// Tokens spent on turns those prompts started; `None` when the shared
    /// session does not report usage.
    #[serde(default)]
    pub tokens: Option<Tokens>,
    /// What those turns cost, in millionths of a US dollar; `None` when the
    /// session gives no cost, or some turn of this guest's had none.
    #[serde(default)]
    pub cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Cap::is_none")]
    pub cap: Cap,
    /// A prompt of the guest's was delivered and its turn is not counted
    /// yet: under a cap, nothing more goes through until it is, so prompts
    /// sent at once cannot all pass the cap before any is charged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

/// Whether a guest may still send prompts, against its cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    /// No cap, or under it.
    Within,
    /// At or past its cap.
    Reached,
    /// A cap is set on something the session does not measure (or that
    /// duet lost track of for this guest): refused, since the host cannot
    /// tell whether the guest is under it.
    Unmeasured,
    /// Under a cap, the guest's last prompt has not been counted yet.
    Waiting,
    /// Under a cap, input whose turn could not be counted: raw keys can
    /// type and submit anything, unseen by the meter.
    Uncountable,
}

impl GuestUsage {
    /// The one rule for caps, for a guest sending `input`: with no cap,
    /// anything goes. Under a cap an interrupt always goes (it stops the
    /// spending); keys never do; a prompt goes only while the guest is
    /// under every limit, on what is measured, with nothing uncounted.
    #[must_use]
    pub fn budget_for(&self, input: &Input) -> Budget {
        if self.cap.is_none() || matches!(input, Input::Interrupt) {
            return Budget::Within;
        }
        match self.budget() {
            Budget::Within if matches!(input, Input::Keys { .. }) => Budget::Uncountable,
            Budget::Within if self.waiting => Budget::Waiting,
            budget => budget,
        }
    }

    /// The cap alone: at or past any limit, or with a limit on something
    /// unknown, the guest is refused.
    #[must_use]
    pub fn budget(&self) -> Budget {
        let checks = [
            self.cap
                .tokens
                .map(|max| self.tokens.map(|tokens| tokens.total() >= max)),
            self.cap
                .cost_micros
                .map(|max| self.cost_micros.map(|cost| cost >= max)),
        ];
        let mut budget = Budget::Within;
        for check in checks.into_iter().flatten() {
            match check {
                Some(true) => return Budget::Reached,
                Some(false) => {},
                None => budget = Budget::Unmeasured,
            }
        }
        budget
    }

    /// One line for people and agents: `3 prompts, 12.4k tokens (12.1k in,
    /// 300 out), $0.04, cap 50k tokens`.
    #[must_use]
    pub fn describe(&self) -> String {
        let prompts = match self.prompts {
            1 => "1 prompt".to_owned(),
            n => format!("{n} prompts"),
        };
        let tokens = match self.tokens {
            Some(tokens) => format!(
                "{} tokens ({} in, {} out)",
                count(tokens.total()),
                count(tokens.input),
                count(tokens.output)
            ),
            None => "tokens unknown".to_owned(),
        };
        let cost = match self.cost_micros {
            Some(micros) => dollars(micros),
            None => "cost unknown".to_owned(),
        };
        let mut line = format!("{prompts}, {tokens}, {cost}");
        if let Some(cap) = describe_cap(&self.cap) {
            line.push_str(&format!(", cap {cap}"));
        }
        line
    }
}

/// A cap as people read it: `50k tokens and $1.00`, or `None` for no cap.
#[must_use]
pub fn describe_cap(cap: &Cap) -> Option<String> {
    let parts: Vec<String> = [
        cap.tokens.map(|tokens| format!("{} tokens", count(tokens))),
        cap.cost_micros.map(dollars),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" and "))
}

/// A token count, shortened: `950`, `12.4k`, `1.2M`.
#[must_use]
pub fn count(n: u64) -> String {
    let short = |value: u64, unit: u64, suffix: &str| {
        let tenths = value.saturating_mul(10) / unit;
        if tenths.is_multiple_of(10) || tenths >= 1_000 {
            format!("{}{suffix}", tenths / 10)
        } else {
            format!("{}.{}{suffix}", tenths / 10, tenths % 10)
        }
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => short(n, 1_000, "k"),
        _ => short(n, 1_000_000, "M"),
    }
}

/// Millionths of a dollar as `$0.04`, with more digits under a cent.
#[must_use]
pub fn dollars(micros: u64) -> String {
    if micros > 0 && micros < 10_000 {
        format!("${}.{:06}", micros / 1_000_000, micros % 1_000_000)
            .trim_end_matches('0')
            .to_owned()
    } else {
        let cents = (micros + 5_000) / 10_000;
        format!("${}.{:02}", cents / 100, cents % 100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(total: Option<u64>, cost: Option<u64>, cap: Cap) -> GuestUsage {
        GuestUsage {
            prompts: 2,
            tokens: total.map(|input| Tokens { input, output: 0 }),
            cost_micros: cost,
            cap,
            waiting: false,
        }
    }

    #[test]
    fn caps_refuse_at_the_limit_and_when_unmeasured() {
        let tokens = |max| Cap {
            tokens: Some(max),
            cost_micros: None,
        };
        let cost = |max| Cap {
            tokens: None,
            cost_micros: Some(max),
        };
        let none = Cap::default();
        let cases = [
            (usage(None, None, none), Budget::Within),
            (usage(Some(10), None, tokens(11)), Budget::Within),
            (usage(Some(11), None, tokens(11)), Budget::Reached),
            (usage(Some(12), None, tokens(11)), Budget::Reached),
            (usage(None, None, tokens(11)), Budget::Unmeasured),
            (usage(Some(1), Some(9), cost(10)), Budget::Within),
            (usage(Some(1), Some(10), cost(10)), Budget::Reached),
            (usage(Some(1), None, cost(10)), Budget::Unmeasured),
            // Any limit reached refuses, even with another unknown.
            (
                usage(
                    Some(50),
                    None,
                    Cap {
                        tokens: Some(40),
                        cost_micros: Some(1),
                    },
                ),
                Budget::Reached,
            ),
        ];
        for (usage, expected) in cases {
            assert_eq!(usage.budget(), expected, "{usage:?}");
        }
    }

    #[test]
    fn under_a_cap_only_countable_input_goes_one_at_a_time() {
        let prompt = Input::Prompt { text: "hi".into() };
        let keys = Input::Keys {
            keys: vec![crate::Key::Enter],
        };
        let capped = usage(
            Some(1),
            None,
            Cap {
                tokens: Some(100),
                cost_micros: None,
            },
        );
        assert_eq!(capped.budget_for(&prompt), Budget::Within);
        assert_eq!(capped.budget_for(&keys), Budget::Uncountable);
        assert_eq!(capped.budget_for(&Input::Interrupt), Budget::Within);
        let waiting = GuestUsage {
            waiting: true,
            ..capped
        };
        assert_eq!(waiting.budget_for(&prompt), Budget::Waiting);
        assert_eq!(waiting.budget_for(&Input::Interrupt), Budget::Within);
        // Without a cap nothing is held back.
        let free = GuestUsage {
            waiting: true,
            ..usage(None, None, Cap::default())
        };
        assert_eq!(free.budget_for(&keys), Budget::Within);
        assert_eq!(free.budget_for(&prompt), Budget::Within);
    }

    #[test]
    fn usage_reads_plainly_and_says_unknown() {
        let known = GuestUsage {
            prompts: 3,
            tokens: Some(Tokens {
                input: 12_100,
                output: 300,
            }),
            cost_micros: Some(42_000),
            cap: Cap {
                tokens: Some(50_000),
                cost_micros: Some(1_000_000),
            },
            waiting: false,
        };
        assert_eq!(
            known.describe(),
            "3 prompts, 12.4k tokens (12.1k in, 300 out), $0.04, cap 50k tokens and $1.00"
        );
        let unknown = GuestUsage {
            prompts: 1,
            ..GuestUsage::default()
        };
        assert_eq!(unknown.describe(), "1 prompt, tokens unknown, cost unknown");
        assert_eq!(count(1_250_000), "1.2M");
        assert_eq!(count(999), "999");
        assert_eq!(count(2_000), "2k");
        assert_eq!(dollars(1_500), "$0.0015");
        assert_eq!(dollars(0), "$0.00");
        assert_eq!(dollars(1_234_567), "$1.23");
    }

    #[test]
    fn older_hosts_and_absent_caps_read_as_unknown_and_none() -> Result<(), serde_json::Error> {
        let usage: GuestUsage = serde_json::from_str(r#"{"prompts":2}"#)?;
        assert_eq!(usage.tokens, None);
        assert!(usage.cap.is_none());
        let json = serde_json::to_string(&usage)?;
        assert!(!json.contains("cap"), "{json}");
        Ok(())
    }
}
