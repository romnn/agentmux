//! What both front ends say about a consultation, phrased once in `agentmux::report`.

use agentmux::accounting::{Tokens, Totals};
use agentmux::quota::{AccountQuota, Observation, Origin};
use agentmux::report::{quota_report, usage_column, usage_window_line};
use agentmux::transcript::UsageWindow;
use chrono::Utc;
use googletest::prelude::*;

/// A Codex window resetting `hours_left` from now.
fn codex_window(hours_left: i64) -> UsageWindow {
    UsageWindow {
        resets_at: Utc::now() + chrono::Duration::hours(hours_left),
        window: Some("codex".to_owned()),
        exhausted: false,
        used_percent: None,
    }
}

/// A window with room left says how much is used and when it resets, never that it reopens.
///
/// "Reopens" reads as "closed until then", and a caller told that of a week-long window that is
/// a quarter used stops sending work to an account that can still answer.
#[gtest]
fn a_window_with_room_left_does_not_read_as_closed() {
    let line = usage_window_line(&UsageWindow {
        used_percent: Some(28.0),
        ..codex_window(157)
    });
    assert_that!(line, starts_with("codex window 28% used, resets in 15"));
    assert_that!(line, not(contains_substring("reopen")));
    assert_that!(line, not(contains_substring("exhausted")));

    // A vendor that reports no figure is still not called closed.
    let line = usage_window_line(&codex_window(157));
    assert_that!(line, starts_with("codex window resets in 15"));
}

/// Only an exhausted window is said to reopen, and once it has, the line says so.
#[gtest]
fn an_exhausted_window_says_when_it_reopens() {
    let line = usage_window_line(&UsageWindow {
        exhausted: true,
        used_percent: Some(100.0),
        ..codex_window(3)
    });
    assert_that!(line, starts_with("codex window exhausted, reopens in 2h"));

    let line = usage_window_line(&UsageWindow {
        exhausted: true,
        ..codex_window(-1)
    });
    assert_that!(line, eq("codex window has reopened"));
}

/// A listing's total fits a column: counts to one decimal of their unit, rounded down, the
/// price to the cent, and a dash for a consultation that reported nothing.
#[gtest]
fn a_listed_total_is_compact() {
    let usage = Tokens {
        input_tokens: Some(12_345_678),
        output_tokens: Some(45_000),
        ..Tokens::default()
    };
    assert_that!(
        usage_column(&Totals {
            usage,
            ..Totals::default()
        }),
        eq("12.3M in / 45k out")
    );
    assert_that!(
        usage_column(&Totals {
            usage: Tokens {
                input_tokens: Some(999),
                output_tokens: Some(1_999),
                ..Tokens::default()
            },
            cost_usd: Some(0.1234),
            ..Totals::default()
        }),
        eq("999 in / 1.9k out · $0.12")
    );
    assert_that!(usage_column(&Totals::default()), eq("-"));
}

/// A listed total that is not all that was spent says so as `status` does, each total for
/// itself: a counter restart qualifies the tokens alone, and a price that could not be counted
/// reads as unknown rather than as none.
#[gtest]
fn a_listed_total_says_what_it_leaves_out() {
    let usage = Tokens {
        input_tokens: Some(130),
        output_tokens: Some(13),
        ..Tokens::default()
    };
    assert_that!(
        usage_column(&Totals {
            usage,
            cost_usd: Some(0.25),
            tokens_incomplete: true,
            price_incomplete: false,
            unreported_turn_count: 0,
        }),
        eq("at least 130 in / 13 out · $0.25")
    );
    assert_that!(
        usage_column(&Totals {
            usage,
            cost_usd: Some(0.25),
            tokens_incomplete: false,
            price_incomplete: true,
            unreported_turn_count: 0,
        }),
        eq("130 in / 13 out · at least $0.25")
    );
    assert_that!(
        usage_column(&Totals {
            usage,
            cost_usd: None,
            tokens_incomplete: false,
            price_incomplete: true,
            unreported_turn_count: 0,
        }),
        eq("130 in / 13 out · price unknown")
    );
}

/// A turn that reported nothing is named beside the totals, so a run missing one does not read
/// as complete: a Claude turn that crashed before reporting, followed by one that reported.
#[gtest]
fn a_listed_total_names_the_turns_that_reported_nothing() {
    let totals = Totals {
        usage: Tokens {
            input_tokens: Some(10),
            output_tokens: Some(1),
            ..Tokens::default()
        },
        cost_usd: Some(0.01),
        unreported_turn_count: 1,
        ..Totals::default()
    };
    assert_that!(
        usage_column(&totals),
        eq("10 in / 1 out · $0.01 · 1 turn unreported")
    );
    assert_that!(
        usage_column(&Totals {
            unreported_turn_count: 2,
            ..totals
        }),
        ends_with("· 2 turns unreported")
    );
    // Nothing reported at all is still a dash.
    assert_that!(
        usage_column(&Totals {
            unreported_turn_count: 2,
            ..Totals::default()
        }),
        eq("-")
    );
}

/// Questions handed over are handed over whole, every one of them, because the caller
/// acknowledges them by number; a header a caller polls shows only the newest few, clipped, and
/// says where the rest are.
#[gtest]
fn questions_handed_over_are_whole_and_summaries_are_bounded() -> Result<()> {
    use agentmux::run::TurnQuestion;
    use agentmux::transcript::{AskedQuestion, ReplyState};

    let long_title = format!("Should the gate run? {}", "context ".repeat(200));
    let mut questions: Vec<TurnQuestion> = (1..=4)
        .map(|number| TurnQuestion {
            turn: 1,
            question: AskedQuestion {
                number,
                title: if number == 1 {
                    long_title.clone()
                } else {
                    format!("Question {number}?")
                },
                options: vec!["Yes (Recommended)".to_owned(), "No".to_owned()],
                multiple: false,
                asked_at: Some(Utc::now()),
                reply_to: None,
                reply: ReplyState::Missing,
            },
        })
        .collect();

    // Handed over: all four, the first with its whole title.
    let handed_over = agentmux::report::asked_lines(&questions).join("\n");
    for number in 1..=4 {
        expect_that!(
            handed_over,
            contains_substring(format!("turn 1 question {number}, asked"))
        );
    }
    expect_that!(handed_over, contains_substring(long_title.trim_end()));

    // Summarised: the newest three, after a line naming where the first is.
    let summary = agentmux::report::asked_summary_lines(&questions).join("\n");
    expect_that!(
        summary,
        contains_substring("1 earlier question(s) not shown; the transcript has every one")
    );
    expect_that!(summary, not(contains_substring("turn 1 question 1, asked")));
    for number in 2..=4 {
        expect_that!(
            summary,
            contains_substring(format!("turn 1 question {number}, asked"))
        );
    }
    expect_that!(summary, not(contains_substring("has followed it")));

    // One that takes no reply any more says why.
    let [_, answered, followed, declined] = questions.as_mut_slice() else {
        return fail!("four questions were made");
    };
    answered.question.reply = ReplyState::Given;
    followed.question.reply = ReplyState::Presumed;
    declined.question.reply = ReplyState::DeclinedOnArrival;
    let summary = agentmux::report::asked_summary_lines(&questions);
    let notes: Vec<&str> = summary
        .iter()
        .map(String::as_str)
        .filter(|line| line.starts_with("  ") && !line.starts_with("  options"))
        .collect();
    expect_that!(
        notes,
        elements_are![
            eq(&"  it has had its reply"),
            eq(&"  a steer or follow-up has followed it"),
            eq(&"  agentmux declined it as it came")
        ]
    );
    Ok(())
}

/// Questions handed over keep the delegate's own whitespace: two options that differ only in
/// spacing stay distinct, and code inside a title keeps its indentation.
#[gtest]
fn questions_handed_over_keep_their_whitespace() {
    use agentmux::run::TurnQuestion;
    use agentmux::transcript::{AskedQuestion, ReplyState};

    let questions = [TurnQuestion {
        turn: 2,
        question: AskedQuestion {
            number: 1,
            title: indoc::indoc! {"
                Which match should the parser use?
                    if a  b {
                        x
                    }"}
            .to_owned(),
            options: vec!["match `a b`".to_owned(), "match `a  b`".to_owned()],
            multiple: false,
            asked_at: Some(Utc::now()),
            reply_to: None,
            reply: ReplyState::Missing,
        },
    }];
    let lines = agentmux::report::asked_lines(&questions);
    let (heading, rest) = lines
        .split_first()
        .map_or(("", &[][..]), |(heading, rest)| (heading.as_str(), rest));

    assert_that!(heading, starts_with("turn 2 question 1, asked"));
    assert_that!(
        rest,
        elements_are![
            eq("  Which match should the parser use?"),
            eq("      if a  b {"),
            eq("          x"),
            eq("      }"),
            eq("  options:"),
            eq("  - match `a b`"),
            eq("  - match `a  b`"),
        ]
    );
}

/// agy's usage reads as one line per window of each group of models, and a window nobody has
/// used yet is said to be unused rather than to have reset at the Unix epoch.
#[gtest]
fn agy_usage_reads_as_its_windows() -> Result<()> {
    let reply: serde_json::Value =
        serde_json::from_str(agentmux::testing::fixtures::AGY_USAGE).or_fail()?;
    let entry = AccountQuota {
        vendor: agentmux::delegate::Vendor::Agy,
        account: None,
        description: None,
        observation: Observation::Reported {
            origin: Origin::Live,
            payload: reply["command"]["data"].clone(),
        },
    };

    assert_that!(
        quota_report(&entry),
        elements_are![
            eq("agy (default)"),
            eq("  live"),
            eq("  Gemini Models weekly: 0% used, resets 2026-12-03T17:34:15Z"),
            eq("  Claude and GPT models weekly: 0% used, not used yet"),
            eq("  Claude and GPT models 5h: 0% used, not used yet"),
        ]
    );
    Ok(())
}
