//! A stop puts the world on disk, and `run_shard` does not return before it has.
//!
//! # Why this needs both ends and a real file
//!
//! "`run_shard` returns only once the world is on disk" is the claim the whole
//! shutdown tail is built out of — the last full sweep, the queued writes, the
//! save task awaited rather than detached — and it is what
//! [`openshard_e2e_shard::Running::stop`] promises a caller who waits on it.
//! Nothing asserted it. Every test around it stops a shard with no database at
//! all, where the store is a `MemoryStore` and a save that never happened is
//! indistinguishable from one that did.
//!
//! So: a real SQLite file or PostgreSQL database, a real login, a step that changes something a player
//! would notice, and then the same file opened again by a reader that shares no
//! state with the shard that wrote it. The character has to be there, at the tile
//! it walked to.
//!
//! The reader opens `SqliteStore` or `PgStore` directly rather than using `boot::open_store`,
//! which is deliberate: the point is that the bytes are on the disk, and going
//! back in through the shard's own opener would make the assertion partly about
//! the shard's own code path.

use std::path::{
    Path,
    PathBuf,
};
use std::time::{
    Duration,
    SystemTime,
    UNIX_EPOCH,
};

use openshard_client_net::connection::Event;
use openshard_client_net::talk;
use openshard_client_net::transport::{
    Socket,
    enter_world_with,
};
use openshard_client_net::walk::{
    Moved,
    Walk,
};
use openshard_config::RawAccessLevel;
use openshard_e2e_shard::{
    ACCOUNT,
    CHARACTER,
    in_process,
    plan,
    stock_config,
    version,
};
use openshard_persistence::{
    PgStore,
    SqliteStore,
    Store,
};
use openshard_protocol::direction::Facing;
use openshard_protocol::server_packet::ServerPacket;
use openshard_protocol::speech::TalkMode;
use openshard_protocol::world::Point;
use openshard_server::shard::SHUTDOWN_NOTICE;
use tokio::io::DuplexStream;
use tokio_postgres::{
    Client,
    NoTls,
};

/// Generous, and only ever paid by a failure. What it bounds is a hang.
const WAIT: Duration = Duration::from_secs(20);

/// A database file that is removed however the test ends.
///
/// `std::env::temp_dir` and the pid rather than a crate for it: a temporary path
/// is two lines here, and a dependency added for two lines is one more thing in
/// the graph of every build.
///
/// Removed on the way in as well as on the way out. A previous run killed between
/// the two would otherwise leave a file behind, and the next run would open a
/// database that already had this character in it — which is exactly the state
/// that would make the assertion below pass without the shard having written
/// anything.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("openshard-{name}-{}.db", std::process::id()));
        remove(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove(&self.0);
    }
}

/// The database and the two files SQLite may have beside it. Failures are
/// ignored on purpose: this is cleanup, and a temporary file that outlives a
/// crashed test is not worth turning into a second failure over the first.
fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut beside = path.as_os_str().to_owned();
        beside.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(beside));
    }
}

#[tokio::test]
async fn a_stop_leaves_the_world_on_disk_before_it_returns() {
    assert_sqlite_world_saved(None, "stop-saves").await;
}

#[tokio::test]
async fn gm_immediate_shutdown_says_goodbye_and_saves() {
    assert_sqlite_world_saved(Some(".shutdown"), "gm-stop-saves").await;
}

#[tokio::test]
async fn administrator_countdown_expires_then_says_goodbye_and_saves() {
    assert_sqlite_world_saved(Some(".shutdown 1"), "admin-stop-saves").await;
}

const CUSTOM_NOTICE: &str = "Maintenance: goodbye, your character is being saved.";

/// An opt-in disposable PostgreSQL schema. The existing storage tests share
/// the default schema; this fixture creates its own instead, to run safely
/// beside them and to guarantee that no earlier save can satisfy an assertion.
/// The URL is never logged and only the schema this test created is dropped.
struct PgScratch {
    control: Client,
    schema:  String,
    url:     String,
}

impl PgScratch {
    async fn new() -> Option<Self> {
        let url = std::env::var("OPENSHARD_POSTGRES").ok()?;
        assert!(
            url.starts_with("postgres://") || url.starts_with("postgresql://"),
            "OPENSHARD_POSTGRES must be a PostgreSQL URL for the shard config"
        );
        let config: tokio_postgres::Config = url.parse().expect("a test database URL");
        assert!(
            config.get_options().is_none(),
            "the test URL must not set connection options"
        );
        let control = connect_pg(&url).await;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the system clock is after 1970")
            .as_nanos();
        let backend: i32 = control
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        // Only generated decimal digits and underscores go into this SQL
        // identifier; no string from the connection URL is interpolated.
        let schema = format!("openshard_stop_{backend}_{nonce}");
        control
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .expect("create a fresh test schema");
        let separator = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{separator}options=-csearch_path%3D{schema}");
        // Fail closed: independently verify the startup options before
        // permitting PgStore to initialize any tables through this URL.
        let probe = connect_pg(&url).await;
        let selected: String = probe
            .query_one("SELECT current_schema()", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            selected, schema,
            "all shard tables must be confined to the test schema"
        );
        let search_path: String = probe.query_one("SHOW search_path", &[]).await.unwrap().get(0);
        assert_eq!(
            search_path, schema,
            "the test must not fall through to another schema"
        );
        drop(probe);
        Some(Self { control, schema, url })
    }

    async fn cleanup(self) {
        self.control
            .batch_execute(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .await
            .expect("drop only the schema created by this test");
    }
}

async fn connect_pg(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect to the configured test PostgreSQL");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

#[tokio::test]
async fn postgres_external_stop_says_goodbye_and_saves() {
    assert_postgres_world_saved(None).await;
}

#[tokio::test]
async fn postgres_gm_stop_says_goodbye_and_saves() {
    assert_postgres_world_saved(Some(".shutdown")).await;
}

async fn assert_postgres_world_saved(command: Option<&'static str>) {
    let Some(scratch) = PgScratch::new().await else {
        eprintln!("PostgreSQL shutdown test skipped: OPENSHARD_POSTGRES is not set");
        return;
    };
    let stepped = drive_shard(command, scratch.url.clone()).await;
    let store = Store::postgres(
        PgStore::connect(&scratch.url)
            .await
            .expect("reopen the PostgreSQL store after the shard returned"),
    );
    assert_saved_position(&store, stepped).await;
    drop(store);
    scratch.cleanup().await;
}

async fn assert_sqlite_world_saved(command: Option<&'static str>, database_name: &str) {
    let scratch = Scratch::new(database_name);
    let database = scratch.path().to_string_lossy().into_owned();
    let stepped = drive_shard(command, database).await;
    let store = Store::sqlite(SqliteStore::open(scratch.path()).expect("the shard left a database behind"));
    assert_saved_position(&store, stepped).await;
}

/// A shared wire-level fixture, identical for both database backends.
async fn drive_shard(command: Option<&'static str>, database: String) -> Point {
    let (dial, shard) = in_process::spawn(
        move |address| {
            let mut config = stock_config(address);
            config.persistence.database = database;
            // The periodic save turned off, so that anything found on the disk
            // afterwards was written by the stop and not by a cadence that happened
            // to fire while the test was walking. Without this the test would pass on
            // a slow machine and prove nothing about shutdown.
            config.persistence.save_seconds = 0;
            if let Some(command) = command {
                let account = config
                    .accounts
                    .iter_mut()
                    .find(|account| account.name == ACCOUNT)
                    .unwrap();
                account.access = RawAccessLevel(
                    if command == ".shutdown" {
                        "gamemaster"
                    } else {
                        "administrator"
                    }
                    .to_owned(),
                );
                config.server.shutdown_notice = CUSTOM_NOTICE.to_owned();
                // The scheduled stop, not the pace watchdog, is under test.
                config.watchdog.tick_behind_windows = 0;
            }
            config
        },
        Vec::new(),
    );

    let (mut socket, mut view) = tokio::time::timeout(WAIT, enter_world_with(dial, plan(), version()))
        .await
        .expect("the login conversation finished inside the deadline")
        .expect("the client reached the world");

    if command.is_none() {
        // Ordinary players can still say dot-prefixed text. It is not a stop
        // request: the speech arrives from a mobile, and the next step is acked.
        socket
            .send(&talk::say(".shutdown", TalkMode::Regular))
            .await
            .unwrap();
        tokio::time::timeout(WAIT, async {
            while let Some(event) = socket.next_event().await.unwrap() {
                let Event::Packet(packet) = event else {
                    continue;
                };
                let ServerPacket::UnicodeMessage(line) = *packet else {
                    continue;
                };
                if line.text == ".shutdown" {
                    assert!(line.serial.is_some(), "this was speech, not a system notice");
                    return;
                }
            }
            panic!("a player stopped the shard");
        })
        .await
        .expect("ordinary speech was echoed");
    }

    // One step, acked. The tile it lands on is the thing the disk is asked about
    // afterwards, so it has to be a tile the shard agreed to — an unacked request
    // would leave the test comparing the disk against a move that never happened.
    let start = view.player.position;
    let mut walk = Walk::new(start, view.player.facing);
    let heading = Facing::walking(view.player.facing.direction);
    let step = walk.step(heading, |_, _| None).expect("room on the map to walk");
    socket.send(step.bytes()).await.expect("the shard is listening");

    let stepped = tokio::time::timeout(WAIT, async {
        while let Some(event) = socket.next_event().await.expect("the socket stayed up") {
            let openshard_client_net::connection::Event::Packet(packet) = event else {
                continue;
            };
            match walk.on_packet(&packet).expect("the shard answered in order") {
                Moved::Stepped { position, facing, .. } => {
                    view.player_stepped(position, facing);
                    return position;
                }
                Moved::Snapped { .. } => panic!("the one step was refused; nothing moved"),
                Moved::Turned { .. } | Moved::Idle => {
                    view.apply(&packet);
                }
            }
        }
        panic!("the shard hung up before it acked the step");
    })
    .await
    .expect("the step was acked inside the deadline");

    assert_ne!(
        stepped, start,
        "the body did not move, so finding it at `start` on the disk would prove nothing"
    );

    // Blocking, and the whole point: `stop` joins the shard's thread, which
    // returns from `run_shard`, which returns only once the save task has drained.
    // Everything after this line runs in a world where that claim is either true
    // or the test is about to say so.
    if let Some(command) = command {
        socket.send(&talk::say(command, TalkMode::Regular)).await.unwrap();
        // The test does not call `stop` until the shard has itself hung up.
        // Seeing the last system line before EOF pins the exact same flush
        // ordering as a signal; a timeout or a watchdog stop cannot pass.
        let lines = system_lines_before_eof(&mut socket, Duration::from_secs(90)).await;
        assert_eq!(lines.last().map(String::as_str), Some(CUSTOM_NOTICE));
        assert!(
            !lines.iter().any(|line| line == SHUTDOWN_NOTICE),
            "the configured goodbye replaced the default"
        );
        if command == ".shutdown 1" {
            let warnings: Vec<_> = lines
                .iter()
                .filter(|line| line.starts_with("The shard will shut down"))
                .map(String::as_str)
                .collect();
            assert_eq!(
                warnings,
                [
                    "The shard will shut down in 1 minute.",
                    "The shard will shut down in 30 seconds.",
                    "The shard will shut down in 10 seconds.",
                    "The shard will shut down in 5 seconds.",
                ]
            );
        }
        assert!(shard.metrics().read().stopping);
        shard.stop();
    } else {
        shard.stop();
        let lines = system_lines_before_eof(&mut socket, WAIT).await;
        assert_eq!(lines.last().map(String::as_str), Some(SHUTDOWN_NOTICE));
    }
    stepped
}

async fn system_lines_before_eof(socket: &mut Socket<DuplexStream>, timeout: Duration) -> Vec<String> {
    tokio::time::timeout(timeout, async {
        let mut lines = Vec::new();
        while let Some(event) = socket.next_event().await.unwrap() {
            let Event::Packet(packet) = event else {
                continue;
            };
            let ServerPacket::SpokenMessage(line) = *packet else {
                continue;
            };
            if line.serial.is_none() {
                lines.push(line.text);
            }
        }
        lines
    })
    .await
    .expect("the shard hung up inside the deadline")
}

async fn assert_saved_position(store: &Store, stepped: Point) {
    let characters = store.characters().await.expect("the database can be read");
    let saved = characters
        .iter()
        .find(|record| record.name == *CHARACTER)
        .expect("the character the client played is not in the database at all");

    assert_eq!(
        (saved.x, saved.y),
        (stepped.x, stepped.y),
        "the stop returned before the step it had already acked reached the disk"
    );
    assert!(
        store.world().await.expect("read world metadata").is_some(),
        "the final sweep saved the world row"
    );
}
