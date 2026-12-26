# An operator's stop from within the world

The last unimplemented decision in the original shutdown plan was the
in-world operator command. The implementation deliberately uses the same
server-authoritative staff speech gate as `.save`: the command vocabulary is
shared by the world and its own client's completion menu, but the client has
no authority over whether a command runs.

The command emits a schedule request. The tick counts the delay and sends
the initial notice and subsequent warning thresholds as ordinary system
messages. It emits `ShutdownRequested` only when the deadline arrives. The
shard reads that event after the tick and calls the existing stop handle;
the final configured system line, flush, hang-up, trade rollback, full
snapshot and save-task join remain the existing shutdown path.

A request may make an announced stop earlier, never later. The schedule is
process-local and does not survive a restart. Zero or no minutes requests an
immediate stop. Existing TOML files without `server.shutdown_notice` retain
the original goodbye; explicit text is constrained to a nonempty printable
Latin-1 line of at most 200 characters, the system-message wire format.

## Evidence

- World tests exercise ordinary-player denial, malformed staff arguments,
  exact expiration after 2,400 simulated ticks with an unchanged wall-clock
  instant, single warning emission at each threshold, and earlier-only
  rescheduling.
- Config tests cover the implicit default, a Latin-1 override and rejection
  of empty, oversized, control-character or unrepresentable text.
- The SQLite end-to-end suite runs a real login and acknowledged movement with
  periodic saves disabled. An ordinary player's dot text is echoed as speech,
  and the shard continues to accept movement before the external stop. A GM's
  immediate command and an Administrator's one-minute countdown each close the
  connection themselves; the configured goodbye arrives before EOF. The timed
  test sees all four warning lines and takes about one real minute. The
  database is reopened after joining the shard thread, and the last
  acknowledged position is present in all three cases.

The second-signal force-exit is unchanged. No new shutdown timeout, gateway
path, client privilege, or persistence mechanism has been introduced.
