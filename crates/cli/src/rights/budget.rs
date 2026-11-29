//! Per-guest budgets: how many prompts, how many prompt characters in
//! all, and how many requests a minute each guest may send. The host sets
//! one budget for the share; every guest has its own count against it.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use serde::Deserialize;
use tma_protocol::{
    Input, Key,
    wire::{Budget as Kind, Refusal},
};

/// The window requests per minute are counted over.
const MINUTE: Duration = Duration::from_secs(60);

/// What each guest may send. `None` is no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Budget {
    pub(crate) max_prompts: Option<u32>,
    pub(crate) max_prompt_chars: Option<u32>,
    pub(crate) requests_per_minute: Option<u32>,
}

impl Budget {
    /// What `self` allows that `old` did not, in words: raised or
    /// removed limits. Empty when every limit is as low or lower.
    pub(crate) fn loosening(&self, old: &Self) -> Vec<String> {
        [
            ("prompts", self.max_prompts, old.max_prompts),
            (
                "prompt characters",
                self.max_prompt_chars,
                old.max_prompt_chars,
            ),
            (
                "requests a minute",
                self.requests_per_minute,
                old.requests_per_minute,
            ),
        ]
        .into_iter()
        .filter_map(|(what, new, old)| match (new, old?) {
            (None, old) => Some(format!("remove the limit of {old} {what}")),
            (Some(new), old) if new > old => Some(format!("raise {what} from {old} to {new}")),
            _ => None,
        })
        .collect()
    }

    /// The budget in words, for the host.
    pub(crate) fn describe(&self) -> String {
        let parts: Vec<String> = [
            self.max_prompts.map(|n| format!("{n} prompts")),
            self.max_prompt_chars
                .map(|n| format!("{n} prompt characters")),
            self.requests_per_minute
                .map(|n| format!("{n} requests a minute")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "no limits".into()
        } else {
            format!("at most {} per guest", parts.join(", "))
        }
    }
}

/// What one guest has used.
#[derive(Debug, Default)]
pub(crate) struct Usage {
    prompts: u32,
    chars: u64,
    /// When its recent requests came, oldest first, within the last minute.
    recent: VecDeque<Instant>,
    /// When the host was last told this guest went over its rate, so a
    /// flood is one note a minute, not one per request.
    rate_noted: Option<Instant>,
}

/// A refusal, and whether the host should hear about it now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Over {
    pub(crate) refusal: Refusal,
    pub(crate) tell_host: bool,
}

impl Usage {
    /// Count one request against the rate; refused once over it. Refused
    /// requests are not counted, so a guest that waits gets through again.
    pub(crate) fn request(&mut self, budget: &Budget, now: Instant) -> Result<(), Over> {
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= MINUTE)
        {
            self.recent.pop_front();
        }
        let Some(limit) = budget.requests_per_minute else {
            return Ok(());
        };
        if self.recent.len() >= limit as usize {
            let tell_host = self
                .rate_noted
                .is_none_or(|at| now.duration_since(at) >= MINUTE);
            if tell_host {
                self.rate_noted = Some(now);
            }
            return Err(Over {
                refusal: Refusal::Budget {
                    budget: Kind::RequestsPerMinute,
                    limit: limit.into(),
                },
                tell_host,
            });
        }
        self.recent.push_back(now);
        Ok(())
    }

    /// Charge a prompt against the budget, or refuse it, charging nothing.
    /// Charged when the host takes it up, before anyone approves it: the
    /// budget bounds how often the person is asked, not only what passes.
    /// A prompt is one prompt, plus one for each line break in it, since
    /// a terminal submits each line. Keys are charged for what they type:
    /// their characters, and a prompt for each Enter.
    pub(crate) fn charge(&mut self, budget: &Budget, input: &Input) -> Result<(), Refusal> {
        let (prompts, chars) = match input {
            Input::Prompt { text } => {
                let breaks = text.chars().filter(|c| matches!(c, '\r' | '\n')).count();
                let prompts = u32::try_from(breaks).unwrap_or(u32::MAX).saturating_add(1);
                (prompts, text.chars().count() as u64)
            },
            Input::Keys { keys } => {
                // Every Enter submits a prompt, and so does a line break
                // sent as a character (a relay could send one).
                let submits = keys
                    .iter()
                    .filter(|key| matches!(key, Key::Enter | Key::Char('\r' | '\n')))
                    .count();
                let typed = super::rules::typed(input);
                let chars = typed.chars().filter(|c| !matches!(c, '\r' | '\n')).count() as u64;
                (u32::try_from(submits).unwrap_or(u32::MAX), chars)
            },
            Input::Interrupt => return Ok(()),
        };
        if let Some(limit) = budget.max_prompts
            && prompts > 0
            && self.prompts.saturating_add(prompts) > limit
        {
            return Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: limit.into(),
            });
        }
        if let Some(limit) = budget.max_prompt_chars
            && self.chars + chars > u64::from(limit)
        {
            return Err(Refusal::Budget {
                budget: Kind::PromptChars,
                limit: limit.into(),
            });
        }
        self.prompts = self.prompts.saturating_add(prompts);
        self.chars += chars;
        Ok(())
    }

    /// What is left of the budget, in words; empty with no limits.
    pub(crate) fn remaining(&self, budget: &Budget, now: Instant) -> String {
        let recent = self
            .recent
            .iter()
            .filter(|at| now.duration_since(**at) < MINUTE)
            .count();
        let parts: Vec<String> = [
            budget.max_prompts.map(|limit| {
                format!(
                    "{} of {limit} prompts left",
                    limit.saturating_sub(self.prompts)
                )
            }),
            budget.max_prompt_chars.map(|limit| {
                format!(
                    "{} of {limit} prompt characters left",
                    u64::from(limit).saturating_sub(self.chars)
                )
            }),
            budget
                .requests_per_minute
                .map(|limit| format!("{recent} of {limit} requests this minute")),
        ]
        .into_iter()
        .flatten()
        .collect();
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(text: &str) -> Input {
        Input::Prompt { text: text.into() }
    }

    #[test]
    fn prompts_and_characters_run_out() {
        let budget = Budget {
            max_prompts: Some(2),
            max_prompt_chars: Some(10),
            requests_per_minute: None,
        };
        let mut usage = Usage::default();
        assert_eq!(usage.charge(&budget, &prompt("hello")), Ok(()));
        let too_long = usage.charge(&budget, &prompt("123456"));
        assert_eq!(
            too_long,
            Err(Refusal::Budget {
                budget: Kind::PromptChars,
                limit: 10
            }),
            "5 + 6 characters is over 10"
        );
        assert_eq!(usage.charge(&budget, &prompt("abcde")), Ok(()));
        assert_eq!(
            usage.charge(&budget, &prompt("x")),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 2
            })
        );
        // Keys and interrupts are not prompts.
        assert_eq!(usage.charge(&budget, &Input::Interrupt), Ok(()));
        let now = Instant::now();
        assert_eq!(
            usage.remaining(&budget, now),
            "0 of 2 prompts left, 0 of 10 prompt characters left"
        );
    }

    #[test]
    fn a_prompt_with_line_breaks_is_several_prompts() {
        let budget = Budget {
            max_prompts: Some(2),
            ..Budget::default()
        };
        let prompt = |text: &str| Input::Prompt { text: text.into() };
        let mut usage = Usage::default();
        assert_eq!(
            usage.charge(&budget, &prompt("echo one\recho two\necho three")),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 2
            })
        );
        assert_eq!(usage.charge(&budget, &prompt("echo one\recho two")), Ok(()));
        assert_eq!(usage.prompts, 2);
    }

    #[test]
    fn keys_are_charged_for_what_they_type() {
        let budget = Budget {
            max_prompts: Some(1),
            max_prompt_chars: Some(6),
            requests_per_minute: None,
        };
        let mut usage = Usage::default();
        let keys = |text: &str, enter: bool| {
            let mut keys: Vec<Key> = text.chars().map(Key::Char).collect();
            if enter {
                keys.push(Key::Enter);
            }
            Input::Keys { keys }
        };
        assert_eq!(usage.charge(&budget, &keys("ab", false)), Ok(()));
        assert_eq!(usage.charge(&budget, &keys("cd", true)), Ok(()), "a prompt");
        // Prompts are used up: typing one with keys and Enter is refused.
        assert_eq!(
            usage.charge(&budget, &keys("x", true)),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 1
            })
        );
        assert_eq!(
            usage.charge(&budget, &keys("xyz", false)),
            Err(Refusal::Budget {
                budget: Kind::PromptChars,
                limit: 6
            })
        );
        assert_eq!(usage.charge(&budget, &keys("xy", false)), Ok(()));
        // Several submits in one input are several prompts.
        let budget = Budget {
            max_prompts: Some(2),
            ..Budget::default()
        };
        let mut usage = Usage::default();
        let three = Input::Keys {
            keys: vec![Key::Char('a'), Key::Enter, Key::Char('\r'), Key::Enter],
        };
        assert_eq!(
            usage.charge(&budget, &three),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 2
            })
        );
        let two = Input::Keys {
            keys: vec![Key::Char('a'), Key::Enter, Key::Char('b'), Key::Enter],
        };
        assert_eq!(usage.charge(&budget, &two), Ok(()));
        assert_eq!(
            usage.charge(&budget, &keys("c", true)),
            Err(Refusal::Budget {
                budget: Kind::Prompts,
                limit: 2
            })
        );
    }

    #[test]
    fn characters_are_counted_not_bytes() {
        let budget = Budget {
            max_prompt_chars: Some(3),
            ..Budget::default()
        };
        assert_eq!(Usage::default().charge(&budget, &prompt("été")), Ok(()));
    }

    #[test]
    fn the_rate_is_per_minute_and_told_once() {
        let budget = Budget {
            requests_per_minute: Some(2),
            ..Budget::default()
        };
        let mut usage = Usage::default();
        let start = Instant::now();
        assert_eq!(usage.request(&budget, start), Ok(()));
        assert_eq!(usage.request(&budget, start), Ok(()));
        let over = usage.request(&budget, start);
        assert_eq!(
            over,
            Err(Over {
                refusal: Refusal::Budget {
                    budget: Kind::RequestsPerMinute,
                    limit: 2
                },
                tell_host: true,
            })
        );
        let again = usage.request(&budget, start + Duration::from_secs(1));
        assert!(
            again.is_err_and(|over| !over.tell_host),
            "one note a minute"
        );
        assert_eq!(
            usage.remaining(&budget, start),
            "2 of 2 requests this minute"
        );
        let later = start + MINUTE;
        assert_eq!(usage.request(&budget, later), Ok(()), "the window moved");
        assert_eq!(usage.request(&Budget::default(), later), Ok(()));
    }

    #[test]
    fn only_raised_or_removed_limits_loosen() {
        let none = Budget::default();
        let ten = Budget {
            max_prompts: Some(10),
            ..none
        };
        let five = Budget {
            max_prompts: Some(5),
            ..none
        };
        assert!(ten.loosening(&none).is_empty());
        assert!(five.loosening(&ten).is_empty());
        assert!(ten.loosening(&ten).is_empty());
        assert_eq!(ten.loosening(&five), ["raise prompts from 5 to 10"]);
        assert_eq!(none.loosening(&ten), ["remove the limit of 10 prompts"]);
        assert_eq!(none.describe(), "no limits");
        assert_eq!(
            Budget {
                requests_per_minute: Some(6),
                ..five
            }
            .describe(),
            "at most 5 prompts, 6 requests a minute per guest"
        );
    }
}
