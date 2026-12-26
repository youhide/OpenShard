//! What changed, and the one moment it is allowed to be read.
//!
//! # The rule this file exists to enforce
//!
//! The database is never touched inside a tick. Not "rarely" — never. A tick
//! that waits on a disk is a tick that took however long the disk took, and at
//! `TICKS_PER_SECOND` — 40Hz — there is 25ms of budget for the entire world.
//!
//! But the *data* can only be read honestly from inside a tick, because that is
//! the only moment nothing is half-applied. So the two halves are split:
//!
//! ```text
//!   inside the tick            outside the tick
//!   ──────────────────         ─────────────────
//!   journal.drain(..)   ───>   store.save(snapshot).await
//!   a memcpy of what                the slow part
//!   changed, taken at
//!   one instant
//! ```
//!
//! [`Journal::drain`] is synchronous and takes a closure over the world's own
//! data, so it can only be called from where that data lives. [`Snapshot`] is
//! plain owned values, so it can go anywhere. The boundary is the type
//! signature, not a comment asking nicely.
//!
//! # Why the snapshot is taken all at once
//!
//! This is the part that looks like an optimisation and is not.
//!
//! If a character is snapshotted at tick 100 and the item in its pack at tick
//! 140, the pair that reaches disk is a world that never existed. That is not a
//! theoretical concern in UO — it is the shape of every duplication bug the game
//! has ever had. Player drags an item out of a container; the save catches the
//! container still holding it *and* the ground already having it; the shard
//! restarts and there are two.
//!
//! One `drain`, one instant, one transaction. The write is allowed to be slow.
//! It is not allowed to be a different world halfway through.
//!
//! # Both of the other emulators stop the world instead
//!
//! This is the alternative, and it is worth knowing what it costs, because two
//! independent projects arrived at it and neither is run by fools.
//!
//! Sphere walks the whole world to save it. ServUO does the same and pauses the
//! network while it does — `NetState.Pause()`, a broadcast to every player
//! reading "The world is saving, please wait", and a global `Saving` flag that
//! the rest of the engine has to know about. Anything that spawns or deletes
//! during the window goes into a "safety queue" and is written to
//! `world-save-errors.log` with the advice that "the offending scripts be
//! corrected".
//!
//! Read that log message again. It is not a bug in anyone's scripts. It is the
//! save design leaking into every other file in the engine: because the save is
//! not atomic with respect to the world, the world is required to hold still,
//! and the parts that will not hold still become the script author's problem.
//!
//! The split here is what buys that back. The world never holds still, no system
//! needs to know a save is happening, and there is no flag to check because
//! there is no window to be inside of. What it costs is this file — the price is
//! paid once, here, instead of being spread across everything that ever mutates
//! anything.

use std::collections::{
    BTreeMap,
    HashSet,
};

use openshard_entities::EntityId;
use openshard_protocol::serial::Serial;

use crate::record::{
    BoatRecord,
    CharacterRecord,
    DecorationRecord,
    GuildRecord,
    HouseDesignRecord,
    HouseRecord,
    Inventory,
    ItemRecord,
    MobileRecord,
    RegionRecord,
    SCHEMA_VERSION,
    SpawnerRecord,
    WorldRecord,
};

/// A consistent picture of everything that changed, taken at one tick.
///
/// Owned values only: this crosses out of the simulation and must not borrow
/// anything the next tick is about to write to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snapshot {
    /// The tick it was taken at. For logging, and for spotting a store that has
    /// fallen behind.
    pub tick:        u64,
    /// The shape the records are in. Travels with the data, so a store can
    /// refuse a save it does not understand rather than write it anyway.
    pub schema:      u32,
    /// Characters that changed.
    pub characters:  Vec<CharacterRecord>,
    /// Serials that are gone and must be deleted.
    pub removed:     Vec<u32>,
    /// The full carried inventory of each character in this snapshot: the store
    /// replaces everything under each `owner` rather than diffing item by item.
    pub inventories: Vec<Inventory>,
    /// Every loose item on the ground, when this snapshot swept it. `Some(_)`
    /// replaces the whole ground; `None` leaves the stored ground untouched (this
    /// snapshot only carried character changes).
    pub ground:      Option<Vec<ItemRecord>>,
    /// Every spawn region and its respawn timer, when this snapshot swept them.
    /// `Some(_)` replaces the whole set; `None` leaves the stored spawners be.
    pub spawners:    Option<Vec<SpawnerRecord>>,
    /// Every NPC mobile in the world, when this snapshot swept them. `Some(_)`
    /// replaces the whole set — a creature killed since the last save is simply
    /// absent, which is what makes its death stick across a restart.
    pub mobiles:     Option<Vec<MobileRecord>>,
    /// Every placed decoration, when this snapshot swept them. Same replace-all
    /// semantics as the mobiles.
    pub decorations: Option<Vec<DecorationRecord>>,
    /// Every facet's named regions, when this snapshot swept them. Replace-all
    /// again — a snapshot is the whole map of the world, so a partial write would
    /// be worse than none.
    pub regions:     Option<Vec<RegionRecord>>,
    /// Every guild on the shard, when this snapshot swept them. Replace-all, and
    /// that is what makes a disbanding stick: a guild dissolved since the last
    /// save is simply absent, the same way a killed creature is.
    ///
    /// A member's own membership does **not** ride here — it is a
    /// [`CharacterRecord`] field, written with the character — so the two halves
    /// are saved on their own schedules and a roster is only ever the sum of who
    /// names the guild.
    pub guilds:      Option<Vec<GuildRecord>>,
    /// Every named alliance, or `None` when none changed. Replace-all like the
    /// guilds and for the same reason: an alliance dissolved since the last save
    /// is absent from this list, and only a sweep makes that stick.
    pub alliances:   Option<Vec<crate::record::AllianceRecord>>,
    /// Every house on the shard, or `None` for a snapshot that did not sweep them.
    ///
    /// Replace-all, for the guilds' reason: a house demolished since the last
    /// save is absent from this list, and the delete is what makes that stick.
    ///
    /// The *components* do not ride here. A multi's shape is a pure function of
    /// its id and lives in the client's files, so what is saved is where the
    /// house stands and which multi it is; the footprint is recomputed at boot.
    pub houses:      Option<Vec<HouseRecord>>,
    /// Every component of every *designed* house, keyed by the house's serial.
    ///
    /// The one place components are saved, and [`HouseDesignRecord`] says why:
    /// a design has no file behind it to go stale against. `None` in a snapshot
    /// that swept no houses; empty on a shard where every house is a classic
    /// multi, which is every shard until somebody designs one.
    pub designs:     Option<Vec<HouseDesignRecord>>,
    /// Every ship on the water. `None` in a snapshot that swept no boats.
    ///
    /// No component list beside it, unlike the houses: a boat's shape is a pure
    /// function of its multi id with no designed case, so it is exactly what
    /// that rule was written for.
    pub boats:       Option<Vec<BoatRecord>>,
    /// The world's own scalars — the clock and the roll generator's position — when
    /// this snapshot swept them. `None` in a snapshot that carried only character
    /// changes; the stored row stands.
    ///
    /// One field for the whole row, rather than one per scalar, so the next thing
    /// the world alone knows costs a [`WorldRecord`] field and touches no caller
    /// here.
    pub world:       Option<WorldRecord>,
}

impl Snapshot {
    /// Whether this snapshot would write nothing.
    pub fn is_empty(&self) -> bool {
        self.characters.is_empty()
            && self.removed.is_empty()
            && self.inventories.is_empty()
            && self.ground.is_none()
            && self.spawners.is_none()
            && self.mobiles.is_none()
            && self.decorations.is_none()
    }

    /// How many rows this would touch.
    ///
    /// Every sweep, including the two that were quietly missing from the count —
    /// the regions and the guilds. It feeds one debug line and nothing decides on
    /// it, but a row count that under-reports is a row count nobody can use to
    /// answer "why is this save slow".
    pub fn len(&self) -> usize {
        self.characters.len()
            + self.removed.len()
            + self.inventories.iter().map(|inv| inv.items.len()).sum::<usize>()
            + self.ground.as_ref().map_or(0, Vec::len)
            + self.spawners.as_ref().map_or(0, Vec::len)
            + self.mobiles.as_ref().map_or(0, Vec::len)
            + self.decorations.as_ref().map_or(0, Vec::len)
            + self.regions.as_ref().map_or(0, Vec::len)
            + self.guilds.as_ref().map_or(0, Vec::len)
            + self.alliances.as_ref().map_or(0, Vec::len)
            + self.houses.as_ref().map_or(0, Vec::len)
            + self.designs.as_ref().map_or(0, Vec::len)
            + self.boats.as_ref().map_or(0, Vec::len)
    }
}

/// What has changed since the last save.
///
/// # Why a dirty set and not a full sweep
///
/// Sphere saves the world by walking all of it, and that is what a world save
/// costs there: the whole shard pauses proportionally to how much is in it. It
/// works, and it is also the thing every operator learns to schedule around.
///
/// Marking what changed makes the common save proportional to *activity* rather
/// than to size. A shard with fifty thousand items and four players awake saves
/// four things.
///
/// The cost is that a missed [`Journal::touch`] is a silent, delayed data loss:
/// the change is in memory, looks right for hours, and is simply not there after
/// a restart. That is a genuinely worse failure than a slow save, which is why
/// [`Journal::touch_all`] exists — a full sweep is always correct, and a shard
/// that suspects it is dropping writes can fall back to one.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Journal {
    dirty:            HashSet<EntityId>,
    kept:             BTreeMap<Serial, CharacterRecord>,
    kept_inventories: BTreeMap<Serial, Inventory>,
    removed:          HashSet<u32>,
}

impl Journal {
    /// An empty journal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark an entity as needing saving.
    ///
    /// Idempotent, and cheap enough to call on every change: the alternative —
    /// calling it only where it "obviously matters" — is how a field goes
    /// unsaved for a month.
    pub fn touch(&mut self, entity: EntityId) {
        self.dirty.insert(entity);
    }

    /// Mark everything in an iterator as needing saving.
    ///
    /// The escape hatch: a full sweep is always correct, whatever the dirty
    /// tracking has missed.
    pub fn touch_all(&mut self, entities: impl IntoIterator<Item = EntityId>) {
        self.dirty.extend(entities);
    }

    /// Record something now, because it will not be readable later.
    ///
    /// # Why this exists and `touch` is not enough
    ///
    /// [`touch`](Self::touch) is a promise to read the entity at save time. That
    /// promise cannot be kept for a character logging out: by the time the next
    /// save comes round the entity is despawned and its components are gone, so
    /// the read returns nothing and the last thing the player did — the whole
    /// session — is never written.
    ///
    /// Logout is exactly when a save matters most, so the record is taken at the
    /// one moment it can be: before the despawn.
    pub fn keep(&mut self, record: CharacterRecord) {
        if !self.removed.contains(&record.serial.raw()) {
            self.kept.insert(record.serial, record);
        }
    }

    /// Record a logging-out character's whole inventory, for the same reason as
    /// [`keep`](Self::keep): in a moment the entity is despawned and its worn and
    /// contained items are unreadable, so they are walked now, before the despawn.
    /// An online character's inventory is walked live at snapshot time instead.
    pub fn keep_inventory(&mut self, inventory: Inventory) {
        if !self.removed.contains(&inventory.owner.raw()) {
            self.kept_inventories.insert(inventory.owner, inventory);
        }
    }

    /// While a save is deferred, retire dirty handles for entities that no
    /// longer exist. Their logout records or tombstones are kept separately.
    pub fn retain_dirty(&mut self, present: impl FnMut(&EntityId) -> bool) {
        self.dirty.retain(present);
    }

    /// Mark a serial as deleted.
    ///
    /// Takes the serial and not just the entity because by the time anything
    /// asks, the entity is gone and there is nothing left to look the serial up
    /// on. This is the same reason `World::disconnect` reads the serial before
    /// it despawns.
    pub fn forget(&mut self, entity: EntityId, serial: Serial) {
        // The delete wins over any pending write. Otherwise a character deleted
        // in the same save window as it moved gets written back by its own
        // gravestone.
        self.dirty.remove(&entity);
        self.forget_serial(serial);
    }

    /// Mark a bare serial deleted, with no entity behind it.
    ///
    /// A character deleted from the select screen is logged out — there is no
    /// live entity to pass [`forget`](Self::forget), only the serial from its
    /// saved record. The next snapshot carries it in `removed`, and the store
    /// drops the character row and its inventory.
    pub fn forget_serial(&mut self, serial: Serial) {
        self.kept.remove(&serial);
        self.kept_inventories.remove(&serial);
        self.removed.insert(serial.raw());
    }

    /// Whether a save would write nothing.
    pub fn is_empty(&self) -> bool {
        self.dirty.is_empty()
            && self.kept.is_empty()
            && self.kept_inventories.is_empty()
            && self.removed.is_empty()
    }

    /// How many rows are waiting to be written.
    pub fn len(&self) -> usize {
        self.dirty.len() + self.kept.len() + self.removed.len()
    }

    /// Whether an entity is waiting to be saved.
    pub fn is_dirty(&self, entity: EntityId) -> bool {
        self.dirty.contains(&entity)
    }

    /// Take everything that changed, as of `tick`.
    ///
    /// `record` turns an entity into what should be written; returning `None`
    /// drops it, which is the honest answer for an entity that is not a
    /// character or was despawned without being forgotten.
    ///
    /// Returns `None` when there is nothing to write, so a quiet shard queues
    /// nothing rather than a stream of empty transactions.
    ///
    /// # This clears the journal
    ///
    /// The caller now owns the only copy of these changes. If the write fails
    /// they are not coming back from here: the recovery is to mark the world
    /// dirty again with [`touch_all`](Self::touch_all) and let the next save
    /// read it fresh. Re-writing this snapshot would write where everyone
    /// *was*, and the world has kept moving.
    pub fn drain<F>(&mut self, tick: u64, mut record: F) -> Option<Snapshot>
    where
        F: FnMut(EntityId) -> Option<CharacterRecord>,
    {
        if self.is_empty() {
            return None;
        }
        // Kept records first, then read the dirty entities. Order matters if a
        // serial is in both: a character that logged out and whose entity was
        // somehow still readable would otherwise be written from the live read,
        // and the live read is the one that is about to be wrong.
        let mut characters: Vec<_> = std::mem::take(&mut self.kept).into_values().collect();
        characters.extend(self.dirty.drain().filter_map(&mut record));
        let removed = self.removed.drain().collect();
        // Logged-out characters' inventories, captured before their despawn. Online
        // characters' inventories are added live by the caller after the drain —
        // `ground` likewise — because both need to read the still-live world.
        let inventories = std::mem::take(&mut self.kept_inventories).into_values().collect();
        Some(Snapshot {
            tick,
            schema: SCHEMA_VERSION,
            characters,
            removed,
            inventories,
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
        })
    }
}

#[cfg(test)]
mod tests {
    use openshard_entities::Registry;
    use openshard_protocol::identity::{
        AccountName,
        CharacterName,
    };
    use openshard_protocol::serial::SerialKind;

    use super::*;
    use crate::record::StatLockRecord;

    fn character(serial: u32, x: u16) -> CharacterRecord {
        CharacterRecord {
            serial: Serial::new(serial).expect("a valid test serial"),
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
            skills: Vec::new(),
            effects: Vec::new(),
            dead: false,
            fame: 0,
            karma: 0,
            murders: 0,
            quests: Vec::new(),
            done_quests: Vec::new(),
            guild: None,
            guild_title: String::new(),
            guild_rank: 0,
            guild_candidate: None,
            stat_locks: StatLockRecord::default(),
        }
    }

    #[test]
    fn repeated_logouts_hold_only_the_latest_record_and_inventory() {
        let serial = Serial::new(42).unwrap();
        let mut journal = Journal::new();
        for x in 0..100 {
            journal.keep(character(serial.raw(), x));
            journal.keep_inventory(Inventory {
                owner: serial,
                items: Vec::new(),
            });
        }
        assert_eq!(journal.len(), 1);
        let snapshot = journal.drain(1, |_| None).unwrap();
        assert_eq!(snapshot.characters.len(), 1);
        assert_eq!(snapshot.characters[0].x, 99);
        assert_eq!(snapshot.inventories.len(), 1);
        assert_eq!(snapshot.inventories[0].owner, serial);
    }

    #[test]
    fn deleting_a_kept_character_removes_the_retained_records() {
        let serial = Serial::new(42).unwrap();
        let mut journal = Journal::new();
        journal.keep(character(serial.raw(), 1));
        journal.keep_inventory(Inventory {
            owner: serial,
            items: Vec::new(),
        });
        journal.forget_serial(serial);
        let snapshot = journal.drain(1, |_| None).unwrap();
        assert!(snapshot.characters.is_empty());
        assert!(snapshot.inventories.is_empty());
        assert_eq!(snapshot.removed, vec![serial.raw()]);
    }

    #[test]
    fn retired_entity_handles_do_not_accumulate_as_dirty_work() {
        let mut registry = Registry::new();
        let (retired, _) = registry.spawn_with_serial(SerialKind::Mobile).unwrap();
        let (live, serial) = registry.spawn_with_serial(SerialKind::Mobile).unwrap();
        let mut journal = Journal::new();
        journal.touch(retired);
        journal.touch(live);
        registry.despawn(retired);
        journal.retain_dirty(|entity| registry.serial_of(*entity).is_some());
        assert_eq!(journal.len(), 1);
        let snapshot = journal
            .drain(1, |entity| {
                assert_eq!(entity, live);
                Some(character(serial.raw(), 1))
            })
            .unwrap();
        assert_eq!(snapshot.characters.len(), 1);
    }

    #[test]
    fn a_quiet_world_saves_nothing() {
        // The reason `drain` returns Option. A shard where nobody is doing
        // anything must not queue a transaction every tick just to say so.
        let mut journal = Journal::new();
        assert!(journal.drain(1, |_| Some(character(1, 0))).is_none());
    }

    #[test]
    fn touching_twice_saves_once() {
        // A character that moved thirty times this second is one row.
        let mut registry = Registry::new();
        let entity = registry.spawn();
        let mut journal = Journal::new();
        for _ in 0..30 {
            journal.touch(entity);
        }
        let snapshot = journal.drain(1, |_| Some(character(1, 5))).expect("dirty");
        assert_eq!(snapshot.characters.len(), 1);
    }

    #[test]
    fn draining_clears_the_journal() {
        let mut registry = Registry::new();
        let entity = registry.spawn();
        let mut journal = Journal::new();
        journal.touch(entity);
        journal.drain(1, |_| Some(character(1, 5))).expect("dirty");
        assert!(journal.is_empty(), "a drained journal must be empty");
        assert!(journal.drain(2, |_| Some(character(1, 5))).is_none());
    }

    #[test]
    fn a_deleted_character_is_not_also_written_back() {
        // The gravestone bug. A character that moved and was then deleted in the
        // same save window must not be resurrected by its own pending write.
        let mut registry = Registry::new();
        let (entity, serial) = registry.spawn_with_serial(SerialKind::Mobile).expect("a serial");

        let mut journal = Journal::new();
        journal.touch(entity);
        journal.forget(entity, serial);

        let snapshot = journal
            .drain(1, |_| panic!("a forgotten entity must not be recorded"))
            .expect("a deletion is a change");
        assert!(snapshot.characters.is_empty());
        assert_eq!(snapshot.removed, vec![serial.raw()]);
    }

    #[test]
    fn a_deletion_alone_is_worth_saving() {
        // The opposite mistake: treating "no dirty entities" as "nothing to do"
        // leaves the deleted character on disk forever.
        let mut registry = Registry::new();
        let (entity, serial) = registry.spawn_with_serial(SerialKind::Mobile).expect("a serial");

        let mut journal = Journal::new();
        journal.forget(entity, serial);
        let snapshot = journal.drain(1, |_| None).expect("a deletion is a change");
        assert_eq!(snapshot.len(), 1);
        assert!(!snapshot.is_empty());
    }

    #[test]
    fn a_serial_without_a_live_entity_is_still_deleted() {
        // Character selection deletes a saved, logged-out character. There is
        // no entity to forget, but the valid domain serial must still reach the
        // storage-shaped snapshot as its raw database key.
        let serial = Serial::new(42).expect("a mobile serial");
        let mut journal = Journal::new();
        journal.forget_serial(serial);

        let snapshot = journal.drain(1, |_| None).expect("a deletion is a change");
        assert_eq!(snapshot.removed, vec![serial.raw()]);
    }

    #[test]
    fn an_entity_with_nothing_to_record_is_dropped_quietly() {
        // `record` returning None is normal, not an error: the journal tracks
        // entities and not everything is a character.
        let mut registry = Registry::new();
        let a = registry.spawn();
        let b = registry.spawn();
        let mut journal = Journal::new();
        journal.touch(a);
        journal.touch(b);
        let snapshot = journal
            .drain(1, |entity| (entity == a).then(|| character(1, 5)))
            .expect("dirty");
        assert_eq!(snapshot.characters.len(), 1);
    }

    #[test]
    fn a_snapshot_carries_the_schema_it_was_written_against() {
        // So a store can refuse rather than guess.
        let mut registry = Registry::new();
        let entity = registry.spawn();
        let mut journal = Journal::new();
        journal.touch(entity);
        let snapshot = journal.drain(7, |_| Some(character(1, 5))).expect("dirty");
        assert_eq!(snapshot.schema, SCHEMA_VERSION);
        assert_eq!(snapshot.tick, 7);
    }

    #[test]
    fn a_full_sweep_saves_everything_whatever_the_tracking_missed() {
        // The escape hatch has to actually work: this is what a shard falls back
        // to when it suspects a `touch` is missing somewhere.
        let mut registry = Registry::new();
        let entities: Vec<_> = (0..10).map(|_| registry.spawn()).collect();
        let mut journal = Journal::new();
        journal.touch_all(entities.iter().copied());
        assert_eq!(journal.len(), 10);
        let snapshot = journal.drain(1, |_| Some(character(1, 5))).expect("dirty");
        assert_eq!(snapshot.characters.len(), 10);
    }
}
