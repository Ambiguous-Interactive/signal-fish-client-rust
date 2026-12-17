//! Per-room compact sender-index table (server issue #2049, client issue
//! #318).
//!
//! A compact game-data frame names its sender by a room-scoped `u32` index
//! instead of a player UUID. The server gives each new incarnation (a join, a
//! seat-fill join, or a reconnect) the next value of a per-room counter and
//! never reuses one while the room lives. A compact connection reads the
//! indexes from the `sender_index` fields of room snapshots, `PlayerJoined`
//! and `PlayerReconnected`, and keeps this table to resolve each frame to
//! the sending player and incarnation epoch.
//!
//! The server's client rules, as this table applies them:
//!
//! - A snapshot (`RoomJoined`, `Reconnected`, `SpectatorJoined`) replaces
//!   the whole table. `PlayerJoined` and `PlayerReconnected` add to it.
//! - Only a roster message that delivery accountability accepts changes the
//!   table. Under `ProtocolViolationPolicy::Observe`, a refused message
//!   still surfaces, but the owner does not apply it here (#325).
//! - `PlayerLeft` marks the incarnation departed. Its index stays valid while
//!   delivery accountability still holds that incarnation's terminal
//!   watermark, that is until frames and gap reports cover `final_seq`.
//!   The entry is dropped at the first frame, report or lifecycle message
//!   that finds the watermark covered.
//! - After a reconnect, the old index stays valid for data from the old
//!   incarnation and is retired at the first frame with a newer index of the
//!   same player.
//! - The owner clears the table on a room or spectator change and on
//!   `Reconnected`.
//! - An unknown or retired index is a protocol violation.
//!
//! Memory is bounded by [`MAX_SENDER_INDEXES`]: an insert into a full table
//! first drops entries that accountability no longer needs, then evicts the
//! oldest (lowest-index) departed entry, then the oldest superseded entry.

use std::collections::BTreeMap;

use crate::accountability::DeliveryAccountability;
use crate::protocol::{PlayerId, PlayerInfo};

/// Most entries one room's table keeps: two per seat of the largest legal
/// roster (`ABSOLUTE_ROSTER_CAPACITY` in the core is 256). Live entries never
/// exceed the roster, so the rest of the room is departed or superseded
/// incarnations whose final frames may still arrive.
pub(crate) const MAX_SENDER_INDEXES: usize = 512;

/// Where an indexed incarnation is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// The current incarnation of a room member.
    Live,
    /// A reconnect announced a newer incarnation of the same player. The
    /// old index stays valid until a frame with a newer index arrives.
    Superseded,
    /// `PlayerLeft` ended this incarnation. Its index stays valid until its
    /// frames and gaps cover `final_seq`.
    Departed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    player_id: PlayerId,
    epoch: Option<u32>,
    status: Status,
}

impl Entry {
    const fn live(player_id: PlayerId, epoch: Option<u32>) -> Self {
        Self {
            player_id,
            epoch,
            status: Status::Live,
        }
    }

    fn same_incarnation(&self, player_id: PlayerId, epoch: Option<u32>) -> bool {
        self.player_id == player_id && self.epoch == epoch
    }

    /// Whether accountability still needs this entry. A live entry is always
    /// needed; a departed one only while its terminal watermark is held; a
    /// superseded one while its player is still tracked.
    fn retained_by(&self, accountability: &DeliveryAccountability) -> bool {
        match self.status {
            Status::Live => true,
            Status::Departed => self
                .epoch
                .is_some_and(|epoch| accountability.holds_departed(self.player_id, epoch)),
            Status::Superseded => accountability.tracks_sender(self.player_id),
        }
    }
}

/// The resolved sender of one compact frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedSender {
    pub(crate) player_id: PlayerId,
    pub(crate) epoch: Option<u32>,
}

/// Room-scoped map from compact sender index to player incarnation.
#[derive(Debug, Default)]
pub(crate) struct SenderIndexTable {
    entries: BTreeMap<u32, Entry>,
}

impl SenderIndexTable {
    /// Forget every index (room or spectator change, `Reconnected`, and the
    /// end of the connection).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table still names `index`.
    pub(crate) fn contains(&self, index: u32) -> bool {
        self.entries.contains_key(&index)
    }

    /// The index of one incarnation, if the table names it.
    pub(crate) fn index_of(&self, player_id: PlayerId, epoch: Option<u32>) -> Option<u32> {
        self.entries
            .iter()
            .find(|(_index, entry)| entry.same_incarnation(player_id, epoch))
            .map(|(index, _entry)| *index)
    }

    /// The index of a player's live incarnation, if any.
    pub(crate) fn live_index(&self, player_id: PlayerId) -> Option<u32> {
        self.entries
            .iter()
            .find(|(_index, entry)| entry.player_id == player_id && entry.status == Status::Live)
            .map(|(index, _entry)| *index)
    }

    /// Check a compact room snapshot before it is applied: every player
    /// carries an index and no two players share one.
    pub(crate) fn validate_snapshot(source: &str, players: &[PlayerInfo]) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for player in players {
            let index = required_index(source, player)?;
            if !seen.insert(index) {
                return Err(format!(
                    "lifecycle violation: compact {source} assigns sender_index {index} to more than one player"
                ));
            }
        }
        Ok(())
    }

    /// Replace the table with a validated snapshot.
    pub(crate) fn replace(&mut self, players: &[PlayerInfo]) {
        self.entries = players
            .iter()
            .filter_map(|player| {
                player
                    .sender_index
                    .map(|index| (index, Entry::live(player.id, player.epoch)))
            })
            .collect();
    }

    /// Check a compact `PlayerJoined` before it is applied.
    pub(crate) fn validate_join(&self, player: &PlayerInfo) -> Result<(), String> {
        let index = required_index("PlayerJoined", player)?;
        self.validate_unused(index, player.id, player.epoch)
    }

    /// Check a compact `PlayerReconnected` before it is applied. The
    /// optional player snapshot must name the same index.
    pub(crate) fn validate_reconnect(
        &self,
        player_id: PlayerId,
        epoch: Option<u32>,
        sender_index: Option<u32>,
        player: Option<&PlayerInfo>,
    ) -> Result<(), String> {
        let Some(index) = sender_index else {
            return Err(format!(
                "lifecycle violation: compact PlayerReconnected for {player_id} omitted its sender_index"
            ));
        };
        if let Some(player) = player {
            if player.sender_index != Some(index) {
                return Err(format!(
                    "lifecycle violation: compact PlayerReconnected for {player_id} carries sender_index {index} but its player snapshot carries {:?}",
                    player.sender_index
                ));
            }
        }
        self.validate_unused(index, player_id, epoch)
    }

    /// An index is never reused while the room lives: a second announcement
    /// may only repeat the same incarnation.
    fn validate_unused(
        &self,
        index: u32,
        player_id: PlayerId,
        epoch: Option<u32>,
    ) -> Result<(), String> {
        match self.entries.get(&index) {
            Some(entry) if !entry.same_incarnation(player_id, epoch) => Err(format!(
                "lifecycle violation: compact sender_index {index} already names another incarnation"
            )),
            _ => Ok(()),
        }
    }

    /// Add a joined incarnation. An older live index of the same player is
    /// superseded, as after a reconnect.
    pub(crate) fn join(&mut self, player: &PlayerInfo, accountability: &DeliveryAccountability) {
        if let Some(index) = player.sender_index {
            self.announce(index, player.id, player.epoch, accountability);
        }
    }

    /// Add a reconnected incarnation and supersede the old one.
    pub(crate) fn reconnect(
        &mut self,
        player_id: PlayerId,
        epoch: Option<u32>,
        sender_index: Option<u32>,
        accountability: &DeliveryAccountability,
    ) {
        if let Some(index) = sender_index {
            self.announce(index, player_id, epoch, accountability);
        }
    }

    fn announce(
        &mut self,
        index: u32,
        player_id: PlayerId,
        epoch: Option<u32>,
        accountability: &DeliveryAccountability,
    ) {
        if self
            .entries
            .get(&index)
            .is_some_and(|entry| entry.same_incarnation(player_id, epoch))
        {
            // An exact repeat (a replayed or duplicate announcement).
            return;
        }
        for (other, entry) in &mut self.entries {
            if *other != index && entry.player_id == player_id && entry.status == Status::Live {
                entry.status = Status::Superseded;
            }
        }
        self.make_room(index, accountability);
        self.entries.insert(index, Entry::live(player_id, epoch));
    }

    /// Mark a departed incarnation. It stays resolvable while accountability
    /// still waits for its frames and gaps to cover `final_seq`.
    pub(crate) fn leave(
        &mut self,
        player_id: PlayerId,
        epoch: Option<u32>,
        accountability: &DeliveryAccountability,
    ) {
        for entry in self.entries.values_mut() {
            if entry.same_incarnation(player_id, epoch) {
                entry.status = Status::Departed;
            }
        }
        self.sweep(accountability);
    }

    /// Drop every entry that accountability no longer needs: departed
    /// incarnations whose terminal watermark is covered, and superseded
    /// incarnations of players that accountability stopped tracking.
    pub(crate) fn sweep(&mut self, accountability: &DeliveryAccountability) {
        self.entries
            .retain(|_index, entry| entry.retained_by(accountability));
    }

    /// Resolve the sender of one compact frame.
    ///
    /// A known index retires every older incarnation of the same player: a
    /// frame from the new incarnation proves that the old one is done.
    pub(crate) fn resolve(
        &mut self,
        index: u32,
        accountability: &DeliveryAccountability,
    ) -> Result<ResolvedSender, String> {
        let Some(entry) = self.entries.get(&index).copied() else {
            return Err(format!(
                "lifecycle violation: compact frame names unknown sender_index {index}"
            ));
        };
        if !entry.retained_by(accountability) {
            self.entries.remove(&index);
            return Err(format!(
                "lifecycle violation: compact frame names retired sender_index {index}"
            ));
        }
        if let Some(epoch) = entry.epoch {
            self.entries.retain(|other, candidate| {
                *other == index
                    || candidate.player_id != entry.player_id
                    || candidate.epoch.is_none_or(|older| older >= epoch)
            });
        }
        Ok(ResolvedSender {
            player_id: entry.player_id,
            epoch: entry.epoch,
        })
    }

    /// Retire a departed index once the frame just recorded covered its
    /// terminal watermark.
    pub(crate) fn after_frame(&mut self, index: u32, accountability: &DeliveryAccountability) {
        if self
            .entries
            .get(&index)
            .is_some_and(|entry| !entry.retained_by(accountability))
        {
            self.entries.remove(&index);
        }
    }

    /// Free one slot for a new index when the table is full.
    fn make_room(&mut self, index: u32, accountability: &DeliveryAccountability) {
        if self.entries.contains_key(&index) || self.entries.len() < MAX_SENDER_INDEXES {
            return;
        }
        self.sweep(accountability);
        if self.entries.len() < MAX_SENDER_INDEXES {
            return;
        }
        let victim = self
            .oldest_with(Status::Departed)
            .or_else(|| self.oldest_with(Status::Superseded))
            .or_else(|| self.entries.keys().next().copied());
        if let Some(victim) = victim {
            self.entries.remove(&victim);
        }
    }

    fn oldest_with(&self, status: Status) -> Option<u32> {
        self.entries
            .iter()
            .find(|(_index, entry)| entry.status == status)
            .map(|(index, _entry)| *index)
    }
}

fn required_index(source: &str, player: &PlayerInfo) -> Result<u32, String> {
    player.sender_index.ok_or_else(|| {
        format!(
            "lifecycle violation: compact {source} player {} omitted its sender_index",
            player.id
        )
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    fn id(value: u128) -> PlayerId {
        PlayerId::from_u128(value)
    }

    fn player(player_id: PlayerId, epoch: u32, index: Option<u32>) -> PlayerInfo {
        PlayerInfo {
            id: player_id,
            name: "p".into(),
            is_authority: false,
            is_ready: false,
            connected_at: String::new(),
            connection_info: None,
            epoch: Some(epoch),
            seq: Some(0),
            sender_index: index,
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    /// A v3 accountability state that knows `players` from a snapshot.
    fn accountability(players: &[PlayerInfo]) -> DeliveryAccountability {
        let mut state = DeliveryAccountability::new(true);
        state.rebaseline_snapshot(players).expect("baseline");
        state
    }

    fn resolved(player_id: PlayerId, epoch: u32) -> ResolvedSender {
        ResolvedSender {
            player_id,
            epoch: Some(epoch),
        }
    }

    #[test]
    fn snapshot_validation_needs_unique_indexes() {
        let (a, b) = (id(1), id(2));
        assert!(SenderIndexTable::validate_snapshot(
            "RoomJoined",
            &[player(a, 1, Some(0)), player(b, 1, Some(1))]
        )
        .is_ok());
        let missing = SenderIndexTable::validate_snapshot(
            "RoomJoined",
            &[player(a, 1, Some(0)), player(b, 1, None)],
        )
        .unwrap_err();
        assert!(missing.contains("omitted its sender_index"), "{missing}");
        let shared = SenderIndexTable::validate_snapshot(
            "SpectatorJoined",
            &[player(a, 1, Some(4)), player(b, 1, Some(4))],
        )
        .unwrap_err();
        assert!(shared.contains("more than one player"), "{shared}");
    }

    #[test]
    fn a_snapshot_replaces_the_table() {
        let (a, b, c) = (id(1), id(2), id(3));
        let first = [player(a, 1, Some(0)), player(b, 1, Some(1))];
        let state = accountability(&first);
        let mut table = SenderIndexTable::default();
        table.replace(&first);
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));

        let second = [player(c, 3, Some(7))];
        let state = accountability(&second);
        table.replace(&second);
        assert_eq!(table.len(), 1);
        assert!(table
            .resolve(1, &state)
            .unwrap_err()
            .contains("unknown sender_index 1"));
        assert_eq!(table.resolve(7, &state), Ok(resolved(c, 3)));
    }

    #[test]
    fn a_join_adds_an_index_and_an_index_is_never_reused() {
        let (a, b, c) = (id(1), id(2), id(3));
        let room = [player(a, 1, Some(0))];
        let mut state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);

        let joined = player(b, 1, Some(1));
        table.validate_join(&joined).expect("fresh index");
        state.note_player_joined(&joined).expect("join");
        table.join(&joined, &state);
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));
        // A repeat of the same incarnation is idempotent.
        table.validate_join(&joined).expect("repeat");
        table.join(&joined, &state);
        assert_eq!(table.len(), 2);
        // Another incarnation cannot take a used index.
        let error = table.validate_join(&player(c, 1, Some(1))).unwrap_err();
        assert!(
            error.contains("already names another incarnation"),
            "{error}"
        );
        let error = table.validate_join(&player(c, 1, None)).unwrap_err();
        assert!(error.contains("PlayerJoined"), "{error}");
    }

    #[test]
    fn a_reconnect_retires_the_old_index_at_the_first_new_index_frame() {
        let (a, b) = (id(1), id(2));
        let room = [player(a, 1, Some(0)), player(b, 1, Some(1))];
        let mut state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);

        let snapshot = player(b, 2, Some(5));
        table
            .validate_reconnect(b, Some(2), Some(5), Some(&snapshot))
            .expect("valid reconnect");
        state.note_player_reconnected(b, Some(2)).expect("announce");
        table.reconnect(b, Some(2), Some(5), &state);

        // Data from the old incarnation keeps its old index.
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));
        // The first frame with the new index retires the old one.
        assert_eq!(table.resolve(5, &state), Ok(resolved(b, 2)));
        assert!(table
            .resolve(1, &state)
            .unwrap_err()
            .contains("unknown sender_index 1"));
        // Other players are untouched.
        assert_eq!(table.resolve(0, &state), Ok(resolved(a, 1)));
    }

    #[test]
    fn reconnect_validation_needs_one_consistent_index() {
        let b = id(2);
        let table = SenderIndexTable::default();
        let error = table
            .validate_reconnect(b, Some(2), None, None)
            .unwrap_err();
        assert!(error.contains("omitted its sender_index"), "{error}");
        let error = table
            .validate_reconnect(b, Some(2), Some(5), Some(&player(b, 2, Some(6))))
            .unwrap_err();
        assert!(error.contains("its player snapshot carries"), "{error}");
        let error = table
            .validate_reconnect(b, Some(2), Some(5), Some(&player(b, 2, None)))
            .unwrap_err();
        assert!(
            error.contains("its player snapshot carries None"),
            "{error}"
        );
        table
            .validate_reconnect(b, Some(2), Some(5), None)
            .expect("a snapshot-less reconnect needs only the top-level index");
    }

    #[test]
    fn a_departed_index_lives_until_final_seq_is_covered() {
        let (a, b) = (id(1), id(2));
        let room = [player(a, 1, Some(0)), player(b, 1, Some(1))];
        let mut state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);

        // b leaves with two frames still in flight.
        state.note_player_left(b, Some(1), Some(2)).expect("leave");
        table.leave(b, Some(1), &state);
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));
        state
            .record_game_data(b, Some(1), Some(1), None, None)
            .expect("seq 1");
        table.after_frame(1, &state);
        assert_eq!(table.resolve(1, &state), Ok(resolved(b, 1)));
        state
            .record_game_data(b, Some(2), Some(1), None, None)
            .expect("seq 2");
        // The frame that covers final_seq retires the index.
        table.after_frame(1, &state);
        assert!(table
            .resolve(1, &state)
            .unwrap_err()
            .contains("unknown sender_index 1"));
    }

    #[test]
    fn a_covered_departure_retires_at_once_and_a_late_lookup_is_refused() {
        let (a, b) = (id(1), id(2));
        let room = [player(a, 1, Some(0)), player(b, 1, Some(1))];
        let mut state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);
        // final_seq 0: nothing in flight.
        state.note_player_left(b, Some(1), Some(0)).expect("leave");
        table.leave(b, Some(1), &state);
        assert_eq!(table.len(), 1);

        // A departed entry that accountability retired behind the table's
        // back (a gap report covered it) is refused as retired.
        let mut state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);
        state.note_player_left(b, Some(1), Some(3)).expect("leave");
        table.leave(b, Some(1), &state);
        let covered = accountability(&[player(a, 1, Some(0))]);
        let error = table.resolve(1, &covered).unwrap_err();
        assert!(error.contains("retired sender_index 1"), "{error}");
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn the_table_is_bounded_and_evicts_departed_entries_first() {
        let live = id(1);
        let room = [player(live, 1, Some(0))];
        let state = accountability(&room);
        let mut table = SenderIndexTable::default();
        table.replace(&room);
        // Fill the table with departed entries that accountability (a fresh
        // state) still holds, then with one superseded entry.
        for index in 1..MAX_SENDER_INDEXES as u32 {
            table.entries.insert(
                index,
                Entry {
                    player_id: id(u128::from(index) + 10),
                    epoch: Some(1),
                    status: Status::Departed,
                },
            );
        }
        assert_eq!(table.len(), MAX_SENDER_INDEXES);
        // The sweep drops every departed entry accountability does not hold.
        table.join(&player(id(9), 1, Some(9_000)), &state);
        assert_eq!(table.len(), 2);

        // With entries accountability does need, eviction removes the
        // oldest departed entry and never a live one.
        let mut holding = DeliveryAccountability::new(true);
        let mut players = vec![player(live, 1, Some(0))];
        for index in 1..MAX_SENDER_INDEXES as u32 {
            players.push(player(id(u128::from(index) + 10), 1, Some(index)));
        }
        holding.rebaseline_snapshot(&players).expect("baseline");
        let mut table = SenderIndexTable::default();
        table.replace(&players);
        for index in 1..MAX_SENDER_INDEXES as u32 {
            let departed = id(u128::from(index) + 10);
            holding
                .note_player_left(departed, Some(1), Some(1))
                .expect("leave");
            table.leave(departed, Some(1), &holding);
        }
        assert_eq!(table.len(), MAX_SENDER_INDEXES);
        let newcomer = player(id(5), 1, Some(9_001));
        table.join(&newcomer, &holding);
        assert_eq!(table.len(), MAX_SENDER_INDEXES);
        assert!(table.entries.contains_key(&0), "the live entry survives");
        assert!(!table.entries.contains_key(&1), "the oldest departed goes");
        assert!(table.entries.contains_key(&9_001));
    }
}
