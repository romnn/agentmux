//! What a consultation spent, derived from what each vendor reported.
//!
//! Changes when how a vendor reports spend changes.
//!
//! A turn keeps the vendor's figures exactly as they were reported, in a [`SpendReport`], and its
//! footer quotes them so; nothing here changes that evidence.
//! What the figures mean depends on who reported them, which each vendor's module says in its
//! `read_spend`: what its tokens count, and what its tokens and its price cover, one turn or the
//! session so far.
//! This module takes it from there, and keeps every vendor's figures in one set of categories:
//! a [`Tokens`] figure counts every prompt token, with the cached ones as a part of it, and counts
//! reasoning as a part of the output, as every vendor does.
//!
//! # Deriving spend
//!
//! Tokens and price are independent measures, each with its own running baseline, because one
//! vendor can report them in different scopes.
//! The turns are read in order, and for each measure:
//!
//! - A report of nothing at all is no report: Codex writes zeros for a turn it saw no usage for,
//!   and Claude for a run that crashed, and neither says what was spent.
//!   It neither counts nor moves the baseline.
//! - A turn that asked to resume a session and opened a new one starts a new session, so every
//!   running baseline is cleared before the turn is read, whether or not it reports anything.
//! - A figure for the one turn is that turn's spend.
//! - A running total with no baseline is the session's whole spend so far, and one at or above
//!   the baseline spent the difference.
//!   One below the baseline means the vendor restarted its counter inside the session: the new
//!   figure is counted, and marked incomplete, because what came before the restart is missing.
//!   Either way the total becomes the baseline, and what it counted covers every turn since the
//!   measure's previous report, so a turn that reported nothing is covered by the next one that
//!   does.
//!   A running total that leaves out a count the baseline knows is skipped, as a report of
//!   nothing is, so the next one covers its turn, unless a count it shares with the baseline
//!   fell, which is a restart and counted as one.
//!   A count only the total knows contributes nothing until the baseline has it, and one already
//!   above zero marks the total incomplete, since what it counted before is not counted.
//!   Either way, nothing is counted twice and every count of a contribution covers the same
//!   turns.
//! - A running total that follows figures for single turns in the same session, as a Claude
//!   upgraded across 2.1.277 mid-consultation reports, would count those turns again, so it is
//!   not counted; it only becomes the baseline.
//!   The same holds after a figure of unknown scope, which may be part of it.
//! - A fork's session goes on from the running total of the one it forked, so that total is the
//!   first baseline, and what it covers was never the fork's.
//! - A running turn has no report yet. What it has reported so far, where its vendor reports
//!   usage step by step as agy does, counts for that turn alone and is marked incomplete; it
//!   leaves the baselines alone, so the turn's report, once it comes, is read as before.
//!
//! A turn that ended with no report covering it, such as a failed Codex turn nothing followed, is
//! listed as unreported.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::delegate::Vendor;
use crate::transcript::{SpendReport, Turn, Usage};
use crate::vendor::{acp, agy, claude, codex, opencode, pi};

/// Token counts in one set of categories whatever the vendor.
///
/// Every field is optional, because a count no report carried is unknown, which is not zero.
/// Serialised under the names [`Usage`] uses, so a reader of either finds the same keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_field_names,
    reason = "the `_tokens` suffix is load-bearing and matches `Usage`'s serialised names, which \
              `status --json` readers already address"
)]
pub struct Tokens {
    /// Every prompt token, those read from or written to the cache included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Prompt tokens read from the cache, a part of `input_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    /// Prompt tokens written to the cache, a part of `input_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    /// Every token the model emitted, reasoning included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Reasoning tokens, a part of `output_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
}

impl Tokens {
    /// What figures whose `input_tokens` already count the cached prompt tokens count, as
    /// Codex's do.
    pub(crate) fn cache_inside_input(usage: &Usage) -> Self {
        let Usage {
            input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            reasoning_output_tokens,
        } = *usage;
        Self {
            input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            reasoning_output_tokens,
        }
    }

    /// What figures that count the cached prompt tokens beside their `input_tokens`, not inside
    /// it, count, as Claude's and agy's do.
    ///
    /// Claude counts the prompt tokens written to the cache beside them too; agy reports no cache
    /// writes.
    pub(crate) fn cache_beside_input(usage: &Usage) -> Self {
        let counted = Self::cache_inside_input(usage);
        Self {
            input_tokens: counted.input_tokens.map(|uncached| {
                uncached
                    .saturating_add(counted.cached_input_tokens.unwrap_or(0))
                    .saturating_add(counted.cache_write_input_tokens.unwrap_or(0))
            }),
            ..counted
        }
    }

    /// Whether no count is known.
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        self.counts().iter().all(Option::is_none)
    }

    fn counts(self) -> [Option<u64>; 5] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
        ]
    }

    /// Each count of `self` and `other` combined by `combine`.
    fn zip_with(
        self,
        other: Self,
        combine: impl Fn(Option<u64>, Option<u64>) -> Option<u64>,
    ) -> Self {
        Self {
            input_tokens: combine(self.input_tokens, other.input_tokens),
            cached_input_tokens: combine(self.cached_input_tokens, other.cached_input_tokens),
            cache_write_input_tokens: combine(
                self.cache_write_input_tokens,
                other.cache_write_input_tokens,
            ),
            output_tokens: combine(self.output_tokens, other.output_tokens),
            reasoning_output_tokens: combine(
                self.reasoning_output_tokens,
                other.reasoning_output_tokens,
            ),
        }
    }

    /// Both added up, where a count either knows is known.
    fn plus(self, other: Self) -> Self {
        self.zip_with(other, |left, right| match (left, right) {
            (None, None) => None,
            (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
        })
    }
}

/// An amount a vendor reports, which a running total can be taken apart into.
trait Measure: Copy {
    /// Whether a report of this amount says nothing was measured.
    fn is_nothing(&self) -> bool;
    /// Whether this running total can be taken apart against `baseline`: it knows every count
    /// the baseline knows.
    fn comparable_with(&self, baseline: &Self) -> bool;
    /// Whether this running total is lower than `baseline` in a count both know, which only a
    /// restarted counter is.
    fn fell_below(&self, baseline: &Self) -> bool;
    /// What this running total added to `baseline`, in the counts both know.
    ///
    /// A count only this total knows contributes nothing: it has no baseline to be taken apart
    /// against, so what it says covers spend from before the turns this delta covers.
    fn since(&self, baseline: &Self) -> Self;
    /// Whether this running total carries a count `baseline` does not, already above zero, whose
    /// history before this report [`Measure::since`] therefore cannot count.
    fn adds_spent_count(&self, baseline: &Self) -> bool;
}

impl Measure for Tokens {
    fn is_nothing(&self) -> bool {
        self.counts().iter().all(|count| count.unwrap_or(0) == 0)
    }

    fn comparable_with(&self, baseline: &Self) -> bool {
        self.counts()
            .iter()
            .zip(baseline.counts())
            .all(|(count, base)| count.is_some() || base.is_none())
    }

    fn fell_below(&self, baseline: &Self) -> bool {
        self.counts().iter().zip(baseline.counts()).any(
            |(count, base)| matches!((count, base), (Some(count), Some(base)) if *count < base),
        )
    }

    fn since(&self, baseline: &Self) -> Self {
        self.zip_with(*baseline, |count, base| {
            count
                .zip(base)
                .map(|(count, base)| count.saturating_sub(base))
        })
    }

    fn adds_spent_count(&self, baseline: &Self) -> bool {
        self.counts()
            .iter()
            .zip(baseline.counts())
            .any(|(count, base)| matches!((count, base), (Some(count), None) if *count > 0))
    }
}

/// A price in US dollars.
impl Measure for f64 {
    fn is_nothing(&self) -> bool {
        !self.is_finite() || *self <= 0.0
    }

    fn comparable_with(&self, _baseline: &Self) -> bool {
        true
    }

    fn fell_below(&self, baseline: &Self) -> bool {
        self < baseline
    }

    fn since(&self, baseline: &Self) -> Self {
        self - baseline
    }

    fn adds_spent_count(&self, _baseline: &Self) -> bool {
        false
    }
}

/// What a vendor's figure covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// What the one turn spent.
    Turn,
    /// The session's running total.
    Session,
}

/// What one vendor's report of a turn says, read as that vendor means it.
pub(crate) struct ReadSpend {
    /// The tokens it reports, in the categories every vendor's are kept in.
    pub(crate) tokens: Tokens,
    /// What those tokens cover.
    pub(crate) tokens_cover: Scope,
    /// What its price covers, or `None` when that cannot be known.
    pub(crate) price_covers: Option<Scope>,
}

/// What a run of turns spent of one measure, by the turns it covers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Spend<T> {
    /// The first turn the amount covers, counted from 1 as the transcript's headings count.
    pub first_turn: u32,
    /// The last turn the amount covers.
    ///
    /// Later than [`Spend::first_turn`] when the turns before it reported nothing of the measure
    /// and a running total covered them.
    pub last_turn: u32,
    /// What those turns spent.
    pub amount: T,
    /// Whether those turns spent more than the amount: the vendor restarted its counter inside
    /// the session, and what was spent before the restart is missing, or the turn is still
    /// running and the amount is what it has reported so far.
    pub incomplete: bool,
}

/// One measure's spends, and what its next running total is to be taken apart against.
struct Ledger<T> {
    spends: Vec<Spend<T>>,
    /// The session's running total at the latest report, when that report was one.
    baseline: Option<T>,
    /// Whether the session spent something a running total would include and `baseline` does not.
    unaccounted: bool,
    /// The first turn the next running total covers.
    next_turn: u32,
}

impl<T: Measure> Ledger<T> {
    fn new() -> Self {
        Self {
            spends: Vec::new(),
            baseline: None,
            unaccounted: false,
            next_turn: 1,
        }
    }

    /// The ledger of a fork, whose session's running total goes on from `total`, or from one that
    /// is not known.
    fn forked_at(total: Option<T>) -> Self {
        Self {
            baseline: total,
            unaccounted: total.is_none(),
            ..Self::new()
        }
    }

    /// The session's running total after `turns`, all it has recorded, when the last of them
    /// reported one.
    ///
    /// A turn that reported nothing may have spent anything since the last total.
    fn total_after(&self, turns: &[Turn]) -> Option<T> {
        let newest = turns.last()?.index.saturating_add(1);
        self.baseline.filter(|_| self.next_turn > newest)
    }

    /// Count from `turn` on as a new session, which owes nothing to the one before.
    fn new_session(&mut self, turn: u32) {
        self.baseline = None;
        self.unaccounted = false;
        self.next_turn = turn;
    }

    /// Note a report at `turn` whose scope is unknown, which a later running total may include.
    fn lose_track(&mut self, turn: u32) {
        self.baseline = None;
        self.unaccounted = true;
        self.next_turn = turn.saturating_add(1);
    }

    /// Count what the report at `turn` says, or return `false` when it cannot be attributed.
    ///
    /// A running total that leaves out a count the baseline knows is skipped instead, as a
    /// report of nothing is: it neither counts nor moves the baseline, and the next total that
    /// can be taken apart covers its turn.
    /// Carrying the missing count's old value over would let a later report of it, taken apart
    /// against that, cover turns the rest of its figures did not; skipping it never counts more
    /// than was spent, and keeps every count of a contribution covering the same turns.
    /// A count it shares with the baseline that fell is still a restart, though, and is counted
    /// as one: skipped, the restart would go unseen and the next total be taken apart against a
    /// baseline from before it.
    fn record(&mut self, turn: u32, amount: T, scope: Scope) -> bool {
        if scope == Scope::Session
            && self.baseline.is_some_and(|baseline| {
                !amount.comparable_with(&baseline) && !amount.fell_below(&baseline)
            })
        {
            return true;
        }
        let first_turn = std::mem::replace(&mut self.next_turn, turn.saturating_add(1));
        let spend = match scope {
            Scope::Turn => {
                // A running total reported later in this session would count this turn again.
                self.baseline = None;
                self.unaccounted = true;
                Some(Spend {
                    first_turn: turn,
                    last_turn: turn,
                    amount,
                    incomplete: false,
                })
            }
            Scope::Session => {
                let unaccounted = std::mem::replace(&mut self.unaccounted, false);
                match self.baseline {
                    // Restarted inside the session
                    Some(baseline) if amount.fell_below(&baseline) => {
                        self.baseline = Some(amount);
                        Some(Spend {
                            first_turn,
                            last_turn: turn,
                            amount,
                            incomplete: true,
                        })
                    }
                    Some(baseline) => {
                        // It knows every count the baseline knows, and maybe more; a count it
                        // adds was spent on before, and that history is not counted.
                        self.baseline = Some(amount);
                        Some(Spend {
                            first_turn,
                            last_turn: turn,
                            amount: amount.since(&baseline),
                            incomplete: amount.adds_spent_count(&baseline),
                        })
                    }
                    None => {
                        self.baseline = Some(amount);
                        (!unaccounted).then_some(Spend {
                            first_turn,
                            last_turn: turn,
                            amount,
                            incomplete: false,
                        })
                    }
                }
            }
        };
        let attributed = spend.is_some();
        self.spends.extend(spend);
        attributed
    }
}

/// What a consultation spent, turn by turn, derived from its vendor's reports.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Accounting {
    /// What each turn, or each run of turns a running total covered, spent in tokens, oldest
    /// first.
    pub tokens: Vec<Spend<Tokens>>,
    /// What each turn, or each run of turns a running total covered, spent in US dollars at list
    /// price, oldest first.
    pub prices: Vec<Spend<f64>>,
    /// The turns whose reported price could not be attributed to them, and so is not counted.
    pub unpriced_turns: Vec<u32>,
    /// The finished turns no report covers, such as a Codex turn that failed after the last
    /// total its session reported.
    ///
    /// A turn still running is not one: it has not reported yet.
    pub unreported_turns: Vec<u32>,
    /// Whether the token total is less than was spent, because a report could not be counted
    /// whole.
    pub tokens_incomplete: bool,
    /// Whether the price total is less than was spent, because a report could not be counted
    /// whole or a turn's price could not be attributed.
    pub price_incomplete: bool,
    /// Where the running totals of the consultation's session stand after its turns, as far as
    /// the newest reported them.
    #[serde(skip)]
    pub session_totals: SessionTotals,
}

/// What a consultation spent across all its turns, and whether that is all it spent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Totals {
    /// The run total across all turns, in tokens.
    pub usage: Tokens,
    /// The run total across all turns, in US dollars at list price, or `None` when no price was
    /// counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// As [`Accounting::tokens_incomplete`] says.
    pub tokens_incomplete: bool,
    /// As [`Accounting::price_incomplete`] says.
    pub price_incomplete: bool,
    /// How many turns no report covers, as [`Accounting::unreported_turns`] lists them.
    ///
    /// Apart from the two marks above, which say a report was not counted whole: a turn that
    /// reported nothing may have spent anything, and the totals cannot say.
    pub unreported_turn_count: u32,
}

/// A session's running totals after a turn, which a fork's own reports go on from.
///
/// A total that is not known, or that its vendor does not keep, is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionTotals {
    /// In tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    /// In US dollars at list price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
}

impl Accounting {
    /// Derive what `turns`, all of one consultation with `vendor`, spent.
    ///
    /// `forked_at` is where the session of a consultation that forked another's stood then: what
    /// it had spent by then is the other's.
    #[must_use]
    pub fn of(vendor: Vendor, turns: &[Turn], forked_at: Option<&SessionTotals>) -> Self {
        let mut tokens = forked_at.map_or_else(Ledger::<Tokens>::new, |totals| {
            Ledger::forked_at(totals.tokens)
        });
        let mut prices =
            forked_at.map_or_else(Ledger::<f64>::new, |totals| Ledger::forked_at(totals.price));
        let mut unpriced_turns = Vec::new();
        let mut tokens_incomplete = false;
        // Turns with a report that could not be attributed, which are reported all the same.
        let mut unattributed = BTreeSet::new();

        for turn in turns {
            let number = turn.index.saturating_add(1);
            if turn.broke_continuity {
                tokens.new_session(number);
                prices.new_session(number);
            }
            let Some(SpendReport {
                usage,
                cost_usd,
                cli_version,
            }) = &turn.spend_report
            else {
                // What a running turn has reported so far stands for it until its terminal
                // result, outside the session's running totals, which that result is read against.
                // A turn that ended without one, cancelled say, keeps it only when it covers the
                // turn alone: a session's later running total would count it again.
                if let Some(usage) = turn.running_usage.as_ref() {
                    let so_far = read_spend(vendor, usage, None);
                    if (!turn.outcome.is_terminal()
                        || turn.token_scope.unwrap_or(so_far.tokens_cover) == Scope::Turn)
                        && !so_far.tokens.is_nothing()
                    {
                        tokens.spends.push(Spend {
                            first_turn: number,
                            last_turn: number,
                            amount: so_far.tokens,
                            incomplete: true,
                        });
                    }
                }
                continue;
            };

            let ReadSpend {
                tokens: reported_tokens,
                tokens_cover,
                price_covers,
            } = read_spend(vendor, usage, cli_version.as_deref());
            let tokens_cover = turn.token_scope.unwrap_or(tokens_cover);
            if !reported_tokens.is_nothing()
                && !tokens.record(number, reported_tokens, tokens_cover)
            {
                unattributed.insert(number);
                tokens_incomplete = true;
            }

            if let Some(price) = cost_usd.filter(|price| !price.is_nothing()) {
                let attributed = if let Some(scope) = price_covers {
                    prices.record(number, price, scope)
                } else {
                    prices.lose_track(number);
                    false
                };
                if !attributed {
                    unpriced_turns.push(number);
                }
            }
        }

        let covered: BTreeSet<u32> = spans(&tokens.spends)
            .chain(spans(&prices.spends))
            .chain(unpriced_turns.iter().copied())
            .chain(unattributed)
            .collect();
        let unreported_turns = turns
            .iter()
            .filter(|turn| turn.outcome.is_terminal())
            .map(|turn| turn.index.saturating_add(1))
            .filter(|number| !covered.contains(number))
            .collect();
        tokens_incomplete |= tokens.spends.iter().any(|spend| spend.incomplete);
        let price_incomplete =
            !unpriced_turns.is_empty() || prices.spends.iter().any(|spend| spend.incomplete);

        Self {
            session_totals: SessionTotals {
                tokens: tokens.total_after(turns),
                price: prices.total_after(turns),
            },
            tokens: tokens.spends,
            prices: prices.spends,
            unpriced_turns,
            unreported_turns,
            tokens_incomplete,
            price_incomplete,
        }
    }

    /// The run totals across all turns, and whether each is all that was spent.
    #[must_use]
    pub fn totals(&self) -> Totals {
        Totals {
            usage: self.total(),
            cost_usd: self.total_cost_usd(),
            tokens_incomplete: self.tokens_incomplete,
            price_incomplete: self.price_incomplete,
            unreported_turn_count: u32::try_from(self.unreported_turns.len()).unwrap_or(u32::MAX),
        }
    }

    /// The run total across all turns, in tokens.
    #[must_use]
    pub fn total(&self) -> Tokens {
        self.tokens
            .iter()
            .fold(Tokens::default(), |total, spend| total.plus(spend.amount))
    }

    /// The run total across all turns, in US dollars at list price, or `None` when no price was
    /// counted.
    #[must_use]
    pub fn total_cost_usd(&self) -> Option<f64> {
        (!self.prices.is_empty()).then(|| self.prices.iter().map(|spend| spend.amount).sum())
    }
}

/// What `vendor`'s report of `usage`, from release `cli_version`, says.
fn read_spend(vendor: Vendor, usage: &Usage, cli_version: Option<&str>) -> ReadSpend {
    match vendor {
        Vendor::Claude => claude::read_spend(usage, cli_version),
        Vendor::Codex => codex::read_spend(usage),
        Vendor::Agy => agy::read_spend(usage),
        Vendor::Pi => pi::read_spend(usage),
        Vendor::Opencode => opencode::read_spend(usage),
        Vendor::Acp => acp::read_spend(usage),
    }
}

/// Every turn the spends cover.
fn spans<T>(spends: &[Spend<T>]) -> impl Iterator<Item = u32> + '_ {
    spends
        .iter()
        .flat_map(|spend| spend.first_turn..=spend.last_turn)
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{Accounting, Spend, Tokens};
    use crate::delegate::Vendor;
    use crate::transcript::{Outcome, SpendReport, Turn, Usage};

    /// A Claude release whose price covers the one call.
    const PER_TURN_PRICE: &str = "2.1.261";
    /// A Claude release whose price is the session's running total.
    const SESSION_PRICE: &str = "2.1.277 (Claude Code)";

    /// Turns numbered from 1 in order, each reporting what `reports` holds for it.
    fn turns(reports: impl IntoIterator<Item = Option<SpendReport>>) -> Vec<Turn> {
        reports
            .into_iter()
            .zip(0..)
            .map(|(report, index)| {
                // Finished, as every turn these tests account for is unless one says otherwise.
                let mut turn = Turn::new(index, "q");
                turn.outcome = Outcome::Completed {
                    usage: Usage::default(),
                    cost_usd: None,
                };
                turn.spend_report = report;
                turn
            })
            .collect()
    }

    /// A Codex report of its thread's running total.
    fn codex(input: u64, output: u64) -> SpendReport {
        SpendReport {
            usage: Usage {
                input_tokens: Some(input),
                cached_input_tokens: Some(0),
                cache_write_input_tokens: Some(0),
                output_tokens: Some(output),
                reasoning_output_tokens: Some(0),
            },
            cost_usd: None,
            cli_version: Some("codex-cli 0.163.0".to_owned()),
        }
    }

    /// A Claude report of one call's tokens and a price, from `release`.
    fn claude(input: u64, price: f64, release: Option<&str>) -> SpendReport {
        SpendReport {
            usage: Usage {
                input_tokens: Some(input),
                cached_input_tokens: Some(0),
                cache_write_input_tokens: Some(0),
                output_tokens: Some(1),
                reasoning_output_tokens: None,
            },
            cost_usd: Some(price),
            cli_version: release.map(ToOwned::to_owned),
        }
    }

    fn input(spend: &Spend<Tokens>) -> Option<u64> {
        spend.amount.input_tokens
    }

    /// A pi turn that ended without its final report, cancelled after it reported a step, still
    /// counts what it reported, as a figure that may fall short; an agy one does not, since the
    /// session's next total covers it.
    #[gtest]
    fn a_turn_ended_without_its_report_keeps_a_figure_that_covers_it_alone() {
        for (vendor, kept) in [(Vendor::Pi, Some(10)), (Vendor::Agy, None)] {
            let mut turn = Turn::new(0, "q");
            turn.outcome = Outcome::Cancelled;
            turn.running_usage = Some(Usage {
                input_tokens: Some(10),
                output_tokens: Some(2),
                ..Usage::default()
            });

            let accounting = Accounting::of(vendor, &[turn], None);

            expect_that!(
                accounting.tokens.first().and_then(input),
                eq(kept),
                "{vendor:?}"
            );
            expect_that!(
                accounting.tokens.iter().all(|spend| spend.incomplete),
                eq(true),
                "{vendor:?}"
            );
        }
    }

    /// Codex's running totals are taken apart into what each turn added.
    #[gtest]
    fn codex_running_totals_become_per_turn_spend() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([Some(codex(100, 10)), Some(codex(160, 15))]),
            None,
        );

        assert_that!(
            accounting.tokens,
            elements_are![
                matches_pattern!(Spend {
                    first_turn: eq(&1),
                    last_turn: eq(&1),
                    amount: matches_pattern!(Tokens {
                        input_tokens: some(eq(&100)),
                        output_tokens: some(eq(&10)),
                        ..
                    }),
                    incomplete: eq(&false),
                }),
                matches_pattern!(Spend {
                    first_turn: eq(&2),
                    last_turn: eq(&2),
                    amount: matches_pattern!(Tokens {
                        input_tokens: some(eq(&60)),
                        output_tokens: some(eq(&5)),
                        ..
                    }),
                    incomplete: eq(&false),
                }),
            ]
        );
        // The total is the session's last running total, not the sum of every report.
        assert_that!(accounting.total().input_tokens, some(eq(160)));
        assert_that!(accounting.total_cost_usd(), none());
        assert_that!(accounting.unreported_turns, is_empty());
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// A failed turn that reported nothing is covered by the next running total, as one span.
    #[gtest]
    fn a_running_total_covers_the_turns_that_reported_nothing() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([Some(codex(100, 10)), None, Some(codex(250, 30))]),
            None,
        );

        assert_that!(
            accounting
                .tokens
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn, input(spend)))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1, Some(100))), eq(&(2, 3, Some(150)))]
        );
        assert_that!(accounting.unreported_turns, is_empty());
    }

    /// Codex's synthetic all-zero usage is no report, so the next total is not counted whole.
    #[gtest]
    fn an_all_zero_report_is_no_report() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([
                Some(codex(100, 10)),
                Some(codex(0, 0)),
                Some(codex(200, 20)),
            ]),
            None,
        );

        assert_that!(
            accounting
                .tokens
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn, input(spend)))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1, Some(100))), eq(&(2, 3, Some(100)))]
        );
        assert_that!(accounting.total().input_tokens, some(eq(200)));
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// A turn that opened a new session counts from zero again, even when it reports nothing
    /// itself.
    #[gtest]
    fn a_broken_continuity_starts_a_new_session() {
        let mut broken = turns([Some(codex(100, 10)), Some(codex(150, 12))]);
        if let Some(turn) = broken.get_mut(1) {
            turn.broke_continuity = true;
        }
        let accounting = Accounting::of(Vendor::Codex, &broken, None);
        assert_that!(
            accounting.tokens.iter().map(input).collect::<Vec<_>>(),
            elements_are![some(eq(&100)), some(eq(&150))]
        );

        // The break clears the baseline although the breaking turn itself reported nothing, so
        // the turn after it counts its total whole and covers only the new session's turns.
        let mut silent_break = turns([Some(codex(100, 10)), None, Some(codex(40, 4))]);
        if let Some(turn) = silent_break.get_mut(1) {
            turn.broke_continuity = true;
        }
        let accounting = Accounting::of(Vendor::Codex, &silent_break, None);
        assert_that!(
            accounting
                .tokens
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn, input(spend)))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1, Some(100))), eq(&(2, 3, Some(40)))]
        );
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// A Codex running total of input, cached input and output, with cached input possibly
    /// left out.
    fn partial(input: u64, cached: Option<u64>, output: u64) -> SpendReport {
        SpendReport {
            usage: Usage {
                input_tokens: Some(input),
                cached_input_tokens: cached,
                cache_write_input_tokens: None,
                output_tokens: Some(output),
                reasoning_output_tokens: None,
            },
            cost_usd: None,
            cli_version: None,
        }
    }

    /// The turns a token spend covers, its input, cached input and output, and whether it is
    /// incomplete.
    #[derive(Debug, PartialEq)]
    struct Shape {
        turns: std::ops::RangeInclusive<u32>,
        input: Option<u64>,
        cached: Option<u64>,
        output: Option<u64>,
        incomplete: bool,
    }

    fn shape(spend: &Spend<Tokens>) -> Shape {
        Shape {
            turns: spend.first_turn..=spend.last_turn,
            input: spend.amount.input_tokens,
            cached: spend.amount.cached_input_tokens,
            output: spend.amount.output_tokens,
            incomplete: spend.incomplete,
        }
    }

    /// A running total that leaves out a count the baseline knows is skipped, and the next one
    /// that knows it covers both turns, every count over the same span.
    #[gtest]
    fn a_total_leaving_out_a_known_count_is_skipped() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([
                Some(partial(100, Some(90), 10)),
                Some(partial(150, None, 15)),
                Some(partial(200, Some(180), 20)),
            ]),
            None,
        );

        assert_that!(
            accounting.tokens.iter().map(shape).collect::<Vec<_>>(),
            elements_are![
                eq(&Shape {
                    turns: 1..=1,
                    input: Some(100),
                    cached: Some(90),
                    output: Some(10),
                    incomplete: false,
                }),
                eq(&Shape {
                    turns: 2..=3,
                    input: Some(100),
                    cached: Some(90),
                    output: Some(10),
                    incomplete: false,
                }),
            ]
        );
        assert_that!(
            accounting.total(),
            eq(Tokens {
                input_tokens: Some(200),
                cached_input_tokens: Some(180),
                cache_write_input_tokens: None,
                output_tokens: Some(20),
                reasoning_output_tokens: None,
            })
        );
        assert_that!(accounting.tokens_incomplete, eq(false));
        assert_that!(accounting.unreported_turns, is_empty());
    }

    /// A skipped total is not a baseline either, so a restart after it is judged against the
    /// last comparable total and counted whole, over the turns since that total.
    #[gtest]
    fn a_restart_after_a_skipped_total_is_counted_whole() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([
                Some(partial(100, Some(90), 10)),
                Some(partial(150, None, 15)),
                Some(partial(200, Some(20), 20)),
            ]),
            None,
        );

        assert_that!(
            accounting.tokens.iter().map(shape).collect::<Vec<_>>(),
            elements_are![
                eq(&Shape {
                    turns: 1..=1,
                    input: Some(100),
                    cached: Some(90),
                    output: Some(10),
                    incomplete: false,
                }),
                eq(&Shape {
                    turns: 2..=3,
                    input: Some(200),
                    cached: Some(20),
                    output: Some(20),
                    incomplete: true,
                }),
            ]
        );
        assert_that!(
            accounting.total(),
            eq(Tokens {
                input_tokens: Some(300),
                cached_input_tokens: Some(110),
                cache_write_input_tokens: None,
                output_tokens: Some(30),
                reasoning_output_tokens: None,
            })
        );
        assert_that!(accounting.tokens_incomplete, eq(true));
    }

    /// A count a total gains has no baseline yet, so it contributes nothing to that turn, marks
    /// that turn incomplete since what it had counted before is not counted, and becomes the
    /// baseline the next total's count is taken apart against.
    #[gtest]
    fn a_count_a_total_gains_counts_from_the_next_total() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([
                Some(partial(100, None, 10)),
                Some(partial(150, Some(80), 15)),
                Some(partial(200, Some(120), 20)),
            ]),
            None,
        );

        assert_that!(
            accounting.tokens.iter().map(shape).collect::<Vec<_>>(),
            elements_are![
                eq(&Shape {
                    turns: 1..=1,
                    input: Some(100),
                    cached: None,
                    output: Some(10),
                    incomplete: false,
                }),
                eq(&Shape {
                    turns: 2..=2,
                    input: Some(50),
                    cached: None,
                    output: Some(5),
                    incomplete: true,
                }),
                eq(&Shape {
                    turns: 3..=3,
                    input: Some(50),
                    cached: Some(40),
                    output: Some(5),
                    incomplete: false,
                }),
            ]
        );
        // The 80 cached tokens turn 2's total first reports were spent before it, and are not
        // counted, so the total is at least what it says.
        assert_that!(accounting.tokens_incomplete, eq(true));
    }

    /// A running total skipped for leaving a count out still shows a restart in the counts it
    /// shares with the baseline, and the next total is taken apart against it, not against the
    /// baseline from before the restart.
    #[gtest]
    fn a_restart_in_a_skipped_total_is_still_a_restart() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([
                Some(partial(100, Some(90), 10)),
                Some(partial(10, None, 1)),
                Some(partial(200, Some(180), 20)),
            ]),
            None,
        );

        assert_that!(
            accounting.tokens.iter().map(shape).collect::<Vec<_>>(),
            elements_are![
                eq(&Shape {
                    turns: 1..=1,
                    input: Some(100),
                    cached: Some(90),
                    output: Some(10),
                    incomplete: false,
                }),
                eq(&Shape {
                    turns: 2..=2,
                    input: Some(10),
                    cached: None,
                    output: Some(1),
                    incomplete: true,
                }),
                eq(&Shape {
                    turns: 3..=3,
                    input: Some(190),
                    cached: None,
                    output: Some(19),
                    incomplete: true,
                }),
            ]
        );
        let total = accounting.total();
        assert_that!(total.input_tokens, some(eq(300)));
        assert_that!(total.output_tokens, some(eq(30)));
        assert_that!(accounting.tokens_incomplete, eq(true));
    }

    /// A running total that falls inside one session means the counter restarted, and what came
    /// before the restart is missing.
    #[gtest]
    fn a_counter_restarted_inside_the_session_is_incomplete() {
        let accounting = Accounting::of(
            Vendor::Codex,
            &turns([Some(codex(100, 10)), Some(codex(30, 3))]),
            None,
        );

        assert_that!(
            accounting.tokens.get(1),
            some(matches_pattern!(Spend {
                amount: matches_pattern!(Tokens {
                    input_tokens: some(eq(&30)),
                    ..
                }),
                incomplete: eq(&true),
                ..
            }))
        );
        assert_that!(accounting.total().input_tokens, some(eq(130)));
        assert_that!(accounting.tokens_incomplete, eq(true));
        assert_that!(accounting.price_incomplete, eq(false));
    }

    /// agy's tokens are its conversation's running total, with cache reads beside the input, so
    /// a follow-up spent what its total adds to the turn before, cache reads included.
    #[gtest]
    fn agy_running_totals_become_per_turn_spend_including_cache_reads() {
        let turns = [
            crate::stream::fold(Vendor::Agy, 0, "q", crate::testing::fixtures::AGY_TOOL_USE).turn,
            crate::stream::fold(Vendor::Agy, 1, "q", crate::testing::fixtures::AGY_RESUME).turn,
        ];
        let accounting = Accounting::of(Vendor::Agy, &turns, None);

        // 13646 + 9425 for the first turn; 15912 + 18986 for both, less the first.
        assert_that!(
            accounting.tokens.iter().map(input).collect::<Vec<_>>(),
            elements_are![some(eq(&23071)), some(eq(&11827))]
        );
        assert_that!(accounting.total().input_tokens, some(eq(34898)));
        assert_that!(accounting.total().cached_input_tokens, some(eq(18986)));
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// A running agy turn counts what its steps have reported so far, as a figure that may fall
    /// short, and here comes to what its result later adds to the conversation's total.
    #[gtest]
    fn a_running_agy_turn_counts_its_steps_so_far() {
        let running: String = crate::testing::fixtures::AGY_RESUME
            .split_inclusive('\n')
            .filter(|line| !line.contains(r#""event":"result""#))
            .collect();
        let turns = [
            crate::stream::fold(Vendor::Agy, 0, "q", crate::testing::fixtures::AGY_TOOL_USE).turn,
            crate::stream::fold(Vendor::Agy, 1, "q", &running).turn,
        ];
        let accounting = Accounting::of(Vendor::Agy, &turns, None);

        // 2266 + 9561 for the running turn's one step.
        assert_that!(
            accounting.tokens.iter().map(input).collect::<Vec<_>>(),
            elements_are![some(eq(&23071)), some(eq(&11827))]
        );
        assert_that!(accounting.tokens_incomplete, eq(true));
        assert_that!(accounting.unreported_turns, is_empty());
    }

    /// Claude's tokens are per call while a current release's price is the session's running
    /// total, so the two measures are taken apart independently.
    #[gtest]
    fn claude_tokens_per_turn_and_price_per_session() {
        let accounting = Accounting::of(
            Vendor::Claude,
            &turns([
                Some(claude(100, 0.10, Some(SESSION_PRICE))),
                Some(claude(50, 0.25, Some(SESSION_PRICE))),
            ]),
            None,
        );

        assert_that!(
            accounting.tokens.iter().map(input).collect::<Vec<_>>(),
            elements_are![some(eq(&100)), some(eq(&50))]
        );
        assert_that!(accounting.total().input_tokens, some(eq(150)));
        assert_that!(
            accounting
                .prices
                .iter()
                .map(|spend| spend.amount)
                .collect::<Vec<_>>(),
            elements_are![approx_eq(0.10), approx_eq(0.15)]
        );
        assert_that!(accounting.total_cost_usd(), some(approx_eq(0.25)));
        assert_that!(accounting.tokens_incomplete, eq(false));
        assert_that!(accounting.price_incomplete, eq(false));
    }

    /// A fork counts from where the session it forked stood, and when that one's newest turn
    /// reported nothing, from its own first total, which leaves its first turn unknown.
    #[gtest]
    fn a_fork_counts_only_its_own_spend() {
        let reported = turns([Some(codex(100, 10))]);
        let unreported = turns([Some(codex(100, 10)), None]);
        let fork = turns([Some(codex(170, 17)), Some(codex(200, 20))]);
        let of_fork = |source: &[Turn]| {
            let stood_at = Accounting::of(Vendor::Codex, source, None).session_totals;
            Accounting::of(Vendor::Codex, &fork, Some(&stood_at))
        };

        let known = of_fork(&reported);
        expect_that!(known.total().input_tokens, some(eq(100)));
        expect_that!(known.tokens_incomplete, eq(false));
        let unknown = of_fork(&unreported);
        expect_that!(unknown.total().input_tokens, some(eq(30)));
        expect_that!(unknown.tokens_incomplete, eq(true));
    }

    /// An older release's price covers the one call, so it adds up turn by turn.
    #[gtest]
    fn an_older_claude_prices_each_turn() {
        let accounting = Accounting::of(
            Vendor::Claude,
            &turns([
                Some(claude(100, 0.10, Some(PER_TURN_PRICE))),
                Some(claude(50, 0.25, Some(PER_TURN_PRICE))),
            ]),
            None,
        );

        assert_that!(accounting.total_cost_usd(), some(approx_eq(0.35)));
        assert_that!(accounting.unpriced_turns, is_empty());
    }

    /// A price whose release cannot be read is not counted, and the turn says its price is
    /// unknown, while its tokens still count.
    #[gtest]
    fn a_price_of_unknown_scope_is_not_guessed() {
        let accounting = Accounting::of(
            Vendor::Claude,
            &turns([
                Some(claude(100, 0.10, None)),
                Some(claude(50, 0.25, Some("an unparsable version"))),
            ]),
            None,
        );

        assert_that!(accounting.prices, is_empty());
        assert_that!(accounting.total_cost_usd(), none());
        assert_that!(accounting.unpriced_turns, elements_are![eq(&1), eq(&2)]);
        assert_that!(accounting.total().input_tokens, some(eq(150)));
        assert_that!(accounting.unreported_turns, is_empty());
        assert_that!(accounting.price_incomplete, eq(true));
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// A Claude upgraded across 2.1.277 mid-consultation reports a running total that includes
    /// the turns already priced one by one, so that one total is not counted, and the next is
    /// taken apart against it.
    #[gtest]
    fn a_price_crossing_into_session_scope_is_not_counted_twice() {
        let accounting = Accounting::of(
            Vendor::Claude,
            &turns([
                Some(claude(100, 0.10, Some(PER_TURN_PRICE))),
                Some(claude(100, 0.30, Some(SESSION_PRICE))),
                Some(claude(100, 0.45, Some(SESSION_PRICE))),
            ]),
            None,
        );

        assert_that!(
            accounting
                .prices
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1)), eq(&(3, 3))]
        );
        assert_that!(accounting.total_cost_usd(), some(approx_eq(0.25)));
        assert_that!(accounting.unpriced_turns, elements_are![eq(&2)]);
        assert_that!(accounting.price_incomplete, eq(true));
        assert_that!(accounting.tokens_incomplete, eq(false));
    }

    /// Tokens and price keep their own spans: a turn that reported tokens but no price leaves
    /// the next running price covering both turns, while the tokens stay per turn.
    #[gtest]
    fn tokens_and_price_keep_their_own_spans() {
        let mut unpriced = claude(50, 0.0, Some(SESSION_PRICE));
        unpriced.cost_usd = None;
        let accounting = Accounting::of(
            Vendor::Claude,
            &turns([
                Some(claude(100, 0.10, Some(SESSION_PRICE))),
                Some(unpriced),
                Some(claude(70, 0.40, Some(SESSION_PRICE))),
            ]),
            None,
        );

        assert_that!(
            accounting
                .tokens
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1)), eq(&(2, 2)), eq(&(3, 3))]
        );
        assert_that!(
            accounting
                .prices
                .iter()
                .map(|spend| (spend.first_turn, spend.last_turn))
                .collect::<Vec<_>>(),
            elements_are![eq(&(1, 1)), eq(&(2, 3))]
        );
        assert_that!(accounting.total_cost_usd(), some(approx_eq(0.40)));
    }

    /// Claude counts cached prompt tokens beside its input, so the input is made inclusive and
    /// the cached counts become parts of it.
    #[gtest]
    fn claude_input_is_made_inclusive_of_the_cache() {
        let report = SpendReport {
            usage: Usage {
                input_tokens: Some(2),
                cached_input_tokens: Some(18_574),
                cache_write_input_tokens: Some(10_866),
                output_tokens: Some(128),
                reasoning_output_tokens: Some(116),
            },
            cost_usd: Some(0.01),
            cli_version: Some(PER_TURN_PRICE.to_owned()),
        };
        let accounting = Accounting::of(Vendor::Claude, &turns([Some(report)]), None);

        assert_that!(
            accounting.total(),
            eq(Tokens {
                input_tokens: Some(29_442),
                cached_input_tokens: Some(18_574),
                cache_write_input_tokens: Some(10_866),
                output_tokens: Some(128),
                reasoning_output_tokens: Some(116),
            })
        );
    }

    /// A finished turn nothing reported for and no later total covers, such as a trailing failed
    /// one, is listed as unreported, a running one is not yet, and a Claude crash's zeros are no
    /// report either.
    #[gtest]
    fn turns_no_report_covers_are_unreported() {
        let mut codex_turns = turns([Some(codex(100, 10)), None, None]);
        if let Some(running) = codex_turns.get_mut(2) {
            running.outcome = Outcome::Running;
        }
        let codex_run = Accounting::of(Vendor::Codex, &codex_turns, None);
        assert_that!(codex_run.unreported_turns, elements_are![eq(&2)]);

        let crashed = SpendReport {
            usage: Usage {
                reasoning_output_tokens: Some(0),
                ..Usage::default()
            },
            cost_usd: Some(0.0),
            cli_version: Some(PER_TURN_PRICE.to_owned()),
        };
        let claude_run = Accounting::of(
            Vendor::Claude,
            &turns([Some(crashed), Some(claude(10, 0.01, Some(PER_TURN_PRICE)))]),
            None,
        );
        assert_that!(claude_run.unreported_turns, elements_are![eq(&1)]);
        // The listed totals say a turn is missing from them rather than read as complete.
        let totals = claude_run.totals();
        assert_that!(totals.usage.input_tokens, some(eq(10)));
        assert_that!(totals.unreported_turn_count, eq(1));
        assert_that!(totals.tokens_incomplete, eq(false));
        assert_that!(totals.price_incomplete, eq(false));
        assert_that!(claude_run.total().input_tokens, some(eq(10)));

        let empty = Accounting::of(Vendor::Codex, &[], None);
        assert_that!(empty.total().is_unknown(), eq(true));
        assert_that!(empty.unreported_turns, is_empty());
    }
}
