//! Staff-scheduled shutdowns live on the simulation clock. The shard sees a
//! single event when the countdown expires, never a gateway handle in the world.

use openshard_state::WorldTick;

use super::*;
use crate::events::{
    ScheduleShutdown,
    ShutdownRequested,
};

const MINUTE_TICKS: u64 = 60 * TICKS_PER_SECOND;
const WARN_AT_SECONDS: [u64; 6] = [15 * 60, 5 * 60, 60, 30, 10, 5];

#[derive(Default)]
pub(super) struct Countdown {
    requests: Cursor<ScheduleShutdown>,
    deadline: Option<WorldTick>,
}

impl World {
    /// Runs once, after the tick's commands and before its events are retired.
    /// A zero delay expires here; a nonzero delay advances only with world
    /// ticks, regardless of the speed of replay or the wall clock.
    pub(super) fn advance_shutdown(&mut self) {
        let now = self.state.ticks;
        let requests: Vec<_> = self
            .state
            .bus
            .read(&mut self.shutdown.requests)
            .copied()
            .collect();
        let mut changed = false;
        for request in requests {
            let deadline = now.saturating_add(u64::from(request.delay.0) * MINUTE_TICKS);
            // A second operator may bring a stop forward, but cannot postpone a
            // shutdown that players have already been warned about.
            if self.shutdown.deadline.is_some_and(|pending| pending <= deadline) {
                self.state.system_message(
                    request.actor,
                    "A shutdown is already scheduled for an earlier or equal time.",
                );
                continue;
            }
            self.shutdown.deadline = Some(deadline);
            changed = true;
        }
        let Some(deadline) = self.shutdown.deadline else {
            return;
        };
        if now >= deadline {
            self.shutdown.deadline = None;
            self.state.bus.send(ShutdownRequested);
            return;
        }
        let remaining = deadline - now;
        if changed
            || WARN_AT_SECONDS
                .iter()
                .any(|seconds| remaining == seconds * TICKS_PER_SECOND)
        {
            let seconds = remaining / TICKS_PER_SECOND;
            let (amount, unit) = if seconds.is_multiple_of(60) {
                (seconds / 60, "minute")
            } else {
                (seconds, "second")
            };
            let plural = if amount == 1 { "" } else { "s" };
            self.announce(&format!("The shard will shut down in {amount} {unit}{plural}."));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tick::tests::{
        START,
        connection,
        enter,
        enter_gm,
        packets_for,
    };

    fn say(world: &mut World, connection: ConnectionId, text: &str, now: Instant) {
        world.queue(Command::Say {
            connection,
            mode: RawTalkMode(0),
            hue: RawHue(0),
            font: RawFont(3),
            text: text.to_owned(),
        });
        world.tick(now);
    }

    fn heard(world: &mut World, connection: ConnectionId, text: &str) -> bool {
        packets_for(world, connection)
            .iter()
            .any(|p| p[0] == 0x1C && String::from_utf8_lossy(p).contains(text))
    }

    #[test]
    fn players_cannot_schedule_a_shutdown_and_invalid_staff_input_does_nothing() {
        let now = Instant::now();
        let mut world = World::new(START).with_save_every(0);
        let player = enter(&mut world, now);
        let mut requests: Cursor<ShutdownRequested> = world.bus().cursor();
        say(&mut world, player, ".shutdown", now);
        assert!(world.shutdown.deadline.is_none());
        assert_eq!(world.bus().read(&mut requests).count(), 0);

        // Use a different account and body: the unprivileged connection above
        // must not acquire the authority of the one writing the next command.
        let admin = connection();
        world.queue(Command::Enter(Entering {
            connection: admin,
            version:    ClientVersion::TOL,
            account:    AccountName::new("operator"),
            name:       CharacterName::new("Operator"),
            access:     AccessLevel::Administrator,
            character:  Character::fresh(Facet(0)),
        }));
        world.tick(now);
        for text in [
            ".shutdown -1",
            ".shutdown 4294967296",
            ".shutdown nonsense",
            ".shutdown 1 extra",
        ] {
            say(&mut world, admin, text, now);
            assert!(heard(&mut world, admin, "Usage: .shutdown [minutes]"));
            assert!(world.shutdown.deadline.is_none());
            assert_eq!(world.bus().read(&mut requests).count(), 0);
        }
        say(&mut world, admin, ".shutdown 0", now);
        assert_eq!(world.bus().read(&mut requests).count(), 1);
        assert!(
            world.drain_saves().next().is_none(),
            "the world did not invent a save path"
        );
    }

    #[test]
    fn countdown_is_exact_on_the_world_clock_and_warns_once_at_each_threshold() {
        let now = Instant::now();
        let mut world = World::new(START).with_save_every(0);
        let gm = enter_gm(&mut world, now);
        let mut requests: Cursor<ShutdownRequested> = world.bus().cursor();
        say(&mut world, gm, ".shutdown 1", now);
        assert!(heard(&mut world, gm, "The shard will shut down in 1 minute."));
        assert_eq!(world.bus().read(&mut requests).count(), 0);
        let deadline = world.state.ticks + MINUTE_TICKS;
        assert_eq!(world.shutdown.deadline, Some(deadline));
        let mut warnings = Vec::new();
        for elapsed in 1..=MINUTE_TICKS {
            // Identical wall-clock instants: only the number of simulations
            // matters, not the amount of wall-clock time the test consumes.
            world.tick(now);
            let packets = packets_for(&mut world, gm);
            for seconds in [30, 10, 5] {
                if packets.iter().any(|p| {
                    p[0] == 0x1C && String::from_utf8_lossy(p).contains(&format!("in {seconds} seconds."))
                }) {
                    warnings.push((elapsed, seconds));
                }
            }
            let count = world.bus().read(&mut requests).count();
            assert_eq!(count, usize::from(elapsed == MINUTE_TICKS));
        }
        assert_eq!(
            warnings,
            [
                (30 * TICKS_PER_SECOND, 30),
                (50 * TICKS_PER_SECOND, 10),
                (55 * TICKS_PER_SECOND, 5)
            ]
        );
        world.tick(now);
        assert_eq!(
            world.bus().read(&mut requests).count(),
            0,
            "the event is not repeated"
        );
    }

    #[test]
    fn a_pending_shutdown_may_be_brought_forward_but_not_postponed() {
        let now = Instant::now();
        let mut world = World::new(START).with_save_every(0);
        let gm = enter_gm(&mut world, now);
        let mut requests: Cursor<ShutdownRequested> = world.bus().cursor();
        say(&mut world, gm, ".shutdown 5", now);
        let first = world.shutdown.deadline;
        say(&mut world, gm, ".shutdown 10", now);
        assert_eq!(world.shutdown.deadline, first);
        assert!(heard(&mut world, gm, "A shutdown is already scheduled"));
        say(&mut world, gm, ".shutdown 1", now);
        assert_eq!(world.shutdown.deadline, Some(world.state.ticks + MINUTE_TICKS));
        assert_eq!(world.bus().read(&mut requests).count(), 0);
        say(&mut world, gm, ".shutdown", now);
        assert_eq!(world.bus().read(&mut requests).count(), 1);
        assert!(world.shutdown.deadline.is_none());
    }

    #[test]
    fn countdown_is_broadcast_to_other_players_even_with_staff_mode_off() {
        let now = Instant::now();
        let mut world = World::new(START).with_save_every(0);
        let gm = enter_gm(&mut world, now);
        let witness = connection();
        world.queue(Command::Enter(Entering {
            connection: witness,
            version:    ClientVersion::TOL,
            account:    AccountName::new("witness"),
            name:       CharacterName::new("Witness"),
            access:     AccessLevel::Player,
            character:  Character::fresh(Facet(0)),
        }));
        world.tick(now);
        say(&mut world, gm, ".gm off", now);
        say(&mut world, gm, ".shutdown 1", now);
        assert!(heard(&mut world, gm, "The shard will shut down in 1 minute."));
        assert!(heard(
            &mut world,
            witness,
            "The shard will shut down in 1 minute."
        ));
    }
}
