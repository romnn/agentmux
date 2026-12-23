//! The files a steered message travels through, between whoever steers and the driver: a Codex
//! turn's driver, or a Claude turn's supervisor, which answers only a message it rejects.
//!
//! One message is one file name stem, and its suffix is its part:
//!
//! ```text
//! <stem>.request.json   written by the caller, whole, by renaming a temporary file into place
//! <stem>.decision.json  claimed by the driver, which then sends `turn/steer`, or withdrawn by a
//!                       caller that stopped waiting; created exactly once
//! <stem>.sent           created by a Claude turn's supervisor for the one answer it writes to
//!                       Claude for a question, before it writes it
//! <stem>.reply.json     written by the driver, whole, once the server has answered
//! ```
//!
//! Claiming and withdrawing both create the one decision file, so exactly one of them succeeds:
//! a message the caller withdrew is never sent, and a message the driver claimed is answered as
//! accepted, rejected, or, when it was sent and the server never said, unconfirmed.
//! Stems sort by the time they were submitted, so the driver sends them in that order.
//! Each stem ends in the message's own id, a UUID, which a Claude turn's supervisor sends it to
//! Claude under.
//! Claude echoes that id where it takes a steer, but an answer to its question goes under the
//! question's id, which says nothing of who answered.
//! The supervisor sends one reply per question, and marks a caller's answer as that reply before
//! writing it, so the question's tool result in the capture is the result of the marked answer.
//!
//! The decision is created with `atomic_file::create_once`, which says why a rename could not
//! arbitrate it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

const REQUEST: &str = "request.json";
const DECISION: &str = "decision.json";
const SENT: &str = "sent";
const REPLY: &str = "reply.json";

/// A turn's mailbox directory.
#[derive(Debug, Clone)]
pub struct Mailbox {
    dir: PathBuf,
}

/// The id of one submitted message, by which its sender tracks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerId {
    stem: String,
}

impl SteerId {
    /// The message's own id.
    #[must_use]
    pub fn uuid(&self) -> Option<Uuid> {
        id_of(&self.stem)
    }
}

/// One message the driver has claimed and must answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedSteer {
    stem: String,
    /// The message or addressed reply to deliver.
    pub request: SteerRequest,
}

impl ClaimedSteer {
    /// What tells this message from every other in its mailbox, identical ones included.
    pub(crate) fn key(&self) -> &str {
        &self.stem
    }

    /// The message's own id.
    #[must_use]
    pub fn uuid(&self) -> Option<Uuid> {
        id_of(&self.stem)
    }
}

/// The id a message's stem ends in.
fn id_of(stem: &str) -> Option<Uuid> {
    let (_, id) = stem.rsplit_once('-')?;
    Uuid::try_parse(id).ok()
}

/// What the driver says about a message it claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SteerReply {
    /// The server confirmed it.
    Accepted,
    /// The server, or the driver, refused it; it was not delivered.
    Rejected {
        /// Why, in the server's words when it gave any.
        reason: String,
    },
    /// It was sent, but whether the server took it is unknown: the turn or the server ended
    /// before the server confirmed it, or the server took it and the transcript could not record
    /// it.
    Unconfirmed {
        /// What happened instead of a confirmation.
        reason: String,
    },
}

/// A steer either joins the conversation or answers a specific blocking request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SteerRequest {
    /// An answer or decline for a native question.
    Answer {
        /// The question and what the caller supplied for it.
        reply: QuestionReply,
    },
    /// A message to deliver to the model.
    Message {
        /// The instruction, kept under its original mailbox field name.
        text: String,
    },
}

impl SteerRequest {
    /// The text of an ordinary steer.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Message { text } => Some(text),
            Self::Answer { .. } => None,
        }
    }
}

/// A reply to a question currently held by a delegate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionReply {
    /// The target reported by status or wait.
    pub reply_to: String,
    /// Values in prompt order. An absent list declines the request.
    pub answers: Option<Vec<QuestionAnswer>>,
}

impl QuestionReply {
    /// The delegate's request id after the turn number. Submission checks the full target.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.reply_to.split_once(':').map(|(_, id)| id)
    }
}

/// One answer, in the shape the question's native form takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QuestionAnswer {
    /// Free text or one choice by its displayed value.
    Text(String),
    /// Multiple choices.
    Choices(Vec<String>),
}

/// Who took a message out of the request state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    /// The driver, which sends it.
    Claimed,
    /// Its sender, which stopped waiting; it is never sent.
    Withdrawn,
}

impl Mailbox {
    /// The mailbox in `dir`, which need not exist yet.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, stem: &str, file_suffix: &str) -> PathBuf {
        self.dir.join(format!("{stem}.{file_suffix}"))
    }

    /// Submit an instruction.
    ///
    /// # Errors
    ///
    /// Returns an error when the mailbox cannot be created or written.
    pub fn submit(&self, text: &str) -> std::io::Result<SteerId> {
        self.submit_request(&SteerRequest::Message {
            text: text.to_owned(),
        })
    }

    /// Submit a steer message or an addressed reply.
    ///
    /// # Errors
    ///
    /// Returns an error when the mailbox cannot be created or written.
    pub fn submit_request(&self, request: &SteerRequest) -> std::io::Result<SteerId> {
        std::fs::create_dir_all(&self.dir)?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let stem = format!("{nanos:024}-{}", Uuid::new_v4().simple());
        let body = serde_json::to_string(request).map_err(std::io::Error::other)?;
        // Only its sender writes a request, and only the driver a reply, so neither rename has
        // anything to arbitrate.
        crate::atomic_file::write_whole(&self.path(&stem, REQUEST), body.as_bytes())?;
        Ok(SteerId { stem })
    }

    /// Whether the driver has taken this steer.
    ///
    /// A decision that cannot be read counts as not claimed: it is created whole, so only a
    /// mailbox damaged from outside has one.
    #[must_use]
    pub fn is_claimed(&self, steer_id: &SteerId) -> bool {
        self.decision(&steer_id.stem) == Some(Decision::Claimed)
    }

    fn decision(&self, stem: &str) -> Option<Decision> {
        let text = std::fs::read_to_string(self.path(stem, DECISION)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Make the one decision about a message.
    ///
    /// Returns `false` when it was already made, by anyone.
    fn decide(&self, stem: &str, decision: Decision) -> std::io::Result<bool> {
        let body = serde_json::to_string(&decision).map_err(std::io::Error::other)?;
        crate::atomic_file::create_once(&self.path(stem, DECISION), body.as_bytes())
    }

    /// Mark a claimed answer as the one reply Claude is sent for its question.
    ///
    /// # Errors
    ///
    /// Returns an error when the mark cannot be created.
    pub fn mark_sent(&self, claim: &ClaimedSteer) -> std::io::Result<()> {
        std::fs::File::create(self.path(&claim.stem, SENT)).map(|_| ())
    }

    /// Whether this answer is the one reply Claude was sent for its question.
    #[must_use]
    pub fn is_sent(&self, steer_id: &SteerId) -> bool {
        self.path(&steer_id.stem, SENT).exists()
    }

    /// The driver's reply to a steer, once there is one.
    ///
    /// # Errors
    ///
    /// Returns an error when a reply exists but cannot be read.
    pub fn reply(&self, steer_id: &SteerId) -> std::io::Result<Option<SteerReply>> {
        match std::fs::read_to_string(self.path(&steer_id.stem, REPLY)) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Take a steer back before the driver claims it.
    ///
    /// Returns `false` when the driver claimed it first, in which case it will be answered.
    ///
    /// # Errors
    ///
    /// Returns an error when the decision cannot be written.
    pub fn withdraw(&self, steer_id: &SteerId) -> std::io::Result<bool> {
        self.decide(&steer_id.stem, Decision::Withdrawn)
    }

    /// The stems of every request ever submitted, oldest first.
    ///
    /// A mailbox nobody has written to yet has none.
    fn request_stems(&self) -> std::io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let suffix = format!(".{REQUEST}");
        let mut stems = Vec::new();
        for entry in entries {
            if let Some(stem) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(&suffix))
            {
                stems.push(stem.to_owned());
            }
        }
        stems.sort_unstable();
        Ok(stems)
    }

    /// The ids of every message ever submitted, whatever became of it.
    ///
    /// # Errors
    ///
    /// Returns an error when the mailbox is there but cannot be listed.
    pub fn request_ids(&self) -> std::io::Result<Vec<Uuid>> {
        Ok(self
            .request_stems()?
            .iter()
            .filter_map(|stem| id_of(stem))
            .collect())
    }

    /// Claim every waiting request, oldest first.
    ///
    /// A request that cannot be read after it was claimed is answered as rejected on the spot,
    /// so its sender is not left waiting on a message nobody will send.
    #[must_use]
    pub fn claim_all(&self) -> Vec<ClaimedSteer> {
        self.claim_oldest(usize::MAX, false)
    }

    /// Claim the oldest waiting request, for a driver that hands its CLI one message at a time
    /// and leaves the rest waiting, where their senders can still withdraw them.
    #[must_use]
    pub fn claim_next(&self) -> Option<ClaimedSteer> {
        self.claim_oldest(1, false).into_iter().next()
    }

    /// Claim the oldest addressed reply while ordinary instructions remain queued.
    #[must_use]
    pub fn claim_answer(&self) -> Option<ClaimedSteer> {
        self.claim_oldest(1, true).into_iter().next()
    }

    /// Claim up to `limit` waiting requests, oldest first.
    fn claim_oldest(&self, limit: usize, answers_only: bool) -> Vec<ClaimedSteer> {
        let mut claims = Vec::new();
        for stem in self.request_stems().unwrap_or_default() {
            if claims.len() >= limit {
                break;
            }
            // Decided already, by an earlier claim or by its sender.
            if self.path(&stem, DECISION).exists() {
                continue;
            }
            let request = std::fs::read_to_string(self.path(&stem, REQUEST))
                .map_err(|error| error.to_string())
                .and_then(|text| {
                    serde_json::from_str::<SteerRequest>(&text).map_err(|error| error.to_string())
                });
            if answers_only && matches!(request, Ok(SteerRequest::Message { .. })) {
                continue;
            }
            match self.decide(&stem, Decision::Claimed) {
                Ok(true) => {}
                Ok(false) => continue,
                // Left waiting, for a later claim or for its sender to withdraw.
                Err(err) => {
                    tracing::warn!(?err, %stem, "cannot claim a steer");
                    continue;
                }
            }
            match request {
                Ok(request) => claims.push(ClaimedSteer { stem, request }),
                // Its sender waits for a reply until it gives up on the driver, so one that
                // cannot be written leaves it waiting that long, and says why here.
                Err(reason) => {
                    let rejected = SteerReply::Rejected {
                        reason: format!("the request could not be read: {reason}"),
                    };
                    self.write_reply_for_stem(&stem, &rejected)
                        .inspect_err(|err| tracing::warn!(?err, %stem, "cannot reject a steer"))
                        .ok();
                }
            }
        }
        claims
    }

    /// Answer a claimed message.
    ///
    /// # Errors
    ///
    /// Returns an error when the reply cannot be written.
    pub fn write_reply(&self, claim: &ClaimedSteer, reply: &SteerReply) -> std::io::Result<()> {
        self.write_reply_for_stem(&claim.stem, reply)
    }

    fn write_reply_for_stem(&self, stem: &str, reply: &SteerReply) -> std::io::Result<()> {
        let body = serde_json::to_string(reply).map_err(std::io::Error::other)?;
        crate::atomic_file::write_whole(&self.path(stem, REPLY), body.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use googletest::prelude::*;

    use super::{Mailbox, SteerReply};

    /// A message travels request, claim, reply, and its sender reads the reply back.
    #[gtest]
    fn a_claimed_message_is_answered() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let mailbox = Mailbox::new(dir.path().join("steer"));

        let steer_id = mailbox.submit("narrow it to auth").or_fail()?;
        assert_that!(mailbox.is_claimed(&steer_id), eq(false));

        let claims = mailbox.claim_all();
        assert_that!(claims, len(eq(1)));
        let claim = claims.first().or_fail()?;
        assert_that!(claim.request.message(), some(eq("narrow it to auth")));
        assert_that!(mailbox.is_claimed(&steer_id), eq(true));

        mailbox
            .write_reply(claim, &SteerReply::Accepted)
            .or_fail()?;
        assert_that!(
            mailbox.reply(&steer_id).or_fail()?,
            some(eq(&SteerReply::Accepted))
        );
        Ok(())
    }

    /// Withdrawing and claiming race to create one decision file, so only one of them can win.
    #[gtest]
    fn a_withdrawn_message_is_never_claimed_and_a_claimed_one_cannot_be_withdrawn() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let mailbox = Mailbox::new(dir.path());

        // Withdrawn first: the driver finds nothing to send.
        let withdrawn = mailbox.submit("first").or_fail()?;
        assert_that!(mailbox.withdraw(&withdrawn).or_fail()?, eq(true));
        assert_that!(mailbox.claim_all(), is_empty());
        assert_that!(mailbox.is_claimed(&withdrawn), eq(false));

        // Claimed first: the sender learns it is too late to take it back.
        let claimed = mailbox.submit("second").or_fail()?;
        assert_that!(mailbox.claim_all(), len(eq(1)));
        assert_that!(mailbox.withdraw(&claimed).or_fail()?, eq(false));
        Ok(())
    }

    /// Two claimers and a withdrawal racing on one message: in every round exactly one of them
    /// wins, and nothing is left for a later claim.
    #[gtest]
    fn racing_claims_and_a_withdrawal_have_exactly_one_winner() -> Result<()> {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().or_fail()?;
        for round in 0..200 {
            let path = dir.path().join(round.to_string());
            let steer_id = Mailbox::new(&path).submit("racing").or_fail()?;
            let start = Arc::new(Barrier::new(3));
            let claimer = || {
                let (mailbox, start) = (Mailbox::new(&path), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    mailbox.claim_all().len()
                })
            };
            let (first, second) = (claimer(), claimer());
            let withdrawer = {
                let (mailbox, start, steer_id) =
                    (Mailbox::new(&path), Arc::clone(&start), steer_id.clone());
                std::thread::spawn(move || {
                    start.wait();
                    mailbox.withdraw(&steer_id)
                })
            };

            let claims = first.join().ok().or_fail()? + second.join().ok().or_fail()?;
            let withdrawn = withdrawer.join().ok().or_fail()?.or_fail()?;
            assert_that!(
                (withdrawn, claims),
                any![eq((true, 0)), eq((false, 1))],
                "round {round}"
            );
            assert_that!(Mailbox::new(&path).claim_all(), is_empty());
        }
        Ok(())
    }

    /// Several waiting messages are claimed in the order they were sent.
    #[gtest]
    fn messages_are_claimed_oldest_first() -> Result<()> {
        let dir = tempfile::tempdir().or_fail()?;
        let mailbox = Mailbox::new(dir.path());
        for text in ["one", "two", "three"] {
            mailbox.submit(text).or_fail()?;
        }

        let texts: Vec<String> = mailbox
            .claim_all()
            .into_iter()
            .filter_map(|claim| claim.request.message().map(str::to_owned))
            .collect();
        assert_that!(texts, elements_are![eq("one"), eq("two"), eq("three")]);
        Ok(())
    }
}
