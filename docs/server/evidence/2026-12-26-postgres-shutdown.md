# Proving a graceful stop against PostgreSQL

The graceful shutdown proof originally reopened SQLite only. That established
that the shard's final sweep and save-task join were real, but not that a
PostgreSQL-backed shard could complete the same transaction. The coverage gap
was especially important after a real PostgreSQL run exposed a world-metadata
upsert whose placeholder list had lagged the schema.

`crates/e2e/shard/tests/stop_saves.rs` now drives a single fixture against
either backend. It starts the real shard and an in-process connection, logs in,
walks a step and waits for the movement acknowledgement. Periodic saving is
disabled. The external stop closes the shard while the client is connected;
the GM stop is requested over the same speech path a client uses. Both require
the final system notice before EOF. After joining the shard, an independent
store connection must find the character at the acknowledged position and
find the world metadata row.

For PostgreSQL, each test creates a unique empty schema, sets its search path
on the connection, verifies that the search path names only the test schema,
then lets the shard itself initialize and use its normal tables. The
independent reader reopens that same schema after the shard returns. The
fixture drops only the schema it created after a passing test; a failed test
may leave its isolated schema behind for diagnosis.

The existing opt-in `OPENSHARD_POSTGRES` convention remains local. The CI
test step now sets it to a disposable PostgreSQL 17 service on the standard
runner, so database-dependent tests are exercised rather than skipped. The
fixture credentials are not used anywhere outside the runner. No production
shutdown or persistence path has changed, and the existing blocking test
handle suffices for the connected-client goodbye and EOF assertion.
