//! Password checks, run where the shard's loop is not waiting for them.
//!
//! # Why a login leaves the loop at all
//!
//! One task owns the world and the network — see [`shard::run_shard`] — and that
//! is deliberate: the tick is single-threaded because determinism is the point.
//! It means anything that blocks that task blocks the shard, and argon2 blocks it
//! for tens of milliseconds: 19 MiB and two passes, on purpose, because that is
//! what makes a stolen credential file expensive to grind. More than a whole
//! `TICK_INTERVAL` — 25 ms — for one client's password, with every other player
//! waiting.
//!
//! So the login state machine hands the comparison back as a value
//! ([`openshard_login::Outcome::Verify`]) instead of doing it, this module runs it
//! on a blocking task, and the verdict returns through a channel like everything
//! else the loop reacts to. The connection waits — it was going to wait either
//! way — and the shard does not.
//!
//! # What is deliberately *not* here
//!
//! Any decision. A verdict is yes-or-no about a credential and carries no
//! identity: who was being logged in stayed in the login session, which is the
//! only thing that will act on the answer. See `Credential::against`.

use openshard_login::{
    CredentialCheck,
    PasswordVerdict,
};
use tokio::sync::OwnedSemaphorePermit;

use super::*;

/// One password check's answer, on its way back to the connection that asked for
/// it.
#[derive(Debug)]
pub(crate) struct Verdict {
    /// Whose check this was. The verdict means nothing without it, and the login
    /// session refuses one that arrives at a connection which asked for none.
    pub(crate) connection: ConnectionId,
    pub(crate) verdict:    PasswordVerdict,
}

/// A completed check still occupies its admission slot until the shard reads
/// its answer. This bounds completed-but-unread verdicts as well as tasks.
#[derive(Debug)]
struct QueuedVerdict {
    answer:     Verdict,
    _admission: OwnedSemaphorePermit,
}

/// Sender half of the verdict channel, held by the tasks doing the hashing.
#[derive(Debug, Clone)]
struct VerdictTx(mpsc::UnboundedSender<QueuedVerdict>);

/// Receiver half of [`VerdictTx`], read by the shard loop's own `select!` arm.
#[derive(Debug)]
pub(crate) struct VerdictRx(mpsc::UnboundedReceiver<QueuedVerdict>);

impl VerdictRx {
    pub(crate) async fn recv(&mut self) -> Option<Verdict> {
        self.0.recv().await.map(|queued| queued.answer)
    }
}

/// Hands password checks to blocking tasks and their answers back to the loop.
pub(crate) struct Verifier {
    done:      VerdictTx,
    /// How many hashes may run at once — see [`Verifier::with_limits`].
    permits:   Arc<Semaphore>,
    /// How many checks may be waiting, running or awaiting consumption.
    admission: Arc<Semaphore>,
}

impl Verifier {
    /// A verifier bounded by this machine's parallelism, and the receiver the
    /// shard loop reads verdicts from.
    pub(crate) fn new() -> (Self, VerdictRx) {
        // `available_parallelism` fails only where the count cannot be
        // determined; one at a time is the safe reading of "unknown".
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        // Allow a short burst above the number of concurrent hashes, but
        // never allocate a waiting task without an admission permit.
        Self::with_limits(cores, cores.saturating_add(32))
    }

    /// A verifier that will not run more than `permits` hashes at once.
    ///
    /// # This bound is memory, not throughput
    ///
    /// Every argon2 in flight holds 19 MiB for as long as it runs, and
    /// `spawn_blocking` is happy to start 512 of them — ten gigabytes, on a burst
    /// of logins from clients none of which has proved anything yet. That is a
    /// door this module would otherwise be opening: before it, the loop ran
    /// checks one at a time because it had no choice.
    ///
    /// Admission is a separate bound: it limits the entire outstanding
    /// workload, including queued verdicts. Hashing still runs one per core.
    pub(crate) fn with_limits(permits: usize, outstanding: usize) -> (Self, VerdictRx) {
        assert!(permits > 0 && outstanding >= permits);
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                done:      VerdictTx(tx),
                permits:   Arc::new(Semaphore::new(permits)),
                admission: Arc::new(Semaphore::new(outstanding)),
            },
            VerdictRx(rx),
        )
    }

    /// Admit a check without waiting. False means the caller must refuse the
    /// login immediately; no task was spawned and no verdict will follow.
    ///
    /// Once admitted, its slot stays occupied until the resulting verdict is
    /// consumed (or the receiver is dropped).
    #[must_use]
    pub(crate) fn try_spawn(&self, connection: ConnectionId, check: CredentialCheck) -> bool {
        let Ok(admission) = Arc::clone(&self.admission).try_acquire_owned() else {
            return false;
        };
        let done = self.done.clone();
        let permits = Arc::clone(&self.permits);
        tokio::spawn(async move {
            // Admission already succeeded; only bounded work waits here.
            let Ok(_permit) = permits.acquire().await else {
                // The semaphore is closed: the shard is going away and there is
                // nobody left to tell.
                return;
            };
            let verdict = match tokio::task::spawn_blocking(move || check.run()).await {
                Ok(verdict) => verdict,
                Err(error) => {
                    error!(%connection, %error, "a password check did not finish; refusing the login");
                    PasswordVerdict::Rejected
                }
            };
            let _ = done.0.send(QueuedVerdict {
                answer:     Verdict { connection, verdict },
                _admission: admission,
            });
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use openshard_login::DevAccounts;
    use openshard_protocol::identity::{
        AccountName,
        PlaintextPassword,
        RawAccountName,
        RawPlaintextPassword,
    };

    use super::*;

    fn accounts() -> DevAccounts {
        DevAccounts::new().with_account(&AccountName::new("admin"), &PlaintextPassword::new("hunter2"))
    }

    /// The check a `0x80` for `admin` with this password would produce.
    fn check(password: &str) -> CredentialCheck {
        let offered = RawPlaintextPassword::new(password);
        let (_account, check) = accounts()
            .credential(&RawAccountName::new("admin"), &offered)
            .expect("admin exists and is not blocked")
            .against(offered);
        check
    }

    #[tokio::test]
    async fn a_verdict_comes_back_for_the_connection_that_asked() {
        // The whole plumbing, end to end: a check goes out, argon2 runs somewhere
        // else, and what comes back is an answer tagged with whose it is. The tag
        // is the part worth pinning — the verdict carries no identity of its own,
        // so a check whose connection got lost would authenticate whoever it
        // reached.
        let (verifier, mut verdicts) = Verifier::new();
        let first = ConnectionId::from_raw(1);
        assert!(verifier.try_spawn(first, check("hunter2")));
        let answer = verdicts.recv().await.expect("the verifier answers");
        assert_eq!(answer.connection, first);
        assert_eq!(answer.verdict, PasswordVerdict::Matched);
    }

    #[tokio::test]
    async fn a_wrong_password_comes_back_rejected() {
        // And the other way, so the test above cannot pass on a verifier that says
        // yes to everything.
        let (verifier, mut verdicts) = Verifier::new();
        assert!(verifier.try_spawn(ConnectionId::from_raw(2), check("wrong")));
        let answer = verdicts.recv().await.expect("the verifier answers");
        assert_eq!(answer.verdict, PasswordVerdict::Rejected);
    }

    #[tokio::test]
    async fn full_admission_refuses_immediately_and_keeps_unread_verdicts_bounded() {
        let (verifier, mut verdicts) = Verifier::with_limits(1, 3);
        for raw in 1..=3 {
            assert!(verifier.try_spawn(ConnectionId::from_raw(raw), check("hunter2")));
        }
        assert!(!verifier.try_spawn(ConnectionId::from_raw(4), check("hunter2")));

        // Wait for the hashes to finish without consuming their answers. A
        // bound only on running/queued tasks would now admit more work.
        tokio::time::timeout(Duration::from_secs(10), async {
            while verdicts.0.len() != 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("every admitted check finishes");
        assert!(!verifier.try_spawn(ConnectionId::from_raw(5), check("hunter2")));

        let first = verdicts.recv().await.expect("an admitted verdict");
        assert!(verifier.try_spawn(ConnectionId::from_raw(6), check("hunter2")));
        let mut received = vec![first.connection];
        for _ in 0..3 {
            let answer = verdicts.recv().await.expect("every admitted check answers");
            assert_eq!(answer.verdict, PasswordVerdict::Matched);
            received.push(answer.connection);
        }
        assert_eq!(first.verdict, PasswordVerdict::Matched);
        for raw in [1, 2, 3, 6] {
            assert!(received.contains(&ConnectionId::from_raw(raw)));
        }
        assert!(verdicts.0.is_empty());
    }

    #[tokio::test]
    async fn a_closed_receiver_releases_admission() {
        let (verifier, verdicts) = Verifier::with_limits(1, 1);
        drop(verdicts);
        assert!(verifier.try_spawn(ConnectionId::from_raw(1), check("hunter2")));
        tokio::time::timeout(Duration::from_secs(10), async {
            while verifier.admission.available_permits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a failed verdict send releases its slot");
    }
}
