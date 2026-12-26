use std::collections::HashSet;
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
};

use openshard_events::Cursor;
use openshard_persistence::StoreError;
use openshard_world::events::ShutdownRequested;

use super::*;

/// What the save task has been handed and has not finished writing.
///
/// # Why anything counts this
///
/// D2 of `docs/server/design_shutdown.md`: the second stop signal is a
/// force-exit, and it owes the operator a line naming what their impatience
/// cost. Without this the line can only say that the save did not finish, which
/// is the one thing they already know — they are the ones who did not wait.
///
/// # It is a number for a log line, and nothing branches on it
///
/// Hence [`Ordering::Relaxed`] throughout, and hence two counters read one after
/// the other rather than one lock: no data is published through these, and a
/// reader that catches the pair mid-update reports a count that was true a
/// moment earlier. That is the correct amount of care for a diagnostic, and
/// paying more for it would suggest something depends on it.
///
/// A write that is *in flight* is counted as unwritten, because at a force-exit
/// that is what it is: `store.save` has not returned, so whether the rows landed
/// is exactly the question nobody can answer.
#[derive(Debug, Clone, Default)]
pub struct Unwritten(Arc<UnwrittenCounts>);

#[derive(Debug, Default)]
struct UnwrittenCounts {
    writes: AtomicUsize,
    rows:   AtomicUsize,
}

impl Unwritten {
    /// Nothing queued and nothing written yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many snapshots have been handed over and not yet written.
    ///
    /// One snapshot is one `Store::save`, which is one transaction — so this is
    /// the number of *writes* D2 promises to name.
    pub fn writes(&self) -> usize {
        self.0.writes.load(Ordering::Relaxed)
    }

    /// How many rows are inside those snapshots.
    ///
    /// Beside [`Unwritten::writes`] because "three writes" tells an operator
    /// nothing about what they lost and "three writes, 12,000 rows" tells them
    /// whether it was a quiet minute or a full sweep.
    pub fn rows(&self) -> usize {
        self.0.rows.load(Ordering::Relaxed)
    }

    /// One more snapshot is outstanding.
    fn queued(&self, rows: usize) {
        self.0.writes.fetch_add(1, Ordering::Relaxed);
        self.0.rows.fetch_add(rows, Ordering::Relaxed);
    }

    /// One fewer is: the store acknowledged success, or the snapshot never reached the queue
    /// at all. Both are "nothing is waiting on it any more", which is the only
    /// thing this counts.
    ///
    /// Always paired with a [`Unwritten::queued`] of the same `rows`, which is
    /// what keeps the subtraction from going below zero — and it is raised
    /// first, in [`SnapshotTx::send`], so a save task that finishes a snapshot
    /// before its sender returns cannot subtract from a count that has not been
    /// added to yet.
    fn cleared(&self, rows: usize) {
        self.0.writes.fetch_sub(1, Ordering::Relaxed);
        self.0.rows.fetch_sub(rows, Ordering::Relaxed);
    }
}

/// What the outside world holds of a running shard: the one word that stops it,
/// the tally of what its save task still owes the disk, and the numbers it
/// publishes about itself.
///
/// # Why they travel together
///
/// They are handed to the same places. [`run_shard`] watches the word, counts
/// into the tally and publishes into the metrics; `stop::watch` says the word on
/// the first signal and reads the tally on the second; [`crate::run`] gives the
/// metrics to a socket. None of the three may live *inside* the shard, and for
/// one reason: the force-exit of `docs/server/design_shutdown.md` D2 has to work
/// at the moment `run_shard` is not going to return, so what reads them cannot
/// be owned by the thing that is stuck. The metrics endpoint wants exactly the
/// same thing for exactly the same reason — a shard nobody can stop is a shard
/// somebody wants to ask about.
///
/// A caller with no way to force-exit and nothing to scrape — every test —
/// builds one with [`Reins::new`] or [`Reins::over`] and never looks at it. That
/// is the point of the type: it was two arguments passed blind, and a signature
/// stops being readable long before it stops compiling.
///
/// Cloning hands out another hold on the same shard, the way cloning a
/// [`Shutdown`] does; there is no owner among the clones.
#[derive(Debug, Clone)]
pub struct Reins {
    shutdown:  Shutdown,
    unwritten: Unwritten,
    metrics:   ShardMetrics,
}

impl Reins {
    /// A shard nobody has asked to stop, owing nothing.
    pub fn new() -> Self {
        Self::over(Shutdown::new())
    }

    /// The same, over a [`Shutdown`] that already exists.
    ///
    /// For a caller that made the stop before the shard — the binary, which
    /// binds the gateway with it, and the e2e harness, whose `Running` holds it
    /// so a test can stop a shard it handed away.
    pub fn over(shutdown: Shutdown) -> Self {
        Self {
            shutdown,
            unwritten: Unwritten::new(),
            // The rate the shard is about to run at, told to the thing that
            // publishes it. `openshard-metrics` knows nothing about what a tick
            // is, which is why it has to be handed the one number every duration
            // this shard puts on the wire is denominated in.
            metrics: ShardMetrics::declaring(TickInterval(TICK_INTERVAL)),
        }
    }

    /// The word that stops this shard. A clone, like every other hold on it.
    pub fn shutdown(&self) -> Shutdown {
        self.shutdown.clone()
    }

    /// The tally of what the save task has been handed and not written.
    pub fn unwritten(&self) -> Unwritten {
        self.unwritten.clone()
    }

    /// What this shard publishes about itself, for whatever serves it.
    pub fn metrics(&self) -> ShardMetrics {
        self.metrics.clone()
    }
}

impl Default for Reins {
    fn default() -> Self {
        Self::new()
    }
}

/// Sender half of the tick's outbound-snapshot channel. Only the tick loop in
/// `run_shard` ever has a snapshot to hand off, so this stays private to the
/// module rather than a bare `Sender` some unrelated `Snapshot`
/// producer could be handed by mistake.
///
/// It carries the [`Unwritten`] tally because this is the only place a snapshot
/// enters the queue: counting here rather than at each call site is the same
/// argument as marking persistence dirty from the event bus — a `queued()`
/// beside every `send` works, and then one is forgotten.
#[derive(Debug)]
pub(crate) struct SnapshotTx {
    snapshots: mpsc::Sender<Snapshot>,
    unwritten: Unwritten,
}

impl SnapshotTx {
    /// Only this sender produces snapshots, so available capacity cannot
    /// disappear between the check and the tick's single handoff. A closed
    /// receiver is not backpressure: let the handoff report its failure.
    fn backpressured(&self) -> bool {
        !self.snapshots.is_closed() && self.snapshots.capacity() == 0
    }

    fn send(&self, snapshot: Snapshot) -> Result<(), Box<mpsc::error::TrySendError<Snapshot>>> {
        // Counted before the send, and only kept if the send took it: a snapshot
        // the channel refused was never handed over, so it is not outstanding
        // work — it is work that went nowhere, and the receiver that would have
        // decremented it is gone.
        let rows = snapshot.len();
        self.unwritten.queued(rows);
        self.snapshots.try_send(snapshot).map_err(|error| {
            self.unwritten.cleared(rows);
            assert!(
                !matches!(&error, mpsc::error::TrySendError::Full(_)),
                "the single snapshot producer must check capacity before ticking"
            );
            Box::new(error)
        })
    }

    /// With play stopped, wait for room to hand over the last snapshot. Count
    /// the final sweep even while waiting for room, so a second signal names it.
    async fn send_final(&self, snapshot: Snapshot) -> Result<(), Box<mpsc::error::SendError<Snapshot>>> {
        let rows = snapshot.len();
        self.unwritten.queued(rows);
        self.snapshots.send(snapshot).await.map_err(|error| {
            self.unwritten.cleared(rows);
            Box::new(error)
        })
    }
}

/// Receiver half of [`SnapshotTx`], drained by [`save_loop`].
///
/// It carries the same [`Unwritten`] the sender does — one tally, counted up on
/// one side and down on the other.
#[derive(Debug)]
pub(crate) struct SnapshotRx {
    snapshots: mpsc::Receiver<Snapshot>,
    unwritten: Unwritten,
}

impl SnapshotRx {
    async fn recv(&mut self) -> Option<Snapshot> {
        self.snapshots.recv().await
    }
}

// Keep only two waiting snapshots, plus the one the store is writing.
// New requests coalesce in the world's journal instead of filling memory.
const SNAPSHOT_QUEUE_CAPACITY: usize = 2;

fn snapshot_channel(unwritten: Unwritten) -> (SnapshotTx, SnapshotRx) {
    let (tx, rx) = mpsc::channel(SNAPSHOT_QUEUE_CAPACITY);
    (
        SnapshotTx {
            snapshots: tx,
            unwritten: unwritten.clone(),
        },
        SnapshotRx {
            snapshots: rx,
            unwritten,
        },
    )
}

/// Whether the shutdown sweep reached the task that owns the store.
///
/// Shutdown has no later opportunity to save, so its handoff is an outcome the
/// teardown must carry all the way to its final log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownSnapshotHandoff {
    Queued,
    SaveTaskGone { tick: u64, rows: usize },
}

async fn handoff_shutdown_snapshot(saves: &SnapshotTx, snapshot: Snapshot) -> ShutdownSnapshotHandoff {
    let tick = snapshot.tick;
    let rows = snapshot.len();
    match saves.send_final(snapshot).await {
        Ok(()) => ShutdownSnapshotHandoff::Queued,
        Err(_) => ShutdownSnapshotHandoff::SaveTaskGone { tick, rows },
    }
}

/// Whether the shard may continue after handing off this tick's snapshots.
///
/// A missing task is terminal for the running shard: continuing would accept
/// play that no future cadence can persist. The tick returns this outcome to
/// `run_shard`, which closes the shared [`Shutdown`] and enters the ordinary
/// final-snapshot teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TickOutcome {
    Continue,
    SaveTaskGone { tick: u64, rows: usize },
}

fn handoff_tick_snapshot(saves: &SnapshotTx, snapshot: Snapshot) -> TickOutcome {
    let tick = snapshot.tick;
    let rows = snapshot.len();
    match saves.send(snapshot) {
        Ok(()) => TickOutcome::Continue,
        Err(_) => TickOutcome::SaveTaskGone { tick, rows },
    }
}

/// Raise the one stop word shared by the tick loop and gateway after a failed
/// periodic handoff, and retain the failure for the loop's diagnostic.
fn stop_for_failed_tick_handoff(shutdown: &Shutdown, outcome: TickOutcome) -> Option<TickOutcome> {
    match outcome {
        TickOutcome::Continue => None,
        failed @ TickOutcome::SaveTaskGone { .. } => {
            shutdown.stop();
            Some(failed)
        }
    }
}

/// Sender half of the save task's successful-write signal. Unlike a handoff,
/// this means the store has answered successfully, so it is the one moment the
/// shard may honestly tell a player that the save is complete.
#[derive(Debug, Clone)]
struct SavedTx(mpsc::UnboundedSender<u64>);

impl SavedTx {
    fn send(&self, tick: u64) -> Result<(), mpsc::error::SendError<u64>> {
        self.0.send(tick)
    }
}

/// Receiver half of [`SavedTx`], read by the shard loop to announce completion
/// to players who were warned before a periodic snapshot began.
#[derive(Debug)]
struct SavedRx(mpsc::UnboundedReceiver<u64>);

impl SavedRx {
    async fn recv(&mut self) -> Option<u64> {
        self.0.recv().await
    }
}

fn saved_channel() -> (SavedTx, SavedRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    (SavedTx(tx), SavedRx(rx))
}

/// Write snapshots in handoff order, without delaying gameplay.
async fn save_loop(
    store: Arc<Store>,
    snapshots: SnapshotRx,
    saved: SavedTx,
    reins: Reins,
) -> Result<(), StoreError> {
    save_loop_with(snapshots, saved, reins, move |snapshot| {
        let store = Arc::clone(&store);
        async move { store.save(&snapshot).await }
    })
    .await
}

/// Keep the failed batch in flight until its transaction is acknowledged.
/// Every backend writes absolute records and replaces or removes rows, so
/// replaying the *same* batch before any newer write is safe even when a commit
/// succeeded but its acknowledgement was lost. A fresh world sweep alone
/// cannot recover drained logout records or deletion tombstones.
async fn save_loop_with<F, Fut>(
    mut snapshots: SnapshotRx,
    saved: SavedTx,
    reins: Reins,
    mut save: F,
) -> Result<(), StoreError>
where
    F: FnMut(Arc<Snapshot>) -> Fut,
    Fut: std::future::Future<Output = Result<(), StoreError>>,
{
    let metrics = reins.metrics();
    while let Some(snapshot) = snapshots.recv().await {
        let snapshot = Arc::new(snapshot);
        let rows = snapshot.len();
        let started = Instant::now();
        let mut delay = Duration::from_secs(1);
        loop {
            match save(Arc::clone(&snapshot)).await {
                Ok(()) => {
                    debug!(tick = snapshot.tick, rows, took = ?started.elapsed(), "saved");
                    snapshots.unwritten.cleared(rows);
                    metrics.save_completed();
                    let _ = saved.send(snapshot.tick);
                    break;
                }
                Err(error) => {
                    metrics.save_failed();
                    if !matches!(&error, StoreError::Database(_)) {
                        error!(tick = snapshot.tick, rows, %error, "unrecoverable save failure; stopping with unsaved rows");
                        // A schema mismatch or corrupt snapshot cannot be fixed
                        // by waiting. Stop accepting play, retain the outstanding
                        // counts and return failure to the shutdown join.
                        reins.shutdown().stop();
                        return Err(error);
                    }
                    error!(tick = snapshot.tick, rows, %error, retry_in = ?delay, "save failed; retaining snapshot for retry");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        }
    }
    Ok(())
}

/// How often abandoned auth keys are swept out of memory.
///
/// A key that is never redeemed is dead weight and nothing else — `AuthKeys::redeem`
/// checks expiry itself, so a stale key is unusable long before it is collected.
/// Sweeping on the key's own lifetime means one lives at most twice that, which is
/// a bound worth having and a cadence not worth tuning.
const KEY_SWEEP: Duration = openshard_login::auth::DEFAULT_TTL;

/// Default goodbye; the actual line comes from `server.shutdown_notice`.
pub const SHUTDOWN_NOTICE: &str = openshard_config::DEFAULT_SHUTDOWN_NOTICE;

/// What players see just before the scheduled world snapshot starts.
///
/// This is sent and flushed before snapshot construction begins, rather than
/// beside the handoff to the writer: the former is where a large world can hold
/// the tick for seconds, while the latter is already after that pause.
pub const PERIODIC_SAVE_START_NOTICE: &str = "The world is saving. You may experience a brief pause.";

/// What players see only after the store confirmed the scheduled snapshot.
pub const PERIODIC_SAVE_COMPLETE_NOTICE: &str = "The world save is complete.";

/// Everything the shard loop owns between ticks.
///
/// One value rather than eight locals threaded through every helper. Each step of
/// `docs/server/evidence/2026-07-30-the-connection-state-machine.md` added one —
/// the tick was up to seven parameters and took another per step — and a
/// signature stops being readable long before it stops compiling.
///
/// It is the loop's *state*, not a place for the loop's rules: the packet handlers
/// below still take the pieces they need one at a time. That is not an oversight.
/// A handler holding `&mut Session` while it queues a command borrows two fields at
/// once, which the compiler allows across fields and not across a `&mut self`.
struct Shard {
    world: World,
    sessions: Sessions,
    /// Keeps the sessions' phases in step with what the world did — the world is
    /// the authority on every transition past `Entering`. See D4 in
    /// `docs/server/design_connection_state.md`.
    phases: PhaseSync,
    /// Credentials, keys and the relay. Everything after the `0x91` is the
    /// world's.
    login: LoginServer,
    /// Where the shard's own content reads the staff menu's buttons from — the
    /// tree's half of what a pack answers in `onEvent`. See [`content::verb`].
    verbs: Cursor<AdminMenuAction>,
    /// Reads only the tick's expired operator shutdown, not network input.
    shutdown_requests: Cursor<ShutdownRequested>,
    /// Where a login's argon2 goes, so that it is not here. See `verify`.
    verifier: Verifier,
    saves: SnapshotTx,
    /// Where the relay tells a client to dial. Read on every connect, to say so
    /// when it is an address that client cannot reach.
    advertised: SocketAddrV4,
    /// Periodic snapshots whose start was announced to players and whose write
    /// has not yet confirmed. A staff save and shutdown snapshot are deliberately
    /// absent: they cannot be announced before their snapshot is built.
    announced_periodic_saves: HashSet<u64>,
}

impl Shard {
    /// Run one tick: advance the world, flush its outbound packets, hand off its
    /// snapshots, and pump the gameplay script.
    fn tick(&mut self) -> TickOutcome {
        let was_deferred = self.world.save_deferred();
        self.world.set_save_backpressure(self.saves.backpressured());
        let periodic_save_due = self.world.periodic_save_due_next_tick();
        if periodic_save_due {
            // `announce` only queues the packet. Flush before constructing the
            // snapshot, otherwise the very pause this notice explains prevents
            // the client from seeing it in time.
            self.world.announce(PERIODIC_SAVE_START_NOTICE);
            self.flush_outbound();
        }
        self.world.tick(Instant::now());
        if !was_deferred && self.world.save_deferred() {
            warn!("save queue full; deferring snapshot until the store catches up");
        }
        // Before anything is sent: what the world did this tick decides which
        // connections are in it, and a refusal means there is nobody left to send
        // to.
        for connection in self.phases.apply(&self.world, &mut self.sessions) {
            self.sessions.close(connection);
        }
        self.flush_outbound();
        // Handed off, not awaited. A live task owns the slow write; a dead one
        // ends play, because accepting another tick would create state no save
        // cadence can ever persist.
        for snapshot in self.world.drain_saves() {
            let tick = snapshot.tick;
            match handoff_tick_snapshot(&self.saves, snapshot) {
                TickOutcome::Continue => {
                    if periodic_save_due {
                        self.announced_periodic_saves.insert(tick);
                    }
                }
                outcome @ TickOutcome::SaveTaskGone { .. } => return outcome,
            }
        }
        self.answer_verbs();
        TickOutcome::Continue
    }

    /// Tell players that the scheduled save they were warned about reached the
    /// store. A write can finish after a later snapshot has already been queued,
    /// so the tick number, rather than a boolean, binds the two messages.
    fn announce_completed_periodic_save(&mut self, tick: u64) {
        if self.announced_periodic_saves.remove(&tick) {
            self.world.announce(PERIODIC_SAVE_COMPLETE_NOTICE);
            self.flush_outbound();
        }
    }

    /// Lay down whatever the tree has for the admin verbs pressed this tick.
    ///
    /// The counterpart of a pack's `onEvent` switch on the verb string, and the
    /// reason `world::admin` can stop saying the engine holds no content of its
    /// own. Collected before queueing because reading the bus borrows the world.
    fn answer_verbs(&mut self) {
        let actions: Vec<String> = self
            .world
            .bus()
            .read(&mut self.verbs)
            .map(|action| action.action.clone())
            .collect();
        for action in actions {
            let commands = content::verb(&action);
            if commands.is_empty() {
                continue;
            }
            debug!(
                action,
                commands = commands.len(),
                "laying the shard's own content"
            );
            for command in commands {
                self.world.queue(command);
            }
        }
    }

    /// Tell every player the shard is going, and get the line onto the wire.
    ///
    /// Two statements that must not be separated, so they are one call. See D6 in
    /// `docs/server/design_shutdown.md`: `announce` queues and `flush_outbound`
    /// sends, and a stop that does the first without the second is a stop that
    /// says nothing — silently, and in the one situation nobody re-runs by hand.
    ///
    /// Not a tick. The world is not advanced here: it has stopped, and what is
    /// wanted is one packet per player, not another tick of simulation on the
    /// way out.
    fn announce_shutdown(&mut self, notice: &str) {
        self.world.announce(notice);
        self.flush_outbound();
    }

    /// Consume the world event after its tick and flush. The existing shutdown
    /// tail is the only place that hangs up players and saves the world.
    fn operator_requested_shutdown(&mut self) -> bool {
        self.world
            .bus()
            .read(&mut self.shutdown_requests)
            .next()
            .is_some()
    }

    /// Hand everything the world has queued to the sessions it is addressed to.
    ///
    /// Its own method because the shutdown path needs it too, and needs it to be
    /// the *same* one: the goodbye of `docs/server/design_shutdown.md` D6 is
    /// queued by the world like any other packet, and a second copy of this loop
    /// written beside the teardown would be a second thing to keep correct.
    ///
    /// A packet for a connection with no session is dropped, not an error: the
    /// world may have addressed a client that was closed between the tick and
    /// here.
    fn flush_outbound(&mut self) {
        for out in self.world.drain_outbound() {
            if let Some(session) = self.sessions.get(out.connection) {
                // A connection reaches the world only after its game
                // login, so this is always a game connection and every
                // packet leaves compressed. `send_packet` gates on the
                // flag anyway, so it stays correct if that ever changes.
                let _ = session.send_packet(out.packet);
            }
        }
    }

    /// Drop the keys of clients that selected a shard and never came back.
    ///
    /// On its own timer rather than riding along with the tick, which is where it
    /// used to be. Nothing about it belongs to the simulation: it is memory upkeep
    /// on a table the world has never heard of, it has no effect any client can
    /// observe, and at the tick's rate it ran twenty times a second to find nothing
    /// 599 times out of 600.
    fn expire_keys(&mut self) {
        self.login.keys.expire(Instant::now());
    }
}

/// One measured window in the shape the metrics endpoint publishes.
///
/// Here rather than in [`crate::pace`] for the same reason [`report_pace`] is:
/// a type that measures a clock should not know who is listening to it, and
/// `Pace` has to stay drivable by a test with nothing attached.
///
/// The work summary is rendered here, once a second, and only reaches the health
/// document — [`openshard_metrics::exposition`] deliberately drops it, because a
/// Prometheus label per command mix is unbounded cardinality.
fn published(window: crate::pace::Window) -> TickWindow {
    TickWindow {
        observed_rate: window.observed_rate(),
        busy_share:    window.busy_share(),
        worst:         window.worst,
        worst_work:    window.worst_work.to_string(),
        behind_ticks:  window.behind_ticks(),
    }
}

/// Say what a closed window found, when it found something new.
///
/// # Why the line reads the way it does
///
/// The number an operator needs is not "the shard is busy" — it is *how far the
/// wire's arithmetic is now from the truth*, because every duration the shard
/// announces is a tick count converted at the declared rate. A shard at a
/// quarter of its rate tells a client a bow lands in 1600ms and lands it in
/// 6500ms, and no packet in the protocol carries anything that would let the
/// client notice. So the rate is named against the rate that was published, and
/// `busy` is beside it because that is what separates a tick this shard cannot
/// finish from a tick this shard was never given the chance to run.
///
/// Announcement lives here rather than in [`crate::pace`] so that the
/// measurement stays a measurement: `Pace` can be driven by a test with no
/// subscriber attached, and nothing it reports depends on having one. The stop
/// is here for the same reason — a type that measures a clock should not be able
/// to end a shard.
fn report_pace(pace: &mut crate::pace::Pace, window: crate::pace::Window, shutdown: &Shutdown) {
    match pace.verdict(window) {
        Some(crate::pace::Verdict::GivingUp { window, windows }) => {
            error!(
                behind_windows = windows,
                observed_ticks_per_second = window.observed_rate(),
                declared_ticks_per_second = openshard_state::TICKS_PER_SECOND,
                busy_share = window.busy_share(),
                worst_tick_ms = window.worst.as_secs_f32() * 1000.0,
                worst_tick_work = %window.worst_work,
                "the tick has been slower than its declared rate for {windows} seconds; every \
                 interval announced in that time was wrong. Stopping — the world is saved on the \
                 way out. Raise or clear `[watchdog] tick_behind_windows` to let it run on."
            );
            // The same stop Ctrl-C asks for, and deliberately not a panic: a
            // panic drops the task that writes the world, so it would answer a
            // silent lie with silent data loss. `run_shard` leaves its loop on
            // this and saves below it.
            shutdown.stop();
        }
        Some(crate::pace::Verdict::FellBehind(window)) => {
            warn!(
                observed_ticks_per_second = window.observed_rate(),
                declared_ticks_per_second = openshard_state::TICKS_PER_SECOND,
                behind_ticks_per_second = window.behind_ticks(),
                busy_share = window.busy_share(),
                worst_tick_ms = window.worst.as_secs_f32() * 1000.0,
                worst_tick_work = %window.worst_work,
                "the tick is slower than the rate every announced duration is denominated in; \
                 clients are being told intervals this shard will not keep"
            )
        }
        Some(crate::pace::Verdict::CaughtUp(window)) => {
            info!(
                observed_ticks_per_second = window.observed_rate(),
                declared_ticks_per_second = openshard_state::TICKS_PER_SECOND,
                busy_share = window.busy_share(),
                worst_tick_ms = window.worst.as_secs_f32() * 1000.0,
                worst_tick_work = %window.worst_work,
                "the tick is keeping its declared rate"
            )
        }
        None => {}
    }
}

/// Drive login and the world until the shard is stopped or the gateway goes.
///
/// One task owns both. That is not a limitation: the world is deliberately
/// single-threaded — a deterministic tick is the whole point — and login is a
/// state machine that does no work worth parallelising. Async lives in the
/// gateway's tasks, on the far side of the channel.
///
/// # Stopping
///
/// `reins` is what the caller keeps of this shard, and both halves of it are the
/// caller's deliberately — see [`Reins`]. The stop inside it is the same
/// [`Shutdown`] the gateway was built with, so that the door closes and the tick
/// ends on one word rather than two; what happens after that word is heard is
/// below the loop — the trades, the last snapshot, and the save task awaited to
/// the end. If that task is gone or cannot accept the final snapshot, shutdown
/// records the failed save instead of claiming the world reached disk.
pub async fn run_shard(
    mut events: ServerEventRx,
    config: &Config,
    world: World,
    store: Arc<Store>,
    reins: Reins,
    seed: &[String],
) {
    let shutdown = reins.shutdown();
    // Read once a tick below and handed to whatever is serving them. Taken here
    // rather than through `reins` at each use so that the loop's own lines say
    // which of the three it is touching.
    let unwritten = reins.unwritten();
    let metrics = reins.metrics();
    // `Config::validate` (run by `Config::load`, which every `Config` reaching
    // here has been through) refuses an IPv6 `server.advertise`, so this is
    // always `Some` in practice.
    let advertised = config
        .advertise_v4()
        .expect("Config::validate rejects an IPv6 server.advertise");

    let (saves, snapshots) = snapshot_channel(reins.unwritten());
    let (saved_tx, mut saved_rx) = saved_channel();
    let (verifier, mut verdicts) = Verifier::new();

    // Everything that comes off a disk, in the one order that works — see
    // `boot::restore`. It borrows the store; the save task takes ownership
    // afterwards, so this has to come first.
    let boot::Restored { accounts, world } = boot::restore(&store, config, world).await;

    // Kept, not detached: shutdown hands it a final snapshot, closes the channel,
    // and awaits this task so every queued write lands before the process exits.
    let save_task = tokio::spawn(save_loop(store, snapshots, saved_tx, reins.clone()));

    let mut shard = Shard {
        // Taken here, beside the script's cursors and for the same reason: before
        // the first tick, so a `--seed` verb sent below is read exactly once.
        verbs: world.bus().cursor(),
        shutdown_requests: world.bus().cursor(),
        // Built after the world is restored for the same reason: the arrivals and
        // departures of the restore are not phase changes for connections that do
        // not exist yet.
        phases: PhaseSync::new(&world),
        // The login server is credentials, keys and the relay, and nothing else:
        // the starting cities and the two capability masks went to the world with
        // the character screen they configure.
        login: LoginServer::new(accounts, &config.server.name, advertised),
        sessions: Sessions::new(),
        world,
        verifier,
        saves,
        advertised,
        announced_periodic_saves: HashSet::new(),
    };

    // The shard's own content, queued between the restore above and the first
    // tick below — the world it lays down is furnished before anybody can walk
    // into it. Queued rather than applied: the tick is the only thing that writes
    // the world, and content is not an exception to that.
    let content = content::boot();
    debug!(commands = content.len(), "queueing the shard's own content");
    for command in content {
        shard.world.queue(command);
    }

    // The verbs this run was told to send itself, after the `verbs` cursor above
    // has been taken and before the first tick retires anything — the one window
    // where an event sent from outside a tick is read exactly once.
    for action in seed {
        info!(action, "seeding from the command line");
        shard.world.seed(action);
    }
    // A verb the tree has no content for lays nothing, and nothing else is
    // listening now, so it is worth saying out loud rather than leaving an
    // operator to wonder why the world is empty.
    let unanswered: Vec<&str> = seed
        .iter()
        .map(String::as_str)
        .filter(|action| content::verb(action).is_empty())
        .collect();
    if !unanswered.is_empty() {
        warn!(
            verbs = unanswered.join(", "),
            "--seed named verbs this shard has no content for; nothing will answer them"
        );
    }

    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    // A tick that ran late must not try to catch up by running several in a row:
    // that turns a hiccup into a stall, and a fixed timestep into a variable one.
    //
    // The cost of that choice is that an overrun becomes a **slower clock**
    // rather than a visible burst, and the shard goes on announcing durations
    // denominated in the rate it is no longer keeping. `pace` below is what makes
    // the slower clock sayable; see `crate::pace` for why the wall clock may be
    // read here and nowhere inside the tick.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pace = crate::pace::Pace::new(crate::pace::BehindWindows(config.watchdog.tick_behind_windows));
    let mut key_sweep = tokio::time::interval(KEY_SWEEP);
    key_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            // Biased so the tick cannot be starved by a busy network. Without
            // this, a flood of packets would keep `recv` ready forever and the
            // world would stop simulating under exactly the load that needs it.
            biased;

            _ = ticker.tick() => {
                let began = Instant::now();
                let work = crate::pace::TickWork::from_kinds(shard.world.queued_command_kinds());
                if let Some(TickOutcome::SaveTaskGone { tick, rows }) =
                    stop_for_failed_tick_handoff(&shutdown, shard.tick())
                {
                    error!(
                        tick,
                        rows,
                        "a periodic snapshot could not reach the save task; stopping before more unsavable play"
                    );
                    // The gateway holds this same word, so no new connection is
                    // accepted while the existing controlled shutdown tail runs.
                    break;
                }
                // Everything an operator watching from outside the process reads,
                // published where the loop already knows it: three relaxed atomic
                // writes and a `HashMap::len`, forty times a second. The
                // connection count is read from the table rather than kept on the
                // open/close edges, which is `Sessions::len`'s own argument.
                metrics.tick_ran();
                metrics.connections(shard.sessions.len());
                metrics.save_backlog(SaveBacklog {
                    writes: unwritten.writes() as u64,
                    rows:   unwritten.rows() as u64,
                });
                if shard.operator_requested_shutdown() {
                    info!("operator shutdown requested; saving the world");
                    shutdown.stop();
                    break;
                }
                // Measured around the tick rather than inside it: the world is
                // never handed a wall clock, so replay is untouched and a run
                // with this measurement produces the same world as one without.
                if let Some(window) = pace.record(began, began.elapsed(), work) {
                    // Every window, and not only the ones worth a line. A log is
                    // edge-triggered because a standing state restated every
                    // second buries it; a sample is the opposite, and a series
                    // with a hole in it where the shard was fine is a series
                    // nobody can average.
                    metrics.tick_window(published(window));
                    report_pace(&mut pace, window, &shutdown);
                }
            }

            // A periodic save was announced before snapshot construction, and
            // only this success signal lets us say that it truly landed.
            Some(tick) = saved_rx.recv() => {
                shard.announce_completed_periodic_save(tick);
            }

            // Before `events` as well: a client waiting on a password check is a
            // client that has been waiting for a hash, and answering it costs
            // nothing but the packet it was going to send anyway.
            Some(verdict) = verdicts.recv() => shard.resume_login(verdict),

            _ = key_sweep.tick() => shard.expire_keys(),

            // A stop was asked for — Ctrl-C in the binary, a handle in a test.
            // Leave the loop and save the world on the way out, rather than dying
            // with the last save cadence's worth of play unwritten.
            //
            // Nothing here has to be done first: the gateway heard the same word
            // and is hanging up on its own connections, and a packet that arrives
            // in this same moment is queued into a tick that will not run. What
            // matters is that the world below is written, and that is what
            // follows the loop.
            () = shutdown.requested() => {
                info!("shutdown requested; saving the world");
                break;
            }

            event = events.recv() => {
                let Some(event) = event else {
                    error!("the gateway stopped; saving the world");
                    break;
                };
                shard.handle_network(event);
            }
        }
    }

    // From here to the last line is everything a stop actually costs: the
    // goodbye, the sweep of a whole world, and however many writes were already
    // queued behind it. The log goes quiet across all of it, so it is timed — an
    // operator setting a stop timeout (systemd's `TimeoutStopSec`, and the
    // patience of whoever is holding Ctrl-C) has nothing else to set it from, and
    // the number they need is this one and not the wall clock of a whole run.
    let stopping = Instant::now();

    // Said before the goodbye, because this is the span it is for. The endpoint
    // outlives this function deliberately — see [`crate::run`] — so a launcher
    // that asks during a long save is told "not serving" rather than left with a
    // refused connection and no way to tell a shard that is going from one that
    // has crashed.
    metrics.stopping();

    // The shard's last word, and then the hang-up — in that order, and the order
    // is the whole of it.
    //
    // A clean stop looks from the client exactly like a crash unless somebody
    // says otherwise, so the world tells every player what is happening while it
    // still has sessions to say it through. The flush is welded to the
    // announcement: `announce` only queues, and anything inserted between these
    // two lines swallows the notice without failing anything — which is why the
    // end-to-end test asserts the *order* and not merely the presence.
    shard.announce_shutdown(&config.server.shutdown_notice);

    // The loop is over, so the state it owned goes back to being the two things
    // shutdown needs: the world to sweep, and the channel to send the sweep down.
    //
    // Below the announcement on purpose: this is what drops the sessions, and
    // dropping a session drops its outbox, which is what hangs the client up.
    // Move it back above and the goodbye is written to nothing.
    let Shard { mut world, saves, .. } = shard;

    // Shutdown: one last full snapshot, then flush every queued write before the
    // process exits. This is the one moment a lost write costs a player real value,
    // so unlike the per-tick handoff it is *awaited*. Dropping the sender ends the
    // save task's receive loop once it has drained what is left.
    //
    // End every trade first. A trade escrow is deliberately not saved — a
    // restored one would be a window nobody can close — so the goods inside one
    // have to be back in the two packs *before* the sweep reads them, or a clean
    // stop taken mid-trade costs both parties whatever they had offered.
    world.cancel_all_trades();
    world.take_snapshot();
    let mut all_snapshots_handed_off = true;
    for snapshot in world.drain_saves() {
        match handoff_shutdown_snapshot(&saves, snapshot).await {
            ShutdownSnapshotHandoff::Queued => {}
            ShutdownSnapshotHandoff::SaveTaskGone { tick, rows } => {
                all_snapshots_handed_off = false;
                error!(
                    tick,
                    rows, "a shutdown snapshot could not reach the save task; these rows were not saved"
                );
            }
        }
    }
    drop(saves);
    let save_task_finished = match save_task.await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            error!(%error, "the save task ended with unsaved rows");
            false
        }
        Err(error) => {
            error!(%error, "the save task did not finish cleanly on shutdown");
            false
        }
    };
    if all_snapshots_handed_off && save_task_finished {
        info!(took = ?stopping.elapsed(), "world saved; shutting down");
    } else {
        error!(
            took = ?stopping.elapsed(),
            "the world was not fully saved; shutting down"
        );
    }
}

/// Whether the relay is about to send this client somewhere it cannot get back
/// from.
///
/// True when `advertise` is loopback and the client is not on this machine: the
/// relay will tell it to dial `127.0.0.1`, it will reach its own loopback, find
/// nothing, and give up.
///
/// # Why this is worth catching here and not only at startup
///
/// The startup warning fires before anyone has connected, and it scrolls away.
/// By the time the mistake is *made* — the moment a client that is not on this
/// machine picks the shard — the warning is a hundred lines up, and what the
/// operator is looking at is a client stuck on "logging into shard" and a server
/// log that says nothing is wrong.
///
/// And nothing here *is* wrong, which is the whole difficulty. This end sends a
/// perfectly good packet and never sees a second connection, because the failure
/// happens somewhere it cannot observe. This is the last moment the shard can
/// still see both addresses at once and say what is about to happen.
pub(crate) fn relay_is_unreachable(client: SocketAddr, advertised: SocketAddrV4) -> bool {
    advertised.ip().is_loopback() && !client.ip().is_loopback()
}

/// Route a decoded login packet: the character screen's two, and everything the
/// login state machine still owns.
///
/// # The screen is not this crate's any more
///
/// Creating and deleting a character are world commands since S5 of
/// `docs/server/evidence/2026-07-30-the-connection-state-machine.md` — the world
/// owns which characters exist, which of them is being played, and where each one
/// was — so both arms here are a translation and nothing else, exactly like
/// `dispatch_world_packet`. Neither touches `login`, and neither answers the
/// client: the reply comes out of the tick that applies the command, which is
/// what keeps the two ends in one order.
///
/// What is left of the login conversation is what is genuinely not simulation:
/// credentials, argon2, the auth key and the relay. It ends at
/// [`Command::Authenticated`], which is queued by [`Shard::resume_login`] — the
/// hand-off happens when the *password* checks out, and that answer arrives on a
/// channel rather than out of this call. See `verify`.
fn handle_login_packet(
    session: &mut Session,
    login: &mut LoginServer,
    world: &mut World,
    verifier: &Verifier,
    packet: LoginStagePacket,
    id: ConnectionId,
) -> bool {
    match packet {
        LoginStagePacket::CreateCharacter(create) => {
            world.queue(Command::CreateCharacter {
                connection: id,
                create,
            });
            // No `enter_world` here, deliberately. A `0x00` is not "let me in":
            // the world may refuse the name, and a refused creation keeps the
            // connection on the creation screen to try again. Moving the phase now
            // would strand it in `Entering` with no character behind it. The
            // `PlayerEntered` that follows a creation that worked is what moves it
            // — see `Session::entered_world`.
            true
        }
        LoginStagePacket::DeleteCharacter(delete) => {
            world.queue(Command::DeleteCharacter {
                connection: id,
                slot:       delete.slot,
            });
            true
        }
        LoginStagePacket::PlayCharacter(play) => {
            // The screen's third packet, and the one that ends the screen.
            // Everything it needs beyond the name — whose account this is, what
            // authority it plays with, which client it is — is on the
            // connection's row in the world, put there at the hand-off.
            //
            // The phase moves here rather than on the `PlayerEntered` that
            // follows: this *is* a request to enter, and everything the client
            // sends next must be queued behind the entry rather than dropped by
            // the world gate. See `WorldPhase::Entering`.
            session.enter_world();
            // Tell the gateway framer this client's version now, before any
            // in-world packet whose length depends on it (the drop packet). The
            // game connection never stated its version; this is the
            // auth-key-linked one the login carried across. Character select is
            // the last quiet moment before world traffic starts.
            let _ = session.control.send(session.login.version());
            world.queue(Command::PlayCharacter {
                connection: id,
                name:       play.name,
            });
            true
        }
        login_packet => {
            // The game login is the seam Sphere calls CONNECT_GAME: from here
            // on, this connection's every server->client packet is
            // Huffman-compressed — starting with the reply `handle` just built,
            // which is why `apply` follows the call rather than the state
            // machine sending anything itself. Nothing is copied out to say so:
            // `Session::send_packet` reads the state machine.
            match login.handle(&mut session.login, login_packet, Instant::now()) {
                Outcome::Reply(response) => session.apply(response, id),
                // A password to check. It goes to a blocking task and the
                // connection waits: the login session will accept no other packet
                // until the verdict lands in `resume_login`. Keeping the
                // connection is the whole point, unless the verifier cannot
                // admit it. In that case refuse it now, without leaving a
                // credential queued or waiting for a verdict that cannot come.
                Outcome::Verify(check) => {
                    if verifier.try_spawn(id, check) {
                        true
                    } else {
                        debug!(%id, "login refused: password verifier is busy");
                        let response = login.verification_unavailable(&mut session.login);
                        session.apply(response, id)
                    }
                }
            }
        }
    }
}

/// Gate a decoded world packet on the connection's phase and queue what the
/// dispatcher makes of it.
///
/// # The one gate
///
/// This `if` is the whole of what thirty arms of `dispatch_world_packet` used to
/// repeat — see that function's doc, and S3 in
/// `docs/server/evidence/2026-07-30-the-connection-state-machine.md`. It is here
/// rather than there because this is the last place that still holds the
/// session: past it, a packet is only a packet.
///
/// Every packet reaching this function is a world packet and nothing else. The
/// character screen's three, `0x5D` included, are [`LoginStagePacket`]s and go to
/// [`handle_login_packet`]; that used to be a fourth arm here, matched out before
/// the gate, with an `unreachable!` in the dispatcher standing in for the
/// invariant. The split at the decode seam is the same statement, made where it
/// cannot be forgotten.
///
/// The dropped packet is not named in the log. `ClientPacket`'s `Debug` carries
/// bodies — a `0x03` would put whatever the player typed in the log — and a
/// per-variant name table would be a second list to keep in step with the enum.
/// The connection is what a reader needs; which packet it was, the client knows.
fn handle_world_packet(
    session: &mut Session,
    world: &mut World,
    packet: ClientPacket,
    id: ConnectionId,
) -> bool {
    if !session.in_world() {
        debug!(%id, "a world packet from a connection that is not in the world");
        return true;
    }
    if let Some(command) = dispatch_world_packet(packet, id) {
        world.queue(command);
    }
    true
}

impl Shard {
    /// Act on one thing the gateway said: a connection opened, a packet arrived,
    /// a connection went away.
    ///
    /// The fields are reached one at a time rather than through a `&mut self`
    /// helper: a handler holds a `&mut Session` while it queues into the world,
    /// and the compiler splits that borrow across fields where it would refuse it
    /// across a method call.
    /// A password check came back: tell the login session, answer the client,
    /// and — if this was the login that authenticates the connection — hand it to
    /// the world.
    ///
    /// # This is the only place a connection becomes somebody
    ///
    /// A `LoginSession` reaches `CharacterListSent` on one transition and one
    /// only: a matching verdict on a game login. So `account()` turning `Some`
    /// *is* the hand-off, with no flag here to keep in step with the state machine
    /// that owns the fact, and no "was it already authenticated?" to compare —
    /// `resume` refuses a second verdict on a session that is no longer waiting
    /// for one.
    fn resume_login(&mut self, verdict: Verdict) {
        let id = verdict.connection;
        let Some(session) = self.sessions.get_mut(id) else {
            // The socket closed while its password was being hashed. Nothing to
            // answer and nothing to clean up: the session went with the
            // `Disconnected` that removed it.
            debug!(%id, "a password verdict for a connection that has gone");
            return;
        };
        let response = self.login.resume(&mut session.login, verdict.verdict);
        if let Some(account) = session.login.account() {
            // The account's authority is re-derived at every login and never saved
            // with a character, so this is where it is looked up: the last moment
            // the accounts and the connection are both in reach.
            let access = self.login.accounts.access_level(account);
            self.world.queue(Command::Authenticated {
                connection: id,
                version: session.login.version(),
                account: account.clone(),
                access,
            });
        }
        if !session.apply(response, id) {
            self.sessions.close(id);
        }
    }

    fn handle_network(&mut self, event: ServerEvent) {
        let (sessions, login, world, verifier, advertised) = (
            &mut self.sessions,
            &mut self.login,
            &mut self.world,
            &self.verifier,
            self.advertised,
        );
        match event {
            ServerEvent::Connected {
                id,
                address,
                outbox,
                control,
            } => {
                info!(%id, %address, "connected");
                if relay_is_unreachable(address, advertised) {
                    error!(
                        client = %address,
                        %advertised,
                        "this client is not on this machine and server.advertise is loopback. \
                         When it picks the shard it will be told to dial {advertised} — its own \
                         loopback — and will hang on \"logging into shard\" until it times out. \
                         Set server.advertise to the address this client can reach."
                    );
                }
                sessions.open(id, Session::new(outbox, control));
            }

            ServerEvent::Received { id, event } => {
                // Read what decoding needs and let the borrow go, rather than
                // holding the session across the routing below. `0x83` is routed
                // with the whole table in hand — see `delete_character` — and a
                // `&mut Session` taken here would still be alive at that point.
                let Some(version) = sessions.get(id).map(|session| session.login.version()) else {
                    // Disconnected arrived first. Possible: the gateway's tasks and
                    // this loop are not synchronised.
                    return;
                };
                // Every arm below looked the session up a line ago and nothing
                // between here and there can remove it: this loop is the only thing
                // that touches the table, and it is not concurrent with itself.
                const PRESENT: &str = "the session was looked up at the top of this arm";
                match event {
                    Event::Seeded(seed) => sessions.get_mut(id).expect(PRESENT).login.on_seed(seed),
                    Event::Packet(packet) => {
                        match packet.parse_packet(version) {
                            // Ok: hand the decoded packet to whichever side it belongs
                            // to. Every handler returns the same "keep the connection?"
                            // bool, so there is one place that acts on it.
                            Ok(packet) => {
                                let session = sessions.get_mut(id).expect(PRESENT);
                                let keep = match packet {
                                    Packet::Login(login_packet) => {
                                        handle_login_packet(session, login, world, verifier, login_packet, id)
                                    }
                                    Packet::World(world_packet) => {
                                        handle_world_packet(session, world, world_packet, id)
                                    }
                                };
                                if !keep {
                                    sessions.close(id);
                                }
                            }
                            // Err: every case here only logs and drops. Nothing decoded,
                            // so there is nothing to route.
                            Err(error) => {
                                match error {
                                    PacketError::Login(ClientLoginDecodeError::CreateCharacter(error)) => {
                                        warn!(%id, %error, "malformed create-character");
                                    }
                                    PacketError::Login(ClientLoginDecodeError::DeleteCharacter(error)) => {
                                        warn!(%id, %error, "malformed delete-character");
                                    }
                                    PacketError::Login(ClientLoginDecodeError::PlayCharacter(error)) => {
                                        warn!(%id, %error, "malformed character-select");
                                    }
                                    PacketError::Login(other) => {
                                        warn!(%id, ?other, "malformed login packet");
                                    }
                                    PacketError::World(error) => {
                                        warn!(%id, ?error, "malformed packet");
                                    }
                                }
                                sessions.close(id);
                            }
                        }
                    }
                }
            }

            ServerEvent::Disconnected { id, reason } => {
                match reason {
                    Some(reason) => warn!(%id, %reason, "disconnected"),
                    None => info!(%id, "disconnected"),
                }
                // The world learns on its own schedule. It owns the entity and the
                // serial, and tearing them down from here would be a write to the
                // world from outside the tick.
                world.queue(Command::Disconnect { connection: id });
                sessions.close(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use openshard_persistence::SCHEMA_VERSION;
    use openshard_protocol::direction::{
        Direction,
        Facing,
    };
    use openshard_protocol::identity::RawCharacterName;
    use openshard_protocol::wire::{
        RawCharacterSlot,
        RawClientIp,
    };
    use openshard_protocol::world::{
        CharacterPlay,
        RawFastwalkKey,
        RawStepSequence,
        WalkRequest,
    };

    use super::*;
    use crate::testing::{
        at_character_screen,
        login_server,
        lord_british,
    };

    fn client(address: &str) -> SocketAddr {
        address.parse().expect("a client address")
    }

    fn advertise(address: &str) -> SocketAddrV4 {
        address.parse().expect("an advertised address")
    }

    #[test]
    fn a_loopback_advertise_is_unreachable_to_a_client_on_the_network() {
        // The bug this exists for: the client dials its own loopback and hangs
        // on "logging into shard" while this end sees one connection, a clean
        // disconnect, and nothing to explain either.
        assert!(relay_is_unreachable(
            client("192.168.11.163:51606"),
            advertise("127.0.0.1:2593")
        ));
    }

    #[test]
    fn a_loopback_advertise_is_fine_for_a_client_on_this_machine() {
        // And this is why the shard does not simply refuse to start on a
        // loopback advertise: a developer with the client on their own desk is
        // the common case, and it works.
        assert!(!relay_is_unreachable(
            client("127.0.0.1:51606"),
            advertise("127.0.0.1:2593")
        ));
    }

    #[test]
    fn a_real_advertise_is_fine_for_anyone() {
        for address in ["127.0.0.1:51606", "192.168.11.163:51606", "8.8.8.8:51606"] {
            assert!(
                !relay_is_unreachable(client(address), advertise("192.168.11.10:2593")),
                "{address} should be able to reach an advertised LAN address"
            );
        }
    }

    /// One step north — any in-world packet would do; this is the smallest.
    fn a_step() -> ClientPacket {
        ClientPacket::Walk(WalkRequest {
            facing:       Facing::walking(Direction::North),
            sequence:     RawStepSequence(0),
            fastwalk_key: RawFastwalkKey(0),
        })
    }

    /// The `0x5D` a client sends when it picks [`lord_british`] off the list.
    fn picking_lord_british() -> LoginStagePacket {
        LoginStagePacket::PlayCharacter(CharacterPlay {
            name:      RawCharacterName(lord_british().0),
            slot:      RawCharacterSlot(0),
            client_ip: RawClientIp(0),
        })
    }

    #[test]
    fn a_world_packet_from_outside_the_world_becomes_no_command() {
        // The gate, from the side it refuses. A connection sitting on the
        // character screen has no entity, so a `0x02` from it would be queued
        // into a tick that drops it on a `players` miss — work created out of a
        // packet nobody can act on. The queue length is the assertion because
        // "nothing happened" has nothing else to look at; see `World::queued`.
        let mut login = login_server();
        let mut world = World::new(openshard_map::grid::Tile::new(1363, 1600));
        let id = ConnectionId::from_raw(1);
        let (mut session, _wire) = at_character_screen(&mut login, Instant::now());

        assert!(
            handle_world_packet(&mut session, &mut world, a_step(), id),
            "a packet that is merely early is not a reason to close"
        );
        assert_eq!(world.queued(), 0, "and it did not become work");
    }

    #[test]
    fn the_same_packet_becomes_a_command_once_the_connection_is_in() {
        // The other direction, so the test above cannot pass by a gate that
        // refuses everything. Nothing changes but the phase — the same session,
        // the same packet.
        let mut login = login_server();
        let mut world = World::new(openshard_map::grid::Tile::new(1363, 1600));
        let id = ConnectionId::from_raw(1);
        let (mut session, _wire) = at_character_screen(&mut login, Instant::now());
        session.enter_world();

        assert!(handle_world_packet(&mut session, &mut world, a_step(), id));
        assert_eq!(world.queued(), 1, "the step is queued for the next tick");
    }

    #[test]
    fn the_character_screen_packet_never_meets_the_gate() {
        // `0x5D` arrives from a connection that is by definition outside the
        // world — it is what puts it in — so it is not a world packet at all: the
        // decode seam hands it to `handle_login_packet` beside the screen's other
        // two. Route it past the gate instead and a shard accepts no logins at
        // all, silently: the client waits on "logging into shard" and this end
        // says nothing.
        let mut login = login_server();
        let mut world = World::new(openshard_map::grid::Tile::new(1363, 1600));
        let (verifier, _verdicts) = Verifier::new();
        let id = ConnectionId::from_raw(1);
        let (mut session, _wire) = at_character_screen(&mut login, Instant::now());
        assert!(!session.in_world(), "the fixture is on the character screen");

        assert!(handle_login_packet(
            &mut session,
            &mut login,
            &mut world,
            &verifier,
            picking_lord_british(),
            id
        ));
        assert_eq!(world.queued(), 1, "the entry is queued");
        assert!(session.in_world(), "and the gate is open for what follows");
    }

    #[tokio::test]
    async fn a_busy_verifier_refuses_the_connection_without_queuing_world_work() {
        use openshard_gateway::{
            outbox_channel,
            version_channel,
        };
        use openshard_protocol::identity::{
            RawAccountName,
            RawPlaintextPassword,
        };
        use openshard_protocol::login::{
            AccountLogin,
            DenyReason,
        };

        let mut login = login_server();
        let mut world = World::new(openshard_map::grid::Tile::new(1363, 1600));
        let (verifier, mut verdicts) = Verifier::with_limits(1, 1);
        let packet = || {
            LoginStagePacket::AccountLogin(AccountLogin {
                account:  RawAccountName::new("admin"),
                password: RawPlaintextPassword::new("hunter2"),
            })
        };
        let (outbox, _wire) = outbox_channel();
        let (control, _control) = version_channel();
        let mut first = Session::new(outbox, control);
        assert!(handle_login_packet(
            &mut first,
            &mut login,
            &mut world,
            &verifier,
            packet(),
            ConnectionId::from_raw(1)
        ));

        let (outbox, mut wire) = outbox_channel();
        let (control, _control) = version_channel();
        let mut refused = Session::new(outbox, control);
        assert!(
            !handle_login_packet(
                &mut refused,
                &mut login,
                &mut world,
                &verifier,
                packet(),
                ConnectionId::from_raw(2)
            ),
            "refusal closes without waiting for a verdict"
        );
        assert_eq!(
            wire.try_recv().expect("refusal is sent"),
            vec![0x82, DenyReason::Other.wire_code()]
        );
        assert_eq!(refused.login.account(), None);
        assert_eq!(world.queued(), 0);
        let answer = verdicts
            .recv()
            .await
            .expect("admitted login receives its verdict");
        assert_eq!(answer.connection, ConnectionId::from_raw(1));
    }

    /// A snapshot worth three rows, built out of removals alone.
    ///
    /// Deliberately not a character: what is being counted is `Snapshot::len`,
    /// and three serials say that in one line where three `CharacterRecord`
    /// fixtures would say it in thirty and invite a reader to look for meaning
    /// in them.
    fn three_rows(tick: u64) -> Snapshot {
        Snapshot {
            tick,
            schema: SCHEMA_VERSION,
            characters: Vec::new(),
            removed: vec![1, 2, 3],
            inventories: Vec::new(),
            ground: None,
            spawners: None,
            mobiles: None,
            decorations: None,
            regions: None,
            guilds: None,
            alliances: None,
            houses: None,
            designs: None,
            boats: None,
            world: None,
        }
    }

    #[tokio::test]
    async fn a_snapshot_is_unwritten_until_the_store_has_answered_for_it() {
        // The number D2's force-exit names. Without it the second signal can
        // only say that the save did not finish — which the operator knows,
        // being the one who did not wait — and the difference between a stop
        // that cost nothing and one that dropped a full sweep is invisible.
        let unwritten = Unwritten::new();
        let (saves, snapshots) = snapshot_channel(unwritten.clone());
        let (saved, mut completed) = saved_channel();

        // Handed over with nothing draining the queue: this is exactly the
        // state a shard is in when its store is slow and the operator is
        // impatient.
        saves.send(three_rows(1)).expect("the receiver is alive");
        saves.send(three_rows(2)).expect("the receiver is alive");
        assert_eq!(unwritten.writes(), 2, "two transactions are outstanding");
        assert_eq!(unwritten.rows(), 6, "and six rows are inside them");

        // Dropping the sender is what ends `save_loop`, so awaiting it here
        // runs it to the end of the queue rather than forever.
        drop(saves);
        let store = Arc::new(Store::memory());
        save_loop(store, snapshots, saved, Reins::new()).await.unwrap();

        assert_eq!(unwritten.writes(), 0, "nothing is owed once the store answered");
        assert_eq!(unwritten.rows(), 0, "and no rows are left behind in the count");
        assert_eq!(
            completed.recv().await,
            Some(1),
            "the successful write reaches the shard loop"
        );
    }

    fn offline_character(serial: u32, x: u16) -> openshard_persistence::CharacterRecord {
        use openshard_persistence::{
            CharacterRecord,
            StatLockRecord,
        };
        use openshard_protocol::identity::{
            AccountName,
            CharacterName,
        };
        use openshard_protocol::serial::Serial;
        CharacterRecord {
            serial: Serial::new(serial).unwrap(),
            account: AccountName::new("admin"),
            name: CharacterName::new("Alpha"),
            body: 0x0190,
            hue: 0,
            facet: 0,
            x,
            y: 1600,
            z: 30,
            facing: 0,
            strength: 100,
            dexterity: 100,
            intelligence: 100,
            skills: vec![],
            effects: vec![],
            dead: false,
            fame: 0,
            karma: 0,
            murders: 0,
            quests: vec![],
            done_quests: vec![],
            guild: None,
            guild_title: String::new(),
            guild_rank: 0,
            guild_candidate: None,
            stat_locks: StatLockRecord::default(),
        }
    }

    fn offline_item(serial: u32, owner: u32, container: u32) -> openshard_persistence::ItemRecord {
        use openshard_protocol::serial::Serial;
        openshard_persistence::ItemRecord {
            serial:         Serial::new(serial).expect("a valid test serial"),
            owner:          Some(Serial::new(owner).expect("a valid test serial")),
            graphic:        0x0EED,
            hue:            0,
            kind:           None,
            material:       None,
            amount:         1,
            stackable:      false,
            container_gump: None,
            price:          None,
            name:           None,
            spellbook:      None,
            corpse:         None,
            poison:         None,
            trap:           None,
            uses:           None,
            crafted:        None,
            rune:           None,
            runebook:       None,
            locked_down:    None,
            addon:          None,
            loom_phase:     None,
            affixes:        Vec::new(),
            location:       openshard_persistence::ItemLocation::Contained {
                container: Serial::new(container).expect("a valid test serial"),
                x:         0,
                y:         0,
                grid:      0,
            },
        }
    }

    #[tokio::test]
    async fn failed_and_ambiguously_committed_snapshots_retry_before_later_writes() {
        let reins = Reins::new();
        let (saves, snapshots) = snapshot_channel(reins.unwritten());
        let (saved, mut completed) = saved_channel();
        let store = Arc::new(Store::sqlite(SqliteStore::open_in_memory().unwrap()));
        // These records represent offline characters. A resweep can no longer
        // reconstruct the logout position or which character was deleted.
        let mut initial = three_rows(0);
        initial.removed.clear();
        initial.characters = vec![offline_character(1, 100), offline_character(2, 200)];
        use openshard_persistence::Inventory;
        use openshard_protocol::serial::Serial;
        initial.inventories = vec![Inventory {
            owner: Serial::new(2).unwrap(),
            items: vec![offline_item(0x4000_0001, 2, 2), offline_item(0x4000_0002, 2, 2)],
        }];
        store.save(&initial).await.unwrap();
        let mut logout = three_rows(1);
        logout.removed = vec![2];
        logout.characters = vec![offline_character(1, 777)];
        // The first item changed owners before the second character was
        // deleted; the second item must disappear with its former owner.
        logout.inventories = vec![Inventory {
            owner: Serial::new(1).unwrap(),
            items: vec![offline_item(0x4000_0001, 1, 1)],
        }];
        let mut later = three_rows(2);
        later.removed.clear();
        later.characters = vec![offline_character(3, 333)];
        saves.send(logout).unwrap();
        saves.send(later).unwrap();
        drop(saves);

        let mut attempts = 0;
        let worker_store = store.clone();
        let counts = reins.unwritten();
        save_loop_with(snapshots, saved, reins.clone(), |snapshot| {
            attempts += 1;
            let attempt = attempts;
            let store = worker_store.clone();
            let counts = counts.clone();
            async move {
                assert_eq!(snapshot.tick, if attempt <= 3 { 1 } else { 2 });
                if attempt <= 3 {
                    assert_eq!(counts.writes(), 2);
                    assert_eq!(counts.rows(), 4);
                }
                if attempt == 1 {
                    return Err(StoreError::Database("temporary failure before commit".into()));
                }
                store.save(&snapshot).await?;
                if attempt == 2 {
                    return Err(StoreError::Database("commit acknowledgement lost".into()));
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        assert_eq!(attempts, 4);
        assert_eq!(completed.recv().await, Some(1));
        assert_eq!(completed.recv().await, Some(2));
        assert_eq!(completed.recv().await, None);
        assert_eq!(reins.unwritten().writes(), 0);
        assert_eq!(reins.unwritten().rows(), 0);
        assert_eq!(reins.metrics().read().saves_failed, 2);
        assert_eq!(reins.metrics().read().saves_completed, 2);
        let characters = store.characters().await.unwrap();
        assert_eq!(characters.len(), 2);
        assert!(characters.iter().any(|c| c.serial.raw() == 1 && c.x == 777));
        assert!(characters.iter().any(|c| c.serial.raw() == 3 && c.x == 333));
        assert!(!characters.iter().any(|c| c.serial.raw() == 2));
        let items = store.items().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].serial.raw(), 0x4000_0001);
        assert_eq!(items[0].owner, Some(Serial::new(1).unwrap()));
    }

    #[tokio::test]
    async fn unrecoverable_shutdown_write_returns_failure_and_retains_unwritten_count() {
        let reins = Reins::new();
        let (saves, snapshots) = snapshot_channel(reins.unwritten());
        let (saved, mut completed) = saved_channel();
        let mut incompatible = three_rows(1);
        incompatible.schema = SCHEMA_VERSION + 1;
        saves.send_final(incompatible).await.unwrap();
        drop(saves);
        let error = save_loop(Arc::new(Store::memory()), snapshots, saved, reins.clone())
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SchemaMismatch { .. }));
        assert_eq!(completed.recv().await, None);
        assert!(reins.shutdown().is_stopping());
        assert_eq!(reins.unwritten().writes(), 1);
        assert_eq!(reins.unwritten().rows(), 3);
        assert_eq!(reins.metrics().read().saves_failed, 1);
        assert_eq!(reins.metrics().read().saves_completed, 0);
    }

    #[tokio::test]
    async fn a_stalled_store_has_bounded_waiting_work_and_shutdown_keeps_its_final_snapshot() {
        let unwritten = Unwritten::new();
        let (saves, mut snapshots) = snapshot_channel(unwritten.clone());
        for tick in 0..SNAPSHOT_QUEUE_CAPACITY {
            assert!(!saves.backpressured());
            saves.send(three_rows(tick as u64)).unwrap();
        }
        assert!(saves.backpressured());
        assert_eq!(unwritten.writes(), SNAPSHOT_QUEUE_CAPACITY);

        let final_snapshot = saves.send_final(three_rows(99));
        tokio::pin!(final_snapshot);
        tokio::select! {
            biased;
            _ = &mut final_snapshot => panic!("the final snapshot must wait for room"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(unwritten.writes(), SNAPSHOT_QUEUE_CAPACITY + 1);
        assert_eq!(snapshots.recv().await.unwrap().tick, 0);
        final_snapshot.await.unwrap();
        assert_eq!(snapshots.recv().await.unwrap().tick, 1);
        assert_eq!(snapshots.recv().await.unwrap().tick, 99);
    }

    #[test]
    fn a_snapshot_the_channel_refused_is_not_owed_by_anybody() {
        // A send that fails means the save task is gone — it panicked, or the
        // shutdown tail already dropped the receiver — so nothing will ever
        // clear that snapshot from the tally. Counting it would make the
        // force-exit line grow a permanent phantom backlog, and an operator
        // reading "3 writes abandoned" every time would learn to ignore it.
        let unwritten = Unwritten::new();
        let (saves, snapshots) = snapshot_channel(unwritten.clone());
        drop(snapshots);

        assert!(saves.send(three_rows(1)).is_err(), "the receiver is gone");
        assert_eq!(
            unwritten.writes(),
            0,
            "a snapshot nobody took is not outstanding work"
        );
        assert_eq!(unwritten.rows(), 0);
    }

    #[tokio::test]
    async fn shutdown_handoff_says_when_the_save_task_is_gone() {
        let (saves, _snapshots) = snapshot_channel(Unwritten::new());
        assert_eq!(
            handoff_shutdown_snapshot(&saves, three_rows(1)).await,
            ShutdownSnapshotHandoff::Queued
        );

        let (saves, snapshots) = snapshot_channel(Unwritten::new());
        drop(snapshots);
        assert_eq!(
            handoff_shutdown_snapshot(&saves, three_rows(2)).await,
            ShutdownSnapshotHandoff::SaveTaskGone { tick: 2, rows: 3 }
        );
    }

    #[test]
    fn periodic_handoff_stops_play_when_the_save_task_is_gone() {
        let unwritten = Unwritten::new();
        let (saves, snapshots) = snapshot_channel(unwritten.clone());
        drop(snapshots);

        let outcome = handoff_tick_snapshot(&saves, three_rows(7));
        assert_eq!(outcome, TickOutcome::SaveTaskGone { tick: 7, rows: 3 });
        let shutdown = Shutdown::new();
        assert_eq!(stop_for_failed_tick_handoff(&shutdown, outcome), Some(outcome));
        assert!(
            shutdown.is_stopping(),
            "the gateway and tick loop were not stopped"
        );
        assert_eq!(unwritten.writes(), 0, "a rejected handoff is not queued work");
        assert_eq!(unwritten.rows(), 0, "and leaves no phantom rows for shutdown");
    }

    #[test]
    fn reins_over_a_stop_hold_that_stop_and_not_a_new_one() {
        // The one thing `Reins::over` exists for: the caller already made the
        // `Shutdown` — it went to the gateway, and a test's `Running` keeps a
        // clone to stop the shard with — so the reins must be another hold on
        // *that* stop. A `Shutdown::new()` inside here would compile, run, and
        // leave every caller with a stop word the shard cannot hear.
        let shutdown = Shutdown::new();
        let reins = Reins::over(shutdown.clone());

        shutdown.stop();
        assert!(
            reins.shutdown().is_stopping(),
            "the reins hold the caller's stop, not one of their own"
        );

        // And a clone is a hold on the same tally, which is what makes it safe
        // for the signal watcher and the shard to be handed one each.
        let elsewhere = reins.clone();
        reins.unwritten().queued(3);
        assert_eq!(elsewhere.unwritten().writes(), 1, "one write is outstanding");
        assert_eq!(elsewhere.unwritten().rows(), 3, "and it carries three rows");
    }

    #[test]
    fn an_ipv6_loopback_client_is_still_on_this_machine() {
        // `::1` is loopback and the obvious check — comparing against the string
        // "127.0.0.1", or against Ipv4Addr::LOCALHOST — misses it, and fires a
        // scary error at a developer whose client happens to have resolved
        // localhost to v6.
        assert!(!relay_is_unreachable(
            client("[::1]:51606"),
            advertise("127.0.0.1:2593")
        ));
    }
}
